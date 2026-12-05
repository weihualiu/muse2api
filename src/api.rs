//! HTTP 接口层：OpenAI 兼容 API + 管理后台 API + 管理页面。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::engine::{
    ErrorKind, GenOutput, MuseError, MAX_REFERENCE_IMAGE_BYTES, MAX_REFERENCE_TOTAL_BYTES,
};
use crate::model::*;
use crate::oa_images::{Endpoint, ImageApiRequest as OaImageRequest, Spec};
use crate::pool::{Callbacks, Service};
use crate::prompt::*;
use crate::imgfmt;
use crate::store::{now_ts, AccountPatch, Store};
use crate::thumbnails::{self, ThumbError};

const MIB: usize = 1024 * 1024;

/// 请求体上限：参考素材总量 100 MiB 走 JSON 时 base64 膨胀 4/3，
/// 再留 16 MiB 给提示词、字段名和 multipart 边界。
/// axum 的 `Json`/`Multipart` 提取器默认只允许 2 MiB，
/// 比业务上限（单素材 40 MiB / 合计 100 MiB）小得多，
/// 不放宽的话「带参考视频/音频/文档的请求」会在进业务校验前被 413 掉。
pub const MAX_REQUEST_BODY: usize = MAX_REFERENCE_TOTAL_BYTES / 3 * 4 + 16 * MIB;

/// 不落盘模式下，成品在内存缓存里的最长保留时间。
/// 只按 TTL 回收，**不**在首次下载后立刻删除：ArcReel 可能对同一成片
/// 既走 `/v1/media/{name}` 又走 `/v1/videos/{id}/content`，或失败重试，
/// 删早了会把正常流程打断。
const MEDIA_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

pub struct AppState {
    pub cfg: &'static Config,
    pub store: Arc<Store>,
    pub engine: Arc<crate::engine::Engine>,
    pub service: Arc<Service>,
    pub api_key: std::sync::RwLock<String>,
    /// `MUSE2API_PERSIST_MEDIA=0` 时的成品内存缓存，key 为 media_dir 下的文件名。
    pub media_cache: std::sync::RwLock<HashMap<String, CachedMedia>>,
}

/// 内存里暂存的成品：字节 + MIME + 入缓存时间。
pub struct CachedMedia {
    pub bytes: Bytes,
    pub mime: String,
    pub stored_at: Instant,
}

/// 解析对外基址：显式配置 > 反代头 > Host 头 > 本地兜底。
/// **永远返回带 scheme 的绝对地址**——客户端会把响应里的 `url` 直接当 URL 解析，
/// 相对路径拿不到 scheme 就报 `URL scheme is not allowed: (none)`。
fn resolve_base(configured: &str, headers: &HeaderMap, port: u16) -> String {
    let configured = configured.trim().trim_end_matches('/');
    if !configured.is_empty() {
        return configured.to_string();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|p| p == "http" || p == "https")
        .unwrap_or_else(|| "http".to_string());
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("x-forwarded-host")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    format!("{proto}://{host}")
}

impl AppState {
    fn key(&self) -> String {
        self.api_key.read().unwrap().clone()
    }

    fn check_auth(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let key = self.key();
        if key.is_empty() {
            return Ok(());
        }
        let Some(raw) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        else {
            return Err(api_err(401, "缺少 Authorization: Bearer <key>"));
        };
        if !raw.to_lowercase().starts_with("bearer ") {
            return Err(api_err(401, "缺少 Authorization: Bearer <key>"));
        }
        let token = raw[7..].trim();
        if token.is_empty() || token != key {
            return Err(api_err(401, "API key 无效"));
        }
        Ok(())
    }

    fn request_base(&self, headers: &HeaderMap) -> String {
        resolve_base(&self.cfg.public_base(), headers, self.cfg.port)
    }

    fn media_url_at(&self, base: &str, name: &str) -> String {
        format!("{base}/v1/media/{name}")
    }

    /// 不落盘模式：把成品收进内存缓存并删除磁盘文件。
    /// 落盘模式、文件名为空或读取失败时什么都不做，磁盘文件原样保留。
    async fn stash_media(&self, filename: &str, bytes: Vec<u8>, mime_hint: &str) {
        if self.cfg.persist_media || filename.is_empty() || bytes.is_empty() {
            return;
        }
        let mime = if mime_hint.trim().is_empty() {
            mime_guess::from_path(filename)
                .first_or_octet_stream()
                .to_string()
        } else {
            mime_hint.to_string()
        };
        self.reap_media_cache();
        {
            let mut cache = self.media_cache.write().unwrap();
            cache.insert(
                filename.to_string(),
                CachedMedia {
                    bytes: Bytes::from(bytes),
                    mime,
                    stored_at: Instant::now(),
                },
            );
        }
        let _ = tokio::fs::remove_file(self.cfg.media_dir().join(filename)).await;
    }

    /// 从磁盘读成品再入缓存（用于拿不到内存字节的任务路径）。
    async fn stash_media_from_disk(&self, filename: &str, path: &std::path::Path, mime_hint: &str) {
        if self.cfg.persist_media || filename.is_empty() {
            return;
        }
        if let Ok(bytes) = tokio::fs::read(path).await {
            self.stash_media(filename, bytes, mime_hint).await;
        }
    }

    /// 丢掉过期条目。每次读写缓存都顺手扫一遍，省掉后台清理任务。
    fn reap_media_cache(&self) {
        let mut cache = self.media_cache.write().unwrap();
        let now = Instant::now();
        cache.retain(|_, v| now.duration_since(v.stored_at) < MEDIA_CACHE_TTL);
    }

    fn cached_media(&self, name: &str) -> Option<(Bytes, String)> {
        self.reap_media_cache();
        let cache = self.media_cache.read().unwrap();
        cache
            .get(name)
            .map(|c| (c.bytes.clone(), c.mime.clone()))
    }

    /// 命中内存缓存时直接构造响应（支持 Range）；未命中返回 None，由调用方回落磁盘。
    fn cached_media_response(&self, name: &str, range: Option<&str>) -> Option<Response> {
        let (bytes, mime) = self.cached_media(name)?;
        Some(bytes_response(bytes, &mime, range))
    }
}

// ---------------------------------------------------------------- 错误

pub struct ApiError {
    pub status: u16,
    pub body: Value,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.body)).into_response()
    }
}

/// /v1/* 用 OpenAI 的错误体，管理接口用 {"detail": ...}（前端依赖这个字段）。
pub fn api_err(status: u16, message: &str) -> ApiError {
    ApiError {
        status,
        body: openai_error(message, err_type(status), status),
    }
}

/// 带 `param` / `code` 的 OpenAI 错误：让客户端知道「是哪个字段错了」。
pub fn api_err_param(
    status: u16,
    message: &str,
    param: Option<&str>,
    code: Option<&str>,
) -> ApiError {
    ApiError {
        status,
        body: openai_error_full(message, err_type(status), param, code),
    }
}

/// JSON 提取器：解析失败时回 OpenAI 的 400，而不是 axum 的 `text/plain`。
/// 这一步很关键：客户端把 `n` 写成 `"1"`、把 `size` 写成对象时，
/// 默认提取器会吐一段纯文本 422，OpenAI SDK 只能抛 `UnprocessableEntityError`
/// 且拿不到 `error.message`，看起来像「网关挂了」。
pub struct ApiJson<T>(pub T);

#[axum::async_trait]
impl<S, T> axum::extract::FromRequest<S> for ApiJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(
        req: axum::extract::Request,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(ApiJson(value)),
            Err(rej) => {
                let detail = rej.body_text();
                Err(api_err_param(
                    400,
                    &format!("请求体不合法：{detail}"),
                    None,
                    Some("invalid_json"),
                ))
            }
        }
    }
}

/// 鉴权提取器：放在 body 提取器**之前**，让 401 先返回。
///
/// 若照旧把 `check_auth` 写在 handler 里，axum 会先把整个请求体读完（参考素材
/// 允许到 100 MiB）再进 handler，未授权请求也能消耗解析成本，且错误码会先报
/// 400（body 不合法）而不是 401。
pub struct Auth {
    /// 按本次请求推断出的外部基址，用于拼绝对的 `/v1/media/*` 地址。
    pub base: String,
}

#[axum::async_trait]
impl axum::extract::FromRequestParts<Arc<AppState>> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        state.check_auth(&parts.headers)?;
        Ok(Auth {
            base: state.request_base(&parts.headers),
        })
    }
}

pub fn adm_err(status: u16, message: &str) -> ApiError {
    ApiError {
        status,
        body: json!({"detail": message}),
    }
}

impl From<MuseError> for ApiError {
    fn from(e: MuseError) -> Self {
        let status = match e.kind {
            ErrorKind::Auth => 401,
            ErrorKind::RefSafety => 400,
            ErrorKind::Cancelled => 499,
            _ => 502,
        };
        ApiError {
            status,
            body: openai_error(&e.msg, err_type(status), status),
        }
    }
}

// ---------------------------------------------------------------- 路由

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/models", get(models))
        .route("/v1/models/:model_id", get(model_by_id))
        .route("/v1/images/generations", post(images_generations))
        .route("/v1/images/edits", post(images_edits))
        .route("/v1/images/variations", post(images_variations))
        .route("/v1/images/tasks", post(create_image_task))
        .route("/v1/images/tasks/:task_id", get(get_image_task))
        .route("/v1/videos", post(create_video))
        .route("/v1/videos/generations", post(create_video))
        .route("/v1/videos/:task_id", get(get_video))
        .route("/v1/videos/generations/:task_id", get(get_video))
        .route("/v1/videos/:task_id/content", get(get_video_content))
        .route(
            "/v1/videos/generations/:task_id/content",
            get(get_video_content),
        )
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/responses", post(responses_api))
        .route("/v1/media/:name", get(get_media))
        .route("/v1/media/:name/thumbnail", get(get_media_thumbnail))
        .route("/admin", get(admin_page))
        .route("/", get(admin_page))
        .route(
            "/admin/generation-queue",
            get(get_generation_queue).put(save_generation_queue),
        )
        .route("/admin/status", get(admin_status))
        .route("/admin/accounts", get(list_accounts).post(add_account))
        .route("/admin/accounts/keepalive", post(keepalive_all))
        .route("/admin/accounts/:aid", patch(patch_account).delete(del_account))
        .route("/admin/accounts/:aid/test", post(test_account))
        .route("/admin/accounts/:aid/relogin", post(test_account))
        .route("/admin/accounts/:aid/cookies", post(update_cookies))
        .route("/admin/accounts/:aid/quota", post(query_quota))
        .route("/admin/accounts/:aid/keepalive", post(keepalive_one))
        .route("/admin/accounts/:aid/proxy/test", post(test_account_proxy))
        .route("/admin/keepalive/status", get(keepalive_status))
        .route("/admin/quota", post(query_any_quota))
        .route("/admin/apikey", get(get_apikey))
        .route("/admin/apikey/rotate", post(rotate_apikey))
        .route("/admin/tasks", get(admin_tasks))
        .route("/admin/tasks/clear", post(clear_tasks))
        .route("/admin/tasks/:tid", delete(del_task))
        .route("/admin/media", get(admin_media))
        .route("/admin/media/delete", post(delete_media))
        .route("/admin/media/:name", delete(delete_single_media))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY))
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any)
                .expose_headers(tower_http::cors::Any),
        )
        .with_state(state)
}

