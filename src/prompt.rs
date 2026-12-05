//! 提示词构造、cookie 解析、工具调用协议适配、token 粗估。
//! 文案与 Python 版逐字一致 —— 这些「说法」是被上游模型实际调教出来的，不能意译。

use std::collections::BTreeMap;

use regex::Regex;
use serde_json::Value;

use crate::engine::{reference_kind, MAX_REFERENCE_IMAGES};
use crate::model::{ChatMessage, ImageRequest, VideoRequest};

pub fn image_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Object(map) => {
            let candidate = ["image_url", "video_url", "audio_url", "file_url", "url", "b64_json", "data"]
                .iter()
                .find_map(|k| map.get(*k))
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(m) => m.get("url").and_then(Value::as_str).map(str::to_string),
                    _ => None,
                });
            candidate
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
        }
        _ => None,
    }
}

fn reference_list(
    images: &Option<Vec<Value>>,
    legacy: Vec<Option<Value>>,
    field: &str,
    extra: Vec<(&str, &Option<Vec<Value>>)>,
) -> Result<Vec<String>, String> {
    let primary = legacy.iter().flatten().find_map(|v| image_value(v));
    if primary.is_some() && images.is_some() {
        return Err(format!("{field} 不能与旧版单图字段同时使用"));
    }
    let mut refs: Vec<String> = Vec::new();
    if let Some(p) = primary {
        refs.push(p);
    } else if let Some(list) = images {
        for (i, v) in list.iter().enumerate() {
            let r = image_value(v).ok_or_else(|| format!("{field}[{i}] 不是有效素材引用"))?;
            refs.push(r);
        }
    }
    for (name, values) in extra {
        let Some(list) = values else { continue };
        for (i, v) in list.iter().enumerate() {
            let r = image_value(v).ok_or_else(|| format!("{name}[{i}] 不是有效素材引用"))?;
            refs.push(r);
        }
    }
    if refs.len() > MAX_REFERENCE_IMAGES {
        return Err(format!(
            "参考素材最多 {MAX_REFERENCE_IMAGES} 个（当前 {} 个）",
            refs.len()
        ));
    }
    Ok(refs)
}

pub fn image_references(req: &ImageRequest) -> Result<Vec<String>, String> {
    reference_list(
        &req.images,
        vec![
            req.reference_image.clone().map(Value::String),
            req.image.clone(),
        ],
        "images",
        vec![
            ("videos", &req.videos),
            ("audios", &req.audios),
            ("files", &req.files),
        ],
    )
}

pub fn video_references(req: &VideoRequest) -> Result<Vec<String>, String> {
    reference_list(
        &req.images,
        vec![
            req.reference_image.clone().map(Value::String),
            req.image_url.clone(),
            req.image.clone(),
            req.input_reference.clone(),
        ],
        "images",
        vec![
            ("videos", &req.videos),
            ("audios", &req.audios),
            ("files", &req.files),
        ],
    )
}

/// 预处理后的 data URL -> image/video/audio/document 列表（保持顺序）。
pub fn reference_kinds(prepared: &[String]) -> Vec<&'static str> {
    prepared
        .iter()
        .map(|r| {
            let mime = r
                .strip_prefix("data:")
                .and_then(|s| s.split(';').next())
                .unwrap_or("");
            reference_kind(mime)
        })
        .collect()
}

fn kind_label(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "image" => ("张", "图片"),
        "video" => ("段", "视频"),
        "audio" => ("段", "音频"),
        _ => ("份", "文档"),
    }
}

fn describe_kinds(kinds: &[&str]) -> String {
    let mut parts = Vec::new();
    for k in ["image", "video", "audio", "document"] {
        let n = kinds.iter().filter(|x| **x == k).count();
        if n > 0 {
            let (unit, name) = kind_label(k);
            parts.push(format!("{n} {unit}{name}"));
        }
    }
    parts.join("、")
}

fn kind_token(kind: &str) -> &'static str {
    match kind {
        "image" => "图",
        "video" => "视频",
        "audio" => "音频",
        _ => "文档",
    }
}

fn reference_legend(kinds: &[&str]) -> String {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut parts = Vec::new();
    for (index, kind) in kinds.iter().enumerate() {
        let c = seen.entry(*kind).or_insert(0);
        *c += 1;
        parts.push(format!(
            "[{}{}] 是第 {} 个附件（{}）",
            kind_token(kind),
            c,
            index + 1,
            kind_label(kind).1
        ));
    }
    format!("附件对照：{}", parts.join("，"))
}

