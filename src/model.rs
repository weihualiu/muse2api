//! 请求 / 响应模型（OpenAI 兼容）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn d_image_model() -> String {
    "muse-image".into()
}
fn d_video_model() -> String {
    "muse-video".into()
}
fn d_chat_model() -> String {
    "muse-spark".into()
}
fn d_url() -> String {
    "url".into()
}
fn d_one() -> i64 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImageRequest {
    pub prompt: String,
    #[serde(default = "d_image_model")]
    pub model: String,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default = "d_one")]
    pub n: i64,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default = "d_url")]
    pub response_format: String,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub extra: Option<String>,
    #[serde(default)]
    pub image: Option<Value>,
    #[serde(default)]
    pub images: Option<Vec<Value>>,
    #[serde(default)]
    pub videos: Option<Vec<Value>>,
    #[serde(default)]
    pub audios: Option<Vec<Value>>,
    #[serde(default)]
    pub files: Option<Vec<Value>>,
    #[serde(default)]
    pub reference_image: Option<String>,
    #[allow(dead_code)]
    #[serde(default, rename = "async")]
    pub async_: bool,
}

impl Default for ImageRequest {
    fn default() -> Self {
        ImageRequest {
            prompt: String::new(),
            model: d_image_model(),
            n: 1,
            size: None,
            aspect_ratio: None,
            response_format: d_url(),
            timeout: None,
            extra: None,
            image: None,
            images: None,
            videos: None,
            audios: None,
            files: None,
            reference_image: None,
            async_: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VideoRequest {
    pub prompt: String,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default = "d_video_model")]
    pub model: String,
    #[serde(default)]
    pub duration: Option<i64>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub extra: Option<String>,
    #[serde(default)]
    pub image: Option<Value>,
    #[serde(default)]
    pub images: Option<Vec<Value>>,
    #[serde(default)]
    pub videos: Option<Vec<Value>>,
    #[serde(default)]
    pub audios: Option<Vec<Value>>,
    #[serde(default)]
    pub files: Option<Vec<Value>>,
    #[serde(default)]
    pub image_url: Option<Value>,
    #[serde(default)]
    pub reference_image: Option<String>,
    /// OpenAI 视频接口的参考图字段。JSON 里可能是 URL / data URL / 文件 id，
    /// multipart 里则是文件上传（见 api.rs 的 `parse_video_body`）。
    #[serde(default)]
    pub input_reference: Option<Value>,
}

impl Default for VideoRequest {
    fn default() -> Self {
        VideoRequest {
            prompt: String::new(),
            model: d_video_model(),
            duration: None,
            size: None,
            aspect_ratio: None,
            resolution: None,
            timeout: None,
            extra: None,
            image: None,
            images: None,
            videos: None,
            audios: None,
            files: None,
            image_url: None,
            reference_image: None,
            input_reference: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ChatMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Option<Value>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub name: Option<String>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatRequest {
    #[serde(default = "d_chat_model")]
    pub model: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub stream: bool,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub temperature: Option<f64>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub tool_choice: Option<Value>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub response_format: Option<Value>,
    #[serde(default)]
    pub stream_options: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResponsesRequest {
    #[serde(default = "d_chat_model")]
    pub model: String,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub stream: bool,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub max_output_tokens: Option<i64>,
    #[serde(default)]
    pub timeout: Option<u64>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    // 仅为「能接收、不 422」而声明：muse.ai 端不做对应处理（与 Python 版一致）。
    #[allow(dead_code)]
    #[serde(default)]
    pub store: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AccountProxyIn {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AccountRequest {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub cookies: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub cookie_header: Option<String>,
    #[serde(default)]
    pub expires: std::collections::BTreeMap<String, i64>,
    #[serde(default)]
    pub batch: Option<String>,
    #[serde(default)]
    pub proxy: Option<AccountProxyIn>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AccountPatchIn {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub proxy: Option<AccountProxyIn>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ProxyTestRequest {
    #[serde(default)]
    pub proxy: Option<AccountProxyIn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueSettings {
    #[serde(default = "d_queue_timeout")]
    pub queue_timeout: i64,
}

fn d_queue_timeout() -> i64 {
    3600
}

impl Default for QueueSettings {
    fn default() -> Self {
        QueueSettings { queue_timeout: 3600 }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

/// OpenAI 风格的错误体：各类智能体都按 `error.message` 取原因。
pub fn openai_error(message: &str, kind: &str, code: u16) -> Value {
    serde_json::json!({
        "error": {"message": message, "type": kind, "param": null, "code": code}
    })
}

/// 带 `param` / `code` 的错误体。OpenAI 用它指明「哪个字段错了」，
/// 严谨的客户端（例如按 `param` 做表单高亮的 UI）依赖这两项。
pub fn openai_error_full(
    message: &str,
    kind: &str,
    param: Option<&str>,
    code: Option<&str>,
) -> Value {
    serde_json::json!({
        "error": {
            "message": message,
            "type": kind,
            "param": param,
            "code": code,
        }
    })
}

pub fn err_type(status: u16) -> &'static str {
    match status {
        404 => "not_found_error",
        429 => "rate_limit_error",
        s if s >= 500 => "server_error",
        _ => "invalid_request_error",
    }
}

pub const MODELS: [(&str, &str); 3] = [
    (
        "muse-spark",
        "Muse Spark —— 文本 / 代码对话（网页免费额度，支持流式）",
    ),
    (
        "muse-image",
        "Muse Image —— 文生图 / 图像编辑（网页免费额度）",
    ),
    (
        "muse-video",
        "Muse Video —— 文生视频 / 图生视频（网页免费额度）",
    ),
];

/// 模型条目的固定发布时间戳（2025-01-01T00:00:00Z）。
///
/// OpenAI 的 model 对象必带 `created`；缺失时官方 SDK 会把它解析成 `None`，
/// 少数按 schema 校验的客户端会因此判定「模型列表异常」。用常量而非 `now()`，
/// 免得每次请求都变、破坏客户端缓存。
pub const MODELS_CREATED: i64 = 1_735_689_600;

fn model_entry(id: &str, desc: &str) -> Value {
    serde_json::json!({
        "id": id,
        "object": "model",
        "created": MODELS_CREATED,
        "owned_by": "muse",
        "description": desc,
    })
}

/// 按 id 查单个模型，对应 `GET /v1/models/{id}`。
pub fn find_model(id: &str) -> Option<Value> {
    MODELS
        .iter()
        .find(|(mid, _)| *mid == id)
        .map(|(id, desc)| model_entry(id, desc))
}

pub fn models_payload() -> Value {
    serde_json::json!({
        "object": "list",
        "data": MODELS.iter()
            .map(|(id, desc)| model_entry(id, desc))
            .collect::<Vec<_>>()
    })
}

/// 把下游常用的模型名映射到三条真实能力上。
pub fn resolve_model(name: Option<&str>, default: &str) -> String {
    let n = name.unwrap_or("").trim().to_lowercase();
    let mapped = match n.as_str() {
        "muse-text" | "muse-chat" | "muse-llm" | "koda" | "gpt-3.5-turbo" | "gpt-4"
        | "gpt-4-turbo" | "gpt-4o" | "gpt-4o-mini" | "gpt-4.1" | "gpt-5" | "gpt-5-mini"
        | "o1" | "o3" | "o4-mini" | "claude-sonnet-4" | "claude-3-5-sonnet" | "deepseek-chat"
        | "deepseek-reasoner" | "gemini-2.5-pro" | "qwen-max" | "glm-4" => "muse-spark",
        "muse-img" | "muse-images" | "dall-e-3" | "dall-e" | "gpt-image-1" | "flux"
        | "midjourney" => "muse-image",
        "muse-vid" | "muse-videos" | "sora" | "sora-2" | "veo" | "veo-3" | "kling"
        | "runway" => "muse-video",
        other => other,
    };
    if mapped.is_empty() {
        default.to_string()
    } else {
        mapped.to_string()
    }
}

pub fn sse(obj: &Value) -> String {
    format!("data: {}\n\n", serde_json::to_string(obj).unwrap_or_default())
}

pub fn sse_event(event: &str, data: &Value) -> String {
    format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(data).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/v1/models` 的响应必须满足 OpenAI 的 `list` 结构：下游客户端按
    /// `data[].id` 拉模型名，缺字段就会被判定「连不上」。
    #[test]
    fn models_payload_matches_openai_list_shape() {
        let v = models_payload();
        assert_eq!(v["object"], "list");
        let data = v["data"].as_array().expect("data 必须是数组");
        assert_eq!(data.len(), MODELS.len());
        for item in data {
            assert_eq!(item["object"], "model");
            assert_eq!(item["owned_by"], "muse");
            let id = item["id"].as_str().expect("id 必须是字符串");
            assert!(!id.is_empty());
            assert!(item["description"].as_str().is_some_and(|d| !d.is_empty()));
            // `created` 必须是正整数：官方 SDK 的 Model.created 是 int，
            // 缺失会被解析成 None，严格客户端会报「模型列表异常」。
            assert!(item["created"].as_i64().is_some_and(|t| t > 0), "created 缺失");
        }
        let ids: Vec<&str> = data.iter().filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(ids, ["muse-spark", "muse-image", "muse-video"]);
    }

    /// `GET /v1/models/{id}`：三个真名都能查到，且与列表里的条目一致；
    /// 未知 id 返回 None（路由层转 404）。
    #[test]
    fn find_model_looks_up_entries_and_rejects_unknown() {
        let list = models_payload();
        for id in ["muse-spark", "muse-image", "muse-video"] {
            let one = find_model(id).unwrap_or_else(|| panic!("{id} 查不到"));
            assert_eq!(one["id"], id);
            assert!(list["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["id"] == id && i["created"] == one["created"]));
        }
        assert!(find_model("gpt-4o").is_none(), "别名不该出现在模型清单里");
        assert!(find_model("").is_none());
    }

    /// 三个真实模型名必须映射到自己，不能被别名表吞掉。
    #[test]
    fn resolve_model_keeps_canonical_names() {
        for id in ["muse-spark", "muse-image", "muse-video"] {
            assert_eq!(resolve_model(Some(id), "muse-spark"), id);
        }
    }

    /// 下游（Codex / Cline / OpenAI SDK 用户）传 OpenAI、Anthropic、国内模型名时，
    /// 要按能力落到三条真实链路上；大小写与首尾空白都要容忍。
    #[test]
    fn resolve_model_maps_foreign_names_by_capability() {
        for n in ["gpt-4o", "GPT-4O", " o3 ", "claude-3-5-sonnet", "deepseek-chat"] {
            assert_eq!(resolve_model(Some(n), "muse-video"), "muse-spark", "输入 {n}");
        }
        for n in ["dall-e-3", "gpt-image-1", "flux"] {
            assert_eq!(resolve_model(Some(n), "muse-spark"), "muse-image", "输入 {n}");
        }
        for n in ["sora-2", "veo-3", "kling", "runway"] {
            assert_eq!(resolve_model(Some(n), "muse-spark"), "muse-video", "输入 {n}");
        }
    }

    /// 未登记的模型名原样透传（前端自己起的名字要能进日志），
    /// 只有空/纯空白才回落到默认值。
    #[test]
    fn resolve_model_passes_through_unknown_and_defaults_on_blank() {
        assert_eq!(resolve_model(Some("my-own-alias"), "muse-spark"), "my-own-alias");
        assert_eq!(resolve_model(None, "muse-image"), "muse-image");
        assert_eq!(resolve_model(Some("   "), "muse-video"), "muse-video");
    }
}