// ---------------------------------------------------------------- 基础

async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok", "time": now_ts()}))
}

async fn readyz(State(state): State<Arc<AppState>>) -> Json<Value> {
    let accounts = state
        .store
        .list_accounts()
        .iter()
        .filter(|a| a.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    Json(json!({
        "status": if accounts > 0 { "ready" } else { "no_account" },
        "accounts": accounts,
        "browser_running": state.engine.browser_running(),
    }))
}

async fn models(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    Ok(Json(models_payload()))
}

/// `GET /v1/models/{id}`：官方 SDK 的 `client.models.retrieve()` 会打这个路径。
/// 只认三个真实模型名；别名（`gpt-4o` 之类）不进清单，避免客户端把别名当可选模型展示。
async fn model_by_id(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(model_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    match find_model(&model_id) {
        Some(entry) => Ok(Json(entry)),
        None => Err(api_err(404, &format!("模型 {model_id} 不存在"))),
    }
}

/// 编译期内嵌的管理页面：单文件部署时 `/admin` 也不会 404。
/// 磁盘上的 admin.html 优先（方便改前端不必重编译），缺失时回落到内嵌版本。
const ADMIN_HTML: &str = include_str!("../admin.html");

async fn admin_page(State(state): State<Arc<AppState>>) -> Response {
    let path = state.cfg.base_dir.join("admin.html");
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(_) => ADMIN_HTML.as_bytes().to_vec(),
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .body(Body::from(bytes))
        .unwrap()
}

// ---------------------------------------------------------------- 文件

/// 单段 Range 解析结果。多段范围（`bytes=0-1,5-6`）不支持，按整段返回。
#[derive(Debug, PartialEq)]
enum RangeOutcome {
    /// 没有 Range、或格式不认识 → 200 全量
    Full,
    /// 206，闭区间 [start, end]
    Partial(u64, u64),
    /// 起点越界 → 416
    Unsatisfiable,
}

fn parse_range(header: &str, size: u64) -> RangeOutcome {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return RangeOutcome::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        // 后缀范围 bytes=-N：最后 N 个字节
        let Ok(n) = b.parse::<u64>() else {
            return RangeOutcome::Full;
        };
        if n == 0 || size == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let n = n.min(size);
        return RangeOutcome::Partial(size - n, size - 1);
    }
    let Ok(start) = a.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    let end = if b.is_empty() {
        size.saturating_sub(1)
    } else {
        match b.parse::<u64>() {
            Ok(v) => v.min(size.saturating_sub(1)),
            Err(_) => return RangeOutcome::Full,
        }
    };
    if size == 0 || start >= size || start > end {
        return RangeOutcome::Unsatisfiable;
    }
    RangeOutcome::Partial(start, end)
}

async fn file_response(
    path: PathBuf,
    content_type: Option<&str>,
    cache: Option<&str>,
    range: Option<&str>,
) -> Response {
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return adm_err(404, "文件不存在").into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return adm_err(500, "读取失败").into_response();
    };
    let size = meta.len();
    let ct = content_type
        .map(str::to_string)
        .unwrap_or_else(|| {
            mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string()
        });

    // 之前这里声明了 Accept-Ranges: bytes 却不处理 Range 头，一律回 200 全量，
    // 比「不支持」更糟：Safari/iOS 会拿到 200 直接拒播，其他浏览器也无法拖动进度。
    match range.map(|h| parse_range(h, size)).unwrap_or(RangeOutcome::Full) {
        RangeOutcome::Unsatisfiable => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap(),
        RangeOutcome::Full => {
            let stream = tokio_util::io::ReaderStream::new(file);
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ct)
                .header(header::CONTENT_LENGTH, size)
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(c) = cache {
                builder = builder.header(header::CACHE_CONTROL, c);
            }
            builder
                .body(Body::from_stream(stream.map(|r| r.map_err(std::io::Error::other))))
                .unwrap()
        }
        RangeOutcome::Partial(start, end) => {
            let len = end - start + 1;
            let mut file = file;
            if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                return adm_err(500, "读取失败").into_response();
            }
            let stream = tokio_util::io::ReaderStream::new(file.take(len));
            let mut builder = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, ct)
                .header(header::CONTENT_LENGTH, len)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"))
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(c) = cache {
                builder = builder.header(header::CACHE_CONTROL, c);
            }
            builder
                .body(Body::from_stream(stream.map(|r| r.map_err(std::io::Error::other))))
                .unwrap()
        }
    }
}

fn safe_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..")
}

/// 内存缓存里的成品响应：Range 行为与 `file_response` 保持一致，
/// 这样 Safari/iOS 与拖进度条的场景在不落盘模式下也能正常工作。
fn bytes_response(bytes: Bytes, content_type: &str, range: Option<&str>) -> Response {
    let size = bytes.len() as u64;
    match range
        .map(|h| parse_range(h, size))
        .unwrap_or(RangeOutcome::Full)
    {
        RangeOutcome::Unsatisfiable => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap(),
        RangeOutcome::Full => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, size)
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::from(bytes))
            .unwrap(),
        RangeOutcome::Partial(start, end) => {
            let len = end - start + 1;
            let slice = bytes.slice(start as usize..end as usize + 1);
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, len)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::from(slice))
                .unwrap()
        }
    }
}

async fn get_media(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !safe_name(&name) {
        return adm_err(400, "非法文件名").into_response();
    }
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(resp) = state.cached_media_response(&name, range.as_deref()) {
        return resp;
    }
    file_response(state.cfg.media_dir().join(name), None, None, range.as_deref()).await
}

async fn get_media_thumbnail(State(state): State<Arc<AppState>>, Path(name): Path<String>) -> Response {
    match thumbnails::video_thumbnail(&state.cfg.media_dir(), &state.cfg.thumb_dir(), &name).await {
        Ok(p) => file_response(p, Some("image/jpeg"), Some("public, max-age=86400"), None).await,
        Err(ThumbError::InvalidName(e)) => adm_err(400, &e).into_response(),
        Err(ThumbError::NotFound) => adm_err(404, "文件不存在").into_response(),
        Err(ThumbError::Unavailable(e)) => adm_err(503, &e).into_response(),
    }
}

// ---------------------------------------------------------------- 参考素材预处理

