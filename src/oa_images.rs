//! OpenAI Images API 兼容层：请求字段校验、尺寸/格式归一、响应与流式事件构造。
//!
//! 设计原则：**校验与副作用分离**。这里全是纯函数，接口层拿到 `Spec` 再去调引擎。
//! 字段规范以官方 SDK 的 `ImageGenerateParams` / `ImageEditParams` /
//! `ImageCreateVariationParams` 为准（2026 版规范，`gpt-image-*` 系列）。
//!
//! 与 OpenAI 有意保留的差异（都写进 README）：
//! - `output_format` 缺省时保持源格式（不主动转码），响应里如实回显实际格式；
//! - `partial_images` 只能接受不能兑现（muse 一次性给成品，没有中间帧）；
//! - `mask` / `moderation` / `user` / `safety_identifier` 只接受不改写生成行为。

use serde::Deserialize;
use serde_json::{json, Value};

use crate::imgfmt;

/// `/v1/images/*` 使用的请求体（三条路由共用一个结构，靠 `Endpoint` 区分必填项）。
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ImageApiRequest {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub n: Option<i64>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub output_format: Option<String>,
    #[serde(default)]
    pub output_compression: Option<i64>,
    #[serde(default)]
    pub moderation: Option<String>,
    #[serde(default)]
    pub response_format: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub safety_identifier: Option<String>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub partial_images: Option<i64>,
    #[serde(default)]
    pub input_fidelity: Option<String>,
    /// 本网关扩展：参考素材与异步/超时控制，OpenAI 侧没有这些字段。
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
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default, rename = "async")]
    pub async_: bool,
}

impl ImageApiRequest {
    /// 从 JSON 值补齐 multipart 里没走到的字段（edits/variations 用）。
    pub fn from_value(v: &Value) -> Self {
        serde_json::from_value(v.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    Generations,
    Edits,
    Variations,
}

impl Endpoint {
    fn prompt_required(self) -> bool {
        !matches!(self, Endpoint::Variations)
    }

    fn refs_required(self) -> bool {
        matches!(self, Endpoint::Edits | Endpoint::Variations)
    }
}

/// 校验失败：带 OpenAI 的 `param` / `code`，下游按字段定位问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImgErr {
    pub status: u16,
    pub message: String,
    pub param: Option<&'static str>,
    pub code: Option<&'static str>,
}

impl ImgErr {
    fn bad(param: Option<&'static str>, message: impl Into<String>) -> Self {
        ImgErr {
            status: 400,
            message: message.into(),
            param,
            code: Some("invalid_value"),
        }
    }
}

/// 校验并归一后的生成规格。
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    /// 已解析成 muse 侧的模型名（日志与任务记录用）。
    pub model: String,
    pub n: usize,
    /// 规范化后的尺寸字符串（回显 + 传给 prompt 构造）。
    pub size: Option<String>,
    pub pixels: Option<(u32, u32)>,
    /// 归约后的宽高比，如 `16:9`。
    pub aspect: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
    /// `None` 表示不转码、保持源格式。
    pub output_format: Option<String>,
    pub output_compression: Option<u8>,
    pub response_format: String,
    pub stream: bool,
    /// 由 quality/style/background/input_fidelity 推出的补充提示语。
    pub hints: Vec<String>,
}

const MAX_PROMPT_CHARS: usize = 32_000;
const MAX_N: i64 = 10;

/// OpenAI `ImageModel` 的现行取值（含已退役名）+ 本网关自有名。
const MODEL_EXACT: [&str; 9] = [
    "muse-image",
    "muse-img",
    "muse-images",
    "dall-e-2",
    "dall-e-3",
    "chatgpt-image-latest",
    "gpt-image-1",
    "gpt-image-1-mini",
    "gpt-image-1.5",
];