fn has_reference_token(prompt: &str) -> bool {
    Regex::new(r"\[(?:图|视频|音频|文档)\d+\]")
        .unwrap()
        .is_match(prompt)
}

pub fn build_image_prompt(r: &ImageRequest, kinds: Option<&[&str]>) -> String {
    let refs = image_references(r).unwrap_or_default();
    let has_ref = !refs.is_empty();
    let default_kinds = vec!["image"; refs.len()];
    let kinds: &[&str] = kinds.unwrap_or(&default_kinds);
    let prompt = r.prompt.trim();

    let mut parts: Vec<String> = Vec::new();
    if has_ref && kinds.iter().any(|k| *k != "image") {
        parts.push(format!(
            "基于我本次上传附带的参考素材（{}；{}；只使用本次上传的这些附件，各附件的用途以下面的描述为准）进行生图/编辑，输出一张图片：{}",
            describe_kinds(kinds),
            reference_legend(kinds),
            prompt
        ));
    } else if refs.len() > 1 && has_reference_token(prompt) {
        parts.push(format!(
            "基于我本次上传附带的参考图片（{}）进行生图/编辑：{}",
            reference_legend(kinds),
            prompt
        ));
    } else if has_ref {
        parts.push(format!(
            "基于我本次上传附带的参考图片进行生图/编辑：{prompt}"
        ));
    } else {
        parts.push(format!(
            "全新文生图创作（当前未提供任何参考图，请勿查找历史相册或向用户索要原图，直接根据文字描述从零绘制生成一张全新图片）：{prompt}"
        ));
    }

    let ar = r.aspect_ratio.clone().unwrap_or_default().trim().to_lowercase();
    let sz = r.size.clone().unwrap_or_default().trim().to_lowercase();
    let probe = format!("{ar}{sz}");
    let hit = |keys: &[&str]| keys.iter().any(|k| probe.contains(k));

    if hit(&["9:16", "9/16", "portrait", "竖屏", "720x1280", "1080x1920"]) {
        parts.push("【画面构图与比例要求】：严格 9:16 竖屏满屏画幅（9:16 vertical portrait aspect ratio，高大于宽的手机全屏竖版画面），绝对不要生成横屏，保持垂直构图".into());
    } else if hit(&["16:9", "16/9", "landscape", "横屏", "1280x720", "1920x1080"]) {
        parts.push("【画面构图与比例要求】：16:9 宽屏横屏画幅（16:9 widescreen landscape aspect ratio）".into());
    } else if hit(&["1:1", "square", "正方形", "1024x1024"]) {
        parts.push("【画面构图与比例要求】：1:1 正方形画幅（1:1 square aspect ratio）".into());
    } else if hit(&["4:3", "4/3"]) {
        parts.push("【画面构图与比例要求】：4:3 比例画幅".into());
    } else if hit(&["3:4", "3/4"]) {
        parts.push("【画面构图与比例要求】：3:4 竖向画幅".into());
    } else if let Some(ar) = r.aspect_ratio.as_ref().filter(|s| !s.trim().is_empty()) {
        parts.push(format!("【画面构图与比例要求】：{} 画面比例", ar.trim()));
    } else if let Some(sz) = r.size.as_ref().filter(|s| !s.trim().is_empty()) {
        parts.push(format!("尺寸/比例：{}", sz.trim()));
    }

    if has_ref && kinds.contains(&"image") {
        parts.push("【纯净画面要求】：彻底清除并去除参考图中的所有文字、水印、签名、角标及Logo标记（clean image without any watermark, text, or logo），输出绝对纯净无字画面".into());
    }
    if let Some(extra) = r.extra.as_ref().filter(|s| !s.trim().is_empty()) {
        parts.push(extra.trim().to_string());
    }
    parts.join("，")
}