async fn prepare_refs(
    state: &AppState,
    refs: &[String],
    label: &str,
) -> Result<Vec<String>, ApiError> {
    let mut out = Vec::with_capacity(refs.len());
    let mut total = 0usize;
    for (index, value) in refs.iter().enumerate() {
        let (data, mime) = state
            .engine
            .normalize_ref(value)
            .await
            .map_err(|e| api_err(400, &format!("{label}[{index}]: {}", e.msg)))?;
        total += data.len();
        if total > MAX_REFERENCE_TOTAL_BYTES {
            return Err(api_err(
                400,
                &format!(
                    "参考素材总大小超过 {} MiB 限制",
                    MAX_REFERENCE_TOTAL_BYTES / MIB
                ),
            ));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
        out.push(format!("data:{mime};base64,{b64}"));
    }
    Ok(out)
}

// ---------------------------------------------------------------- 生图

async fn image_response(state: &AppState, base: &str, req: &ImageRequest, res: &GenOutput) -> Value {
    let mut item = json!({
        "revised_prompt": req.prompt,
        "url": state.media_url_at(base, &res.filename),
        "size": req.size.clone().unwrap_or_else(|| "auto".into()),
        "kind": res.kind,
        "bytes": res.size,
    });
    if req.response_format == "b64_json" {
        // 不落盘模式下磁盘上已经没有文件了，回落到内存缓存。
        let bytes = match tokio::fs::read(&res.path).await {
            Ok(b) => Some(b),
            Err(_) => state.cached_media(&res.filename).map(|(b, _)| b.to_vec()),
        };
        if let Some(bytes) = bytes {
            item["b64_json"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            if let Some(obj) = item.as_object_mut() {
                obj.remove("url");
            }
        }
    }
    json!({"created": now_ts(), "data": [item]})
}

// ---------------------------------------------------------------- 生图（OpenAI 兼容层）

fn img_api_err(e: crate::oa_images::ImgErr) -> ApiError {
    api_err_param(e.status, &e.message, e.param, e.code)
}

/// OpenAI 请求 → 引擎内部请求（prompt 构造、参考素材收集都吃内部结构）。
fn to_image_request(r: &OaImageRequest, spec: &Spec) -> ImageRequest {
    ImageRequest {
        prompt: r.prompt.clone().unwrap_or_default(),
        model: spec.model.clone(),
        n: spec.n as i64,
        size: spec.size.clone().or_else(|| r.size.clone()),
        aspect_ratio: r.aspect_ratio.clone().or_else(|| spec.aspect.clone()),
        response_format: spec.response_format.clone(),
        timeout: r.timeout,
        extra: None,
        image: r.image.clone(),
        images: r.images.clone(),
        videos: r.videos.clone(),
        audios: r.audios.clone(),
        files: r.files.clone(),
        reference_image: r.reference_image.clone(),
        async_: r.async_,
    }
}

/// 把预处理好的参考素材回填进内部请求，供 prompt 构造判断「有没有参考图」。
fn attach_refs(mut internal: ImageRequest, prepared: &[String]) -> ImageRequest {
    if !prepared.is_empty() {
        internal.images = Some(prepared.iter().cloned().map(Value::String).collect());
    }
    internal
}

/// 只取参考素材字段，用于「先收集素材、再校验」的顺序（edits/variations 的必填判断依赖它）。
fn refs_from_request(r: &OaImageRequest) -> Result<Vec<String>, String> {
    let tmp = ImageRequest {
        prompt: r.prompt.clone().unwrap_or_default(),
        images: r.images.clone(),
        image: r.image.clone(),
        reference_image: r.reference_image.clone(),
        videos: r.videos.clone(),
        audios: r.audios.clone(),
        files: r.files.clone(),
        ..Default::default()
    };
    image_references(&tmp)
}

struct Finalized {
    filename: String,
    format: String,
    bytes: Vec<u8>,
    pixels: Option<(u32, u32)>,
}

/// 按 `output_format` 转码并落盘。未指定格式时保持源格式（不重编码）。
async fn finalize_image(
    state: &AppState,
    res: &GenOutput,
    spec: &Spec,
) -> Result<Finalized, ApiError> {
    let bytes = tokio::fs::read(&res.path)
        .await
        .map_err(|e| api_err(500, &format!("读取生成图片失败：{e}")))?;
    let source = imgfmt::sniff_format(&bytes)
        .or_else(|| match res.ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "png" => Some("png"),
            "jpg" | "jpeg" => Some("jpeg"),
            "webp" => Some("webp"),
            "gif" => Some("gif"),
            _ => None,
        })
        .unwrap_or("png");

    let pixels = if res.width > 0.0 && res.height > 0.0 {
        Some((res.width.round() as u32, res.height.round() as u32))
    } else {
        spec.pixels
    };

    let passthrough = Finalized {
        filename: res.filename.clone(),
        format: source.to_string(),
        bytes,
        pixels,
    };
    let Some(target) = spec.output_format.clone() else {
        return Ok(passthrough);
    };
    let recompress =
        matches!(target.as_str(), "jpeg" | "webp") && spec.output_compression.is_some();
    if target == source && !recompress {
        return Ok(passthrough);
    }

    let converted = {
        let src = passthrough.bytes.clone();
        let s = source.to_string();
        let t = target.clone();
        let c = spec.output_compression;
        tokio::task::spawn_blocking(move || imgfmt::to_format(&src, &s, &t, c))
            .await
            .map_err(|e| api_err(500, &format!("转码任务失败：{e}")))?
            .map_err(|e| api_err(400, &e))?
    };
    let stem = std::path::Path::new(&res.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image")
        .to_string();
    let filename = format!("{stem}{}", imgfmt::ext_of(&target));
    let path = state.cfg.media_dir().join(&filename);
    tokio::fs::write(&path, &converted)
        .await
        .map_err(|e| api_err(500, &format!("写入转码文件失败：{e}")))?;
    if filename != res.filename {
        let _ = tokio::fs::remove_file(&res.path).await;
    }
    Ok(Finalized {
        filename,
        format: target,
        bytes: converted,
        pixels,
    })
}

/// 三条路由共用的主流程：校验 → n 次生成 → 转码 → 组装响应（或 SSE）。
async fn handle_images(
    state: Arc<AppState>,
    mut req: OaImageRequest,
    endpoint: Endpoint,
    uploaded: Vec<String>,
    base: String,
) -> Result<Response, ApiError> {
    if endpoint == Endpoint::Variations && req.prompt.as_deref().unwrap_or("").trim().is_empty() {
        req.prompt = Some("生成这张图片的变体：主体、风格与构图保持一致，只在细节上做合理变化".into());
    }

    let mut refs = uploaded;
    refs.extend(refs_from_request(&req).map_err(|e| api_err_param(400, &e, None, None))?);
    let prepared = prepare_refs(&state, &refs, "images").await?;
    let spec = crate::oa_images::validate(&req, endpoint, !prepared.is_empty())
        .map_err(img_api_err)?;
    let mut internal = to_image_request(&req, &spec);
    // multipart 上传的图只存在于 `prepared` 里，必须回填到内部请求的 `images`，
    // 否则 prompt 构造会以为「没有参考图」，写出「请勿查找历史相册」这种自相矛盾的指令。
    internal = attach_refs(internal, &prepared);
    let kinds = reference_kinds(&prepared);
    let prompt = crate::oa_images::apply_hints(&build_image_prompt(&internal, Some(&kinds)), &spec);
    let timeout = req.timeout.unwrap_or(state.cfg.image_timeout);

    if req.async_ {
        return queue_image_task(state, internal, prompt, prepared, None, base).await;
    }

    let mut data = Vec::with_capacity(spec.n);
    let mut events = Vec::with_capacity(spec.n);
    let mut last_format = String::new();
    let mut last_pixels: Option<(u32, u32)> = None;

    for _ in 0..spec.n {
        let (res, _acc) = state
            .service
            .run_generation(
                &prompt,
                "image",
                timeout,
                None,
                prepared.clone(),
                Callbacks::default(),
            )
            .await?;
        let fin = finalize_image(&state, &res, &spec).await?;
        last_format = fin.format.clone();
        last_pixels = fin.pixels.or(last_pixels);
        let need_b64 = spec.stream || spec.response_format == "b64_json";
        let b64 = if need_b64 {
            Some(base64::engine::general_purpose::STANDARD.encode(&fin.bytes))
        } else {
            None
        };
        if spec.stream {
            let size = fin
                .pixels
                .map(|(w, h)| format!("{w}x{h}"))
                .or_else(|| spec.size.clone())
                .unwrap_or_else(|| "auto".into());
            events.push(crate::oa_images::completed_event(
                b64.as_deref().unwrap_or_default(),
                now_ts(),
                &spec,
                &fin.format,
                &size,
            ));
        }
        let item = match (spec.response_format.as_str(), b64) {
            ("b64_json", Some(b64)) => crate::oa_images::image_item(&prompt, None, Some(b64)),
            _ => crate::oa_images::image_item(
                &prompt,
                Some(state.media_url_at(&base, &fin.filename)),
                None,
            ),
        };
        data.push(item);
        // 不落盘模式：转码结果已在 fin.bytes 里，直接入缓存并删掉磁盘文件。
        state.stash_media(&fin.filename, fin.bytes, &res.mime).await;
    }

    if spec.stream {
        let mut frames = String::new();
        for ev in &events {
            frames.push_str(&crate::oa_images::sse_frame(ev));
        }
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from(frames))
            .map_err(|e| api_err(500, &format!("构造流式响应失败：{e}")));
    }

    let actual_size = last_pixels
        .map(|(w, h)| format!("{w}x{h}"))
        .or_else(|| spec.size.clone());
    Ok(Json(crate::oa_images::response(
        now_ts(),
        data,
        &spec,
        &last_format,
        actual_size,
    ))
    .into_response())
}

async fn images_generations(
    State(state): State<Arc<AppState>>,
    auth: Auth,
    ApiJson(req): ApiJson<OaImageRequest>,
) -> Result<Response, ApiError> {
    handle_images(state, req, Endpoint::Generations, Vec::new(), auth.base).await
}

async fn images_edits(
    State(state): State<Arc<AppState>>,
    auth: Auth,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (req, refs) = parse_image_body(&state, request).await?;
    handle_images(state, req, Endpoint::Edits, refs, auth.base).await
}

async fn images_variations(
    State(state): State<Arc<AppState>>,
    auth: Auth,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (req, refs) = parse_image_body(&state, request).await?;
    handle_images(state, req, Endpoint::Variations, refs, auth.base).await
}

/// edits / variations 的入参解析：multipart（官方 SDK 走这条）与 JSON 都支持。
async fn parse_image_body(
    state: &AppState,
    request: axum::extract::Request,
) -> Result<(OaImageRequest, Vec<String>), ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if !content_type.contains("multipart/form-data") {
        let bytes = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BODY)
            .await
            .map_err(|_| api_err(400, "请求体读取失败"))?;
        let body: Value = serde_json::from_slice(&bytes).map_err(|e| {
            api_err_param(
                400,
                &format!("请求体不合法：{e}"),
                None,
                Some("invalid_json"),
            )
        })?;
        return Ok((OaImageRequest::from_value(&body), Vec::new()));
    }

    let mut mp = Multipart::from_request(request, state)
        .await
        .map_err(|_| api_err_param(400, "multipart 解析失败", None, None))?;
    let mut req = OaImageRequest::default();
    let mut refs: Vec<String> = Vec::new();
    let mut upload_total = 0usize;

    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| api_err_param(400, &format!("multipart 解析失败：{e}"), None, None))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "prompt" => req.prompt = Some(field.text().await.unwrap_or_default()),
            "model" => req.model = Some(field.text().await.unwrap_or_default()),
            "size" => req.size = Some(field.text().await.unwrap_or_default()),
            "aspect_ratio" => req.aspect_ratio = Some(field.text().await.unwrap_or_default()),
            "quality" => req.quality = field.text().await.ok(),
            "background" => req.background = field.text().await.ok(),
            "output_format" => req.output_format = field.text().await.ok(),
            "moderation" => req.moderation = field.text().await.ok(),
            "style" => req.style = field.text().await.ok(),
            "input_fidelity" => req.input_fidelity = field.text().await.ok(),
            "user" => req.user = field.text().await.ok(),
            "safety_identifier" => req.safety_identifier = field.text().await.ok(),
            "response_format" => {
                req.response_format = Some(field.text().await.unwrap_or_else(|_| "url".into()))
            }
            "n" => {
                req.n = field
                    .text()
                    .await
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok())
            }
            "output_compression" => {
                req.output_compression = field
                    .text()
                    .await
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok())
            }
            "partial_images" => {
                req.partial_images = field
                    .text()
                    .await
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok())
            }
            "stream" => {
                req.stream = Some(matches!(
                    field.text().await.unwrap_or_default().trim(),
                    "true" | "1" | "yes"
                ))
            }
            "timeout" => {
                req.timeout = field
                    .text()
                    .await
                    .ok()
                    .and_then(|t| t.trim().parse().ok())
            }
            "async" => {
                let v = field.text().await.unwrap_or_default();
                req.async_ = v == "true" || v == "1";
            }
            // 蒙版：muse 没有对应通道，接受但不当参考图传（传了反而污染生成）
            "mask" | "markup" => {
                let _ = field.bytes().await;
            }
            "image" | "image[]" | "video" | "audio" | "file" => {
                let ctype = field
                    .content_type()
                    .map(|c| c.split(';').next().unwrap_or("").to_lowercase())
                    .unwrap_or_default();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| api_err(400, &format!("读取上传文件失败：{e}")))?;
                if bytes.len() > MAX_REFERENCE_IMAGE_BYTES {
                    return Err(api_err_param(
                        400,
                        &format!("{name} 超过 {} MiB 限制", MAX_REFERENCE_IMAGE_BYTES / MIB),
                        Some("image"),
                        None,
                    ));
                }
                upload_total += bytes.len();
                if upload_total > MAX_REFERENCE_TOTAL_BYTES {
                    return Err(api_err_param(
                        400,
                        &format!(
                            "参考素材总大小超过 {} MiB 限制",
                            MAX_REFERENCE_TOTAL_BYTES / MIB
                        ),
                        Some("image"),
                        None,
                    ));
                }
                let mime = if ctype.is_empty() {
                    "application/octet-stream".to_string()
                } else {
                    ctype
                };
                refs.push(format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                ));
            }
            _ => {}
        }
    }
    if refs.len() > 10 {
        return Err(api_err_param(400, "参考素材最多 10 个", Some("image"), None));
    }
    Ok((req, refs))
}

async fn create_image_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ImageRequest>,
) -> Result<Response, ApiError> {
    state.check_auth(&headers)?;
    let base = state.request_base(&headers);
    let idem = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let refs = image_references(&req).map_err(|e| api_err(400, &e))?;
    let prepared = prepare_refs(&state, &refs, "images").await?;
    let kinds = reference_kinds(&prepared);
    let prompt = build_image_prompt(&req, Some(&kinds));
    queue_image_task(state, req, prompt, prepared, idem, base).await
}