/// 未知模型按 OpenAI 的行为返回 404 `model_not_found`；
/// 用前缀匹配容纳 `gpt-image-2.6-*` 这类后续版本。
pub fn is_known_model(name: &str) -> bool {
    let m = name.trim().to_ascii_lowercase();
    MODEL_EXACT.contains(&m.as_str()) || m.starts_with("gpt-image-") || m.starts_with("dall-e-")
}

/// 解析 `WIDTHxHEIGHT`；`auto` / 空串 → `None`。
///
/// 比 OpenAI 宽松一点：不强制宽高能被 16 整除（很多客户端会传 1920x1080），
/// 但拦住 0、负数、超 4096 以及超过 3:1 的极端画幅。
pub fn parse_size(raw: &str) -> Result<Option<(u32, u32)>, ImgErr> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "auto" {
        return Ok(None);
    }
    let (w, h) = s.split_once('x').ok_or_else(|| {
        ImgErr::bad(
            Some("size"),
            format!("size 必须形如 1024x1024，收到 {raw:?}"),
        )
    })?;
    let parse = |v: &str, which: &str| -> Result<u32, ImgErr> {
        v.trim().parse::<u32>().map_err(|_| {
            ImgErr::bad(Some("size"), format!("size 的{which}不是整数：{raw:?}"))
        })
    };
    let (w, h) = (parse(w, "宽")?, parse(h, "高")?);
    if w == 0 || h == 0 {
        return Err(ImgErr::bad(Some("size"), "size 的宽高必须为正数"));
    }
    if w > 4096 || h > 4096 {
        return Err(ImgErr::bad(
            Some("size"),
            format!("size 的宽高不能超过 4096（收到 {w}x{h}）"),
        ));
    }
    if w > h.saturating_mul(3) || h > w.saturating_mul(3) {
        return Err(ImgErr::bad(
            Some("size"),
            format!("size 的宽高比需在 1:3 与 3:1 之间（收到 {w}x{h}）"),
        ));
    }
    Ok(Some((w, h)))
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

pub fn aspect_of(w: u32, h: u32) -> String {
    let g = gcd(w, h);
    format!("{}:{}", w / g, h / g)
}

fn one_of(param: &'static str, value: &str, allowed: &[&str]) -> Result<String, ImgErr> {
    let v = value.trim().to_ascii_lowercase();
    if allowed.contains(&v.as_str()) {
        Ok(v)
    } else {
        Err(ImgErr::bad(
            Some(param),
            format!("{param} 只能是 {}，收到 {value:?}", allowed.join(" / ")),
        ))
    }
}

/// `background=transparent` 需要能带 alpha 的格式，JPEG 直接拒绝（与 OpenAI 一致）。
fn check_alpha_compat(background: Option<&str>, format: Option<&str>) -> Result<(), ImgErr> {
    if background == Some("transparent") && format == Some("jpeg") {
        return Err(ImgErr::bad(
            Some("output_format"),
            "background=transparent 不支持 jpeg 输出，请用 png 或 webp",
        ));
    }
    Ok(())
}

fn quality_hint(q: &str) -> Option<&'static str> {
    match q {
        "low" => Some("【画质要求】快速出图即可，允许细节简化"),
        "medium" => Some("【画质要求】中等精细度"),
        "high" => Some("【画质要求】高细节、高锐度"),
        "xhigh" | "max" => Some("【画质要求】最高细节与质感，尽可能接近照片级完成度"),
        "hd" => Some("【画质要求】高清输出，细节清晰"),
        "standard" => None,
        _ => None,
    }
}

fn style_hint(s: &str) -> Option<&'static str> {
    match s {
        "vivid" => Some("【风格要求】色彩鲜明、对比强烈、视觉冲击力强"),
        "natural" => Some("【风格要求】自然写实，色彩与光影贴近真实"),
        _ => None,
    }
}

fn background_hint(b: &str) -> Option<&'static str> {
    match b {
        "transparent" => Some("【背景要求】纯透明背景，主体之外不出现任何背景元素，保留 alpha 通道"),
        "opaque" => Some("【背景要求】不透明背景，背景完整填充"),
        _ => None,
    }
}