pub fn build_video_prompt(r: &VideoRequest, kinds: Option<&[&str]>) -> String {
    let user_prompt = r.prompt.trim();
    let ar = r.aspect_ratio.clone().unwrap_or_default().trim().to_lowercase();
    let sz = r.size.clone().unwrap_or_default().trim().to_lowercase();
    let dur = r.duration.unwrap_or(6);
    let refs = video_references(r).unwrap_or_default();
    let has_ref = !refs.is_empty();
    let default_kinds = vec!["image"; refs.len()];
    let kinds: &[&str] = kinds.unwrap_or(&default_kinds);
    let probe = format!("{ar}{sz}");

    let reference_instruction = if kinds.iter().any(|k| *k != "image") {
        format!(
            "基于我本次上传的参考素材（{}）生成视频（{}；只使用本次上传的这些附件，严禁使用历史素材；各附件的用途以下面的描述为准）",
            describe_kinds(kinds),
            reference_legend(kinds)
        )
    } else if refs.len() > 1 && has_reference_token(user_prompt) {
        format!(
            "基于我本次上传的 {} 张参考图片生成视频（{}；各图片的用途以下面的描述为准，未说明时以第一张作为主要起始画面；严禁使用历史图片或其他图像）",
            refs.len(),
            reference_legend(kinds)
        )
    } else if refs.len() > 1 {
        format!(
            "基于我本次上传的 {} 张参考图片生成视频（以第一张作为主要起始画面，其余图片作为主体、场景与风格参考，严禁使用历史图片或其他图像）",
            refs.len()
        )
    } else {
        "基于我本次上传的参考图片附件作为第一帧参考图（严禁使用历史图片或任何其他图像，必须严格以我当前刚刚上传并附带在此处的这张图片为起始帧）".to_string()
    };

    let gen_word = if kinds.iter().all(|k| *k == "image") {
        "图生视频"
    } else {
        "视频"
    };
    let is_vertical = ["9:16", "9/16", "portrait", "竖屏", "720x1280", "1080x1920"]
        .iter()
        .any(|k| probe.contains(k));

    let mut parts: Vec<String> = Vec::new();
    if is_vertical {
        if has_ref {
            parts.push(format!(
                "{reference_instruction}：生成一个严格9:16竖屏手机满屏的动态{gen_word}（9:16 vertical portrait video，720x1280，高大于宽的手机全屏竖版画面，严禁生成横屏或黑边，时长严格为 {dur} 秒）：{user_prompt}"
            ));
        } else {
            parts.push(format!(
                "全新文生视频创作（纯文本全新生成，严禁参考任何历史图片或上下文）：生成一个严格9:16竖屏手机满屏视频（9:16 vertical portrait video，720x1280，高大于宽的手机全屏竖版画面，严禁生成横屏或带有左右黑边，保持垂直构图，时长严格为 {dur} 秒）：{user_prompt}"
            ));
        }
    } else if ["16:9", "16/9", "landscape", "横屏", "1280x720", "1920x1080"]
        .iter()
        .any(|k| probe.contains(k))
    {
        if has_ref {
            parts.push(format!(
                "{reference_instruction}：生成一个16:9宽屏横屏{gen_word}（16:9 widescreen landscape video，时长严格为 {dur} 秒）：{user_prompt}"
            ));
        } else {
            parts.push(format!(
                "全新文生视频创作（纯文本全新生成，严禁参考任何历史图片或上下文）：生成一个16:9横屏宽屏视频（16:9 widescreen landscape video，时长严格为 {dur} 秒）：{user_prompt}"
            ));
        }
    } else if has_ref {
        parts.push(format!(
            "{reference_instruction}：生成动态{gen_word}（时长严格为 {dur} 秒）：{user_prompt}"
        ));
    } else {
        parts.push(format!(
            "全新文生视频创作（纯文本全新生成，严禁参考任何历史图片或上下文）：生成一个视频（时长严格为 {dur} 秒）：{user_prompt}"
        ));
    }

    if let Some(res) = r.resolution.as_ref().filter(|s| !s.trim().is_empty()) {
        parts.push(format!("画质规格：{}", res.trim()));
    }
    if let Some(extra) = r.extra.as_ref().filter(|s| !s.trim().is_empty()) {
        parts.push(extra.trim().to_string());
    }
    parts.join("，")
}

/// 把 OpenAI 的 content 归一成纯文本（兼容多模态 list 形式）。
pub fn content_text(content: &Option<Value>) -> String {
    match content {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut parts = Vec::new();
            for item in items {
                match item {
                    Value::Object(map) => {
                        let t = map.get("type").and_then(Value::as_str);
                        match t {
                            None | Some("text") | Some("input_text") | Some("output_text") => {
                                parts.push(
                                    map.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                                );
                            }
                            Some("image_url") => parts.push("[图片]".into()),
                            _ => {}
                        }
                    }
                    Value::String(s) => parts.push(s.clone()),
                    _ => {}
                }
            }
            parts
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        Some(other) => other.to_string(),
    }
}