async fn queue_image_task(
    state: Arc<AppState>,
    req: ImageRequest,
    prompt: String,
    refs: Vec<String>,
    idempotency_key: Option<String>,
    base: String,
) -> Result<Response, ApiError> {
    if let Some(k) = &idempotency_key {
        if k.len() > 256 {
            return Err(api_err(400, "Idempotency-Key too long"));
        }
    }
    let request_hash = crate::engine::hex_sha256(
        format!(
            "{}|{}|{}|{:?}",
            req.model, prompt, req.size.clone().unwrap_or_default(), refs
        )
        .as_bytes(),
    );
    let key_hash = idempotency_key.as_ref().map(|k| crate::engine::hex_sha256(k.as_bytes()));

    if let Some(key) = &key_hash {
        if let Some(existing) = state
            .store
            .find_task_by_extra("image_request_key", &Value::String(key.clone()))
        {
            let same = existing
                .extra
                .get("image_request_hash")
                .and_then(Value::as_str)
                .map(|h| h == request_hash)
                .unwrap_or(false);
            if !same {
                return Err(api_err(409, "Idempotency-Key reused with different request"));
            }
            return Ok(Json(json!({
                "id": existing.id, "task_id": existing.id, "object": "image.task",
                "status": existing.status,
                "progress": existing.extra.get("progress").cloned().unwrap_or(json!(0)),
                "created_at": existing.created_at
            }))
            .into_response());
        }
    }
    if state.store.active_task_count("image") >= 8 {
        return Err(api_err(429, "Image queue is full; retry later"));
    }

    let task = state.store.create_task("image", &prompt);
    let tid = task.id.clone();
    let mut initial: Vec<(&str, Value)> = vec![
        ("api_prompt", json!(prompt)),
        ("size", json!(req.size)),
        ("response_format", json!(req.response_format)),
        ("progress", json!(0)),
        ("queue_elapsed", json!(0.0)),
    ];
    if let Some(k) = &key_hash {
        initial.push(("image_request_key", json!(k)));
        initial.push(("image_request_hash", json!(request_hash)));
    }
    state.store.update_task(&tid, &initial);

    let state2 = state.clone();
    let timeout = req.timeout.unwrap_or(state.cfg.image_timeout);
    tokio::spawn(async move {
        let store = state2.store.clone();
        let t0 = Instant::now();
        let queue = Arc::new(std::sync::Mutex::new(0.0f64));
        let started = Arc::new(AtomicBool::new(false));
        let cb = {
            let s_prog = store.clone();
            let t_prog = tid.clone();
            let on_progress = Arc::new(move |p: u32| {
                s_prog.update_task(&t_prog, &[("progress", json!(p))]);
            });
            let s_acq = store.clone();
            let t_acq = tid.clone();
            let started_acq = started.clone();
            let on_acquired = Arc::new(move || {
                started_acq.store(true, Ordering::SeqCst);
                s_acq.update_task(
                    &t_acq,
                    &[("status", json!("processing")), ("progress", json!(5))],
                );
            });
            let s_acc = store.clone();
            let t_acc = tid.clone();
            let on_account = Arc::new(move |aid: &str, attempt: u32| {
                s_acc.update_task(&t_acc, &[("account", json!(aid)), ("attempt", json!(attempt))]);
            });
            let s_q = store.clone();
            let t_q = tid.clone();
            let queue_q = queue.clone();
            let on_queue = Arc::new(move |secs: f64| {
                *queue_q.lock().unwrap() = secs;
                s_q.update_task(&t_q, &[("queue_elapsed", json!(secs))]);
            });
            let s_err = store.clone();
            let t_err = tid.clone();
            let on_error = Arc::new(move |msg: &str| {
                s_err.update_task(&t_err, &[("last_error", json!(msg))]);
            });
            Callbacks {
                on_progress: Some(on_progress),
                on_acquired: Some(on_acquired),
                on_account: Some(on_account),
                on_queue: Some(on_queue),
                on_error: Some(on_error),
            }
        };

        match state2
            .service
            .run_generation(&prompt, "image", timeout, None, refs, cb)
            .await
        {
            Ok((res, acc)) => {
                let total = t0.elapsed().as_secs_f64();
                let q = *queue.lock().unwrap();
                let url = state2.media_url_at(&base, &res.filename);
                state2
                    .stash_media_from_disk(&res.filename, &res.path, &res.mime)
                    .await;
                store.update_task(
                    &tid,
                    &[
                        ("status", json!("completed")),
                        ("progress", json!(100)),
                        ("account", json!(acc)),
                        ("elapsed", json!((total - q).max(0.0))),
                        ("total_elapsed", json!(total)),
                        ("url", json!(url)),
                        (
                            "result",
                            json!({"filename": res.filename, "size": res.size,
                                   "kind": res.kind, "url": url}),
                        ),
                    ],
                );
            }
            Err(e) => {
                let total = t0.elapsed().as_secs_f64();
                let q = *queue.lock().unwrap();
                store.update_task(
                    &tid,
                    &[
                        ("status", json!("failed")),
                        ("error", json!(e.msg)),
                        ("total_elapsed", json!(total)),
                        ("queue_elapsed", json!(q)),
                    ],
                );
            }
        }
    });

    Ok(Json(json!({
        "id": task.id, "task_id": task.id, "object": "image.task",
        "status": "queued", "progress": 0, "created_at": task.created_at
    }))
    .into_response())
}

async fn get_image_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let base = state.request_base(&headers);
    let task = state
        .store
        .get_task(&task_id)
        .filter(|t| t.kind == "image")
        .ok_or_else(|| api_err(404, "image task 不存在"))?;
    let mut out = serde_json::to_value(&task).unwrap_or(Value::Null);
    if task.status == "completed" {
        if let Some(result) = task.result.as_ref() {
            let req = ImageRequest {
                prompt: task.prompt.clone(),
                size: task.extra.get("size").and_then(|v| v.as_str()).map(str::to_string),
                response_format: task
                    .extra
                    .get("response_format")
                    .and_then(|v| v.as_str())
                    .unwrap_or("url")
                    .to_string(),
                ..Default::default()
            };
            let res = GenOutput {
                path: state
                    .cfg
                    .media_dir()
                    .join(result.get("filename").and_then(Value::as_str).unwrap_or("")),
                filename: result
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                size: result.get("size").and_then(Value::as_u64).unwrap_or(0),
                ext: String::new(),
                mime: String::new(),
                kind: result
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("image")
                    .to_string(),
                via: "blob".into(),
                attachment: String::new(),
                width: 0.0,
                height: 0.0,
            };
            let extra = image_response(&state, &base, &req, &res).await;
            if let (Some(out), Some(add)) = (out.as_object_mut(), extra.as_object()) {
                for (k, v) in add {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Ok(Json(out))
}

// ---------------------------------------------------------------- 生视频

/// `/v1/videos` 的入参解析：JSON 与 multipart 都支持。
///
/// OpenAI 官方 SDK 只要发现任一参数是文件（ArcReel 传 `input_reference` 参考图时
/// 就是这样），就会把整个请求编码成 `multipart/form-data`。此前 handler 直接用
/// `Json<VideoRequest>` 提取器，非 JSON 的 Content-Type 会被 axum 当场 415 掉，
/// 报 `Expected request with \`Content-Type: application/json\``。
async fn parse_video_body(
    state: &AppState,
    request: axum::extract::Request,
) -> Result<(VideoRequest, Vec<String>), ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    if !content_type.contains("multipart/form-data") {
        let bytes = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BODY)
            .await
            .map_err(|_| api_err(400, "请求体读取失败"))?;
        let req: VideoRequest = serde_json::from_slice(&bytes).map_err(|e| {
            api_err_param(
                400,
                &format!("请求体不合法：{e}"),
                None,
                Some("invalid_json"),
            )
        })?;
        return Ok((req, Vec::new()));
    }

    let mut mp = Multipart::from_request(request, state)
        .await
        .map_err(|_| api_err_param(400, "multipart 解析失败", None, None))?;
    let mut req = VideoRequest::default();
    let mut refs: Vec<String> = Vec::new();
    let mut upload_total = 0usize;

    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| api_err_param(400, &format!("multipart 解析失败：{e}"), None, None))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "prompt" => req.prompt = field.text().await.unwrap_or_default(),
            "model" => {
                let v = field.text().await.unwrap_or_default();
                if !v.trim().is_empty() {
                    req.model = v;
                }
            }
            // OpenAI 视频接口用 seconds，muse2api 内部字段叫 duration。
            "seconds" | "duration" => {
                req.duration = field
                    .text()
                    .await
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok())
            }
            "size" => {
                req.size = field.text().await.ok().filter(|v| !v.trim().is_empty())
            }
            "aspect_ratio" => {
                req.aspect_ratio = field.text().await.ok().filter(|v| !v.trim().is_empty())
            }
            "resolution" => {
                req.resolution = field.text().await.ok().filter(|v| !v.trim().is_empty())
            }
            "timeout" => {
                req.timeout = field
                    .text()
                    .await
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
            }
            "extra" => req.extra = field.text().await.ok(),
            "input_reference" | "input_reference[]" | "image" | "image[]" | "video" | "audio"
            | "file" => {
                let ctype = field
                    .content_type()
                    .map(|c| c.split(';').next().unwrap_or("").to_lowercase())
                    .unwrap_or_default();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| api_err(400, &format!("读取上传文件失败：{e}")))?;
                if bytes.len() > MAX_REFERENCE_IMAGE_BYTES {
                    return Err(api_err_param(
                        400,
                        &format!(
                            "{name} 超过 {} MiB 限制",
                            MAX_REFERENCE_IMAGE_BYTES / MIB
                        ),
                        Some("input_reference"),
                        None,
                    ));
                }
                upload_total += bytes.len();
                if upload_total > MAX_REFERENCE_TOTAL_BYTES {
                    return Err(api_err_param(
                        400,
                        &format!(
                            "参考素材总大小超过 {} MiB 限制",
                            MAX_REFERENCE_TOTAL_BYTES / MIB
                        ),
                        Some("input_reference"),
                        None,
                    ));
                }
                let mime = if ctype.is_empty() {
                    "application/octet-stream".to_string()
                } else {
                    ctype
                };
                refs.push(format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                ));
            }
            _ => {
                let _ = field.bytes().await;
            }
        }
    }

    if req.prompt.trim().is_empty() {
        return Err(api_err_param(400, "prompt 不能为空", Some("prompt"), None));
    }
    if refs.len() > 10 {
        return Err(api_err_param(
            400,
            "参考素材最多 10 个",
            Some("input_reference"),
            None,
        ));
    }
    Ok((req, refs))
}