fn fidelity_hint(f: &str) -> Option<&'static str> {
    match f {
        "high" => Some("【一致性要求】尽量保持参考图的主体、构图、文字与细节，只改需要改的部分"),
        "low" => Some("【一致性要求】允许对参考图做较大幅度的重绘"),
        _ => None,
    }
}

/// 校验请求并生成规格。`refs` 是已预处理好的参考素材个数（用于判必填）。
pub fn validate(
    req: &ImageApiRequest,
    endpoint: Endpoint,
    has_refs: bool,
) -> Result<Spec, ImgErr> {
    let prompt = req.prompt.as_deref().unwrap_or("").trim().to_string();
    if endpoint.prompt_required() && prompt.is_empty() {
        return Err(ImgErr::bad(Some("prompt"), "prompt 不能为空"));
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(ImgErr::bad(
            Some("prompt"),
            format!("prompt 超过 {MAX_PROMPT_CHARS} 字符上限"),
        ));
    }
    if endpoint.refs_required() && !has_refs {
        return Err(ImgErr::bad(
            Some("image"),
            match endpoint {
                Endpoint::Variations => "variations 需要上传 image",
                _ => "edits 需要上传 image",
            },
        ));
    }

    let model_raw = req.model.as_deref().unwrap_or("muse-image").trim().to_string();
    let model_raw = if model_raw.is_empty() {
        "muse-image".to_string()
    } else {
        model_raw
    };
    if !is_known_model(&model_raw) {
        return Err(ImgErr {
            status: 404,
            message: format!("模型 {model_raw} 不存在"),
            param: Some("model"),
            code: Some("model_not_found"),
        });
    }
    let model = crate::model::resolve_model(Some(&model_raw), "muse-image");

    let n = req.n.unwrap_or(1);
    if !(1..=MAX_N).contains(&n) {
        return Err(ImgErr::bad(
            Some("n"),
            format!("n 必须在 1..{MAX_N} 之间，收到 {n}"),
        ));
    }

    let pixels = match req.size.as_deref() {
        Some(s) => parse_size(s)?,
        None => None,
    };
    let size = match (&req.size, pixels) {
        (Some(s), _) if !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("auto") => {
            Some(format!("{}x{}", pixels.unwrap().0, pixels.unwrap().1))
        }
        (Some(_), _) => Some("auto".to_string()),
        (None, _) => None,
    };
    let aspect = pixels.map(|(w, h)| aspect_of(w, h));

    let quality = match req.quality.as_deref() {
        Some(q) => Some(one_of(
            "quality",
            q,
            &["low", "medium", "high", "xhigh", "max", "auto", "standard", "hd"],
        )?),
        None => None,
    };
    let background = match req.background.as_deref() {
        Some(b) => Some(one_of("background", b, &["transparent", "opaque", "auto"])?),
        None => None,
    };
    let style = match req.style.as_deref() {
        Some(s) => Some(one_of("style", s, &["vivid", "natural"])?),
        None => None,
    };
    let input_fidelity = match req.input_fidelity.as_deref() {
        Some(f) => Some(one_of("input_fidelity", f, &["high", "low"])?),
        None => None,
    };
    let _ = one_of("moderation", req.moderation.as_deref().unwrap_or("auto"), &["low", "auto"])?;

    let output_format = match req.output_format.as_deref() {
        Some(f) => {
            let f = one_of("output_format", f, &imgfmt::OPENAI_OUTPUT_FORMATS)?;
            if !imgfmt::is_supported_output_format(&f) {
                return Err(ImgErr::bad(
                    Some("output_format"),
                    format!("本服务不支持输出为 {f}，请用 png / jpeg / webp"),
                ));
            }
            Some(f)
        }
        // 透明背景必须能存 alpha：缺省时就钉成 png。
        None if background.as_deref() == Some("transparent") => Some("png".to_string()),
        None => None,
    };
    check_alpha_compat(background.as_deref(), output_format.as_deref())?;

    let output_compression = match req.output_compression {
        Some(c) => {
            if !(0..=100).contains(&c) {
                return Err(ImgErr::bad(
                    Some("output_compression"),
                    format!("output_compression 必须在 0..100 之间，收到 {c}"),
                ));
            }
            Some(c as u8)
        }
        None => None,
    };

    let default_format = if model_raw
        .to_ascii_lowercase()
        .starts_with("gpt-image")
        || model_raw.to_ascii_lowercase().starts_with("chatgpt-image")
    {
        "b64_json"
    } else {
        "url"
    };
    let response_format = match req.response_format.as_deref() {
        Some(f) => one_of("response_format", f, &["url", "b64_json"])?,
        None => default_format.to_string(),
    };

    let mut hints: Vec<String> = Vec::new();
    let mut push = |h: Option<&'static str>| {
        if let Some(h) = h {
            hints.push(h.to_string());
        }
    };
    if let Some(q) = quality.as_deref() {
        push(quality_hint(q));
    }
    if let Some(s) = style.as_deref() {
        push(style_hint(s));
    }
    if let Some(b) = background.as_deref() {
        push(background_hint(b));
    }
    if let Some(f) = input_fidelity.as_deref() {
        // 纯文生图没有参考图，这条提示只会自相矛盾。
        if has_refs {
            push(fidelity_hint(f));
        }
    }

    Ok(Spec {
        model,
        n: n as usize,
        size,
        pixels,
        aspect,
        quality,
        background,
        output_format,
        output_compression,
        response_format,
        stream: req.stream.unwrap_or(false),
        hints,
    })
}