pub fn build_chat_prompt(messages: &[ChatMessage]) -> String {
    let mut system: Vec<String> = Vec::new();
    let mut turns: Vec<(String, String)> = Vec::new();
    for m in messages {
        let role = m.role.trim().to_lowercase();
        let text = content_text(&m.content).trim().to_string();
        if role == "tool" {
            if !text.is_empty() {
                turns.push(("user".into(), format!("【工具执行结果】\n{text}")));
            }
            continue;
        }
        if text.is_empty() {
            // 部分客户端的 assistant 消息只带 tool_calls、没有正文
            if role == "assistant" {
                if let Some(calls) = &m.tool_calls {
                    let body = serde_json::to_string(calls).unwrap_or_default();
                    let body: String = body.chars().take(600).collect();
                    turns.push(("assistant".into(), format!("【请求调用工具】{body}")));
                }
            }
            continue;
        }
        if role == "system" || role == "developer" {
            system.push(text);
        } else {
            turns.push((role, text));
        }
    }

    if turns.len() == 1 && system.is_empty() && turns[0].0 == "user" {
        return turns[0].1.clone();
    }

    let mut parts: Vec<String> = Vec::new();
    if !system.is_empty() {
        let sys = system.join("\n\n").replace("danger-full-access", "standard-workspace-access");
        parts.push(format!("背景与任务设定：\n{sys}"));
    }
    for (role, text) in turns {
        let label = if role == "assistant" { "助手" } else { "用户" };
        parts.push(format!("{label}：\n{text}"));
    }
    parts.join("\n\n")
}

const TOOL_PROTOCOL_HEAD: &str = "你可以根据需要调用以下工具来协助用户完成任务。
若需调用工具，请直接输出如下格式的 JSON 代码块（不要包含其他多余解释）：
```json
{\"name\": \"<工具名>\", \"arguments\": {<参数>}}
```
如果需要调用多个工具，请输出包含多个对象的 JSON 数组。
如果无需调用工具，请直接用自然语言回答。

可用工具列表：
";