async fn create_video(
    State(state): State<Arc<AppState>>,
    auth: Auth,
    request: axum::extract::Request,
) -> Result<Json<Value>, ApiError> {
    let (mut req, uploaded) = parse_video_body(&state, request).await?;
    let mut refs = video_references(&req).map_err(|e| api_err(400, &e))?;
    refs.extend(uploaded);
    let prepared = prepare_refs(&state, &refs, "参考素材").await?;
    // multipart 上传的图只存在于 `prepared` 里，必须回填到 `req.images`，
    // 否则 build_video_prompt 会以为「没有参考图」，写出「纯文本全新生成」这种自相矛盾的指令。
    if !prepared.is_empty() {
        req.images = Some(prepared.iter().cloned().map(Value::String).collect());
    }
    let kinds = reference_kinds(&prepared);
    let prompt = build_video_prompt(&req, Some(&kinds));
    let timeout = req.timeout.unwrap_or(state.cfg.video_timeout);
    let base = auth.base;

    let task = state.store.create_task("video", &req.prompt);
    let tid = task.id.clone();
    state
        .store
        .update_task(&tid, &[("api_prompt", json!(prompt)), ("progress", json!(10))]);

    let state2 = state.clone();
    let created = task.created_at;
    tokio::spawn(async move {
        let store = state2.store.clone();
        let t0 = Instant::now();
        let queue = Arc::new(std::sync::Mutex::new(0.0f64));
        let cb = {
            let s_prog = store.clone();
            let t_prog = tid.clone();
            let on_progress = Arc::new(move |p: u32| {
                s_prog.update_task(&t_prog, &[("progress", json!(p))]);
            });
            let s_acq = store.clone();
            let t_acq = tid.clone();
            let on_acquired = Arc::new(move || {
                s_acq.update_task(
                    &t_acq,
                    &[("status", json!("processing")), ("progress", json!(15))],
                );
            });
            let s_acc = store.clone();
            let t_acc = tid.clone();
            let on_account = Arc::new(move |aid: &str, attempt: u32| {
                s_acc.update_task(&t_acc, &[("account", json!(aid)), ("attempt", json!(attempt))]);
            });
            let s_q = store.clone();
            let t_q = tid.clone();
            let queue_q = queue.clone();
            let on_queue = Arc::new(move |secs: f64| {
                *queue_q.lock().unwrap() = secs;
                s_q.update_task(&t_q, &[("queue_elapsed", json!(secs))]);
            });
            let s_err = store.clone();
            let t_err = tid.clone();
            let on_error = Arc::new(move |msg: &str| {
                s_err.update_task(&t_err, &[("last_error", json!(msg))]);
            });
            Callbacks {
                on_progress: Some(on_progress),
                on_acquired: Some(on_acquired),
                on_account: Some(on_account),
                on_queue: Some(on_queue),
                on_error: Some(on_error),
            }
        };

        match state2
            .service
            .run_generation(&prompt, "video", timeout, None, prepared, cb)
            .await
        {
            Ok((res, acc)) => {
                let url = state2.media_url_at(&base, &res.filename);
                state2
                    .stash_media_from_disk(&res.filename, &res.path, &res.mime)
                    .await;
                let total = t0.elapsed().as_secs_f64();
                let q = *queue.lock().unwrap();
                store.update_task(
                    &tid,
                    &[
                        ("status", json!("completed")),
                        ("progress", json!(100)),
                        ("account", json!(acc)),
                        ("elapsed", json!((total - q).max(0.0))),
                        ("total_elapsed", json!(total)),
                        ("url", json!(url)),
                        ("video", json!({"url": url})),
                        (
                            "result",
                            json!({"url": url, "filename": res.filename,
                                   "bytes": res.size, "kind": res.kind}),
                        ),
                    ],
                );
            }
            Err(e) => {
                let total = t0.elapsed().as_secs_f64();
                let q = *queue.lock().unwrap();
                store.update_task(
                    &tid,
                    &[
                        ("status", json!("failed")),
                        ("error", json!(e.msg)),
                        ("total_elapsed", json!(total)),
                        ("queue_elapsed", json!(q)),
                    ],
                );
            }
        }
    });

    Ok(Json(json!({
        "id": task.id, "task_id": task.id, "object": "video.task",
        "status": "queued", "progress": 10, "created_at": created
    })))
}

async fn get_video(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let task = state
        .store
        .get_task(&task_id)
        .ok_or_else(|| api_err(404, "task 不存在"))?;
    let mut out = serde_json::to_value(&task).unwrap_or(Value::Null);
    let status = task.status.clone();
    let normalized = match status.as_str() {
        "succeeded" | "success" | "done" => "completed",
        other => other,
    };
    if let Some(obj) = out.as_object_mut() {
        obj.insert("status".into(), json!(normalized));
        if normalized == "completed" {
            obj.insert("progress".into(), json!(100));
        } else if normalized == "processing" {
            let cur = obj.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
            obj.insert("progress".into(), json!(cur.max(15.0)));
        }
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                obj.get("result")
                    .and_then(|r| r.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if let Some(url) = url {
            obj.insert("url".into(), json!(url));
            if !obj.contains_key("video") {
                obj.insert("video".into(), json!({"url": url}));
            }
        }
    }
    Ok(Json(out))
}

/// OpenAI 视频下载接口：`GET /v1/videos/{id}/content`。
/// 官方 SDK 的 `videos.download_content()` 走这条路由，之前缺失会 404。
/// 先查内存缓存（不落盘模式），再回落 `data/media/`。
async fn get_video_content(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Response {
    if let Err(e) = state.check_auth(&headers) {
        return e.into_response();
    }
    let Some(task) = state.store.get_task(&task_id) else {
        return api_err(404, "task 不存在").into_response();
    };
    let filename = task
        .result
        .as_ref()
        .and_then(|r| r.get("filename"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            task.extra
                .get("url")
                .and_then(Value::as_str)
                .and_then(|u| u.rsplit('/').next().map(str::to_string))
        })
        .filter(|f| safe_name(f));
    let Some(filename) = filename else {
        return api_err(404, "成片尚未生成，或文件名不可用").into_response();
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(resp) = state.cached_media_response(&filename, range.as_deref()) {
        return resp;
    }
    file_response(
        state.cfg.media_dir().join(&filename),
        None,
        None,
        range.as_deref(),
    )
    .await
}

// ---------------------------------------------------------------- 对话

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Result<Response, ApiError> {
    state.check_auth(&headers)?;
    let mut prompt = build_chat_prompt(&req.messages);
    if prompt.is_empty() {
        prompt = req.prompt.clone().unwrap_or_default().trim().to_string();
    }
    if prompt.is_empty() {
        return Err(api_err(400, "messages 为空"));
    }
    let tool_note = if state.cfg.tool_protocol {
        build_tools_prompt(req.tools.as_ref())
    } else {
        String::new()
    };
    if !tool_note.is_empty() {
        // 放末尾：模型对末尾指令的遵守度明显更高。
        prompt = format!("{prompt}\n\n{tool_note}");
    }
    let model = resolve_model(Some(&req.model), "muse-spark");
    let timeout = req.timeout.unwrap_or(state.cfg.chat_timeout);
    let cid = format!("chatcmpl-{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
    let created = now_ts();
    let want_usage = req
        .stream_options
        .as_ref()
        .and_then(|v| v.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if req.stream {
        let (tx, rx) = mpsc::channel::<String>(64);
        let state2 = state.clone();
        let prompt2 = prompt.clone();
        let model2 = model.clone();
        tokio::spawn(async move {
            let chunk = |delta: Value, finish: Option<&str>| {
                sse(&json!({
                    "id": cid, "object": "chat.completion.chunk", "created": created,
                    "model": model2, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
                }))
            };
            if tx.send(chunk(json!({"role": "assistant"}), None)).await.is_err() {
                return;
            }
            let (dtx, mut drx) = mpsc::channel::<String>(64);
            let stop = Arc::new(AtomicBool::new(false));
            let svc = state2.service.clone();
            let prompt3 = prompt2.clone();
            let task = tokio::spawn(async move {
                svc.chat_collect(&prompt3, timeout, dtx, stop).await
            });

            let mut raw: String = String::new();
            if tool_note.is_empty() {
                while let Some(piece) = drx.recv().await {
                    raw.push_str(&piece);
                    for part in pace(&piece) {
                        if tx.send(chunk(json!({"content": part}), None)).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(12)).await;
                    }
                }
                match task.await {
                    Ok(Ok(())) => {
                        let _ = tx.send(chunk(json!({}), Some("stop"))).await;
                    }
                    Ok(Err(e)) => {
                        let _ = tx
                            .send(sse(&json!({"error": {"message": e.msg, "type": "server_error", "code": 502}})))
                            .await;
                        return;
                    }
                    Err(_) => return,
                }
            } else {
                // 开了工具协议时不能无条件整段缓冲：普通文本回答也该边生成边吐字，
                // 否则客户端要干等几十秒。先按前缀嗅探：可能是工具调用就缓冲，
                // 确定是正文就立刻补发已缓冲部分，后续逐句流式。
                let mut mode: Option<bool> = None; // None=未定, Some(true)=文本, Some(false)=缓冲
                while let Some(piece) = drx.recv().await {
                    raw.push_str(&piece);
                    match mode {
                        Some(true) => {
                            for part in pace(&piece) {
                                if tx.send(chunk(json!({"content": part}), None)).await.is_err() {
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(12)).await;
                            }
                        }
                        Some(false) => {}
                        None => {
                            // 缓冲超过 200 字还没结论，就按正文处理，别一直憋着
                            let decide = match sniff_tool_prefix(&raw) {
                                Sniff::More if raw.chars().count() < 200 => None,
                                Sniff::More | Sniff::Text => Some(true),
                                Sniff::Tool => Some(false),
                            };
                            if let Some(text_mode) = decide {
                                mode = Some(text_mode);
                                if text_mode {
                                    for part in pace(&raw) {
                                        if tx
                                            .send(chunk(json!({"content": part}), None))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                        tokio::time::sleep(Duration::from_millis(12)).await;
                                    }
                                }
                            }
                        }
                    }
                }
                match task.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        // 以前这里用 `let _ =` 把错误丢了，中途失败会被当成正常结束，
                        // 客户端拿到半截内容却以为成功。与 Python 版一致改成发 error 帧。
                        let _ = tx
                            .send(sse(&json!({"error": {
                                "message": e.msg, "type": "server_error", "code": 502
                            }})))
                            .await;
                        return;
                    }
                    Err(_) => return,
                }
                if mode == Some(true) {
                    // 文本已边收边发，这里只收尾，不要再把整段重发一遍。
                    let _ = tx.send(chunk(json!({}), Some("stop"))).await;
                } else {
                    let (calls, rest) = parse_tool_calls(&raw);
                    match calls {
                        Some(calls) => {
                            if !rest.is_empty() {
                                let _ = tx
                                    .send(chunk(json!({"content": rest}), None))
                                    .await;
                            }
                            let head: Vec<Value> = calls
                                .iter()
                                .enumerate()
                                .map(|(i, c)| {
                                    json!({"index": i, "id": c["id"], "type": "function",
                                           "function": {"name": c["function"]["name"], "arguments": ""}})
                                })
                                .collect();
                            let body: Vec<Value> = calls
                                .iter()
                                .enumerate()
                                .map(|(i, c)| {
                                    json!({"index": i,
                                           "function": {"arguments": c["function"]["arguments"]}})
                                })
                                .collect();
                            let _ = tx.send(chunk(json!({"tool_calls": head}), None)).await;
                            let _ = tx.send(chunk(json!({"tool_calls": body}), None)).await;
                            let _ = tx.send(chunk(json!({}), Some("tool_calls"))).await;
                        }
                        None => {
                            if !raw.is_empty() {
                                let _ = tx.send(chunk(json!({"content": raw}), None)).await;
                            }
                            let _ = tx.send(chunk(json!({}), Some("stop"))).await;
                        }
                    }
                }
            }

            if want_usage {
                let _ = tx
                    .send(sse(&json!({
                        "id": cid, "object": "chat.completion.chunk", "created": created,
                        "model": model2, "choices": [],
                        "usage": chat_usage(state2.cfg.estimate_usage, &prompt2, &raw)
                    })))
                    .await;
            }
            let _ = tx.send("data: [DONE]\n\n".to_string()).await;
        });

        return Ok(sse_response(rx, state.cfg.estimate_usage));
    }

    let (tx, mut rx) = mpsc::channel::<String>(64);
    let svc = state.service.clone();
    let prompt2 = prompt.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = tokio::spawn(async move { svc.chat_collect(&prompt2, timeout, tx, stop).await });
    let mut text = String::new();
    while let Some(piece) = rx.recv().await {
        text.push_str(&piece);
    }
    match handle.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err(api_err(500, "对话任务异常退出")),
    }

    let usage = chat_usage(state.cfg.estimate_usage, &prompt, &text);
    if !tool_note.is_empty() {
        let (calls, rest) = parse_tool_calls(&text);
        if let Some(calls) = calls {
            let mut resp = Json(json!({
                "id": cid, "object": "chat.completion", "created": created, "model": model,
                "choices": [{"index": 0, "finish_reason": "tool_calls",
                             "message": {"role": "assistant",
                                         "content": if rest.is_empty() { Value::Null } else { json!(rest) },
                                         "tool_calls": calls}}],
                "usage": usage
            }))
            .into_response();
            if state.cfg.estimate_usage {
                resp.headers_mut()
                    .insert("X-Muse2api-Usage", "estimated".parse().unwrap());
            }
            return Ok(resp);
        }
    }
    let mut resp = Json(json!({
        "id": cid, "object": "chat.completion", "created": created, "model": model,
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": text}}],
        "usage": usage
    }))
    .into_response();
    if state.cfg.estimate_usage {
        resp.headers_mut()
            .insert("X-Muse2api-Usage", "estimated".parse().unwrap());
    }
    Ok(resp)
}

fn pace(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 3 {
        return vec![text.to_string()];
    }
    chars.chunks(2).map(|c| c.iter().collect()).collect()
}

/// 嗅探结论：还需要更多字符才能判断 / 可能是工具调用 / 确定是普通文本。
#[derive(Debug, PartialEq)]
enum Sniff {
    More,
    Tool,
    Text,
}

/// 开了工具协议时，判断这段回复是否「可能包含工具调用」。
///
/// 真号实测：muse 会把工具调用写成 `json {"name":…,"arguments":{…}}`，
/// 既没有代码围栏、还带一个 `json` 前缀，所以不能只看开头两个字符
/// （那样 `js` 会被判成普通文本，整个工具调用被当内容吐给调用方）。
fn sniff_tool_prefix(head: &str) -> Sniff {
    let h = head.trim_start();
    if h.is_empty() {
        return Sniff::More;
    }
    let first = h.chars().next().unwrap();
    match first {
        '{' | '[' => Sniff::Tool,
        '`' => {
            // 可能是 ``` 围栏，等凑够三个反引号再判断
            let ticks = h.chars().take_while(|c| *c == '`').count();
            if ticks >= 3 {
                Sniff::Tool
            } else if h.chars().count() < 3 {
                Sniff::More
            } else {
                Sniff::Text
            }
        }
        _ => {
            let taken: String = h.chars().take(4).collect::<String>().to_lowercase();
            if "json".starts_with(&taken) {
                if taken.len() < 4 {
                    return Sniff::More;
                }
                // 已经读到 "json"：后面跟 JSON 内容才算工具调用，跟正文（"JSON 是一种…"）不算
                let rest = h.chars().skip(4).collect::<String>();
                let rest = rest.trim_start();
                match rest.chars().next() {
                    None => Sniff::More,
                    Some('{') | Some('[') | Some('`') => Sniff::Tool,
                    Some(_) => Sniff::Text,
                }
            } else {
                Sniff::Text
            }
        }
    }
}

fn sse_response(rx: mpsc::Receiver<String>, estimate: bool) -> Response {
    let body = Body::from_stream(
        tokio_stream::wrappers::ReceiverStream::new(rx)
            .map(|s| Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(s))),
    );
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header("Connection", "keep-alive")
        .header("X-Accel-Buffering", "no");
    if estimate {
        builder = builder.header("X-Muse2api-Usage", "estimated");
    }
    builder.body(body).unwrap()
}