/// 把 hints 拼进最终 prompt（放在正文之后、比例要求之前更自然，这里统一追加）。
pub fn apply_hints(prompt: &str, spec: &Spec) -> String {
    if spec.hints.is_empty() {
        return prompt.to_string();
    }
    format!("{prompt}\n{}", spec.hints.join("\n"))
}

pub fn image_item(revised_prompt: &str, url: Option<String>, b64: Option<String>) -> Value {
    let mut item = serde_json::Map::new();
    if let Some(b64) = b64 {
        item.insert("b64_json".into(), json!(b64));
    } else if let Some(url) = url {
        item.insert("url".into(), json!(url));
    }
    item.insert("revised_prompt".into(), json!(revised_prompt));
    Value::Object(item)
}

/// 响应体：`created` + `data`，并按 OpenAI 的做法回显生效的 `background` /
/// `output_format` / `quality` / `size`（只回显实际生效的，不虚构）。
pub fn response(
    created: i64,
    data: Vec<Value>,
    spec: &Spec,
    actual_format: &str,
    actual_size: Option<String>,
) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("created".into(), json!(created));
    out.insert("data".into(), Value::Array(data));
    out.insert("output_format".into(), json!(actual_format));
    if let Some(b) = spec.background.clone() {
        out.insert("background".into(), json!(b));
    }
    if let Some(q) = spec.quality.clone() {
        out.insert("quality".into(), json!(q));
    }
    if let Some(s) = actual_size.or_else(|| spec.size.clone()) {
        out.insert("size".into(), json!(s));
    }
    Value::Object(out)
}

/// SSE 事件：`image_generation.completed`。
///
/// 我们不支持 `partial_images`（muse 只给成品），因此流式只在结束时发这唯一的
/// 事件；OpenAI 的客户端拿到 `type` 后按同样分支处理。
pub fn completed_event(b64: &str, created_at: i64, spec: &Spec, format: &str, size: &str) -> Value {
    let quality = match spec.quality.as_deref() {
        Some("standard") | Some("auto") | None => "auto",
        Some("hd") => "high",
        Some(q) => q,
    };
    json!({
        "type": "image_generation.completed",
        "b64_json": b64,
        "created_at": created_at,
        "background": spec.background.clone().unwrap_or_else(|| "auto".into()),
        "output_format": format,
        "quality": quality,
        "size": size,
    })
}

