//! Chrome DevTools Protocol 客户端。
//!
//! 与 Python 版的关键差异：Python 每个页面开一条 WebSocket、请求-响应严格串行
//! （每次 `send` 都要拿锁、逐条读直到 id 匹配）。这里是一条连接 + pending 表
//! 的多路复用实现：任意多个调用可以同时在飞，事件帧不会挡住响应帧，
//! 读取循环由独立 tokio 任务承担。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

pub type CdpResult<T> = Result<T, CdpError>;

#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("CDP {0}: {1}")]
    Protocol(String, String),
    #[error("CDP {0} 超时")]
    Timeout(String),
    #[error("CDP 连接已关闭")]
    Closed,
    #[error("CDP 传输错误: {0}")]
    Transport(String),
}

struct Pending {
    tx: oneshot::Sender<CdpResult<Value>>,
}

pub struct Cdp {
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    timeout: std::time::Duration,
}

impl Cdp {
    pub async fn connect(ws_url: &str, timeout: std::time::Duration) -> CdpResult<Self> {
        use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
        // muse.ai 的生成结果（尤其视频）经 base64 回传，单帧很容易超过默认 64 MiB。
        let cfg = WebSocketConfig {
            max_message_size: Some(256 << 20),
            max_frame_size: None,
            ..Default::default()
        };
        let (stream, _resp) =
            tokio_tungstenite::connect_async_with_config(ws_url, Some(cfg), false)
                .await
                .map_err(|e| CdpError::Transport(e.to_string()))?;
        let (mut sink, mut source) = stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();

        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let pending: Arc<Mutex<HashMap<u64, Pending>>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let pending_reader = pending.clone();
        let closed_reader = closed.clone();

        tokio::spawn(async move {
            while let Some(msg) = source.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        let Some(id) = v.get("id").and_then(Value::as_u64) else {
                            continue; // 事件帧：本实现不消费事件
                        };
                        let Some(slot) = pending_reader.lock().await.remove(&id) else {
                            continue;
                        };
                        if let Some(err) = v.get("error") {
                            let _ = slot.tx.send(Err(CdpError::Protocol(
                                v.get("method")
                                    .and_then(Value::as_str)
                                    .unwrap_or("call")
                                    .to_string(),
                                err.to_string(),
                            )));
                        } else {
                            let _ = slot.tx.send(Ok(v));
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
            closed_reader.store(true, Ordering::SeqCst);
            // 连接断开：所有在飞的调用立即失败，而不是各自等到超时。
            let mut map = pending_reader.lock().await;
            for (_, slot) in map.drain() {
                let _ = slot.tx.send(Err(CdpError::Closed));
            }
        });

        Ok(Cdp {
            tx,
            pending,
            next_id: AtomicU64::new(0),
            closed,
            timeout,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub async fn send(&self, method: &str, params: Value) -> CdpResult<Value> {
        self.send_timeout(method, params, self.timeout).await
    }

    pub async fn send_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> CdpResult<Value> {
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, Pending { tx });
        let frame = json!({"id": id, "method": method, "params": params}).to_string();
        if self.tx.send(frame).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(CdpError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(CdpError::Timeout(method.to_string()))
            }
        }
    }

    /// Runtime.evaluate 的便捷封装：直接返回 JS 的字符串/数值结果。
    pub async fn js(&self, expr: &str) -> CdpResult<Value> {
        self.js_opts(expr, false, None).await
    }

    pub async fn js_opts(
        &self,
        expr: &str,
        await_promise: bool,
        timeout: Option<std::time::Duration>,
    ) -> CdpResult<Value> {
        let res = self
            .send_timeout(
                "Runtime.evaluate",
                json!({
                    "expression": expr,
                    "returnByValue": true,
                    "awaitPromise": await_promise
                }),
                timeout.unwrap_or(self.timeout),
            )
            .await?;
        // 页面里的异常当成错误抛出：Python 版这里会静默返回 None，导致
        // 明明脚本报错却被当成「找不到元素」，排查成本很高。
        if let Some(details) = res.pointer("/result/exceptionDetails") {
            return Err(CdpError::Protocol(
                "Runtime.evaluate".into(),
                details
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("JS 执行异常")
                    .to_string(),
            ));
        }
        let result = res.pointer("/result/result").cloned().unwrap_or(Value::Null);
        if let Some(v) = result.get("value") {
            return Ok(v.clone());
        }
        if result.get("objectId").is_some() || result.get("subtype").is_some() {
            return Ok(Value::Null);
        }
        Ok(result)
    }

    /// 求值并返回 JS 结果里的 objectId（上传控件交给 DOM.setFileInputFiles 用）。
    pub async fn js_object_id(&self, expr: &str) -> CdpResult<Option<String>> {
        let res = self
            .send(
                "Runtime.evaluate",
                json!({"expression": expr, "returnByValue": false}),
            )
            .await?;
        Ok(res
            .pointer("/result/result/objectId")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut map = self.pending.lock().await;
        for (_, slot) in map.drain() {
            let _ = slot.tx.send(Err(CdpError::Closed));
        }
    }
}

/// 从 `http://127.0.0.1:port/json/version` 取浏览器级 WebSocket 地址。
pub async fn debug_ws_url(port: u16) -> Option<String> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let value: Value = client.get(url).send().await.ok()?.json().await.ok()?;
    value
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
}