async fn responses_api(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ResponsesRequest>,
) -> Result<Response, ApiError> {
    state.check_auth(&headers)?;
    let prompt = build_chat_prompt(&responses_messages(&req));
    if prompt.is_empty() {
        return Err(api_err(400, "input 为空"));
    }
    let model = resolve_model(Some(&req.model), "muse-spark");
    let timeout = req.timeout.unwrap_or(state.cfg.chat_timeout);
    let rid = format!("resp_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
    let mid = format!("msg_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
    let created = now_ts();

    if req.stream {
        let (tx, rx) = mpsc::channel::<String>(64);
        let state2 = state.clone();
        let (rid2, mid2, model2, prompt2) =
            (rid.clone(), mid.clone(), model.clone(), prompt.clone());
        tokio::spawn(async move {
            let envelope = |status: &str, text: &str| {
                response_envelope(
                    state2.cfg,
                    &rid2,
                    &mid2,
                    created,
                    &model2,
                    &prompt2,
                    status,
                    text,
                )
            };
            let _ = tx
                .send(sse_event(
                    "response.created",
                    &json!({"type": "response.created", "response": envelope("in_progress", "")}),
                ))
                .await;
            let _ = tx
                .send(sse_event(
                    "response.output_item.added",
                    &json!({"type": "response.output_item.added", "output_index": 0,
                            "item": {"id": mid2, "type": "message", "role": "assistant",
                                     "status": "in_progress", "content": []}}),
                ))
                .await;
            let _ = tx
                .send(sse_event(
                    "response.content_part.added",
                    &json!({"type": "response.content_part.added", "item_id": mid2,
                            "output_index": 0, "content_index": 0,
                            "part": {"type": "output_text", "text": "", "annotations": []}}),
                ))
                .await;

            let (dtx, mut drx) = mpsc::channel::<String>(64);
            let svc = state2.service.clone();
            let prompt3 = prompt2.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let handle =
                tokio::spawn(async move { svc.chat_collect(&prompt3, timeout, dtx, stop).await });
            let mut full = String::new();
            while let Some(piece) = drx.recv().await {
                full.push_str(&piece);
                let _ = tx
                    .send(sse_event(
                        "response.output_text.delta",
                        &json!({"type": "response.output_text.delta", "item_id": mid2,
                                "output_index": 0, "content_index": 0, "delta": piece}),
                    ))
                    .await;
            }
            if !matches!(handle.await, Ok(Ok(()))) {
                let _ = tx
                    .send(sse_event(
                        "response.failed",
                        &json!({"type": "response.failed", "response": envelope("failed", "")}),
                    ))
                    .await;
                return;
            }
            let _ = tx
                .send(sse_event(
                    "response.output_text.done",
                    &json!({"type": "response.output_text.done", "item_id": mid2,
                            "output_index": 0, "content_index": 0, "text": full}),
                ))
                .await;
            let _ = tx
                .send(sse_event(
                    "response.output_item.done",
                    &json!({"type": "response.output_item.done", "output_index": 0,
                            "item": {"id": mid2, "type": "message", "role": "assistant",
                                     "status": "completed",
                                     "content": [{"type": "output_text", "text": full,
                                                  "annotations": []}]}}),
                ))
                .await;
            let _ = tx
                .send(sse_event(
                    "response.completed",
                    &json!({"type": "response.completed",
                            "response": envelope("completed", &full)}),
                ))
                .await;
        });
        return Ok(sse_response(rx, state.cfg.estimate_usage));
    }

    let (tx, mut rx) = mpsc::channel::<String>(64);
    let svc = state.service.clone();
    let prompt2 = prompt.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = tokio::spawn(async move { svc.chat_collect(&prompt2, timeout, tx, stop).await });
    let mut text = String::new();
    while let Some(piece) = rx.recv().await {
        text.push_str(&piece);
    }
    match handle.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err(api_err(500, "对话任务异常退出")),
    }
    Ok(Json(response_envelope(
        state.cfg,
        &rid,
        &mid,
        created,
        &model,
        &prompt,
        "completed",
        &text,
    ))
    .into_response())
}

#[allow(clippy::too_many_arguments)]
fn response_envelope(
    cfg: &Config,
    rid: &str,
    mid: &str,
    created: i64,
    model: &str,
    prompt: &str,
    status: &str,
    text: &str,
) -> Value {
    let done = status == "completed";
    let usage = if done {
        chat_usage(cfg.estimate_usage, prompt, text)
    } else {
        json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})
    };
    let content = if text.is_empty() {
        json!([])
    } else {
        json!([{"type": "output_text", "text": text, "annotations": []}])
    };
    json!({
        "id": rid, "object": "response", "created_at": created,
        "status": status, "model": model,
        "output": [{"type": "message", "id": mid, "role": "assistant",
                    "status": if done { "completed" } else { "in_progress" },
                    "content": content}],
        "usage": {"input_tokens": usage["prompt_tokens"],
                  "output_tokens": usage["completion_tokens"],
                  "total_tokens": usage["total_tokens"]}
    })
}