pub fn sse_frame(event: &Value) -> String {
    format!("data: {}\n\n", serde_json::to_string(event).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(prompt: &str) -> ImageApiRequest {
        ImageApiRequest {
            prompt: Some(prompt.into()),
            ..Default::default()
        }
    }

    #[test]
    fn parses_standard_and_legacy_sizes() {
        assert_eq!(parse_size("1024x1024").unwrap(), Some((1024, 1024)));
        assert_eq!(parse_size("1536x1024").unwrap(), Some((1536, 1024)));
        assert_eq!(parse_size("1024x1536").unwrap(), Some((1024, 1536)));
        assert_eq!(parse_size("1792x1024").unwrap(), Some((1792, 1024)));
        assert_eq!(parse_size("512x512").unwrap(), Some((512, 512)));
        assert_eq!(parse_size("auto").unwrap(), None);
        assert_eq!(parse_size("  ").unwrap(), None);
        assert_eq!(aspect_of(1536, 1024), "3:2");
        assert_eq!(aspect_of(1024, 1536), "2:3");
    }

    #[test]
    fn rejects_bad_sizes_with_param() {
        for bad in ["1024", "0x100", "1024x0", "5000x5000", "100x1000", "axb"] {
            let e = parse_size(bad).expect_err(bad);
            assert_eq!(e.param, Some("size"), "{bad}");
            assert_eq!(e.status, 400);
        }
    }

    #[test]
    fn prompt_is_required_and_length_capped() {
        let e = validate(&req("   "), Endpoint::Generations, false).unwrap_err();
        assert_eq!(e.param, Some("prompt"));
        assert_eq!(e.status, 400);
        let long = "字".repeat(MAX_PROMPT_CHARS + 1);
        let e = validate(&req(&long), Endpoint::Generations, false).unwrap_err();
        assert_eq!(e.param, Some("prompt"));
        // variations 允许不传 prompt
        assert!(validate(&req(""), Endpoint::Variations, true).is_ok());
    }

    #[test]
    fn unknown_model_returns_404_model_not_found() {
        let mut r = req("a cat");
        r.model = Some("my-private-model".into());
        let e = validate(&r, Endpoint::Generations, false).unwrap_err();
        assert_eq!(e.status, 404);
        assert_eq!(e.code, Some("model_not_found"));
        assert_eq!(e.param, Some("model"));
        // gpt-image 后续版本用前缀放行
        r.model = Some("gpt-image-2.6-sunburst".into());
        assert!(validate(&r, Endpoint::Generations, false).is_ok());
    }

    #[test]
    fn n_is_bounded_like_openai() {
        let mut r = req("a cat");
        r.n = Some(0);
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap_err().param, Some("n"));
        r.n = Some(11);
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap_err().param, Some("n"));
        r.n = Some(3);
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().n, 3);
        r.n = None;
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().n, 1);
    }

    #[test]
    fn response_format_default_follows_model_family() {
        let mut r = req("a cat");
        r.model = Some("gpt-image-2".into());
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().response_format, "b64_json");
        r.model = Some("dall-e-3".into());
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().response_format, "url");
        r.response_format = Some("B64_JSON".into());
        assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().response_format, "b64_json");
        r.response_format = Some("png".into());
        assert_eq!(
            validate(&r, Endpoint::Generations, false).unwrap_err().param,
            Some("response_format")
        );
    }

    #[test]
    fn output_format_supports_three_and_rejects_gif_svg() {
        let mut r = req("a cat");
        for f in ["png", "jpeg", "webp"] {
            r.output_format = Some(f.into());
            assert_eq!(validate(&r, Endpoint::Generations, false).unwrap().output_format.as_deref(), Some(f));
        }
        for f in ["gif", "svg", "bmp"] {
            r.output_format = Some(f.into());
            let e = validate(&r, Endpoint::Generations, false).unwrap_err();
            assert_eq!(e.param, Some("output_format"), "{f}");
        }
    }

    #[test]
    fn transparent_background_pins_png_and_rejects_jpeg() {
        let mut r = req("a cat");
        r.background = Some("transparent".into());
        assert_eq!(
            validate(&r, Endpoint::Generations, false).unwrap().output_format.as_deref(),
            Some("png")
        );
        r.output_format = Some("jpeg".into());
        let e = validate(&r, Endpoint::Generations, false).unwrap_err();
        assert_eq!(e.param, Some("output_format"));
    }

    #[test]
    fn edits_and_variations_require_image() {
        let e = validate(&req("改一下"), Endpoint::Edits, false).unwrap_err();
        assert_eq!(e.param, Some("image"));
        let e = validate(&req(""), Endpoint::Variations, false).unwrap_err();
        assert_eq!(e.param, Some("image"));
        assert!(validate(&req("改一下"), Endpoint::Edits, true).is_ok());
    }

    #[test]
    fn quality_and_style_become_prompt_hints() {
        let mut r = req("a cat");
        r.quality = Some("high".into());
        r.style = Some("natural".into());
        r.input_fidelity = Some("high".into());
        let spec = validate(&r, Endpoint::Edits, true).unwrap();
        let prompt = apply_hints("a cat", &spec);
        assert!(prompt.contains("高细节"));
        assert!(prompt.contains("自然写实"));
        assert!(prompt.contains("保持参考图"));
        // 非法取值要拦住
        r.quality = Some("ultra".into());
        assert_eq!(validate(&r, Endpoint::Edits, true).unwrap_err().param, Some("quality"));
    }

    #[test]
    fn response_echoes_only_effective_fields() {
        let mut r = req("a cat");
        r.quality = Some("high".into());
        let spec = validate(&r, Endpoint::Generations, false).unwrap();
        let body = response(
            1_700_000_000,
            vec![image_item("a cat", Some("/v1/media/x.png".into()), None)],
            &spec,
            "webp",
            Some("1280x720".into()),
        );
        assert_eq!(body["created"], 1_700_000_000);
        assert_eq!(body["output_format"], "webp");
        assert_eq!(body["quality"], "high");
        assert_eq!(body["size"], "1280x720");
        assert!(body.get("background").is_none(), "没请求就不该凭空回显");
        assert_eq!(body["data"][0]["url"], "/v1/media/x.png");
        assert!(body["data"][0].get("b64_json").is_none());
    }

    #[test]
    fn b64_item_has_no_url() {
        let item = image_item("p", None, Some("AAA".into()));
        assert_eq!(item["b64_json"], "AAA");
        assert!(item.get("url").is_none());
    }

    #[test]
    fn completed_event_matches_openai_schema() {
        let mut r = req("a cat");
        r.quality = Some("hd".into());
        r.background = Some("opaque".into());
        let spec = validate(&r, Endpoint::Generations, false).unwrap();
        let ev = completed_event("AAA", 42, &spec, "png", "1024x1024");
        assert_eq!(ev["type"], "image_generation.completed");
        assert_eq!(ev["b64_json"], "AAA");
        assert_eq!(ev["created_at"], 42);
        assert_eq!(ev["quality"], "high", "hd 要映射成事件允许的 high");
        assert_eq!(ev["output_format"], "png");
        assert_eq!(ev["size"], "1024x1024");
        assert_eq!(ev["background"], "opaque");
        assert!(sse_frame(&ev).starts_with("data: {"));
    }

    #[test]
    fn spec_accepted_by_engine_uses_aspect_ratio() {
        let mut r = req("a cat");
        r.size = Some("1536x1024".into());
        let spec = validate(&r, Endpoint::Generations, false).unwrap();
        assert_eq!(spec.aspect.as_deref(), Some("3:2"));
        assert_eq!(spec.size.as_deref(), Some("1536x1024"));
        assert_eq!(spec.pixels, Some((1536, 1024)));
    }
}
