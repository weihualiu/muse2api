//! 账号级代理：地址规范化、对外脱敏、reqwest 侧转发，以及给 Chromium 用的
//! 本地回环中继。
//!
//! Chromium 的 `--proxy-server` 不支持 SOCKS5 认证，新版也不接受带凭据的
//! HTTP 代理，所以浏览器流量统一走本机中继（与 Python 版 `proxy.py` 行为一致）。

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProxyCfg {
    #[serde(default)]
    pub server: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
}

pub struct ProxyError(pub String);

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::fmt::Debug for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ProxyError {}

const USE_HINT: &str = "Use http://host:port, socks5://host:port or socks5h://host:port";

/// `http://h:1` / `socks5://h:1` / `socks5h://h:1`，拒绝带凭据或路径的写法。
pub fn normalize_server(value: &str) -> Result<String, ProxyError> {
    let raw = value.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err(ProxyError(USE_HINT.into()));
    }
    let parsed = Url::parse(raw).map_err(|_| ProxyError(USE_HINT.into()))?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "socks5" | "socks5h") {
        return Err(ProxyError(USE_HINT.into()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ProxyError(USE_HINT.into()));
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some()
    {
        return Err(ProxyError(USE_HINT.into()));
    }
    let host = parsed.host_str().ok_or(ProxyError(USE_HINT.into()))?;
    if host.contains('/') || host.contains('\\') || host.contains('@') || host.contains('%') {
        return Err(ProxyError(USE_HINT.into()));
    }
    let port = parsed
        .port()
        .unwrap_or(if scheme.starts_with("socks5") { 1080 } else { 80 });
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(format!("{scheme}://{host}:{port}"))
}

/// 粘贴整条 `http://user:pass@host:port` 时拆成 server + 凭据。
pub fn split_proxy_url(value: &Value) -> Result<Option<ProxyCfg>, ProxyError> {
    let Some(raw) = value.get("server").and_then(Value::as_str) else {
        return Ok(None);
    };
    let parsed = match Url::parse(raw.trim()) {
        Ok(u) => u,
        Err(_) => return Ok(None),
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return Ok(None);
    }
    let password = parsed.password().unwrap_or("");
    let origin = format!(
        "{}://{}",
        parsed.scheme(),
        parsed
            .host_str()
            .map(|h| if h.contains(':') {
                format!("[{h}]:{}", parsed.port().unwrap_or(80))
            } else {
                format!("{h}:{}", parsed.port().unwrap_or(80))
            })
            .unwrap_or_default()
    );
    let server = normalize_server(&origin).map_err(|_| {
        ProxyError(
            "Invalid proxy URL; use http://user:password@host:port or socks5://user:password@host:port"
                .into(),
        )
    })?;
    Ok(Some(ProxyCfg {
        server,
        username: percent_decode(parsed.username()),
        password: percent_decode(password),
    }))
}

fn percent_decode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .to_string()
}

/// 管理接口展示用：绝不回显密码。
pub fn public_proxy(proxy: Option<&ProxyCfg>) -> Option<Value> {
    let p = proxy?;
    if p.server.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "server": p.server,
        "username": p.username,
        "has_password": !p.password.is_empty(),
    }))
}

pub fn is_socks(server: &str) -> bool {
    server.starts_with("socks5")
}

pub fn host_port(server: &str) -> (String, u16) {
    match Url::parse(server) {
        Ok(u) => (
            u.host_str().unwrap_or("127.0.0.1").to_string(),
            u.port().unwrap_or(if is_socks(server) { 1080 } else { 80 }),
        ),
        Err(_) => ("127.0.0.1".into(), 80),
    }
}

/// 给 reqwest 客户端装上该账号的出口；代理失败绝不静默回退直连。
pub fn apply_reqwest_proxy(
    builder: reqwest::ClientBuilder,
    proxy: Option<&ProxyCfg>,
) -> Result<reqwest::ClientBuilder, ProxyError> {
    let Some(p) = proxy else {
        return Ok(builder);
    };
    if p.server.is_empty() {
        return Ok(builder);
    }
    let rp = reqwest::Proxy::all(&p.server)
        .map_err(|e| ProxyError(format!("代理地址无效: {e}")))?;
    let rp = if p.username.is_empty() && p.password.is_empty() {
        rp
    } else {
        rp.basic_auth(&p.username, &p.password)
    };
    Ok(builder.proxy(rp))
}