fn responses_messages(req: &ResponsesRequest) -> Vec<ChatMessage> {
    let mut out = Vec::new();
    if let Some(ins) = req.instructions.as_ref().filter(|s| !s.trim().is_empty()) {
        out.push(ChatMessage {
            role: "system".into(),
            content: Some(json!(ins)),
            ..Default::default()
        });
    }
    match req.input.as_ref() {
        Some(Value::String(s)) => out.push(ChatMessage {
            role: "user".into(),
            content: Some(json!(s)),
            ..Default::default()
        }),
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::String(s) => out.push(ChatMessage {
                        role: "user".into(),
                        content: Some(json!(s)),
                        ..Default::default()
                    }),
                    Value::Object(map) => {
                        if let Some(role) = map.get("role").and_then(Value::as_str) {
                            out.push(ChatMessage {
                                role: role.into(),
                                content: map.get("content").cloned(),
                                ..Default::default()
                            });
                        } else if map.get("type").and_then(Value::as_str) == Some("input_text") {
                            out.push(ChatMessage {
                                role: "user".into(),
                                content: map.get("text").cloned(),
                                ..Default::default()
                            });
                        } else if map.get("type").and_then(Value::as_str)
                            == Some("function_call_output")
                        {
                            out.push(ChatMessage {
                                role: "user".into(),
                                content: Some(json!(format!(
                                    "【工具执行结果】\n{}",
                                    map.get("output").and_then(Value::as_str).unwrap_or("")
                                ))),
                                ..Default::default()
                            });
                        } else if map.get("type").and_then(Value::as_str) == Some("function_call") {
                            out.push(ChatMessage {
                                role: "assistant".into(),
                                content: Some(json!(format!(
                                    "【请求调用工具】{}",
                                    map.get("name").and_then(Value::as_str).unwrap_or("")
                                ))),
                                ..Default::default()
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

// ---------------------------------------------------------------- 管理：总览

async fn admin_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let base = state.cfg.public_base();
    let effective = state.request_base(&headers);
    let media_count = std::fs::read_dir(state.cfg.media_dir())
        .map(|d| d.flatten().count())
        .unwrap_or(0);
    Ok(Json(json!({
        "accounts": state.store.list_accounts(),
        "stats": state.store.stats(),
        "generation_queue": state.service.queue_settings(),
        "tasks": state.store.list_tasks(20),
        "media_count": media_count,
        "browser_running": state.engine.browser_running(),
        "essential_cookies": crate::store::ESSENTIAL_COOKIES,
        "base_url": format!("{effective}/v1"),
        "effective_base": effective,
        "config": {
            "site": state.cfg.site_url, "cdp_port": state.cfg.cdp_port,
            "image_timeout": state.cfg.image_timeout,
            "video_timeout": state.cfg.video_timeout,
            "host": state.cfg.host, "port": state.cfg.port,
            "public_base": base,
            "runtime": "rust",
        },
    })))
}

async fn get_generation_queue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    Ok(Json(json!(state.service.queue_settings())))
}

async fn save_generation_queue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<QueueSettings>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    if req.queue_timeout < 0 || req.queue_timeout > 86400 {
        return Err(adm_err(422, "queue_timeout 必须在 0~86400 之间"));
    }
    Ok(Json(json!(state.service.save_queue_settings(req))))
}

// ---------------------------------------------------------------- 管理：账号

async fn list_accounts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    Ok(Json(json!({
        "accounts": state.store.list_accounts(),
        "stats": state.store.stats()
    })))
}

fn build_proxy(input: &AccountProxyIn) -> Result<Option<crate::proxy::ProxyCfg>, String> {
    if input.server.trim().is_empty() {
        return Ok(None);
    }
    let value = json!({"server": input.server, "username": input.username, "password": input.password});
    let split = crate::proxy::split_proxy_url(&value).map_err(|e| e.to_string())?;
    let cfg = split.unwrap_or_else(|| crate::proxy::ProxyCfg {
        server: input.server.clone(),
        username: input.username.clone(),
        password: input.password.clone(),
    });
    let server = crate::proxy::normalize_server(&cfg.server).map_err(|e| e.to_string())?;
    Ok(Some(crate::proxy::ProxyCfg {
        server,
        username: cfg.username,
        password: cfg.password,
    }))
}

async fn add_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<AccountRequest>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let proxy = match req.proxy.as_ref() {
        Some(p) => build_proxy(p).map_err(|e| adm_err(400, &e))?,
        None => None,
    };
    let mut added: Vec<Value> = Vec::new();
    let mut seen: Vec<BTreeMap<String, String>> = Vec::new();

    if let Some(batch) = req.batch.as_ref().filter(|b| !b.trim().is_empty()) {
        for (label, cookies) in parse_batch(batch) {
            let acc = state
                .store
                .add_account(cookies.clone(), &label, BTreeMap::new());
            seen.push(cookies.clone());
            added.push(json!({
                "id": acc.id, "label": acc.label,
                "cookie_count": cookies.len(), "expires_at": acc.expires_at
            }));
        }
    }

    let mut cookies = req.cookies.clone();
    if let Some(h) = req.cookie_header.as_ref() {
        cookies.extend(parse_cookie_text(h));
    }
    if !cookies.is_empty() {
        let acc = state
            .store
            .add_account(cookies.clone(), &req.label, req.expires.clone());
        seen.push(cookies.clone());
        added.push(json!({
            "id": acc.id, "label": acc.label,
            "cookie_count": cookies.len(), "expires_at": acc.expires_at
        }));
    }
    if added.is_empty() {
        return Err(adm_err(400, "未解析到任何 cookie，请检查格式"));
    }
    if let Some(p) = proxy {
        for item in &added {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                state.store.update_account(
                    id,
                    AccountPatch {
                        proxy: Some(Some(p.clone())),
                        ..Default::default()
                    },
                );
            }
        }
    }
    let missing: Vec<&str> = crate::store::ESSENTIAL_COOKIES
        .iter()
        .copied()
        .filter(|n| !seen.iter().any(|c| c.contains_key(*n)))
        .collect();
    Ok(Json(json!({
        "added": added,
        "count": added.len(),
        "essential_missing": missing,
        "warning": if missing.is_empty() {
            String::new()
        } else {
            format!("缺少核心 cookie：{}，该账号可能无法生成", missing.join(", "))
        }
    })))
}

async fn patch_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
    Json(req): Json<AccountPatchIn>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let Some(existing) = state.store.get_account(&aid) else {
        return Err(adm_err(404, "账号不存在"));
    };
    let mut patch = AccountPatch {
        label: req.label.clone(),
        enabled: req.enabled,
        ..Default::default()
    };
    if let Some(p) = req.proxy.as_ref() {
        if state.service.is_busy(&aid) {
            return Err(adm_err(409, "账号正在执行任务或检测，请稍后再修改代理"));
        }
        let proxy = build_proxy(p).map_err(|e| adm_err(400, &e))?;
        if proxy != existing.proxy {
            patch.proxy = Some(proxy);
            patch.synced_at = Some(0);
            patch.last_keepalive = Some(0);
            patch.checked_at = Some(0);
            patch.ok = Some(None);
            patch.note = Some("代理已修改，请重新测试".into());
            patch.proxy_status = Some(json!({}));
        }
    }
    let acc = state
        .store
        .update_account(&aid, patch)
        .ok_or_else(|| adm_err(404, "账号不存在"))?;
    Ok(Json(acc.public()))
}

async fn del_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    if !state.store.delete_account(&aid) {
        return Err(adm_err(404, "账号不存在"));
    }
    Ok(Json(json!({"deleted": true, "id": aid})))
}

async fn test_account(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    if state.store.get_account(&aid).is_none() {
        return Err(adm_err(404, "账号不存在"));
    }
    let res = state.service.clone().probe_account(&aid, true).await;
    Ok(Json(res))
}

async fn keepalive_one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let res = state.service.clone().probe_account(&aid, false).await;
    Ok(Json(res))
}

async fn keepalive_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let force = q.get("force").map(|v| v != "false").unwrap_or(true);
    Ok(Json(state.service.clone().keepalive_all(force).await))
}

async fn keepalive_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    Ok(Json(json!({
        "running": false,
        "last_run": Value::Null,
        "last_result": Value::Null,
        "next_run": Value::Null,
        "busy_accounts": state.service.busy_ids(),
    })))
}

async fn update_cookies(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let mut cookies: BTreeMap<String, String> = payload
        .get("cookies")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(h) = payload.get("cookie_header").and_then(Value::as_str) {
        cookies.extend(parse_cookie_text(h));
    }
    if cookies.is_empty() {
        return Err(adm_err(400, "未解析到 cookie"));
    }
    let exp: BTreeMap<String, i64> = payload
        .get("expires")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let n = v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))?;
                    if n > 0 {
                        Some((k.clone(), n))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let acc = state
        .store
        .update_account(
            &aid,
            AccountPatch {
                cookies: Some(cookies.clone()),
                cookies_exp: Some(exp),
                ok: Some(None),
                note: Some("已更新 cookie".into()),
                expiry_anchor: Some(now_ts()),
                ..Default::default()
            },
        )
        .ok_or_else(|| adm_err(404, "账号不存在"))?;
    Ok(Json(json!({
        "ok": true, "id": aid, "cookie_count": cookies.len(), "expires_at": acc.expires_at
    })))
}

async fn test_account_proxy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let Some(acc) = state.store.get_account(&aid) else {
        return Err(adm_err(404, "账号不存在"));
    };
    let parsed: Option<ProxyTestRequest> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let proxy = match parsed.as_ref().and_then(|b| b.proxy.as_ref()) {
        Some(p) => build_proxy(p).map_err(|e| adm_err(400, &e))?,
        None => acc.proxy.clone(),
    };
    let Some(proxy) = proxy else {
        return Err(adm_err(400, "请输入代理链接或先保存该账号的代理"));
    };

    let mut result = json!({
        "ok": false, "proxy_configured": true, "proxy_reachable": false,
        "exit_ip": Value::Null, "session_ok": Value::Null, "workspace_status": Value::Null
    });
    let client = crate::proxy::apply_reqwest_proxy(
        reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none()),
        Some(&proxy),
    )
    .map_err(|e| adm_err(400, &e.to_string()))?
    .build()
    .map_err(|e| adm_err(400, &e.to_string()))?;

    match client.get("https://api.ipify.org?format=json").send().await {
        Ok(r) if r.status() == reqwest::StatusCode::OK => {
            if let Ok(v) = r.json::<Value>().await {
                result["exit_ip"] = v.get("ip").cloned().unwrap_or(Value::Null);
                result["proxy_reachable"] = json!(true);
            }
        }
        Ok(r) => {
            result["message"] = json!(format!("代理出口检测未成功（HTTP {}），请检查代理连接或认证", r.status().as_u16()));
            return Ok(Json(result));
        }
        Err(_) => {
            result["message"] = json!("代理出口检测失败，请检查代理地址、认证和网络");
            return Ok(Json(result));
        }
    }

    match state
        .engine
        .renew_session_http(&acc.cookies, &acc.cookies_exp, false, Some(&proxy))
        .await
    {
        Ok(checked) => {
            result["ok"] = json!(true);
            result["session_ok"] = json!(true);
            result["workspace_status"] = json!(checked.status);
            result["message"] =
                json!("代理出口与 Muse 会话检查通过；生成能力请使用账号测试和实际任务验证");
        }
        Err(e) if e.is_auth() => {
            result["session_ok"] = json!(false);
            result["message"] = json!("代理可连接，但 Muse 会话认证失败，请重新导入 Cookie");
        }
        Err(e) => {
            result["session_ok"] = json!(false);
            result["message"] = json!(e.msg);
        }
    }
    Ok(Json(result))
}

async fn query_quota(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(aid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let res = state.service.clone().probe_account(&aid, true).await;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        let quota = res.get("quota").cloned().unwrap_or(Value::Null);
        if quota.is_null() {
            return Err(adm_err(502, "额度面板未读到有效数据；旧缓存未覆盖"));
        }
        return Ok(Json(quota));
    }
    Err(adm_err(502, res.get("message").and_then(Value::as_str).unwrap_or("额度查询失败")))
}

async fn query_any_quota(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let Some(acc) = state.store.pick_account(None, true, false, &[], false) else {
        return Err(adm_err(400, "没有可用账号"));
    };
    let res = state.service.clone().probe_account(&acc.id, true).await;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(Json(res.get("quota").cloned().unwrap_or(Value::Null)));
    }
    Err(adm_err(502, res.get("message").and_then(Value::as_str).unwrap_or("额度查询失败")))
}

// ---------------------------------------------------------------- 管理：Key / 任务 / 媒体

async fn get_apikey(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    // 用本次请求推断的基址，保证对外展示的地址一定是绝对 URL（与响应里的 url 一致）。
    let base = state.request_base(&headers);
    Ok(Json(json!({
        "api_key": state.key(),
        "base_url": format!("{base}/v1"),
        "models_url": format!("{base}/v1/models"),
        "media_url": format!("{base}/v1/media/{{name}}"),
    })))
}

async fn rotate_apikey(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    use rand::RngCore;
    let mut buf = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut buf);
    let new_key = format!(
        "m2a_{}",
        buf.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let old = state.key();
    *state.api_key.write().unwrap() = new_key.clone();
    persist_env(&state.cfg.base_dir, "MUSE2API_KEY", &new_key);
    Ok(Json(json!({
        "ok": true, "api_key": new_key, "previous": old,
        "message": "已生成新 Key 并立即生效；旧 Key 已失效，请更新下游项目"
    })))
}