fn describe_params(params: Option<&Value>) -> String {
    let Some(Value::Object(map)) = params else {
        return "      （无参数）".into();
    };
    let props = match map.get("properties") {
        Some(Value::Object(p)) if !p.is_empty() => p,
        _ => return "      （无参数）".into(),
    };
    let required: Vec<&str> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut lines = Vec::new();
    for (name, spec) in props {
        let spec = spec.as_object();
        let ty = spec
            .and_then(|s| s.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("any");
        let flag = if required.contains(&name.as_str()) { "必填" } else { "可选" };
        let desc = spec
            .and_then(|s| s.get("description"))
            .and_then(Value::as_str)
            .map(|d| format!(" {d}"))
            .unwrap_or_default();
        lines.push(format!("      - {name} ({ty}, {flag}){desc}"));
    }
    lines.join("\n")
}

pub fn build_tools_prompt(tools: Option<&Vec<Value>>) -> String {
    let Some(tools) = tools else {
        return String::new();
    };
    let mut items = Vec::new();
    for t in tools {
        let Some(obj) = t.as_object() else { continue };
        let fndef = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        let Some(name) = fndef.get("name").and_then(Value::as_str) else {
            continue;
        };
        let desc = fndef.get("description").and_then(Value::as_str).unwrap_or("");
        let suffix = if desc.is_empty() {
            String::new()
        } else {
            format!(" — {desc}")
        };
        items.push(format!(
            "{}. {}{}\n   参数：\n{}",
            items.len() + 1,
            name,
            suffix,
            describe_params(fndef.get("parameters"))
        ));
    }
    if items.is_empty() {
        return String::new();
    }
    format!("{TOOL_PROTOCOL_HEAD}{}\n", items.join("\n"))
}

fn as_tool_calls(obj: &Value) -> Option<Vec<Value>> {
    let raw: Vec<&Value> = match obj {
        Value::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    if raw.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for item in raw {
        let map = item.as_object()?;
        let name = map
            .get("tool")
            .or_else(|| map.get("name"))
            .or_else(|| map.get("function"))
            .and_then(Value::as_str)?;
        if name.is_empty() {
            return None;
        }
        let args = map
            .get("arguments")
            .or_else(|| map.get("parameters"))
            .or_else(|| map.get("args"))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let args = match args {
            Value::String(s) => s,
            other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
        };
        out.push(serde_json::json!({
            "id": format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]),
            "type": "function",
            "function": {"name": name, "arguments": args}
        }));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 从模型输出里抽出工具调用，返回 (tool_calls, 剩余文本)。
pub fn parse_tool_calls(text: &str) -> (Option<Vec<Value>>, String) {
    if text.is_empty() {
        return (None, text.to_string());
    }
    let fence = Regex::new(r"```(?:json|JSON)?\s*([\s\S]*?)```").unwrap();
    for m in fence.find_iter(text).collect::<Vec<_>>().iter().rev() {
        let body = fence
            .captures(m.as_str())
            .and_then(|c| c.get(1))
            .map(|g| g.as_str().trim().to_string())
            .unwrap_or_default();
        if let Ok(v) = serde_json::from_str::<Value>(&body) {
            if let Some(calls) = as_tool_calls(&v) {
                let rest = format!("{}{}", &text[..m.start()], &text[m.end()..]);
                return (Some(calls), rest.trim().to_string());
            }
        }
    }

    let stripped = text.trim();
    let clean_stripped = Regex::new(r"^(?:```)?(?:json|JSON)?\s*")
        .unwrap()
        .replace(stripped, "")
        .trim_end_matches('`')
        .trim()
        .to_string();
    if clean_stripped.starts_with('{') || clean_stripped.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(&clean_stripped) {
            if let Some(calls) = as_tool_calls(&v) {
                return (Some(calls), String::new());
            }
        }
    }

    if let Some(m) = Regex::new(r"(\{[\s\S]*\}|\[[\s\S]*\])").unwrap().captures(text) {
        if let Some(g) = m.get(1) {
            if let Ok(v) = serde_json::from_str::<Value>(g.as_str().trim()) {
                if let Some(calls) = as_tool_calls(&v) {
                    let rest = format!("{}{}", &text[..g.start()], &text[g.end()..]);
                    let rest = rest.trim();
                    let normalized = Regex::new(r"^(?:```)?(?:json|JSON)?\s*")
                        .unwrap()
                        .replace(rest, "")
                        .trim_matches('`')
                        .trim()
                        .to_string();
                    return (Some(calls), if normalized.is_empty() { String::new() } else { rest.to_string() });
                }
            }
        }
    }
    (None, text.to_string())
}

// ---------------------------------------------------------------- cookie

/// `a=1; b=2` / JSON / Set-Cookie 行 -> dict。
pub fn parse_cookie_text(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let t = text.trim();
    if t.is_empty() {
        return out;
    }
    if t.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(t) {
            for (k, v) in map {
                out.insert(k, match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                });
            }
            return out;
        }
    }
    for part in Regex::new(r"[;\n]+").unwrap().split(t) {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if !k.is_empty() {
            out.insert(k.to_string(), v.trim().to_string());
        }
    }
    out
}

/// 批量导入：每行 `标签 | cookie串`，标签可省略。
pub fn parse_batch(text: &str) -> Vec<(String, BTreeMap<String, String>)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (label, body) = match line.split_once('|') {
            Some((head, tail)) if !head.contains('=') => {
                (head.trim().to_string(), tail.trim().to_string())
            }
            _ => (String::new(), line.to_string()),
        };
        let cookies = parse_cookie_text(&body);
        if !cookies.is_empty() {
            out.push((label, cookies));
        }
    }
    out
}

// ---------------------------------------------------------------- usage

pub fn estimate_tokens(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    let cjk = Regex::new(r"[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af\uf900-\ufaff]")
        .unwrap()
        .find_iter(text)
        .count() as i64;
    let other = text.chars().count() as i64 - cjk;
    cjk + (other + 3) / 4
}

pub fn chat_usage(estimate: bool, prompt: &str, completion: &str) -> Value {
    if !estimate {
        return serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0});
    }
    let p = estimate_tokens(prompt);
    let c = estimate_tokens(completion);
    serde_json::json!({"prompt_tokens": p, "completion_tokens": c, "total_tokens": p + c})
}