// ---------------------------------------------------------------- 本地中继

/// 一条存活的本机代理，Chromium 通过 `--proxy-server=http://127.0.0.1:port` 使用。
pub struct Relay {
    pub url: String,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

struct RelayInner {
    address: (String, u16),
    socks: bool,
    authorization: Option<String>,
    closed: Arc<AtomicBool>,
    stop: watch::Receiver<bool>,
}

impl Relay {
    pub async fn start(proxy: ProxyCfg) -> Result<Relay, ProxyError> {
        let server = normalize_server(&proxy.server)?;
        let (host, port) = host_port(&server);
        let authorization = if proxy.username.is_empty() && proxy.password.is_empty() {
            None
        } else {
            let raw = format!("{}:{}", proxy.username, proxy.password);
            Some(format!(
                "Basic {}",
                base64_encode(raw.as_bytes())
            ))
        };
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| ProxyError(format!("无法监听本地中继端口: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| ProxyError(e.to_string()))?;
        tracing::info!(
            upstream = %server,
            socks = is_socks(&server),
            relay = %format!("127.0.0.1:{}", addr.port()),
            "本地代理中继已启动"
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let inner = Arc::new(RelayInner {
            address: (host, port),
            socks: is_socks(&server),
            authorization,
            closed: Arc::new(AtomicBool::new(false)),
            stop: stop_rx.clone(),
        });
        let task = tokio::spawn(async move {
            loop {
                let mut stop = inner.stop.clone();
                let accepted = tokio::select! {
                    r = listener.accept() => r,
                    _ = stop.changed() => break,
                };
                let Ok((socket, _)) = accepted else { continue };
                let inner2 = inner.clone();
                tokio::spawn(async move {
                    let _ = handle_client(socket, inner2).await;
                });
            }
        });
        Ok(Relay {
            url: format!("http://127.0.0.1:{}", addr.port()),
            stop: stop_tx,
            task,
        })
    }
}

impl RelayInner {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || *self.stop.borrow()
    }
}

async fn handle_client(mut client: TcpStream, inner: Arc<RelayInner>) -> std::io::Result<()> {
    if inner.is_closed() {
        return Ok(());
    }
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        let n = client.read(&mut byte).await?;
        if n == 0 {
            return Ok(());
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > 65536 {
            return Ok(());
        }
    }
    let text = String::from_utf8_lossy(&head[..head.len() - 4]).to_string();
    let mut lines = text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(());
    };
    let parts: Vec<&str> = request_line.splitn(3, ' ').collect();
    if parts.len() < 3 {
        return Ok(());
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);
    if method != "CONNECT" && !target.starts_with("http://") {
        return Ok(());
    }
    let headers: Vec<String> = lines
        .filter(|l| {
            let name = l.split(':').next().unwrap_or("").to_ascii_lowercase();
            !matches!(
                name.as_str(),
                "proxy-authorization" | "proxy-connection" | "connection"
            )
        })
        .map(str::to_string)
        .collect();

    let upstream = if inner.socks {
        let (host, port) = if method == "CONNECT" {
            let (h, p) = host_port(&format!("http://{target}"));
            (h, p)
        } else {
            let u = Url::parse(target).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad uri")
            })?;
            (
                u.host_str().unwrap_or_default().to_string(),
                u.port_or_known_default().unwrap_or(80),
            )
        };
        if host.is_empty() {
            return Ok(());
        }
        let (ah, ap) = inner.address.clone();
        let sock = TcpStream::connect((ah.as_str(), ap)).await?;
        match socks5_connect(sock, &host, port, &inner).await {
            Ok(s) => s,
            Err(e) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return Err(e);
            }
        }
    } else {
        let (ah, ap) = inner.address.clone();
        TcpStream::connect((ah.as_str(), ap)).await?
    };

    // CONNECT：把原始请求（补上认证头）转给上游，返回 200 后进入隧道。
    let mut out = Vec::new();
    if method == "CONNECT" || !inner.socks {
        out.extend_from_slice(request_line.as_bytes());
        out.extend_from_slice(b"\r\n");
        for h in &headers {
            out.extend_from_slice(h.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if let Some(auth) = &inner.authorization {
            out.extend_from_slice(b"Proxy-Authorization: ");
            out.extend_from_slice(auth.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if method != "CONNECT" {
            out.extend_from_slice(b"Connection: close\r\n");
        }
        out.extend_from_slice(b"\r\n");
    } else {
        // SOCKS 上游 + 明文 HTTP：改写为 origin-form 再发。
        let u = Url::parse(target)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad uri"))?;
        let mut path = u.path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(q) = u.query() {
            path.push('?');
            path.push_str(q);
        }
        out.extend_from_slice(format!("{method} {path} {version}\r\n").as_bytes());
        for h in &headers {
            out.extend_from_slice(h.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"Connection: close\r\n\r\n");
    }

    let mut upstream = upstream;
    upstream.write_all(&out).await?;

    if method == "CONNECT" {
        // 上游的 200 响应必须原样回给浏览器（不含认证头透传）。
        let mut resp = Vec::with_capacity(128);
        let mut b = [0u8; 1];
        loop {
            if upstream.read(&mut b).await? == 0 {
                return Ok(());
            }
            resp.push(b[0]);
            if resp.ends_with(b"\r\n\r\n") {
                break;
            }
            if resp.len() > 65536 {
                return Ok(());
            }
        }
        let ok = resp.starts_with(b"HTTP/1.");
        client.write_all(&resp).await?;
        if !ok {
            return Ok(());
        }
    }

    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn socks5_connect(
    mut sock: TcpStream,
    host: &str,
    port: u16,
    inner: &RelayInner,
) -> std::io::Result<TcpStream> {
    let need_auth = inner.authorization.is_some();
    let method = if need_auth { 2u8 } else { 0u8 };
    sock.write_all(&[5, 1, method]).await?;
    let mut resp = [0u8; 2];
    sock.read_exact(&mut resp).await?;
    if resp != [5, method] {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "SOCKS5 认证方式被拒绝",
        ));
    }
    if need_auth {
        let user = inner_user(inner);
        let pass = inner_pass(inner);
        if user.len() > 255 || pass.len() > 255 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SOCKS5 凭据超过 255 字节",
            ));
        }
        let mut buf = vec![1u8, user.len() as u8];
        buf.extend_from_slice(&user);
        buf.push(pass.len() as u8);
        buf.extend_from_slice(&pass);
        sock.write_all(&buf).await?;
        let mut r = [0u8; 2];
        sock.read_exact(&mut r).await?;
        if r != [1, 0] {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "SOCKS5 认证失败",
            ));
        }
    }
    let mut req = vec![5u8, 1, 0];
    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(1);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(4);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let d = host.as_bytes();
        if d.is_empty() || d.len() > 255 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "SOCKS5 域名无效",
            ));
        }
        req.push(3);
        req.push(d.len() as u8);
        req.extend_from_slice(d);
    }
    req.extend_from_slice(&port.to_be_bytes());
    sock.write_all(&req).await?;
    let mut head = [0u8; 4];
    sock.read_exact(&mut head).await?;
    if head[0] != 5 || head[1] != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "SOCKS5 连接被拒绝",
        ));
    }
    let extra = match head[3] {
        1 => 4,
        3 => {
            let mut l = [0u8; 1];
            sock.read_exact(&mut l).await?;
            l[0] as usize
        }
        4 => 16,
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "SOCKS5 响应无效",
            ))
        }
    };
    let mut skip = vec![0u8; extra + 2];
    sock.read_exact(&mut skip).await?;
    Ok(sock)
}

// 认证头是 `Basic base64(user:pass)`，解析出原始凭据供 SOCKS5 握手使用。
fn inner_user(inner: &RelayInner) -> Vec<u8> {
    decode_basic(inner).map(|(u, _)| u).unwrap_or_default()
}
fn inner_pass(inner: &RelayInner) -> Vec<u8> {
    decode_basic(inner).map(|(_, p)| p).unwrap_or_default()
}
fn decode_basic(inner: &RelayInner) -> Option<(Vec<u8>, Vec<u8>)> {
    let auth = inner.authorization.as_ref()?;
    let b64 = auth.strip_prefix("Basic ")?;
    let raw = base64_decode(b64.as_bytes())?;
    let idx = raw.iter().position(|b| *b == b':')?;
    Some((raw[..idx].to_vec(), raw[idx + 1..].to_vec()))
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}
fn base64_decode(data: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}