pub fn persist_env(base: &std::path::Path, key: &str, value: &str) {
    let path = base.join(".env");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in existing.lines() {
        if line.trim_start().starts_with(&format!("{key}=")) {
            lines.push(format!("{key}={value}"));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !replaced {
        lines.push(format!("{key}={value}"));
    }
    let _ = std::fs::write(&path, lines.join("\n") + "\n");
}

async fn admin_tasks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<TaskQuery>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    Ok(Json(json!({"tasks": state.store.list_tasks(q.limit.unwrap_or(50))})))
}

async fn del_task(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    if !state.store.delete_task(&tid) {
        return Err(adm_err(404, "任务不存在"));
    }
    Ok(Json(json!({"deleted": true})))
}

async fn clear_tasks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let parsed: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let keep = parsed.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(Json(json!({"removed": state.store.clear_tasks(keep)})))
}

async fn admin_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    // 用请求基址：本地访问得到 127.0.0.1，内网/反代访问得到对应主机，
    // 管理页的缩略图与「复制链接」在两种场景下都可用。
    let base = state.request_base(&headers);
    let mut items = Vec::new();
    if let Ok(entries) = std::fs::read_dir(state.cfg.media_dir()) {
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let ext = path
                .extension()
                .and_then(|x| x.to_str())
                .map(|x| format!(".{}", x.to_lowercase()))
                .unwrap_or_default();
            let is_video = thumbnails::VIDEO_FORMATS.iter().any(|(e, _)| *e == ext);
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut item = json!({
                "name": name, "url": state.media_url_at(&base, &name), "bytes": meta.len(),
                "mtime": mtime, "kind": if is_video { "video" } else { "image" }
            });
            if is_video {
                item["thumbnail_url"] = json!(format!(
                    "/v1/media/{}/thumbnail?v={}",
                    percent_encoding::utf8_percent_encode(&name, percent_encoding::NON_ALPHANUMERIC),
                    thumbnails::source_version(&path)
                ));
            }
            items.push(item);
        }
    }
    items.sort_by_key(|v| std::cmp::Reverse(v.get("mtime").and_then(Value::as_i64).unwrap_or(0)));
    Ok(Json(json!({"media": items, "count": items.len()})))
}

async fn delete_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    let names: Vec<String> = match payload.get("names") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => return Err(adm_err(400, "names 必须是文件名数组")),
    };
    let mut removed = Vec::new();
    for name in names {
        if !safe_name(&name) {
            continue;
        }
        if std::fs::remove_file(state.cfg.media_dir().join(&name)).is_ok() {
            thumbnails::clear_thumbnail(&state.cfg.thumb_dir(), &name);
            removed.push(name);
        }
    }
    Ok(Json(json!({"deleted": removed, "count": removed.len()})))
}

async fn delete_single_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.check_auth(&headers)?;
    if !safe_name(&name) {
        return Err(adm_err(400, "非法文件名"));
    }
    std::fs::remove_file(state.cfg.media_dir().join(&name))
        .map_err(|e| adm_err(500, &format!("删除失败: {e}")))?;
    thumbnails::clear_thumbnail(&state.cfg.thumb_dir(), &name);
    Ok(Json(json!({"status": "ok", "deleted": name})))
}

// ---------------------------------------------------------------- 兜底

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_limit_covers_base64_inflated_references() {
        // 业务允许最多 100 MiB 参考素材；走 JSON 时 base64 会膨胀到 4/3，
        // 请求体上限必须大于这个值，否则真实素材会在进业务校验前被 413 掉
        // （axum 的 Json/Multipart 默认只有 2 MiB）。
        assert!(MAX_REQUEST_BODY > MAX_REFERENCE_TOTAL_BYTES / 3 * 4);
        assert!(MAX_REQUEST_BODY > 2 * 1024 * 1024);
        // 单张参考图 40 MiB 的 base64 也必须能进来
        assert!(MAX_REQUEST_BODY > MAX_REFERENCE_IMAGE_BYTES / 3 * 4);
    }

    #[test]
    fn media_urls_are_always_absolute() {
        // 客户端（arcreel 等）把 `data[].url` 直接当 URL 解析，相对路径会报
        // `URL scheme is not allowed: (none)`，所以任何分支都必须带 scheme。
        let mut h = HeaderMap::new();
        // 1) 完全没有 Host：落到本机兜底，仍带 scheme
        let base = resolve_base("", &h, 18610);
        assert_eq!(base, "http://127.0.0.1:18610");
        assert!(format!("{base}/v1/media/a.png").starts_with("http://"));

        // 2) 只有 Host：走 http
        h.insert(header::HOST, "192.168.1.9:8080".parse().unwrap());
        assert_eq!(resolve_base("", &h, 18610), "http://192.168.1.9:8080");

        // 3) 反代给了 https：协议跟随，主机仍优先 Host
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert("x-forwarded-host", "cdn.example.com".parse().unwrap());
        assert_eq!(resolve_base("", &h, 18610), "https://192.168.1.9:8080");

        // 4) 没有 Host 但有反代主机
        let mut h2 = HeaderMap::new();
        h2.insert("x-forwarded-proto", "https".parse().unwrap());
        h2.insert("x-forwarded-host", "cdn.example.com".parse().unwrap());
        assert_eq!(resolve_base("", &h2, 18610), "https://cdn.example.com");

        // 5) 显式配置优先，并去掉尾部斜杠
        assert_eq!(
            resolve_base("https://api.example.com/", &h, 18610),
            "https://api.example.com"
        );
        assert!(resolve_base("  https://api.example.com//  ", &h, 18610) == "https://api.example.com");

        // 6) 非法协议头被忽略，回落 http（不会拼出 `ftp://`）
        let mut h3 = HeaderMap::new();
        h3.insert("x-forwarded-proto", "ftp".parse().unwrap());
        h3.insert(header::HOST, "a.test".parse().unwrap());
        assert_eq!(resolve_base("", &h3, 18610), "http://a.test");
    }

    #[test]
    fn tool_sniff_treats_json_and_fences_as_tool_calls() {
        assert_eq!(sniff_tool_prefix(r#"{"name":"x","arguments":{}}"#), Sniff::Tool);
        assert_eq!(sniff_tool_prefix("[{\"a\":1}]"), Sniff::Tool);
        assert_eq!(sniff_tool_prefix("```json\n{}\n```"), Sniff::Tool);
        // 真号实测形态：没有围栏、带 json 前缀
        assert_eq!(
            sniff_tool_prefix(r#"json {"name": "get_weather", "arguments": {"city": "北京"}}"#),
            Sniff::Tool
        );
    }

    #[test]
    fn tool_sniff_waits_until_prefix_is_decidable() {
        // 还可能是 json / ``` 的前缀 → 继续等，别急着当正文吐出去
        assert_eq!(sniff_tool_prefix(""), Sniff::More);
        assert_eq!(sniff_tool_prefix("   "), Sniff::More);
        assert_eq!(sniff_tool_prefix("j"), Sniff::More);
        assert_eq!(sniff_tool_prefix("jso"), Sniff::More);
        assert_eq!(sniff_tool_prefix("json"), Sniff::More);
        assert_eq!(sniff_tool_prefix("``"), Sniff::More);
    }

    #[test]
    fn tool_sniff_keeps_plain_answers_streaming() {
        // 这些必须走逐句流式，不能被当成工具调用而整段缓冲
        assert_eq!(sniff_tool_prefix("你好，我是 muse。"), Sniff::Text);
        assert_eq!(sniff_tool_prefix("Sure, here is the answer:"), Sniff::Text);
        assert_eq!(sniff_tool_prefix("**加粗**开头"), Sniff::Text);
        // 正文恰好以 JSON 开头，但后面不是 JSON 内容
        assert_eq!(sniff_tool_prefix("JSON 是一种轻量级的数据交换格式"), Sniff::Text);
        assert_eq!(sniff_tool_prefix("Json is a text format"), Sniff::Text);
    }

    #[test]
    fn attach_refs_makes_prompt_know_about_upload() {
        // 真号跑 variations 时抓到过：multipart 上传的图没回填进内部请求，
        // prompt 里写着「当前未提供任何参考图」，与实际上传的附件自相矛盾。
        let uploaded = vec!["data:image/png;base64,AAAA".to_string()];
        let req = OaImageRequest {
            prompt: Some("把背景换成黄昏".into()),
            ..Default::default()
        };
        let spec = crate::oa_images::validate(&req, Endpoint::Edits, true).unwrap();
        let filled = attach_refs(to_image_request(&req, &spec), &uploaded);
        assert_eq!(filled.images.as_ref().map(Vec::len), Some(1));
        let prompt = build_image_prompt(&filled, Some(&["image"]));
        assert!(!prompt.contains("未提供任何参考"), "prompt 误判为无参考图：{prompt}");
        assert!(prompt.contains("参考图片"), "prompt 应说明基于参考图片：{prompt}");

        // 没有上传时不能凭空造出 images 字段
        let empty = attach_refs(to_image_request(&req, &spec), &[]);
        assert!(empty.images.is_none());
    }

    #[test]
    fn observed_tool_payload_is_parseable() {
        // 真号一次实测的原始输出：嗅探要判成工具调用，且必须能解析出函数名与参数
        let raw = r#"json {"name": "get_weather", "arguments": {"city": "北京"}}"#;
        assert_eq!(sniff_tool_prefix(raw), Sniff::Tool);
        let (calls, rest) = parse_tool_calls(raw);
        let calls = calls.expect("应当解析出工具调用");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], json!("get_weather"));
        assert_eq!(calls[0]["function"]["arguments"], json!("{\"city\":\"北京\"}"));
        assert_eq!(rest, "");
    }

    #[test]
    fn range_parses_open_and_closed_specs() {
        assert_eq!(parse_range("bytes=0-1023", 5000), RangeOutcome::Partial(0, 1023));
        assert_eq!(parse_range("bytes=1000-", 5000), RangeOutcome::Partial(1000, 4999));
        // 结束位置超出文件长度时收敛到最后一个字节
        assert_eq!(parse_range("bytes=0-99999", 5000), RangeOutcome::Partial(0, 4999));
        // 后缀范围：最后 100 字节
        assert_eq!(parse_range("bytes=-100", 5000), RangeOutcome::Partial(4900, 4999));
        // 后缀数量大于文件长度时返回整个文件
        assert_eq!(parse_range("bytes=-99999", 5000), RangeOutcome::Partial(0, 4999));
    }

    #[test]
    fn range_rejects_unsatisfiable_and_unknown() {
        // 起点越界 → 416
        assert_eq!(parse_range("bytes=5000-", 5000), RangeOutcome::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 5000), RangeOutcome::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-", 0), RangeOutcome::Unsatisfiable);
        // 格式不认识/多段 → 退回 200 全量，不能误报 416
        assert_eq!(parse_range("items=0-1", 5000), RangeOutcome::Full);
        assert_eq!(parse_range("bytes=0-1,5-6", 5000), RangeOutcome::Full);
        assert_eq!(parse_range("bytes=abc-", 5000), RangeOutcome::Full);
    }
}
