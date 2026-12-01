//! Muse 生成引擎：用真实网页会话驱动 muse.ai 完成对话 / 生图 / 生视频。
//!
//! 与 Python 版的行为对齐，但并发模型换成了 async：
//!   - 每个操作独占一个 BrowserContext（cookie 隔离），用完即销毁；
//!   - 一条 CDP WebSocket 承载全部请求，不做逐条读循环；
//!   - 所有等待都是 `tokio::time::sleep` + 可取消，不会占住线程。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::cdp::{Cdp, CdpError};
use crate::config::Config;
use crate::proxy::{apply_reqwest_proxy, ProxyCfg};
use crate::store::{now_ts, truncate_chars};

pub const MAX_REFERENCE_IMAGES: usize = 10;
pub const MAX_REFERENCE_IMAGE_BYTES: usize = 40 * 1024 * 1024;
pub const MAX_REFERENCE_TOTAL_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_REFERENCE_VIDEO_SECONDS: f64 = 120.0;
const MIB: usize = 1024 * 1024;

// ---------------------------------------------------------------- 错误

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Auth,
    Generation,
    Proxy,
    SessionUnavailable,
    Refusal,
    Busy,
    Cancelled,
    RefSafety,
}

#[derive(Debug, Clone, Default)]
pub struct SessionDetail {
    pub cookies: BTreeMap<String, String>,
    pub cookies_exp: BTreeMap<String, i64>,
    pub rotated: bool,
}

#[derive(Debug, Clone)]
pub struct MuseError {
    pub kind: ErrorKind,
    pub msg: String,
    pub detail: Option<SessionDetail>,
}

impl MuseError {
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Self {
        MuseError {
            kind,
            msg: msg.into(),
            detail: None,
        }
    }
    pub fn auth(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, msg)
    }
    pub fn generation(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Generation, msg)
    }
    pub fn proxy(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Proxy, msg)
    }
    pub fn refusal(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Refusal, msg)
    }
    pub fn busy(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Busy, msg)
    }
    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Cancelled, msg)
    }
    pub fn ref_safety(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::RefSafety, msg)
    }

    pub fn is_busy(&self) -> bool {
        self.kind == ErrorKind::Busy
    }
    pub fn is_auth(&self) -> bool {
        self.kind == ErrorKind::Auth
    }
    pub fn is_cancelled(&self) -> bool {
        self.kind == ErrorKind::Cancelled
    }
}

impl std::fmt::Display for MuseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}
impl std::error::Error for MuseError {}

impl From<CdpError> for MuseError {
    fn from(e: CdpError) -> Self {
        MuseError::generation(format!("浏览器通信失败: {e}"))
    }
}

type Result<T> = std::result::Result<T, MuseError>;

// ---------------------------------------------------------------- 参考素材类型表

pub fn reference_mime_ext(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/heic" => ".heic",
        "image/heif" => ".heif",
        "image/avif" => ".avif",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "video/3gpp" => ".3gp",
        "audio/mpeg" => ".mp3",
        "audio/wav" => ".wav",
        "audio/mp4" => ".m4a",
        "audio/ogg" => ".ogg",
        "audio/flac" => ".flac",
        "audio/aac" => ".aac",
        "audio/opus" => ".opus",
        "application/pdf" => ".pdf",
        "application/msword" => ".doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        _ => return None,
    })
}

fn mime_alias(mime: &str) -> &str {
    match mime {
        "image/jpg" | "image/pjpeg" => "image/jpeg",
        "video/x-m4v" => "video/mp4",
        "video/mov" => "video/quicktime",
        "audio/mp3" | "audio/x-mp3" | "audio/mpeg3" => "audio/mpeg",
        "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => "audio/wav",
        "audio/x-m4a" | "audio/m4a" => "audio/mp4",
        "audio/x-flac" => "audio/flac",
        "audio/x-aac" | "audio/aacp" => "audio/aac",
        other => other,
    }
}

fn is_generic_mime(mime: &str) -> bool {
    matches!(
        mime,
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/binary"
            | "application/unknown"
    )
}

pub fn reference_kind(mime: &str) -> &'static str {
    match mime.split('/').next().unwrap_or("") {
        "image" => "image",
        "video" => "video",
        "audio" => "audio",
        _ => "document",
    }
}

/// 从文件头读图片像素尺寸（PNG / JPEG / WebP）。
/// 下载兜底拿到的成品必须按真实文件算尺寸：附件元数据里给的是缩略图尺寸，
/// 直接沿用会把 1920×1280 的原图报成 498×332。
pub fn image_dimensions(b: &[u8]) -> Option<(f64, f64)> {
    if b.len() > 24 && b.starts_with(&[0x89, b'P', b'N', b'G']) {
        let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]) as f64;
        let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]) as f64;
        return Some((w, h));
    }
    if b.len() > 12 && b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as f64;
                let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as f64;
                return Some((w, h));
            }
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            if len < 2 {
                return None;
            }
            i += 2 + len;
        }
        return None;
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return match &b[12..16] {
            b"VP8X" => {
                let w = 1.0 + u32::from_le_bytes([b[24], b[25], b[26], 0]) as f64;
                let h = 1.0 + u32::from_le_bytes([b[27], b[28], b[29], 0]) as f64;
                Some((w, h))
            }
            b"VP8L" => {
                let bits = u32::from_le_bytes([b[21], b[22], b[23], b[24]]);
                Some((
                    1.0 + (bits & 0x3FFF) as f64,
                    1.0 + ((bits >> 14) & 0x3FFF) as f64,
                ))
            }
            b"VP8 " => Some((
                (u16::from_le_bytes([b[26], b[27]]) & 0x3FFF) as f64,
                (u16::from_le_bytes([b[28], b[29]]) & 0x3FFF) as f64,
            )),
            _ => None,
        };
    }
    None
}

fn sniff_mime(data: &[u8]) -> Option<&'static str> {
    let at = |a: usize, b: usize| -> &[u8] {
        if data.len() >= b {
            &data[a..b]
        } else {
            &[]
        }
    };
    if at(0, 8) == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if at(0, 3) == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if at(0, 6) == b"GIF87a" || at(0, 6) == b"GIF89a" {
        return Some("image/gif");
    }
    if at(0, 4) == b"RIFF" && at(8, 12) == b"WEBP" {
        return Some("image/webp");
    }
    if at(0, 4) == b"RIFF" && at(8, 12) == b"WAVE" {
        return Some("audio/wav");
    }
    if at(4, 8) == b"ftyp" {
        let brand = at(8, 12);
        return Some(match brand {
            b"qt  " => "video/quicktime",
            b"M4A " | b"M4B " => "audio/mp4",
            b"heic" | b"heix" | b"hevc" | b"heim" | b"heis" => "image/heic",
            b"mif1" | b"msf1" | b"heif" => "image/heif",
            b"avif" | b"avis" => "image/avif",
            b if b.starts_with(b"3g") => "video/3gpp",
            _ => "video/mp4",
        });
    }
    if at(0, 4) == b"\x1a\x45\xdf\xa3" {
        return Some("video/webm");
    }
    if at(0, 3) == b"ID3" || matches!(at(0, 2), b"\xff\xfb" | b"\xff\xf3" | b"\xff\xf2") {
        return Some("audio/mpeg");
    }
    if matches!(at(0, 2), b"\xff\xf1" | b"\xff\xf9") {
        return Some("audio/aac");
    }
    if at(0, 4) == b"OggS" {
        let head = at(0, 64.min(data.len()));
        return Some(if head.windows(8).any(|w| w == b"OpusHead") {
            "audio/opus"
        } else {
            "audio/ogg"
        });
    }
    if at(0, 4) == b"fLaC" {
        return Some("audio/flac");
    }
    if at(0, 4) == b"%PDF" {
        return Some("application/pdf");
    }
    None
}

fn mp4_duration(data: &[u8]) -> Option<f64> {
    fn boxes(data: &[u8], start: usize, end: usize) -> Vec<([u8; 4], usize, usize)> {
        let mut out = Vec::new();
        let mut pos = start;
        while pos + 8 <= end {
            let mut size =
                u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                    as usize;
            let mut kind = [0u8; 4];
            kind.copy_from_slice(&data[pos + 4..pos + 8]);
            let mut header = 8usize;
            if size == 1 && pos + 16 <= end {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&data[pos + 8..pos + 16]);
                size = u64::from_be_bytes(buf) as usize;
                header = 16;
            } else if size == 0 {
                size = end - pos;
            }
            if size < header || pos + size > end || size == 0 {
                break;
            }
            out.push((kind, pos + header, pos + size));
            pos += size;
        }
        out
    }
    for (kind, body, end) in boxes(data, 0, data.len()) {
        if &kind != b"moov" {
            continue;
        }
        for (sub, sbody, send) in boxes(data, body, end) {
            if &sub != b"mvhd" || send < sbody + 20 {
                continue;
            }
            let (scale, duration) = if data[sbody] == 1 {
                if send < sbody + 32 {
                    return None;
                }
                (
                    u32::from_be_bytes(data[sbody + 20..sbody + 24].try_into().ok()?) as u64,
                    u64::from_be_bytes(data[sbody + 24..sbody + 32].try_into().ok()?),
                )
            } else {
                (
                    u32::from_be_bytes(data[sbody + 12..sbody + 16].try_into().ok()?) as u64,
                    u32::from_be_bytes(data[sbody + 16..sbody + 20].try_into().ok()?) as u64,
                )
            };
            return if scale == 0 {
                None
            } else {
                Some(duration as f64 / scale as f64)
            };
        }
    }
    None
}

fn webm_duration(data: &[u8]) -> Option<f64> {
    fn vint(data: &[u8], pos: usize, end: usize, keep_marker: bool) -> Option<(Option<u64>, usize)> {
        if pos >= end || data[pos] == 0 {
            return None;
        }
        let mut width = 1usize;
        while width <= 8 && (data[pos] & (0x80 >> (width - 1))) == 0 {
            width += 1;
        }
        if width > 8 || pos + width > end {
            return None;
        }
        let mut value: u64 = 0;
        for b in &data[pos..pos + width] {
            value = (value << 8) | *b as u64;
        }
        if !keep_marker {
            let mask = (1u64 << (7 * width)) - 1;
            value &= mask;
            if value == mask {
                return Some((None, pos + width));
            }
        }
        Some((Some(value), pos + width))
    }
    fn elements(data: &[u8], start: usize, end: usize) -> Vec<(u64, usize, usize)> {
        let mut out = Vec::new();
        let mut pos = start;
        while pos < end {
            let Some((Some(tag), after_tag)) = vint(data, pos, end, true) else {
                break;
            };
            let Some((size, body)) = vint(data, after_tag, end, false) else {
                break;
            };
            let stop = match size {
                Some(s) => body + s as usize,
                None => end,
            };
            if stop > end || stop <= pos {
                break;
            }
            out.push((tag, body, stop));
            pos = stop;
        }
        out
    }
    for (tag, body, end) in elements(data, 0, data.len()) {
        if tag != 0x1853_8067 {
            continue;
        }
        for (tag, body, end) in elements(data, body, end) {
            if tag != 0x1549_a966 {
                continue;
            }
            let mut scale: u64 = 1_000_000;
            let mut duration: Option<f64> = None;
            for (tag, body, end) in elements(data, body, end) {
                let len = end.saturating_sub(body);
                if tag == 0x2AD7B1 && (1..=8).contains(&len) {
                    let mut v = 0u64;
                    for b in &data[body..end] {
                        v = (v << 8) | *b as u64;
                    }
                    scale = v;
                } else if tag == 0x4489 && (len == 4 || len == 8) {
                    duration = if len == 4 {
                        Some(f32::from_be_bytes(data[body..end].try_into().ok()?) as f64)
                    } else {
                        Some(f64::from_be_bytes(data[body..end].try_into().ok()?))
                    };
                }
            }
            return match duration {
                Some(d) if scale > 0 => Some(d * scale as f64 / 1e9),
                _ => None,
            };
        }
    }
    None
}

// ---------------------------------------------------------------- JS 片段

const JS_WAIT_WS: &str = r#"(function(){
    if (document.readyState !== 'complete') return 'loading';
    if (!document.querySelector('textarea')) return 'no-ta';
    var h = document.querySelector('[data-hatch-shell-hydration-state]');
    if (h && h.getAttribute('data-hatch-shell-hydration-state') !== 'hydrated') return 'hydrating';
    var b = document.body ? (document.body.innerText || '') : '';
    if (b.indexOf('Connecting...') !== -1) return 'connecting';
    if (document.querySelector('textarea').disabled) return 'input-disabled';
    return 'ready';
})()"#;

const JS_RESET_THREAD: &str = r#"(function(forChat){
    var d = document.querySelector('[role="dialog"]');
    if (d) {
        var b = d.querySelector('button[aria-label*="close" i], button');
        if (b) b.click();
    }
    var scope = document.querySelector('main,[class*="chat-scroll"],[class*="hatch-chat-scroll"]') || document.body;
    var bubbleCount = scope ? scope.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]').length : 0;
    var hasAtts = document.querySelectorAll('[data-testid^="hatch-chat-attachment-presentation-"]').length > 0;
    var hasStop = !!(document.querySelector('[data-testid="hatch-composer-stop-button"]')
        || document.querySelector('button[aria-label*="Stop" i]')
        || document.querySelector('button[aria-label*="停止"]'));
    var bodyTxt = document.body ? (document.body.innerText || '') : '';
    var hasStuck = bodyTxt.indexOf('Still sending') !== -1 || bodyTxt.indexOf('Connecting...') !== -1;
    if (hasStop || hasStuck || hasAtts) return true;
    if (forChat) {
        return bubbleCount >= 24;
    }
    return (window.location.pathname !== '/thread/new') || bubbleCount > 0;
})(FORCHAT)"#;

const JS_RESET_READY: &str = r#"(function(){
    return document.readyState === 'complete'
        && !!document.querySelector('textarea')
        && document.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]').length === 0;
})()"#;

const JS_ATT: &str = r#"(function(){
    var list = []; var seen = new Set();
    function addEl(el, tid){
      if(!el || seen.has(el)) return;
      seen.add(el);
      if(el.closest('form, [class*=chat-user-bubble], [class*="group/msg"]')) return;
      var v = el.querySelector('video') || (el.tagName === 'VIDEO' ? el : null);
      var img = el.querySelector('img') || (el.tagName === 'IMG' ? el : null);
      var isVid = (tid || '').includes('video') || !!v;
      var primary = isVid ? (v || img) : (img || v);
      var src = primary ? (primary.currentSrc || primary.src || '') : '';
      if(src && !seen.has(src)){
        seen.add(src);
        list.push({
          tid: tid || el.getAttribute('data-testid') || (isVid ? 'video' : 'image'),
          hasVideo: !!v,
          hasImg: !!img,
          src: src,
          vSrc: v ? (v.currentSrc || v.src || '') : '',
          iSrc: img ? (img.currentSrc || img.src || '') : '',
          w: primary ? (primary.videoWidth || primary.naturalWidth || 0) : 0,
          h: primary ? (primary.videoHeight || primary.naturalHeight || 0) : 0
        });
      }
    }
    document.querySelectorAll('[data-testid^="hatch-chat-attachment-presentation-"]').forEach(function(a){ addEl(a, a.getAttribute('data-testid')); });
    document.querySelectorAll('div[class*="hatch-agent-bubble-bg"] img, div[class*="hatch-agent-bubble-bg"] video').forEach(function(m){
      var s = m.currentSrc || m.src || '';
      if(s && !s.includes('avatar') && !s.includes('emoji')) addEl(m.parentElement || m, 'agent-media');
    });
    return JSON.stringify(list);
})()"#;

const JS_SEND_BUTTON: &str = r#"(function(){
    function visible(e){
        return e.getClientRects().length > 0
            && getComputedStyle(e).visibility !== 'hidden';
    }
    var ta = document.activeElement;
    if (!ta || !ta.matches('textarea') || !visible(ta)) {
        ta = Array.from(document.querySelectorAll('textarea')).find(visible);
    }
    if (!ta) return null;
    var label = /^(?:send(?:\s+message)?|发送(?:消息)?|發送(?:訊息)?|傳送(?:訊息)?|送出)$/i;
    var testId = /^(?:hatch-composer-send-button|composer-send-button|send-button)$/i;
    function isSend(b){
        if (!visible(b) || b.closest('aside,nav,[role="navigation"],'
            + 'div[class*="chat-user-bubble"],div[class*="group/msg"],'
            + 'div[class*="hatch-chat-groupable-bubble"]')) return false;
        return label.test((b.getAttribute('aria-label') || '').trim())
            || testId.test((b.getAttribute('data-testid') || '').trim())
            || label.test((b.innerText || '').trim());
    }
    for (var r = ta.parentElement; r && r !== document.body; r = r.parentElement) {
        var b = Array.from(r.querySelectorAll('button,[role="button"]')).find(isSend);
        if (b) return b;
        if (r.matches('form,main,[role="main"]')) break;
    }
    return null;
})()"#;

const JS_SEND_DISABLED: &str = r#"b.disabled || b.matches(':disabled') || b.getAttribute('aria-disabled') === 'true' || b.closest('[inert]')"#;

const JS_SET_VALUE: &str = r#"(function(t){var ta=document.querySelector('textarea');
if(!ta) return 0;
ta.focus();
var s=Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype,'value').set;
s.call(ta,t);
ta.dispatchEvent(new Event('input',{bubbles:true}));
ta.dispatchEvent(new Event('change',{bubbles:true}));
return (ta.value||'').length;})(PROMPT)"#;

const JS_SCROLL_BOTTOM: &str = r#"(function(){
    var els=[...document.querySelectorAll('*')].filter(function(e){
    var s=getComputedStyle(e);
    return (s.overflowY==='auto'||s.overflowY==='scroll')
    &&e.scrollHeight>e.clientHeight+100;});
    els.sort(function(a,b){return b.scrollHeight-a.scrollHeight;});
    if(els[0])els[0].scrollTop=els[0].scrollHeight;
    var s=document.scrollingElement||document.body;
    s.scrollTop=s.scrollHeight;
    var el=document.querySelector('textarea');
    if(el)el.scrollIntoView({block:'end'});return 1;})()"#;

const JS_WAIT_STATUS: &str = r#"(function(){
    var bs=[].slice.call(document.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]'))
        .filter(function(b){return /hatch-agent-bubble-bg/.test(b.className||'');});
    var lastTxt = bs.length ? (bs[bs.length-1].innerText||'').trim() : '';
    var hasStop = !!(document.querySelector('[data-testid="hatch-composer-stop-button"]')
        || document.querySelector('button[aria-label*="Stop" i]')
        || document.querySelector('button[aria-label*="停止"]'));
    var tail = document.body ? (document.body.innerText||'').slice(-1200) : '';
    return JSON.stringify({cnt: bs.length, txt: lastTxt, stop: hasStop, tail: tail,
        path: location.pathname || '', href: location.href || ''});
})()"#;

const JS_EXTRACT: &str = r#"(async function(src, expect){
  try{
    var u = src;
    if(!u) return JSON.stringify({ok:false,err:'no-media-src'});
    var r = await fetch(u);
    if(!r.ok) return JSON.stringify({ok:false,err:'media-http-'+r.status});
    var b = await r.blob();
    var ab = await b.arrayBuffer();
    var bytes = new Uint8Array(ab);
    var s = '';
    for(var i=0; i<bytes.length; i+=65536){
      s += String.fromCharCode.apply(null, bytes.subarray(i, i+65536));
    }
    return JSON.stringify({ok:true, mime:b.type||'', size:b.size, url:u, b64:btoa(s)});
  }catch(e){
    return JSON.stringify({ok:false, err:String(e)});
  }
})(SRC, EXPECT)"#;

const JS_POLL_CHAT: &str = r#"(function(){
    var els=[...document.querySelectorAll('*')].filter(function(e){
    var s=getComputedStyle(e);
    return (s.overflowY==='auto'||s.overflowY==='scroll')&&e.scrollHeight>e.clientHeight+100;});
    els.sort(function(a,b){return b.scrollHeight-a.scrollHeight;});
    if(els[0])els[0].scrollTop=els[0].scrollHeight;
    var scope=document.querySelector('main,[class*="chat-scroll"],[class*="hatch-chat-scroll"]')||document.body;
    var bs=[].slice.call(scope.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]'))
    .filter(function(b){return /hatch-agent-bubble-bg/.test(b.className||'');});
    var nonEmpty=bs.filter(function(b){return ((b.innerText||'').trim().length)>0;});
    var txt=nonEmpty.length?(nonEmpty[nonEmpty.length-1].innerText||'').trim():'';
    var stop=!!(document.querySelector('[data-testid="hatch-composer-stop-button"]')
    ||document.querySelector('button[aria-label*="Stop" i]')
    ||document.querySelector('button[aria-label*="停止"]'));
    return JSON.stringify({cnt:nonEmpty.length,total:bs.length,txt:txt,stop:stop});})()"#;

const JS_AGENT_COUNT: &str = r#"(function(){
    var bs=[].slice.call(document.querySelectorAll('div[class*="hatch-chat-groupable-bubble"]'));
    var n=0;for(var i=0;i<bs.length;i++){
    if(/hatch-agent-bubble-bg/.test(bs[i].className||''))n++;}
    return String(n);})()"#;

const JS_OPEN_VIEWER: &str = r#"(function(src){
      var img=[...document.querySelectorAll('img')].find(function(m){return (m.currentSrc||m.src||'')===src;});
      if(!img) return 'no-thumbnail';
      var box=img.closest('[data-testid^="hatch-chat-attachment-presentation-"]');
      var b=img.closest('button,[role=button]');
      if(!b||!box||!box.contains(b)) return 'no-button';
      if(b.disabled||b.getAttribute('aria-disabled')==='true') return 'disabled';
      b.click(); return 'clicked';
    })(SRC)"#;

const JS_VIEWER_IMG: &str = r#"(function(src, minW){
      var best=null;
      document.querySelectorAll('img').forEach(function(m){
        var s=m.currentSrc||m.src||'';
        if(!s||s===src||!m.complete||!(m.naturalWidth>minW)) return;
        if(m.closest('[data-testid^="hatch-chat-attachment-presentation-"]')) return;
        var area=m.naturalWidth*m.naturalHeight;
        if(!best||area>best.area) best={src:s,w:m.naturalWidth,h:m.naturalHeight,area:area,
          dialog:!!m.closest('[role=dialog],[aria-modal=true]')};
      });
      return JSON.stringify(best);
    })(SRC, MINW)"#;

const JS_CLOSE_VIEWER: &str = r#"(function(){var t=document.activeElement||document.body;
['keydown','keyup'].forEach(function(k){t.dispatchEvent(new KeyboardEvent(k,
{key:'Escape',code:'Escape',keyCode:27,which:27,bubbles:true,cancelable:true}));});return 1;})()"#;

/// 下载兜底：优先点页面自带的下载按钮；找不到按钮（或按钮点了不产出文件）时
/// 自己造一个 `<a download>` 触发下载 —— 只依赖 CDP 的下载目录，不依赖 UI 结构。
/// 返回值带原因码，失败时能直接看出是哪一环断了。
const JS_DOWNLOAD_FALLBACK: &str = r#"(function(src){
            var why='';
            var media=[...document.querySelectorAll('img,video')]
                .find(m=>(m.currentSrc||m.src||'')===src);
            var node=media && media.closest('[data-testid^="hatch-chat-attachment-presentation-"]');
            if(node){
                node=node.closest('[class*="group/widget-presentation"]')||node;
                var b=[...node.querySelectorAll('button,[role=button]')]
                    .find(x=>/下载|保存|download/i.test(x.getAttribute('aria-label')||''));
                if(b){ b.click(); return 'button'; }
                why='no-button';
            }else{
                why = media ? 'no-node' : 'no-media';
            }
            try{
                var a=document.createElement('a');
                a.href=src; a.setAttribute('download',''); a.style.display='none';
                (document.body||document.documentElement).appendChild(a);
                a.click(); a.remove();
                return 'synth:'+why;
            }catch(e){ return 'fail:'+why+':'+String(e); }
        })(SRC)"#;

const JS_COMPOSER_ROOTS: &str = r#"
        function __composerRoots(){
            var ov = document.querySelector('[data-testid="hatch-composer-placeholder-overlay"]');
            var legacy = ov ? (ov.closest('form') || ov.parentElement.parentElement.parentElement) : null;
            if (legacy) return [legacy];
            var ta = document.querySelector('textarea');
            if (!ta) return [];
            var form = ta.closest('form');
            if (form) return [form];
            var out = [], el = ta.parentElement;
            for (var i = 0; i < 4 && el && el !== document.body; i++) { out.push(el); el = el.parentElement; }
            return out;
        }
"#;

const JS_QUOTA_SETTINGS: &str = r#"(() => {
        const visible = e => e.getClientRects().length > 0
            && getComputedStyle(e).visibility !== 'hidden';
        const labels = ['Settings', '設定', '设置'];
        const b = [...document.querySelectorAll('[data-testid="hatch-dock-more"]')].find(visible)
            || [...document.querySelectorAll('button,[role=button]')].find(e =>
                visible(e) && labels.includes((e.getAttribute('aria-label') || '').trim()));
        if (!b) return null;
        const r = b.getBoundingClientRect();
        return JSON.stringify({x:Math.round(r.x+r.width/2),y:Math.round(r.y+r.height/2)});
    })()"#;

const JS_QUOTA_MENU: &str = r#"(() => {
        const visible = e => e.getClientRects().length > 0
            && getComputedStyle(e).visibility !== 'hidden';
        const labels = ['Settings', '設定', '设置'];
        const exact = e => labels.includes((e.textContent || '').trim());
        const b = [...document.querySelectorAll('[role=menuitem]')].find(e =>
            visible(e) && (exact(e) || [...e.querySelectorAll('span,div')].some(exact)))
            || [...document.querySelectorAll('[role=menu] button,[role=menu] span,[role=menu] div')]
                .find(e => visible(e) && exact(e));
        if (!b) return null;
        const r = b.getBoundingClientRect();
        return JSON.stringify({x:Math.round(r.x+r.width/2),y:Math.round(r.y+r.height/2)});
    })()"#;

const JS_QUOTA_DIALOG: &str = r#"(() => {
        const d = [...document.querySelectorAll('[role=dialog],[aria-modal=true]')]
            .find(e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== 'hidden');
        return d ? (d.innerText || '') : '';
    })()"#;

fn fill(js: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = js.to_string();
    for (k, v) in pairs {
        out = out.replace(k, v);
    }
    out
}

// ---------------------------------------------------------------- 附件结构

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Att {
    #[serde(default)]
    pub tid: String,
    #[serde(default, rename = "hasVideo")]
    pub has_video: bool,
    #[serde(default)]
    pub src: String,
    #[serde(default, rename = "vSrc")]
    pub v_src: String,
    #[serde(default, rename = "iSrc")]
    pub i_src: String,
    #[serde(default)]
    pub w: f64,
    #[serde(default)]
    pub h: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PollChat {
    #[serde(default)]
    cnt: i64,
    #[serde(default)]
    txt: String,
    #[serde(default)]
    stop: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WaitStatus {
    #[serde(default)]
    cnt: i64,
    #[serde(default)]
    txt: String,
    #[serde(default)]
    stop: bool,
    #[serde(default)]
    tail: String,
    #[serde(default)]
    path: String,
}

// ---------------------------------------------------------------- 引擎

pub struct GenOutput {
    pub path: PathBuf,
    pub filename: String,
    pub size: u64,
    pub ext: String,
    pub mime: String,
    pub kind: String,
    pub via: String,
    pub attachment: String,
    pub width: f64,
    pub height: f64,
}

impl GenOutput {
    /// 生成成功的统一观测日志：交付文件、取回路径（blob 直取 / 落盘下载）、
    /// 尺寸与附件 id —— 线上排查「为何取回的是图片/尺寸异常」全靠这几项。
    fn report(self) -> Self {
        tracing::info!(
            file = %self.filename,
            kind = %self.kind,
            ext = %self.ext,
            mime = %self.mime,
            via = %self.via,
            attachment = %self.attachment,
            w = self.width,
            h = self.height,
            bytes = self.size,
            "成品已落盘"
        );
        self
    }
}

pub struct Renewed {
    pub ok: bool,
    pub status: Option<String>,
    pub vm_state: Option<String>,
    pub wake_ok: bool,
    pub wake_requested: bool,
    pub cookies: BTreeMap<String, String>,
    pub cookies_exp: BTreeMap<String, i64>,
}

/// 一个操作独占的浏览器上下文。
pub struct Session {
    pub conn: Arc<Cdp>,
    pub ctx_id: String,
    pub acc_id: Option<String>,
    pub download_dir: PathBuf,
    /// 本会话的账号代理：服务端直取媒体、续签都要走同一条出口。
    pub proxy: Option<ProxyCfg>,
    relay: Option<crate::proxy::Relay>,
    closed: bool,
}

impl Session {
    pub async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(acc) = self.acc_id.as_deref() {
            tracing::debug!(account = acc, ctx = %self.ctx_id, "关闭浏览器上下文");
        }
        if !self.conn.is_closed() {
            let _ = self
                .conn
                .send_timeout(
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": self.ctx_id}),
                    Duration::from_secs(5),
                )
                .await;
        }
        let _ = self.conn.close().await;
        self.relay.take();
        let _ = std::fs::remove_dir_all(&self.download_dir);
    }

}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.closed {
            // 兜底：调用方忘了 close 时，至少把临时目录清掉（context 由浏览器回收）。
            let dir = self.download_dir.clone();
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct BrowserState {
    child: Option<tokio::process::Child>,
    conn: Option<Arc<Cdp>>,
}

pub struct Engine {
    pub cfg: &'static Config,
    state: tokio::sync::Mutex<BrowserState>,
    renew_at: StdMutex<HashMap<String, Instant>>,
}

impl Engine {
    pub fn new(cfg: &'static Config) -> Self {
        let _ = std::fs::create_dir_all(cfg.profile_dir());
        Engine {
            cfg,
            state: tokio::sync::Mutex::new(BrowserState {
                child: None,
                conn: None,
            }),
            renew_at: StdMutex::new(HashMap::new()),
        }
    }

    pub fn mark_renewed(&self, aid: &str) {
        self.renew_at
            .lock()
            .unwrap()
            .insert(aid.to_string(), Instant::now());
    }

    pub fn renewed_within(&self, aid: &str, window: Duration) -> bool {
        self.renew_at
            .lock()
            .unwrap()
            .get(aid)
            .map(|t| t.elapsed() < window)
            .unwrap_or(false)
    }

    pub fn browser_running(&self) -> bool {
        // 同步探测：只看缓存的子进程状态（避免在同步 handler 里加锁等待）。
        match self.state.try_lock() {
            Ok(st) => st.child.is_some() || st.conn.is_some(),
            Err(_) => true,
        }
    }

    // ------------------------------------------------------------ 浏览器生命周期

    pub async fn start(&self) -> Result<Arc<Cdp>> {
        let mut st = self.state.lock().await;
        if let Some(conn) = st.conn.clone() {
            if !conn.is_closed() {
                return Ok(conn);
            }
        }
        st.conn = None;

        // 复用已在跑的 CDP（比如上一个进程没退干净）
        if let Some(url) = crate::cdp::debug_ws_url(self.cfg.cdp_port).await {
            if let Ok(conn) = Cdp::connect(&url, Duration::from_secs(180)).await {
                let conn = Arc::new(conn);
                st.conn = Some(conn.clone());
                return Ok(conn);
            }
        }

        self.reap(&mut st).await;

        for lock in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let p = self.cfg.profile_dir().join(lock);
            if p.exists() || p.symlink_metadata().is_ok() {
                if let Err(e) = std::fs::remove_file(&p) {
                    // 删不掉锁文件时 Chromium 会直接拒绝启动（ProcessSingleton），
                    // 这个原因必须显式打出来，否则只表现为「调试端口未就绪」。
                    tracing::warn!(lock = %p.display(), error = %e, "无法清理 profile 锁文件");
                }
            }
        }
        let _ = std::fs::create_dir_all(self.cfg.data_dir());
        let log_path = self.cfg.data_dir().join("chromium.log");
        let open_log = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .map(std::process::Stdio::from)
                .unwrap_or_else(|_| std::process::Stdio::null())
        };

        let mut cmd = tokio::process::Command::new(&self.cfg.chromium);
        cmd.arg("--headless=new")
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--disable-background-networking")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--autoplay-policy=no-user-gesture-required")
            .arg("--window-size=1440,2400")
            .arg(format!("--remote-debugging-port={}", self.cfg.cdp_port))
            .arg("--remote-allow-origins=*")
            .arg(format!("--user-data-dir={}", self.cfg.profile_dir().display()))
            .arg("about:blank")
            .env("HOME", &self.cfg.home_dir)
            .stdout(open_log())
            .stderr(open_log())
            .kill_on_drop(true);
        if self.cfg.home_dir.is_dir() {
            cmd.current_dir(&self.cfg.home_dir);
        }
        let path = std::env::var("PATH").unwrap_or_default();
        if !self.cfg.extra_path.is_empty() {
            cmd.env("PATH", format!("{}:{}", self.cfg.extra_path, path));
        }

        let child = cmd.spawn().map_err(|e| {
            MuseError::generation(format!(
                "Chromium 启动失败: {} ({e})",
                self.cfg.chromium
            ))
        })?;
        st.child = Some(child);

        let mut last = String::new();
        for _ in 0..90 {
            match crate::cdp::debug_ws_url(self.cfg.cdp_port).await {
                Some(url) => match Cdp::connect(&url, Duration::from_secs(180)).await {
                    Ok(conn) => {
                        let conn = Arc::new(conn);
                        st.conn = Some(conn.clone());
                        return Ok(conn);
                    }
                    Err(e) => last = e.to_string(),
                },
                None => last = "调试端口未就绪".into(),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.reap(&mut st).await;
        // 把 chromium.log 尾部带进错误信息：这条日志是唯一能解释「为什么起不来」的证据。
        let tail: String = {
            let text = std::fs::read_to_string(&log_path).unwrap_or_default();
            let chars: Vec<char> = text.trim_end().chars().collect();
            let from = chars.len().saturating_sub(600);
            chars[from..].iter().collect::<String>().replace('\n', " | ")
        };
        if tail.is_empty() {
            Err(MuseError::generation(format!("Chromium 启动失败: {last}")))
        } else {
            Err(MuseError::generation(format!(
                "Chromium 启动失败: {last}；chromium 日志尾部: {tail}"
            )))
        }
    }

    async fn reap(&self, st: &mut BrowserState) {
        if let Some(mut conn) = st.conn.take() {
            if let Some(c) = Arc::get_mut(&mut conn) {
                let _ = c.close().await;
            }
        }
        if let Some(mut child) = st.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(15), child.wait()).await;
        }
    }

    pub async fn stop(&self) {
        let mut st = self.state.lock().await;
        self.reap(&mut st).await;
    }

    // ------------------------------------------------------------ 独立上下文

    async fn open_page(
        &self,
        browser: &Arc<Cdp>,
        proxy: Option<&ProxyCfg>,
    ) -> Result<(Arc<Cdp>, String, Option<crate::proxy::Relay>, PathBuf)> {
        let relay = match proxy {
            Some(p) if !p.server.is_empty() => Some(
                crate::proxy::Relay::start(p.clone())
                    .await
                    .map_err(|e| MuseError::proxy(format!("无法建立账号代理中继: {e}")))?,
            ),
            _ => None,
        };
        let ctx_params = match &relay {
            Some(r) => json!({"proxyServer": r.url, "proxyBypassList": "<-loopback>"}),
            None => json!({}),
        };
        let res = browser
            .send("Target.createBrowserContext", ctx_params)
            .await
            .map_err(|e| {
                if proxy.is_some() {
                    MuseError::proxy(format!("无法创建代理上下文: {e}"))
                } else {
                    MuseError::generation(format!("无法创建独立浏览器会话: {e}"))
                }
            })?;
        let ctx_id = res
            .pointer("/result/browserContextId")
            .and_then(Value::as_str)
            .ok_or_else(|| MuseError::generation("Chromium 未返回独立上下文 ID"))?
            .to_string();

        let target = browser
            .send(
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": ctx_id}),
            )
            .await?;
        let target_id = target
            .pointer("/result/targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| MuseError::generation("Chromium 未返回独立页面 ID"))?
            .to_string();

        let ws = format!(
            "ws://127.0.0.1:{}/devtools/page/{}",
            self.cfg.cdp_port, target_id
        );
        let conn = Arc::new(
            Cdp::connect(&ws, Duration::from_secs(180))
                .await
                .map_err(|e| MuseError::generation(format!("无法连接页面: {e}")))?,
        );
        let _ = conn.send("Network.enable", json!({})).await;
        let _ = conn.send("Page.enable", json!({})).await;
        let _ = conn.send("Runtime.enable", json!({})).await;

        let dir = self.cfg.download_dir().join(format!(
            "context-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        let _ = std::fs::create_dir_all(&dir);
        let _ = conn
            .send(
                "Browser.setDownloadBehavior",
                json!({
                    "behavior": "allow",
                    "downloadPath": dir.to_string_lossy(),
                    "browserContextId": ctx_id
                }),
            )
            .await;
        Ok((conn, ctx_id, relay, dir))
    }

    // ------------------------------------------------------------ /api/session 续签

    pub async fn renew_session_http(
        &self,
        cookies: &BTreeMap<String, String>,
        expires: &BTreeMap<String, i64>,
        wake_vm: bool,
        proxy: Option<&ProxyCfg>,
    ) -> Result<Renewed> {
        let mut cur_cookies = cookies.clone();
        let mut cur_exp = expires.clone();
        let mut rotated = false;

        let client = apply_reqwest_proxy(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none()),
            proxy,
        )
        .map_err(|e| MuseError::proxy(e.to_string()))?
        .build()
        .map_err(|e| MuseError::generation(format!("HTTP 客户端创建失败: {e}")))?;

        let base_headers = |cookie: String| {
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36"
                    .parse()
                    .unwrap(),
            );
            h.insert("Origin", "https://muse.ai".parse().unwrap());
            h.insert("Referer", "https://muse.ai/thread/new".parse().unwrap());
            h.insert("Sec-Fetch-Site", "same-origin".parse().unwrap());
            h.insert("Sec-Fetch-Mode", "cors".parse().unwrap());
            h.insert("Sec-Fetch-Dest", "empty".parse().unwrap());
            if let Ok(v) = cookie.parse() {
                h.insert(reqwest::header::COOKIE, v);
            }
            h
        };

        let r = client
            .get("https://muse.ai/api/session")
            .headers(base_headers(cookie_header(&cur_cookies)))
            .send()
            .await
            .map_err(|e| {
                if proxy.is_some() {
                    MuseError::proxy(format!(
                        "账号代理请求失败 ({})；请检查代理连接或认证，未回退直连",
                        err_name(&e)
                    ))
                } else {
                    MuseError::generation(format!(
                        "/api/session 网络请求失败 ({})；请检查服务器网络/代理后重试",
                        err_name(&e)
                    ))
                }
            })?;

        if proxy.is_some() && r.status() == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            return Err(MuseError::proxy("账号代理认证失败 (HTTP 407)，请检查代理用户名和密码"));
        }
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(MuseError::auth(
                "会话认证失败 (/api/session HTTP 401)，请在官网确认登录后重新导入 cookie",
            ));
        }
        if r.status() != reqwest::StatusCode::OK {
            let code = r.status().as_u16();
            let hint = if code == 403 {
                "访问被拒绝，请检查服务器出口/地区/访问限制；不能据此判定 Cookie 失效"
            } else {
                "上游请求未成功，请稍后重试并检查服务器网络"
            };
            return Err(MuseError::generation(format!("/api/session HTTP {code}：{hint}")));
        }

        // Set-Cookie 必须在判断工作区状态之前收割：即使会话不可用，上游也可能已经轮换了凭据。
        for v in r.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(s) = v.to_str() {
                parse_set_cookie(s, &mut cur_cookies, &mut cur_exp, Some(&mut rotated));
            }
        }
        let body: Value = r
            .json()
            .await
            .map_err(|_| MuseError::generation("/api/session HTTP 200 返回非 JSON；会话状态未确认"))?;
        let Some(obj) = body.as_object() else {
            return Err(MuseError::generation(
                "/api/session HTTP 200 未返回 assigned 会话；请在官网检查账号/工作区状态",
            ));
        };
        let status = obj.get("status").and_then(Value::as_str).map(str::to_string);
        let vm_id = obj.get("vm_id").and_then(Value::as_str).map(str::to_string);
        let mut vm_state = obj.get("vm_state").and_then(Value::as_str).map(str::to_string);

        if status.as_deref() != Some("assigned") {
            return Err(MuseError {
                kind: ErrorKind::SessionUnavailable,
                msg: format!(
                    "/api/session HTTP 200 未返回 assigned 会话（status={}）；工作区暂未分配，已保留 muse.ai 轮换下发的新 cookie",
                    status.clone().unwrap_or_else(|| "null".into())
                ),
                detail: Some(SessionDetail {
                    cookies: cur_cookies,
                    cookies_exp: cur_exp,
                    rotated,
                }),
            });
        }

        let mut wake_ok = false;
        let mut wake_requested = false;
        if wake_vm {
            if let (Some(vid), Some(state)) = (vm_id.clone(), vm_state.clone()) {
                if state != "DISABLED" {
                    let cookie = cookie_header(&cur_cookies);
                    let rw = client
                        .post("https://muse.ai/api/hatch/vm/wake")
                        .headers(base_headers(cookie.clone()))
                        .json(&json!({
                            "vm_id": vid,
                            "retry_count": 0,
                            "connect_attempt_id": uuid::Uuid::new_v4().to_string(),
                        }))
                        .send()
                        .await;
                    match rw {
                        Ok(rw) => {
                            if proxy.is_some()
                                && rw.status() == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED
                            {
                                return Err(MuseError::proxy(
                                    "账号代理认证失败 (HTTP 407)，未完成 VM 唤醒",
                                ));
                            }
                            wake_requested = rw.status() == reqwest::StatusCode::OK;
                            for v in rw.headers().get_all(reqwest::header::SET_COOKIE) {
                                if let Ok(s) = v.to_str() {
                                    parse_set_cookie(s, &mut cur_cookies, &mut cur_exp, None);
                                }
                            }
                            if wake_requested {
                                // HTTP 200 只代表受理；必须再查会话确认 VM 真的起来了。
                                if let Ok(verify) = client
                                    .get("https://muse.ai/api/session")
                                    .headers(base_headers(cookie_header(&cur_cookies)))
                                    .send()
                                    .await
                                {
                                    for v in verify.headers().get_all(reqwest::header::SET_COOKIE) {
                                        if let Ok(s) = v.to_str() {
                                            parse_set_cookie(
                                                s,
                                                &mut cur_cookies,
                                                &mut cur_exp,
                                                None,
                                            );
                                        }
                                    }
                                    if verify.status() == reqwest::StatusCode::OK {
                                        if let Ok(vs) = verify.json::<Value>().await {
                                            if vs.get("status").and_then(Value::as_str)
                                                == Some("assigned")
                                            {
                                                vm_state = vs
                                                    .get("vm_state")
                                                    .and_then(Value::as_str)
                                                    .map(str::to_string)
                                                    .or(vm_state);
                                                wake_ok = vm_state.as_deref() == Some("RUNNING");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            if proxy.is_some() {
                                return Err(MuseError::proxy(format!(
                                    "经账号代理唤醒或确认 VM 失败 ({})；未回退直连",
                                    err_name(&e)
                                )));
                            }
                        }
                    }
                }
            }
        }

        Ok(Renewed {
            ok: true,
            status,
            vm_state,
            wake_ok,
            wake_requested,
            cookies: cur_cookies,
            cookies_exp: cur_exp,
        })
    }

    // ------------------------------------------------------------ 页面准备

    async fn apply_cookies(
        &self,
        conn: &Cdp,
        cookies: &BTreeMap<String, String>,
        expires: &BTreeMap<String, i64>,
    ) {
        let _ = conn.send("Network.clearBrowserCookies", json!({})).await;
        let now = crate::store::now_f64();
        for (name, value) in cookies {
            if value.is_empty() {
                continue;
            }
            // 绝不写入过去时间的 expires，否则 Chromium 会直接丢掉 hatch_vml。
            let exp = expires
                .get(name)
                .copied()
                .filter(|e| (*e as f64) > now + 3600.0)
                .unwrap_or((now + 7.0 * 86400.0) as i64);
            for dom in [".muse.ai", "muse.ai"] {
                let _ = conn
                    .send(
                        "Network.setCookie",
                        json!({
                            "name": name,
                            "value": value,
                            "domain": dom,
                            "path": "/",
                            "secure": true,
                            "expires": exp
                        }),
                    )
                    .await;
            }
        }
    }

    pub async fn read_cookies(&self, conn: &Cdp) -> BTreeMap<String, (String, i64)> {
        let mut out = BTreeMap::new();
        let Ok(msg) = conn
            .send_timeout(
                "Network.getCookies",
                json!({"urls": [self.cfg.site_url]}),
                Duration::from_secs(20),
            )
            .await
        else {
            return out;
        };
        let Some(list) = msg.pointer("/result/cookies").and_then(Value::as_array) else {
            return out;
        };
        for c in list {
            let Some(name) = c.get("name").and_then(Value::as_str) else {
                continue;
            };
            let value = c
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let exp = c
                .get("expires")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
                .unwrap_or(-1);
            out.insert(name.to_string(), (value, exp));
        }
        out
    }

    async fn wait_ws_ready(&self, conn: &Cdp, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(v) = conn.js(JS_WAIT_WS).await {
                if v.as_str() == Some("ready") {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// 打开（或复用）一个账号专属页面。
    pub async fn ensure_session(
        &self,
        cookies: &BTreeMap<String, String>,
        expires: &BTreeMap<String, i64>,
        account_id: Option<&str>,
        proxy: Option<&ProxyCfg>,
        on_rotated: Option<&(dyn Fn(&str, BTreeMap<String, String>, BTreeMap<String, i64>) + Send + Sync)>,
    ) -> Result<Session> {
        let mut cookies = cookies.clone();
        let mut expires = expires.clone();

        // 10 分钟内刚续签过就不再阻塞在 /api/session 上。
        let need_renew = match account_id {
            Some(aid) => !self.renewed_within(aid, Duration::from_secs(600)),
            None => true,
        };
        if need_renew {
            match self
                .renew_session_http(&cookies, &expires, true, proxy)
                .await
            {
                Ok(r) => {
                    cookies = r.cookies;
                    expires = r.cookies_exp;
                    if let Some(aid) = account_id {
                        self.mark_renewed(aid);
                    }
                }
                Err(e) if e.kind == ErrorKind::Auth || e.kind == ErrorKind::Proxy => return Err(e),
                Err(e) if e.kind == ErrorKind::SessionUnavailable => {
                    if let Some(d) = e.detail.clone() {
                        cookies = d.cookies;
                        expires = d.cookies_exp;
                        if d.rotated {
                            if let (Some(aid), Some(sink)) = (account_id, on_rotated) {
                                sink(aid, cookies.clone(), expires.clone());
                            }
                        }
                    }
                    if let Some(aid) = account_id {
                        self.mark_renewed(aid);
                    }
                    tracing::warn!("预续签 /api/session 未分配工作区（继续用现有 cookie 加载页面）: {}", e.msg);
                }
                Err(e) => {
                    tracing::warn!("预续签 /api/session 失败（继续尝试浏览器加载）: {}", e.msg);
                }
            }
        }

        let browser = self.start().await?;
        let (conn, ctx_id, relay, download_dir) = self.open_page(&browser, proxy).await?;
        let mut session = Session {
            conn,
            ctx_id,
            acc_id: account_id.map(str::to_string),
            download_dir,
            proxy: proxy.cloned(),
            relay,
            closed: false,
        };

        self.apply_cookies(&session.conn, &cookies, &expires).await;
        if let Err(e) = session
            .conn
            .send("Page.navigate", json!({"url": "https://muse.ai/thread/new"}))
            .await
        {
            session.close().await;
            return Err(MuseError::generation(format!("页面导航失败: {e}")));
        }
        if self
            .wait_ws_ready(&session.conn, Duration::from_secs(self.cfg.login_wait))
            .await
        {
            return Ok(session);
        }

        let body = session
            .conn
            .js("document.body ? document.body.innerText.slice(0,1200) : ''")
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
            .to_lowercase();
        session.close().await;

        let re = |p: &str| regex::Regex::new(p).unwrap();
        if proxy.is_some()
            && re(r"err_(?:proxy|tunnel)|proxy authentication|代理认证失败")
                .is_match(&body)
        {
            return Err(MuseError::proxy(
                "账号代理浏览器连接失败，请检查节点或认证；未回退直连",
            ));
        }
        if body.contains("connecting...") {
            return Err(MuseError::generation(
                "页面网关连接超时 (Connecting...)，正在自动切换账号",
            ));
        }
        if re(r"log in|sign in|create an account|登录|use another account").is_match(&body) {
            return Err(MuseError::auth(
                "会话已被 muse.ai 登出（可能被其它登录挤掉或触发风控），请用浏览器扩展重新导入 cookie",
            ));
        }
        Err(MuseError::generation(
            "muse.ai 页面加载超时（未出现聊天输入框），请检查服务器网络后重试；未确认会话失效",
        ))
    }

    /// 清掉残留弹窗，确保处于干净会话（纯对话可复用已有热页面）。
    pub async fn reset_thread(&self, conn: &Cdp, for_chat: bool) {
        let script = fill(
            JS_RESET_THREAD,
            &[("FORCHAT", if for_chat { "true" } else { "false" })],
        );
        let Ok(needs_nav) = conn.js(&script).await else {
            return;
        };
        if needs_nav.as_bool() != Some(true) {
            return;
        }
        let _ = conn
            .send("Page.navigate", json!({"url": "https://muse.ai/thread/new"}))
            .await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(80)).await;
            if let Ok(v) = conn.js(JS_RESET_READY).await {
                if v.as_bool() == Some(true) {
                    break;
                }
            }
        }
        self.wait_ws_ready(conn, Duration::from_secs(12)).await;
    }

    // ------------------------------------------------------------ 发送

    async fn click_send(&self, conn: &Cdp) -> String {
        let script = format!(
            "(function(){{var b={};if(!b)return 'no-button';if({})return 'disabled';b.click();return 'clicked';}})()",
            JS_SEND_BUTTON, JS_SEND_DISABLED
        );
        conn.js(&script)
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "error".into())
    }

    async fn composer_unsent(&self, conn: &Cdp) -> String {
        let count_js = format!(
            "(function(){{{}\n var rx = /remove\\s*attachment|移除附件|删除附件/i;\
             var bubble = '[class*=chat-user-bubble], [class*=\"group/msg\"], [class*=hatch-chat-groupable-bubble]';\
             var roots = __composerRoots();\
             for (var r of roots) {{ var n = Array.from(r.querySelectorAll('button[aria-label]')).filter(function(b){{\
             return rx.test(b.getAttribute('aria-label') || '') && !b.closest(bubble);}}).length; if (n) return n; }}\
             return 0;}})()",
            JS_COMPOSER_ROOTS
        );
        let n = conn
            .js(&count_js)
            .await
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let t = conn
            .js("(document.querySelector('textarea')||{value:''}).value.length")
            .await
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let mut parts = Vec::new();
        if n > 0 {
            parts.push(format!("{n} 个附件"));
        }
        if t > 0 {
            parts.push(format!("{t} 字提示词"));
        }
        parts.join("、")
    }

    pub async fn send_prompt(&self, conn: &Cdp, prompt: &str) -> Result<String> {
        // 1. 输入框滚到视口中央并获得真实焦点
        let _ = conn
            .js(r#"(function(){
                var ta = document.querySelector('textarea');
                if (ta) { ta.scrollIntoView({block: 'center', inline: 'nearest'}); ta.focus(); }
            })()"#)
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let rect = conn
            .js(
                "(function(){var t=document.querySelector('textarea');if(!t)return null;\
                 var r=t.getBoundingClientRect();\
                 return JSON.stringify({x:Math.round(r.left+r.width/2),\
                 y:Math.round(r.top+r.height/2)});})()",
            )
            .await?;
        let Some(rect) = rect.as_str() else {
            return Err(MuseError::generation("找不到聊天输入框"));
        };
        let pt: Value = serde_json::from_str(rect).unwrap_or(Value::Null);
        let (x, y) = (
            pt.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            pt.get("y").and_then(Value::as_f64).unwrap_or(0.0),
        );
        for t in ["mousePressed", "mouseReleased"] {
            let _ = conn
                .send(
                    "Input.dispatchMouseEvent",
                    json!({"type": t, "x": x, "y": y, "button": "left", "clickCount": 1}),
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        // 2. 走 React 18 原型 setter + input/change，10 万字上下文也能 1 秒内注入完
        let literal = serde_json::to_string(prompt).unwrap_or_else(|_| "\"\"".into());
        let setter = fill(JS_SET_VALUE, &[("PROMPT", &literal)]);
        let val_len = conn
            .js(&setter)
            .await
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if val_len == 0 && prompt.chars().count() < 500 {
            let _ = conn
                .send("Input.insertText", json!({"text": prompt}))
                .await;
            let _ = conn
                .js(&setter)
                .await
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
        }

        // 3. 等发送按钮就绪再点；点不到再退回 Enter
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut clicked = "no-button".to_string();
        while Instant::now() < deadline {
            let res = self.click_send(conn).await;
            if res == "clicked" {
                clicked = res;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if clicked != "clicked" {
            for modifiers in [1, 0] {
                for t in ["keyDown", "char", "keyUp"] {
                    let mut params = json!({
                        "type": t, "key": "Enter", "code": "Enter",
                        "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13,
                        "modifiers": modifiers
                    });
                    if t == "char" {
                        params["text"] = json!("\r");
                        params["unmodifiedText"] = json!("\r");
                    }
                    let _ = conn.send("Input.dispatchKeyEvent", params).await;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Ok(v) = conn
                    .js("!(document.querySelector('textarea')||{value:''}).value")
                    .await
                {
                    if v.as_bool() == Some(true) {
                        clicked = "enter-sent".into();
                        break;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(clicked)
    }

    // ------------------------------------------------------------ 页面读取

    pub async fn attachments(&self, conn: &Cdp) -> Vec<Att> {
        match conn.js(JS_ATT).await {
            Ok(v) => v
                .as_str()
                .and_then(|s| serde_json::from_str::<Vec<Att>>(s).ok())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn agent_count(&self, conn: &Cdp) -> i64 {
        conn.js(JS_AGENT_COUNT)
            .await
            .ok()
            .and_then(|v| v.as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0)
    }

    async fn poll_chat(&self, conn: &Cdp) -> PollChat {
        match conn.js(JS_POLL_CHAT).await {
            Ok(v) => v
                .as_str()
                .and_then(|s| serde_json::from_str::<PollChat>(s).ok())
                .unwrap_or_default(),
            Err(_) => PollChat::default(),
        }
    }

    async fn scroll_bottom(&self, conn: &Cdp) {
        let _ = conn.js(JS_SCROLL_BOTTOM).await;
    }

    // ------------------------------------------------------------ 对话

    /// 发一条消息，增量文本通过 channel 推给调用方。
    pub async fn chat_stream(
        &self,
        session: &Session,
        prompt: &str,
        timeout: u64,
        tx: mpsc::Sender<String>,
        stop: Arc<AtomicBool>,
        yielded: Arc<AtomicBool>,
    ) -> Result<()> {
        let conn = &session.conn;
        self.reset_thread(conn, true).await;
        let base = self.poll_chat(conn).await;
        let base_agent = base.cnt;
        let base_text = base.txt.clone();

        self.send_prompt(conn, prompt).await?;

        let sent_at = Instant::now();
        let deadline = sent_at + Duration::from_secs(timeout);
        let first_deadline = std::cmp::min(deadline, sent_at + Duration::from_secs(40));

        let mut sent = String::new();
        let mut last = String::new();
        let mut got_first = false;

        while Instant::now() < first_deadline {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
            let cur = self.poll_chat(conn).await;
            if cur.txt.is_empty() || (cur.cnt <= base_agent && cur.txt == base_text) {
                if sent_at.elapsed() > Duration::from_secs(14) {
                    let tail = conn
                        .js("document.body.innerText.slice(-500)")
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default();
                    if tail.contains("Still sending") || tail.contains("Connecting...") {
                        return Err(MuseError::generation("云端 VM 连接超时 (Still sending)"));
                    }
                }
                continue;
            }
            let delta = if cur.txt.starts_with(&sent) {
                cur.txt[sent.len()..].to_string()
            } else {
                cur.txt.clone()
            };
            if !delta.is_empty() {
                sent = cur.txt.clone();
                yielded.store(true, Ordering::SeqCst);
                if tx.send(delta).await.is_err() {
                    return Ok(());
                }
                last = cur.txt;
                got_first = true;
                break;
            }
        }
        if !got_first {
            return Err(MuseError::generation("等待助手首字响应超时"));
        }

        let mut stable = 0;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
            let cur = self.poll_chat(conn).await;
            if cur.txt.is_empty() {
                continue;
            }
            if cur.txt != last {
                let delta = if cur.txt.starts_with(&sent) {
                    cur.txt[sent.len()..].to_string()
                } else {
                    cur.txt.clone()
                };
                if !delta.is_empty() {
                    sent = cur.txt.clone();
                    yielded.store(true, Ordering::SeqCst);
                if tx.send(delta).await.is_err() {
                        return Ok(());
                    }
                }
                last = cur.txt;
                stable = 0;
            } else {
                stable += 1;
                if !cur.stop && stable >= 3 {
                    return Ok(());
                }
                if cur.stop && stable >= 80 {
                    return Ok(());
                }
            }
        }
        Err(MuseError::generation("等待助手回复超时"))
    }

    // ------------------------------------------------------------ 取字节

    pub async fn extract_bytes(&self, conn: &Cdp, src: &str, expect: &str) -> Result<(Vec<u8>, String, String)> {
        // 排障开关：强制放弃 blob 直取，让调用方落到 download_fallback。
        // 兜底链路在正常路径下永远不会被执行，没有这个开关就无法验证它还有效。
        if self.cfg.force_download {
            tracing::warn!("MUSE2API_FORCE_DOWNLOAD 已开启，跳过 blob 直取，强制走下载兜底");
            return Err(MuseError::generation(
                "force_download: 按配置跳过 blob 直取".to_string(),
            ));
        }
        let script = fill(
            JS_EXTRACT,
            &[
                ("SRC", &serde_json::to_string(src).unwrap_or("\"\"".into())),
                (
                    "EXPECT",
                    &serde_json::to_string(expect).unwrap_or("\"\"".into()),
                ),
            ],
        );
        let mut last = "未知".to_string();
        for _ in 0..4 {
            let raw = conn
                .js_opts(&script, true, Some(Duration::from_secs(600)))
                .await;
            let info: Value = match raw {
                Ok(v) => match v.as_str() {
                    Some(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                    None => v,
                },
                Err(e) => {
                    last = e.to_string();
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            if info.get("ok").and_then(Value::as_bool) == Some(true) {
                let b64 = info.get("b64").and_then(Value::as_str).unwrap_or("");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| MuseError::generation(format!("结果解码失败: {e}")))?;
                return Ok((
                    bytes,
                    info.get("mime").and_then(Value::as_str).unwrap_or("").to_string(),
                    info.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
                ));
            }
            last = info
                .get("err")
                .and_then(Value::as_str)
                .unwrap_or("未知")
                .to_string();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Err(MuseError::generation(format!("未能取回生成结果: {last}")))
    }

    /// muse.ai 聊天里只有 ~498px 缩略图，点开查看器取原图。
    async fn full_image_src(&self, conn: &Cdp, att: &Att) -> Option<(String, f64, f64)> {
        let src = att.src.clone();
        if src.is_empty() || att.w <= 0.0 || att.w.max(att.h) >= 1000.0 {
            return None;
        }
        let open = fill(
            JS_OPEN_VIEWER,
            &[("SRC", &serde_json::to_string(&src).unwrap_or("\"\"".into()))],
        );
        let opened = conn
            .js(&open)
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "error".into());
        if opened != "clicked" {
            tracing::warn!(
                "图片只有 {}x{} 缩略图，没能打开查看器取原图（{}），先返回缩略图",
                att.w,
                att.h,
                opened
            );
            return None;
        }
        let view = fill(
            JS_VIEWER_IMG,
            &[
                ("SRC", &serde_json::to_string(&src).unwrap_or("\"\"".into())),
                ("MINW", &format!("{}", att.w)),
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut best: Option<(String, f64, f64)> = None;
        let mut stable = 0;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let cur = conn.js(&view).await.ok().and_then(|v| {
                let s = v.as_str()?.to_string();
                let obj: Value = serde_json::from_str(&s).ok()?;
                if obj.is_null() {
                    return None;
                }
                let s = obj.get("src")?.as_str()?.to_string();
                let w = obj.get("w")?.as_f64().unwrap_or(0.0);
                let h = obj.get("h")?.as_f64().unwrap_or(0.0);
                Some((s, w, h))
            });
            let Some(cur) = cur else { continue };
            match &best {
                Some(b) if b.0 == cur.0 => stable += 1,
                _ => {
                    best = Some(cur);
                    stable = 0;
                }
            }
            if stable >= 2 {
                break;
            }
        }
        if best.is_none() {
            tracing::warn!("查看器里没有出现比 {}x{} 更大的图片，先返回缩略图", att.w, att.h);
        }
        best
    }

    async fn close_viewer(&self, conn: &Cdp) {
        let _ = conn.js(JS_CLOSE_VIEWER).await;
    }

    /// 服务端直取媒体：CDP 之外的第二条取字节通道。
    /// `blob:` 只有页面自己能读，这里放弃；`http(s)` 则带上当前账号 cookie 直连，
    /// 既绕开页面 CSP，也不依赖附件气泡的 UI 结构（那里可能压根没有下载按钮）。
    async fn fetch_media_server(
        &self,
        conn: &Cdp,
        src: &str,
        proxy: Option<&ProxyCfg>,
    ) -> Option<(Vec<u8>, String)> {
        let lower = src.trim().to_lowercase();
        if lower.is_empty() || lower.starts_with("blob:") || lower.starts_with("data:") {
            // blob: 只有页面自己读得到，这是常态（附件就是 blob:），不是异常。
            tracing::debug!(src = %truncate_chars(src, 60), "服务端直取：非 http(s) 地址，改用页面内通道");
            return None;
        }
        let parsed = url::Url::parse(src).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?.to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);

        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::none());
        // 与参考图下载同一条 SSRF 规则：只允许公网地址，且不跟随重定向。
        if !self.cfg.ref_image_private_fetch {
            let addrs: Vec<std::net::IpAddr> = tokio::net::lookup_host((host.clone(), port))
                .await
                .ok()?
                .map(|s| s.ip())
                .collect();
            if addrs.is_empty() || addrs.iter().any(|ip| !is_public_ip(*ip)) {
                tracing::warn!(host = %host, "服务端直取：目标解析到内网地址，已拒绝");
                return None;
            }
            builder = builder.resolve(&host, std::net::SocketAddr::new(addrs[0], port));
        }
        let builder = match apply_reqwest_proxy(builder, proxy) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "服务端直取：代理配置无效");
                return None;
            }
        };
        let client = match builder.build() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "服务端直取：HTTP 客户端创建失败");
                return None;
            }
        };

        let cookies = self.read_cookies(conn).await;
        let jar: BTreeMap<String, String> = cookies
            .into_iter()
            .map(|(k, (v, _))| (k, v))
            .collect();
        let referer = format!("{}thread/new", self.cfg.site_url.trim_end_matches('/'));
        let resp = client
            .get(src)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .header(reqwest::header::REFERER, referer)
            .header(reqwest::header::COOKIE, cookie_header(&jar))
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %err_name(&e), "服务端直取：请求失败");
                return None;
            }
        };
        if !resp.status().is_success() {
            tracing::warn!(status = resp.status().as_u16(), "服务端直取：HTTP 非 2xx");
            return None;
        }
        let mut mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let bytes = match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                tracing::warn!(error = %err_name(&e), "服务端直取：读取响应体失败");
                return None;
            }
        };
        if bytes.is_empty() {
            tracing::warn!("服务端直取：响应体为空");
            return None;
        }
        if is_generic_mime(&mime) {
            if let Some(s) = sniff_mime(&bytes) {
                mime = s.to_string();
            }
        }
        Some((bytes, mime))
    }

    /// 兜底取回成品。返回 (文件路径, via 标记)，via 用于告诉调用方走的是哪一条通道。
    async fn download_fallback(
        &self,
        conn: &Cdp,
        src: &str,
        timeout: u64,
        proxy: Option<&ProxyCfg>,
        dl_dir: &Path,
    ) -> Option<(PathBuf, &'static str)> {
        // 第一环：服务端带 cookie 直取。不依赖页面 CSP，也不依赖「附件上有没有下载按钮」——
        // 后者的 UI 结构随时会变，实测这一版页面上就没有带 下载/保存 标签的按钮。
        if let Some((bytes, mime)) = self.fetch_media_server(conn, src, proxy).await {
            let _ = std::fs::create_dir_all(dl_dir);
            let ext = resolve_ext(&mime, src, "", &bytes);
            let p = dl_dir.join(format!("srv-{}{}", uuid::Uuid::new_v4().simple(), ext));
            match std::fs::write(&p, &bytes) {
                Ok(_) => {
                    tracing::info!(bytes = bytes.len(), mime = %mime, "兜底取回成功：服务端直取");
                    return Some((p, "http"));
                }
                Err(e) => tracing::warn!(error = %e, "兜底取回：写入文件失败"),
            }
        }
        let dir = dl_dir.to_path_buf();
        let _ = std::fs::create_dir_all(&dir);
        let before: HashSet<String> = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        let script = fill(
            JS_DOWNLOAD_FALLBACK,
            &[("SRC", &serde_json::to_string(src).unwrap_or("\"\"".into()))],
        );
        let clicked = conn
            .js(&script)
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))?;
        // 兜底链路的每一步都要留痕：这条路径平时不执行，出问题时只剩「未取回文件」会无从下手。
        if clicked.starts_with("fail:") {
            tracing::warn!(result = %clicked, "下载兜底：构造下载链接失败");
            return None;
        }
        tracing::info!(result = %clicked, "下载兜底：已触发下载，等待文件落盘");
        let deadline = Instant::now() + Duration::from_secs(timeout);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let now: Vec<String> = std::fs::read_dir(&dir)
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| !before.contains(n) && !n.ends_with(".crdownload"))
                .collect();
            if let Some(name) = now.into_iter().max_by_key(|n| {
                std::fs::metadata(dir.join(n))
                    .and_then(|m| m.modified())
                    .ok()
            }) {
                let p = dir.join(&name);
                if std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false) {
                    tracing::info!(file = %p.display(), "兜底取回成功：页面下载");
                    return Some((p, "download"));
                }
            }
        }
        None
    }

    // ------------------------------------------------------------ 参考素材

    pub async fn normalize_ref(&self, value: &str) -> Result<(Vec<u8>, String)> {
        if value.is_empty() {
            return Err(MuseError::generation("参考素材为空"));
        }
        let v = value.trim();

        if let Some(rest) = v.strip_prefix("data:") {
            let (head, payload) = rest
                .split_once(',')
                .ok_or_else(|| MuseError::generation("参考图 Data URL 格式无效"))?;
            let mime = head.split(';').next().unwrap_or("").to_lowercase();
            let data = if head.to_lowercase().contains(";base64") {
                base64::engine::general_purpose::STANDARD
                    .decode(payload.trim())
                    .map_err(|_| MuseError::generation("参考图 Data URL 编码无效"))?
            } else {
                percent_encoding::percent_decode_str(payload).collect::<Vec<u8>>()
            };
            let mime = self.check_reference(data, &mime, "")?;
            return Ok((mime.0, mime.1));
        }

        if v.starts_with("http://") || v.starts_with("https://") {
            return self.fetch_ref(v).await;
        }

        if let Ok(data) = base64::engine::general_purpose::STANDARD.decode(v) {
            let (d, m) = self.check_reference(data, "", "")?;
            return Ok((d, m));
        }

        if !self.cfg.ref_image_local_files {
            return Err(MuseError::ref_safety(
                "参考图本地路径被拒绝；如确需读取服务器文件，请显式设置 MUSE2API_REF_IMAGE_LOCAL_FILES=1",
            ));
        }
        let path = std::path::Path::new(v);
        if path.is_file() {
            let meta = std::fs::metadata(path)
                .map_err(|e| MuseError::generation(format!("读取本地参考图失败: {e}")))?;
            if meta.len() as usize > MAX_REFERENCE_IMAGE_BYTES {
                return Err(MuseError::generation(format!(
                    "单个参考素材超过 {} MiB 限制",
                    MAX_REFERENCE_IMAGE_BYTES / MIB
                )));
            }
            let data = std::fs::read(path)
                .map_err(|e| MuseError::generation(format!("读取本地参考图失败: {e}")))?;
            let guess = mime_guess::from_path(path)
                .first_raw()
                .unwrap_or("")
                .to_string();
            let (d, m) = self.check_reference(data, &guess, v)?;
            return Ok((d, m));
        }
        Err(MuseError::generation(
            "参考图必须是 URL、Data URL、本地图片或有效 Base64",
        ))
    }

    fn check_reference(
        &self,
        data: Vec<u8>,
        mime: &str,
        name: &str,
    ) -> Result<(Vec<u8>, String)> {
        // 空文件：multipart 表单里漏传、或者用 `-F image=@空文件` 时会出现。
        // 之前只校验 MIME 与大小时会放行，最后在网页端变成一个 0 字节附件。
        if data.is_empty() {
            return Err(MuseError::generation("参考素材为空（0 字节）"));
        }
        let mut mime = mime.split(';').next().unwrap_or("").trim().to_lowercase();
        mime = mime_alias(&mime).to_string();
        if is_generic_mime(&mime) {
            mime = sniff_mime(&data)
                .map(str::to_string)
                .or_else(|| {
                    let g = mime_guess::from_path(name).first_raw().map(str::to_string);
                    g.map(|g| mime_alias(&g).to_string())
                })
                .unwrap_or_default();
        }
        if reference_mime_ext(&mime).is_none() {
            return Err(MuseError::generation(format!(
                "参考文件类型不受支持（{}）；支持图片、视频(mp4/mov/webm/3gp)、音频(mp3/wav/m4a/ogg/flac/aac/opus)与 PDF/Word",
                if mime.is_empty() { "unknown" } else { &mime }
            )));
        }
        if data.len() > MAX_REFERENCE_IMAGE_BYTES {
            return Err(MuseError::generation(format!(
                "单个参考素材超过 {} MiB 限制",
                MAX_REFERENCE_IMAGE_BYTES / MIB
            )));
        }
        if mime.starts_with("video/") {
            let seconds = if mime == "video/webm" {
                webm_duration(&data)
            } else {
                mp4_duration(&data)
            };
            let Some(seconds) = seconds.filter(|s| s.is_finite() && *s > 0.0) else {
                return Err(MuseError::generation(
                    "无法确认参考视频时长，请提供带有效时长信息的 MP4/MOV/WebM/3GP 文件",
                ));
            };
            if seconds > MAX_REFERENCE_VIDEO_SECONDS {
                return Err(MuseError::generation(format!(
                    "参考视频时长 {seconds:.0} 秒，超过 {MAX_REFERENCE_VIDEO_SECONDS:.0} 秒限制"
                )));
            }
        }
        Ok((data, mime))
    }

    async fn fetch_ref(&self, url: &str) -> Result<(Vec<u8>, String)> {
        let parsed = url::Url::parse(url)
            .map_err(|e| MuseError::generation(format!("参考图 URL 无效: {e}")))?;
        let host = parsed.host_str().unwrap_or("").to_string();

        // 默认只允许公网出口（防 SSRF），且逐跳检查、不许跟随重定向。
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none());
        if !self.cfg.ref_image_private_fetch {
            let addrs = tokio::net::lookup_host((
                host.clone(),
                parsed.port_or_known_default().unwrap_or(443),
            ))
            .await
            .map_err(|_| MuseError::generation("下载远程参考图失败: DNS 解析失败"))?
            .map(|s| s.ip())
            .collect::<Vec<_>>();
            if addrs.is_empty() || addrs.iter().any(|ip| !is_public_ip(*ip)) {
                return Err(MuseError::ref_safety(
                    "参考图 URL 指向内网/本机地址，已拒绝（如需放行请设置 MUSE2API_REF_IMAGE_PRIVATE_FETCH=1）",
                ));
            }
            if let Some(ip) = addrs.first() {
                builder = builder.resolve(&host, std::net::SocketAddr::new(*ip, parsed.port_or_known_default().unwrap_or(443)));
            }
        }
        let client = builder
            .build()
            .map_err(|e| MuseError::generation(format!("HTTP 客户端创建失败: {e}")))?;
        let resp = client
            .get(url)
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
            .send()
            .await
            .map_err(|e| MuseError::generation(format!("下载远程参考图失败: {}", err_name(&e))))?;
        if !resp.status().is_success() {
            return Err(MuseError::generation(format!(
                "下载远程参考图失败: HTTP {}",
                resp.status().as_u16()
            )));
        }
        let declared = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MuseError::generation(format!("下载远程参考图失败: {}", err_name(&e))))?;
        if bytes.len() > MAX_REFERENCE_IMAGE_BYTES + 1 {
            return Err(MuseError::generation(format!(
                "单个参考素材超过 {} MiB 限制",
                MAX_REFERENCE_IMAGE_BYTES / MIB
            )));
        }
        self.check_reference(bytes.to_vec(), &declared, parsed.path())
    }

    async fn set_input_files(&self, conn: &Cdp, paths: &[String]) -> Result<()> {
        let script = format!(
            "(function(){{{}\n var inputs = Array.from(document.querySelectorAll('input[type=\"file\"]'));\
             var roots = __composerRoots();\
             for (var r of roots) {{ var hit = inputs.find(function(x){{ return r.contains(x); }}); if (hit) return hit; }}\
             return null;}})()",
            JS_COMPOSER_ROOTS
        );
        let object_id = conn
            .js_object_id(&script)
            .await?
            .ok_or_else(|| MuseError::generation("找不到上传控件，已停止生成"))?;
        conn.send_timeout(
            "DOM.setFileInputFiles",
            json!({"files": paths, "objectId": object_id}),
            Duration::from_secs(60),
        )
        .await?;
        Ok(())
    }

    async fn clear_attachments(&self, conn: &Cdp) {
        let _ = conn
            .js(
                "(function(){\
                 var btns=Array.from(document.querySelectorAll('button[aria-label]')).filter(function(b){\
                 var al=b.getAttribute('aria-label')||'';\
                 return /remove\\s*attachment|移除附件|删除附件|移除|删除/i.test(al);});\
                 btns.forEach(function(b){b.click();});\
                 Array.from(document.querySelectorAll('input[type=\"file\"]')).forEach(function(inp){inp.value='';});\
                 return btns.length;})()",
            )
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    /// 上传参考素材，返回 (临时目录, 素材 sha256 集合)。
    async fn attach_images(
        &self,
        conn: &Cdp,
        refs: &[String],
    ) -> Result<Option<(PathBuf, HashSet<String>)>> {
        if refs.len() > MAX_REFERENCE_IMAGES {
            return Err(MuseError::generation(format!(
                "参考素材最多 {MAX_REFERENCE_IMAGES} 个"
            )));
        }
        let mut files: Vec<(usize, Vec<u8>, String)> = Vec::new();
        let mut total = 0usize;
        for (i, value) in refs.iter().enumerate() {
            if value.is_empty() {
                continue;
            }
            let (data, mime) = self.normalize_ref(value).await?;
            total += data.len();
            if total > MAX_REFERENCE_TOTAL_BYTES {
                return Err(MuseError::generation(format!(
                    "参考素材总大小超过 {} MiB 限制",
                    MAX_REFERENCE_TOTAL_BYTES / MIB
                )));
            }
            files.push((i + 1, data, mime));
        }
        if files.is_empty() {
            return Ok(None);
        }

        self.clear_attachments(conn).await;
        let _ = std::fs::create_dir_all(self.cfg.profile_dir());
        let upload_dir = self.cfg.profile_dir().join(format!(
            "muse2api-refs-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        std::fs::create_dir_all(&upload_dir)
            .map_err(|e| MuseError::generation(format!("临时目录创建失败: {e}")))?;

        let mut hashes = HashSet::new();
        for (index, data, mime) in &files {
            let ext = reference_mime_ext(mime).unwrap_or(".bin");
            let path = upload_dir.join(format!("reference_{index}{ext}"));
            std::fs::write(&path, data)
                .map_err(|e| MuseError::generation(format!("写入临时素材失败: {e}")))?;
            hashes.insert(hex_sha256(data));
            if let Err(e) = self
                .set_input_files(conn, &[path.to_string_lossy().to_string()])
                .await
            {
                let _ = std::fs::remove_dir_all(&upload_dir);
                return Err(e);
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
        }

        // 有「移除附件」按钮只说明附件进了输入框，不代表上游处理成功。
        let count_js = format!(
            "(function(){{{}\n var rx = /remove\\s*attachment|移除附件|删除附件/i;\
             var bubble = '[class*=chat-user-bubble], [class*=\"group/msg\"], [class*=hatch-chat-groupable-bubble]';\
             var roots = __composerRoots();\
             for (var r of roots) {{ var n = Array.from(r.querySelectorAll('button[aria-label]')).filter(function(b){{\
             return rx.test(b.getAttribute('aria-label') || '') && !b.closest(bubble);}}).length; if (n) return n; }}\
             return 0;}})()",
            JS_COMPOSER_ROOTS
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut attached = 0i64;
        while Instant::now() < deadline {
            attached = conn
                .js(&count_js)
                .await
                .ok()
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if attached >= files.len() as i64 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        if attached < files.len() as i64 {
            let _ = std::fs::remove_dir_all(&upload_dir);
            return Err(MuseError::generation(format!(
                "参考素材上传未确认（{attached}/{}），已停止生成",
                files.len()
            )));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(Some((upload_dir, hashes)))
    }

    // ------------------------------------------------------------ 等待生成

    async fn wait_attachment(
        &self,
        conn: &Cdp,
        baseline_src: &str,
        timeout: u64,
        expect: &str,
        on_progress: Option<&(dyn Fn(u32) + Send + Sync)>,
        base_agent_cnt: i64,
        base_att_cnt: usize,
        stop: &Arc<AtomicBool>,
        baseline_sources: &HashSet<String>,
    ) -> Result<Option<Att>> {
        let mut baseline = baseline_sources.clone();
        baseline.insert(baseline_src.to_string());
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let start = Instant::now();
        let mut stable_src = String::new();
        let mut stable_n = 0;
        let mut last_txt = String::new();
        let mut txt_stable = 0;
        let mut refusal_last = String::new();
        let mut refusal_stable = 0;
        let mut seen_stop = false;
        let mut previous_state: Option<(i64, String, usize, bool, String)> = None;
        let mut last_activity = start;
        let mut progress_sent = 0u32;
        let mut resent = false;

        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return Err(MuseError::cancelled("客户端已断开连接，终止生成任务"));
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
            self.scroll_bottom(conn).await;
            let atts = self.attachments(conn).await;

            let matching: Vec<&Att> = atts
                .iter()
                .filter(|a| {
                    let tid = a.tid.to_lowercase();
                    if expect == "video" {
                        a.has_video
                            || !a.v_src.is_empty()
                            || ends_video(&a.src)
                    } else {
                        tid.contains("image")
                            || (!a.has_video && !ends_video(&a.src))
                    }
                })
                .collect();
            if let Some(att) = matching.last() {
                let check_src = if expect == "video" {
                    if !att.v_src.is_empty() {
                        att.v_src.clone()
                    } else if ends_video(&att.src) {
                        att.src.clone()
                    } else {
                        String::new()
                    }
                } else {
                    att.src.clone()
                };
                if !check_src.is_empty() && !baseline.contains(&check_src) {
                    if att.w > 0.0 && att.h > 0.0 {
                        return Ok(Some((*att).clone()));
                    }
                    if check_src == stable_src {
                        stable_n += 1;
                    } else {
                        stable_src = check_src;
                        stable_n = 0;
                    }
                    if stable_n >= 1 {
                        return Ok(Some((*att).clone()));
                    }
                }
            }

            let elapsed = start.elapsed().as_secs_f64();
            let st = conn
                .js(JS_WAIT_STATUS)
                .await
                .ok()
                .and_then(|v| {
                    v.as_str()
                        .and_then(|s| serde_json::from_str::<WaitStatus>(s).ok())
                })
                .unwrap_or_default();
            let has_stop = st.stop;
            seen_stop |= has_stop;
            let state = (
                st.cnt,
                st.txt.clone(),
                atts.len(),
                has_stop,
                st.path.clone(),
            );
            if previous_state.as_ref() != Some(&state) {
                last_activity = Instant::now();
                previous_state = Some(state);
            }

            if let Some(cb) = on_progress {
                let mut milestone = if seen_stop { 25 } else { 20 };
                if st.cnt > base_agent_cnt {
                    milestone = 40;
                }
                if milestone > progress_sent {
                    cb(milestone);
                    progress_sent = milestone;
                }
            }

            // 25 秒还没任何回复、输入框里还留着附件/文字 = 这条消息没发出去，补点一次。
            if elapsed > 25.0 && st.cnt == base_agent_cnt {
                let unsent = self.composer_unsent(conn).await;
                if !unsent.is_empty() && !resent {
                    resent = true;
                    tracing::warn!("提示词发出 {elapsed:.0} 秒后仍在输入框（{unsent}），补点一次发送");
                    self.click_send(conn).await;
                } else if !unsent.is_empty() && elapsed > 60.0 {
                    return Err(MuseError::generation(format!(
                        "提示词没有发出去（{unsent} 仍在输入框里），终止等待并换号重试"
                    )));
                }
            }

            let re_busy_words = regex::Regex::new(
                r"(?i)额度不足|积分不足|out of credits|达到上限|token limit",
            )
            .unwrap();
            if re_busy_words.is_match(&st.tail) {
                return Err(MuseError::generation("账号额度不足"));
            }
            if elapsed > 30.0
                && st.cnt == base_agent_cnt
                && regex::Regex::new(r"(?i)Still sending|Delivery not confirmed|正在发送|未确认送达")
                    .unwrap()
                    .is_match(&st.tail)
            {
                return Err(MuseError::generation(
                    "提示词未成功送达后端（Still sending / Delivery not confirmed），终止等待并重试",
                ));
            }

            let refusal_source = if st.cnt > base_agent_cnt {
                st.txt.clone()
            } else if seen_stop && !has_stop && elapsed > 20.0 {
                st.tail.clone()
            } else {
                String::new()
            };
            let refusal = refusal_text(&refusal_source, expect);
            if !refusal.is_empty() && !has_stop && atts.len() <= base_att_cnt {
                if refusal == refusal_last {
                    refusal_stable += 1;
                } else {
                    refusal_last = refusal;
                    refusal_stable = 0;
                }
                if refusal_stable >= 4 && elapsed > 8.0 {
                    return Err(MuseError::refusal(format!(
                        "模型未生成媒体，仅返回文本: {refusal_last}"
                    )));
                }
            } else {
                refusal_last.clear();
                refusal_stable = 0;
            }

            if st.cnt > base_agent_cnt && !st.txt.is_empty() && !has_stop && atts.len() <= base_att_cnt
            {
                if !media_status_pending(&st.txt) {
                    if st.txt == last_txt {
                        txt_stable += 1;
                    } else {
                        last_txt = st.txt.clone();
                        txt_stable = 0;
                    }
                    if txt_stable >= 15 && elapsed > 8.0 {
                        let clean = clean_model_text(&st.txt, 240);
                        if media_service_busy(&st.txt) {
                            return Err(MuseError::busy(format!(
                                "Muse 媒体服务暂时不可用（上游过载/503），本次未生成媒体: {clean}"
                            )));
                        }
                        return Err(MuseError::refusal(format!(
                            "模型未生成媒体，仅返回文本: {clean}"
                        )));
                    }
                } else {
                    txt_stable = 0;
                }
            } else {
                txt_stable = 0;
            }

            // 视频：Stop 按钮已消失、页面停在 /thread/new 且长时间无任何变化 = 上游没建线程。
            if expect == "video"
                && seen_stop
                && !has_stop
                && st.path.trim_end_matches('/').ends_with("/thread/new")
                && st.cnt <= base_agent_cnt
                && atts.len() <= base_att_cnt
                && elapsed >= 180.0
                && last_activity.elapsed().as_secs_f64() >= 90.0
            {
                return Err(MuseError::generation(
                    "Muse 未建立视频任务线程，页面在提交结束后持续无响应（已提前停止等待）",
                ));
            }
        }
        Ok(None)
    }

    // ------------------------------------------------------------ 主流程

    pub async fn generate(
        &self,
        session: &Session,
        prompt: &str,
        expect: &str,
        timeout: u64,
        refs: &[String],
        on_progress: Option<&(dyn Fn(u32) + Send + Sync)>,
        stop: Arc<AtomicBool>,
    ) -> Result<GenOutput> {
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let conn = &session.conn;
        self.reset_thread(conn, false).await;
        self.scroll_bottom(conn).await;

        let upload = if refs.is_empty() {
            self.clear_attachments(conn).await;
            None
        } else {
            self.attach_images(conn, refs).await?
        };
        let upload_hashes = upload
            .as_ref()
            .map(|(_, h)| h.clone())
            .unwrap_or_default();
        let result = self
            .generate_attached(
                conn,
                prompt,
                expect,
                deadline,
                on_progress,
                &stop,
                &upload_hashes,
                session.proxy.as_ref(),
                &session.download_dir,
            )
            .await;
        if let Some((dir, _)) = upload {
            let _ = std::fs::remove_dir_all(dir);
        }
        result
    }

    async fn generate_attached(
        &self,
        conn: &Cdp,
        prompt: &str,
        expect: &str,
        deadline: Instant,
        on_progress: Option<&(dyn Fn(u32) + Send + Sync)>,
        stop: &Arc<AtomicBool>,
        upload_hashes: &HashSet<String>,
        proxy: Option<&ProxyCfg>,
        dl_dir: &Path,
    ) -> Result<GenOutput> {
        let atts_before = self.attachments(conn).await;
        let mut baseline_sources: HashSet<String> = atts_before
            .iter()
            .flat_map(|a| {
                [a.src.clone(), a.v_src.clone(), a.i_src.clone()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
            })
            .collect();
        let baseline_src = atts_before.last().map(|a| a.src.clone()).unwrap_or_default();
        let base_agent_cnt = self.agent_count(conn).await;
        if Instant::now() >= deadline {
            return Err(MuseError::generation("任务准备超时，已停止发送"));
        }
        let clicked = self.send_prompt(conn, prompt).await?;
        if clicked != "clicked" && clicked != "enter-sent" {
            return Err(MuseError::generation("提示词发送未确认，已停止生成"));
        }
        let _ = std::fs::create_dir_all(self.cfg.media_dir());

        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return Err(MuseError::cancelled("任务已取消"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
            let att = self
                .wait_attachment(
                    conn,
                    &baseline_src,
                    remaining,
                    expect,
                    on_progress,
                    base_agent_cnt,
                    atts_before.len(),
                    stop,
                    &baseline_sources,
                )
                .await?;
            let Some(att) = att else {
                return Err(MuseError::generation("等待生成超时，未出现新的生成结果"));
            };

            let mut selected_src = if expect == "video" && !att.v_src.is_empty() {
                att.v_src.clone()
            } else {
                att.src.clone()
            };
            let mut out_w = att.w;
            let mut out_h = att.h;
            let mut data: Option<(Vec<u8>, String, String)> = None;
            // 查看器里拿到的原图地址：即使页面内取字节失败，也留着让下载兜底优先用它，
            // 否则会静默降级成 498px 缩略图，而调用方要的是 1024。
            let mut full_src: Option<String> = None;

            if expect == "image" {
                if let Some((src, w, h)) = self.full_image_src(conn, &att).await {
                    match self.extract_bytes(conn, &src, expect).await {
                        Ok(v) => {
                            data = Some(v);
                            out_w = w;
                            out_h = h;
                        }
                        Err(_) => {
                            tracing::warn!("原图取字节失败，改由下载兜底取原图");
                            full_src = Some(src);
                        }
                    }
                    self.close_viewer(conn).await;
                }
            }
            if data.is_none() {
                if selected_src.is_empty() {
                    selected_src = att.src.clone();
                }
                data = self.extract_bytes(conn, &selected_src, expect).await.ok();
            }

            if let Some((bytes, _, _)) = &data {
                if upload_hashes.contains(&hex_sha256(bytes)) {
                    tracing::warn!(
                        "命中的附件是本次上传的参考素材，忽略并继续等待: {}",
                        truncate_chars(&selected_src, 80)
                    );
                    baseline_sources.extend(
                        [att.src.clone(), att.v_src.clone(), att.i_src.clone()]
                            .into_iter()
                            .filter(|s| !s.is_empty()),
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            }

            if let Some((bytes, mime, url)) = data {
                let ext = resolve_ext(&mime, &url, expect, &bytes);
                // MIME 为空或是 application/octet-stream 时，用文件头补一个真实的。
                let mime = if mime.is_empty() || is_generic_mime(&mime) {
                    sniff_mime(&bytes).map(str::to_string).unwrap_or(mime)
                } else {
                    mime
                };
                let filename = format!("{}{}", uuid::Uuid::new_v4().simple(), ext);
                let dst = self.cfg.media_dir().join(&filename);
                std::fs::write(&dst, &bytes)
                    .map_err(|e| MuseError::generation(format!("写入媒体文件失败: {e}")))?;
                let kind = if matches!(ext, ".mp4" | ".webm" | ".mov") {
                    "video"
                } else {
                    "image"
                };
                if expect == "video" && kind != "video" {
                    return Err(MuseError::generation(format!(
                        "期望生成视频，但提取成品类型为图片 ({ext})，拒绝以图片冒充视频交付"
                    )));
                }
                return Ok(GenOutput {
                    path: dst,
                    filename,
                    size: bytes.len() as u64,
                    ext: ext.to_string(),
                    mime,
                    kind: kind.to_string(),
                    via: "blob".into(),
                    attachment: att.tid.clone(),
                    width: out_w,
                    height: out_h,
                }
                .report());
            }

            // 先试原图，再退化到缩略图；两者同源时只试一次。
            let mut tried: Vec<String> = Vec::new();
            let mut hit: Option<(PathBuf, &'static str)> = None;
            for cand in [full_src.as_deref(), Some(selected_src.as_str())] {
                let Some(cand) = cand else { continue };
                if cand.is_empty() || tried.iter().any(|t| t == cand) {
                    continue;
                }
                tried.push(cand.to_string());
                if let Some(found) = self.download_fallback(conn, cand, 90, proxy, dl_dir).await {
                    hit = Some(found);
                    break;
                }
            }
            let Some((path, how)) = hit else {
                return Err(MuseError::generation("已生成但未能取回文件"));
            };
            let bytes = std::fs::read(&path).unwrap_or_default();
            let real_dims = image_dimensions(&bytes);
            if upload_hashes.contains(&hex_sha256(&bytes)) {
                let _ = std::fs::remove_file(&path);
                tracing::warn!("下载到的文件是本次上传的参考素材，忽略并继续等待");
                baseline_sources.extend(
                    [att.src.clone(), att.v_src.clone(), att.i_src.clone()]
                        .into_iter()
                        .filter(|s| !s.is_empty()),
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            // 临时文件的扩展名是按 MIME/URL 猜的：视频取不到 MIME 时会退化成 .png，
            // 之后就会被「以图片冒充视频」的检查误拒。这里按文件头 + expect 重新判定。
            let hint = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_lowercase()))
                .unwrap_or_default();
            let ext = resolve_ext(&hint, "", expect, &bytes);
            let filename = format!("{}{}", uuid::Uuid::new_v4().simple(), ext);
            let dst = self.cfg.media_dir().join(&filename);
            std::fs::rename(&path, &dst)
                .or_else(|_| std::fs::copy(&path, &dst).map(|_| ()))
                .map_err(|e| MuseError::generation(format!("移动下载文件失败: {e}")))?;
            let kind = if matches!(ext, ".mp4" | ".webm" | ".mov") {
                "video"
            } else {
                "image"
            };
            if expect == "video" && kind != "video" {
                return Err(MuseError::generation(format!(
                    "期望生成视频，但下载成品类型为图片 ({ext})，拒绝以图片冒充视频交付"
                )));
            }
            return Ok(GenOutput {
                path: dst.clone(),
                filename,
                size: std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0),
                ext: ext.to_string(),
                mime: String::new(),
                kind: kind.to_string(),
                via: how.to_string(),
                attachment: att.tid.clone(),
                width: real_dims.map(|d| d.0).unwrap_or(att.w),
                height: real_dims.map(|d| d.1).unwrap_or(att.h),
            }
            .report());
        }
        Err(MuseError::generation(
            "页面只返回了本次上传的参考素材，未出现新的生成结果",
        ))
    }

    // ------------------------------------------------------------ 额度

    async fn quota_click(&self, conn: &Cdp, script: &str, error: &str, timeout: u64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            if let Ok(v) = conn.js(script).await {
                if let Some(s) = v.as_str() {
                    if let Ok(pt) = serde_json::from_str::<Value>(s) {
                        let x = pt.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                        let y = pt.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                        self.click_point(conn, x, y).await;
                        return Ok(());
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(MuseError::generation(error));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn click_point(&self, conn: &Cdp, x: f64, y: f64) {
        for t in ["mousePressed", "mouseReleased"] {
            let _ = conn
                .send(
                    "Input.dispatchMouseEvent",
                    json!({"type": t, "x": x, "y": y, "button": "left", "clickCount": 1}),
                )
                .await;
        }
    }

    async fn dismiss_quota_ui(&self, conn: &Cdp) {
        for _ in 0..2 {
            for t in ["keyDown", "keyUp"] {
                let _ = conn
                    .send(
                        "Input.dispatchKeyEvent",
                        json!({"type": t, "key": "Escape", "code": "Escape",
                               "windowsVirtualKeyCode": 27, "nativeVirtualKeyCode": 27}),
                    )
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn quota(&self, session: &Session) -> Result<Value> {
        let conn = &session.conn;
        self.quota_click(conn, JS_QUOTA_SETTINGS, "找不到设置入口（Settings／設定／设置）", 8)
            .await?;
        self.quota_click(conn, JS_QUOTA_MENU, "设置菜单未出现可识别的设置项", 8)
            .await?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let txt = conn
                .js(JS_QUOTA_DIALOG)
                .await
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let parsed = parse_quota(&txt);
            if parsed.get("found").and_then(Value::as_bool) == Some(true) {
                return Ok(parsed);
            }
            if Instant::now() >= deadline {
                self.dismiss_quota_ui(conn).await;
                return Err(MuseError::generation(
                    "额度面板未读到有效用量；旧缓存未覆盖",
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

// ---------------------------------------------------------------- 纯函数工具

fn ends_video(src: &str) -> bool {
    let s = src.to_lowercase();
    s.ends_with(".mp4") || s.ends_with(".webm") || s.ends_with(".mov")
}

pub fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 定成品扩展名：MIME/URL 都没有信息时（附件是 `blob:` 且 `blob.type` 为空），
/// `pick_ext` 只能按 expect 猜默认值，会把 WebM 存成 `.mp4`。真实文件头更可信，优先用。
pub fn resolve_ext(mime: &str, url: &str, expect: &str, bytes: &[u8]) -> &'static str {
    let by_meta = pick_ext(mime, url, expect);
    match sniff_mime(bytes) {
        Some(s) => pick_ext(s, "", expect),
        None => by_meta,
    }
}

pub fn pick_ext(mime: &str, url: &str, expect: &str) -> &'static str {
    let m = mime.to_lowercase();
    for (key, ext) in [
        ("mp4", ".mp4"),
        ("webm", ".webm"),
        ("png", ".png"),
        ("jpeg", ".jpg"),
        ("jpg", ".jpg"),
        ("webp", ".webp"),
        ("gif", ".gif"),
    ] {
        if m.contains(key) {
            return ext;
        }
    }
    let u = url.to_lowercase();
    for e in [".mp4", ".webm", ".png", ".jpg", ".webp"] {
        if u.contains(e) {
            return e;
        }
    }
    if expect == "video" {
        ".mp4"
    } else {
        ".png"
    }
}

pub fn clean_model_text(text: &str, limit: usize) -> String {
    let squashed = regex::Regex::new(r"\s+")
        .unwrap()
        .replace_all(text, " ")
        .trim()
        .to_string();
    truncate_chars(&squashed, limit)
}

/// 「已生成/生成了」这类成功口吻先于附件出现，不能当成失败依据。
pub fn media_status_pending(text: &str) -> bool {
    let fail = regex::Regex::new(
        r"(?i)(?:未|没(?:有)?|无法|不能|未能)[^。！？!?\n]{0,16}(?:生成|制作|提供|完成)|(?:生成|制作|渲染|处理)[^。！？!?\n]{0,12}(?:失败|未成功)|\b(?:not|never|hasn['’]t|wasn['’]t|isn['’]t)\s+(?:(?:be|been|successfully)\s+){0,3}(?:generated|created|completed|ready)|\b(?:no|without)\s+(?:video|clip|image|picture|animation)\b[^.\n]{0,60}\b(?:generated|created|ready)|\b(?:failed|cannot|can['’]t|could not|couldn['’]t|unable to)\b[^.\n]{0,60}\b(?:generat(?:e|ed|ing)|creat(?:e|ed|ing)|render|provide|video|image)\b|\b(?:video|image|render|upload)\b[^.\n]{0,32}\bfailed\b",
    )
    .unwrap();
    if fail.is_match(text) {
        return false;
    }
    regex::Regex::new(
        r"(?i)\.(?:webp|png|jpe?g|mp4|webm)|imagine_media|deliverable|generated\s+.*image|verified\s+generated|artifact|^(?:已(?:经)?(?:成功)?生成|生成好了|生成完毕|已完成|做好了)(?:[，。！\s]|$)|(?:视频|影片|短片|图片|图像)[^。！？!?\n]{0,40}(?:已(?:经)?(?:成功)?生成|生成(?:成功|好了|完毕|完成)|已(?:经)?完成|做好了)|(?:已(?:经)?(?:成功)?生成|生成好了|生成完毕|已完成|做好了)[^。！？!?\n]{0,32}(?:视频|影片|短片|图片|图像)|\b(?:video|clip|image|picture|animation)\b[^.\n]{0,60}\b(?:generated|created|rendered|completed|ready)\b|\b(?:generated|created|rendered|completed)\b[^.\n]{0,32}\b(?:video|clip|image|picture|animation)\b",
    )
    .unwrap()
    .is_match(text)
}

/// 只在回复把问题归到「Muse 媒体服务临时故障」时返回 true。
pub fn media_service_busy(text: &str) -> bool {
    let clean = clean_model_text(text, 2000);
    if clean.is_empty() {
        return false;
    }
    let exclude = regex::Regex::new(
        r"(?i)国家|地区|country|region|违规|政策|policy|安全|safety|不允许|not allowed|额度|积分|credits?\b|quota|上限|limit reached",
    )
    .unwrap();
    if exclude.is_match(&clean) {
        return false;
    }
    regex::Regex::new(
        r"(?i)(?:\b50[234]\b|过载|超载|繁忙|拥挤|(?:服务|接口|后端|那边)[^。！？!?\n]{0,12}(?:暂时)?(?:不可用|无法使用|出错|返回(?:了)?(?:错误|不可用))|暂时不可用|暂不可用|\boverload(?:ed)?\b|\btemporarily unavailable\b|\bservice unavailable\b|\b(?:service|server|backend)\b[^.\n]{0,40}\b(?:unavailable|down|busy|error)\b)",
    )
    .unwrap()
    .is_match(&clean)
}

pub fn refusal_text(text: &str, expect: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let patterns: Vec<&str> = if expect == "video" {
        vec![
            r"(?i)^(?:没生成成|视频没生成成功|视频未生成成功|视频生成失败)[^\n]{0,240}(?:国家|地区|country|region)[^\n]{0,160}(?:不支持|不可用|无法|not available|unavailable|not supported)",
            r"(?i)^(?:could not|couldn't|cannot|can't|unable to)[^\n]{0,120}video[^\n]{0,160}(?:country|region|not available|unavailable|not supported)",
        ]
    } else {
        vec![
            r"(?i)^(?:图片没生成成功|图片未生成成功|图片生成失败|无法生成图片)",
            r"(?i)^(?:could not|couldn't|cannot|can't|unable to)[^\n]{0,120}image",
        ]
    };
    let compiled: Vec<regex::Regex> = patterns
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect();
    for line in text.lines().rev() {
        let clean = clean_model_text(line, 240);
        if clean.is_empty() {
            continue;
        }
        if compiled.iter().any(|re| re.is_match(&clean)) {
            return clean;
        }
    }
    String::new()
}

/// 解析 Settings → Usage 面板文本（英 / 繁 / 简）。
pub fn parse_quota(txt: &str) -> Value {
    let lines: Vec<String> = txt
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines
        .iter()
        .position(|l| matches!(l.to_lowercase().as_str(), "usage" | "用量" | "使用量"))
        .map(|i| i + 1)
        .unwrap_or(0);
    let lines: Vec<String> = lines[start..].to_vec();
    let end = lines
        .iter()
        .position(|l| matches!(l.to_lowercase().as_str(), "language" | "语言" | "語言"))
        .unwrap_or(lines.len());
    let lines = &lines[..end];

    let mut out = serde_json::Map::new();
    out.insert(
        "raw".into(),
        Value::String(lines.iter().take(40).cloned().collect::<Vec<_>>().join("\n")),
    );
    let plan_re = regex::Regex::new(r"(?i)^.{1,60}?(?:\s+plan|計劃|计划|方案)$").unwrap();
    // 中文面板只写「免费版」这类词，没有 "plan" 后缀，单独认一次。
    let plan_word = regex::Regex::new(
        r"^(?:免費版|免费版|專業版|专业版|標準版|标准版|企業版|企业版|基礎版|基础版)$",
    )
    .unwrap();
    for ln in lines {
        if plan_re.is_match(ln) || plan_word.is_match(ln) {
            out.insert("plan".into(), Value::String(ln.clone()));
            break;
        }
    }
    let text = lines.join("\n");
    // 面板文案在不同语言/版本下差异很大，四种写法都要认：
    //   Weekly limit resets on Monday, December 5
    //   Weekly limit reset time: December 5
    //   周限额重置时间：12月5日          （实测 Meta 面板简体中文写法）
    //   每週上限將於 12月5日 重設        （繁体旧写法）
    let reset_re = regex::Regex::new(r"(?i)Weekly limit resets?\s+(?:on|at)\s+([^\n]+)").unwrap();
    let reset_re2 =
        regex::Regex::new(r"(?i)Weekly limit reset(?:\s+time)?\s*[：:]\s*([^\n]+)").unwrap();
    let reset_cn = regex::Regex::new(
        r"(?:上限|限額|限额|額度|额度)\s*重(?:設|设|置)(?:時間|时间)?\s*[：:]\s*([^\n]+)",
    )
    .unwrap();
    let reset_cn_old = regex::Regex::new(
        r"(?:每(?:週|周|星期)|週|周)(?:上限|限額|限额|額度|额度)(?:會|会|將|将)?(?:於|于|在)\s*([^\n]+?)\s*(?:重設|重置)",
    )
    .unwrap();
    let reset = reset_re
        .captures(&text)
        .or_else(|| reset_re2.captures(&text))
        .or_else(|| reset_cn.captures(&text))
        .or_else(|| reset_cn_old.captures(&text));
    if let Some(c) = reset {
        if let Some(v) = c.get(1) {
            out.insert("weekly_reset".into(), Value::String(v.as_str().trim().into()));
        }
    }

    let extra_re = regex::Regex::new(
        r"(?i)^(?:(?:Additional|Extra)\s+tokens|(?:額外|额外)(?:的)?(?:符元|符記|代幣|代币|令牌|憑證|凭证|tokens))",
    )
    .unwrap();
    let extra_at = lines
        .iter()
        .position(|l| extra_re.is_match(l))
        .unwrap_or(lines.len());

    let pct = |line: &str| -> Option<f64> {
        let a = regex::Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*%\s*(?:used\b|已(?:使)?用)").unwrap();
        let b = regex::Regex::new(r"已(?:使)?用\s*(\d+(?:\.\d+)?)\s*%").unwrap();
        let m = a.captures(line).or_else(|| b.captures(line))?;
        let v: f64 = m.get(1)?.as_str().parse().ok()?;
        if !(0.0..=100.0).contains(&v) {
            return None;
        }
        Some(v)
    };

    for ln in &lines[..extra_at.min(lines.len())] {
        if let Some(v) = pct(ln) {
            out.insert("weekly_used_pct".into(), json!(v));
            break;
        }
    }
    for ln in &lines[extra_at.min(lines.len())..] {
        if let Some(v) = pct(ln) {
            out.insert("extra_used_pct".into(), json!(v));
            if let Some(c) = regex::Regex::new(r"\(([^)]+)\)").unwrap().captures(ln) {
                if let Some(v) = c.get(1) {
                    out.insert("extra_left".into(), Value::String(v.as_str().trim().into()));
                }
            }
            break;
        }
    }
    if regex::Regex::new(r"(?i)Never expires|永不過期|永不过期")
        .unwrap()
        .is_match(&text)
    {
        out.insert("extra_expires".into(), Value::String("never".into()));
    }
    let found = out.contains_key("weekly_used_pct");
    out.insert("found".into(), Value::Bool(found));
    Value::Object(out)
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn err_name(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "Timeout".into()
    } else if e.is_connect() {
        "ConnectError".into()
    } else if e.is_request() {
        "RequestException".into()
    } else {
        "NetworkError".into()
    }
}

fn parse_set_cookie(
    raw: &str,
    cookies: &mut BTreeMap<String, String>,
    expires: &mut BTreeMap<String, i64>,
    mut rotated: Option<&mut bool>,
) {
    let mut parts = raw.split(';');
    let Some(pair) = parts.next() else { return };
    let Some((name, value)) = pair.split_once('=') else {
        return;
    };
    let name = name.trim();
    let value = value.trim();
    if name.is_empty() {
        return;
    }
    if !value.is_empty() {
        if cookies.get(name).map(|v| v != value).unwrap_or(true) {
            if let Some(r) = rotated.as_deref_mut() {
                *r = true;
            }
        }
        cookies.insert(name.to_string(), value.to_string());
    }
    for attr in parts {
        if let Some((k, v)) = attr.split_once('=') {
            if k.trim().eq_ignore_ascii_case("expires") {
                if let Some(ts) = httpdate_to_unix(v.trim()) {
                    expires.insert(name.to_string(), ts);
                }
            } else if k.trim().eq_ignore_ascii_case("max-age") {
                if let Ok(secs) = v.trim().parse::<i64>() {
                    expires.insert(name.to_string(), now_ts() + secs);
                }
            }
        }
    }
}

/// 解析 `Wed, 21 Oct 2015 07:28:00 GMT`。只用于 Cookie 过期时间，够了。
fn httpdate_to_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    let time_part = s.split_whitespace().nth(4)?;
    let mut it = time_part.split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let sec: i64 = it.next()?.parse().ok()?;
    let mut d = s.split_whitespace();
    let _wday = d.next()?;
    let day: i64 = d.next()?.parse().ok()?;
    let mon = d.next()?;
    let year: i64 = d.next()?.parse().ok()?;
    let month = match mon {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    Some(days_from_civil(year, month, day) * 86400 + h * 3600 + m * 60 + sec)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
                || (v4.octets()[0] == 169 && v4.octets()[1] == 254))
        }
        std::net::IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().map(|v4| !is_public_ip(std::net::IpAddr::V4(v4))).unwrap_or(false))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webp_vp8x_dimensions() {
        let mut b = vec![0u8; 40];
        b[0..4].copy_from_slice(b"RIFF");
        b[8..12].copy_from_slice(b"WEBP");
        b[12..16].copy_from_slice(b"VP8X");
        // VP8X 存的是 宽-1 / 高-1（各 3 字节小端）
        let w = (1920u32 - 1).to_le_bytes();
        let h = (1280u32 - 1).to_le_bytes();
        b[24..27].copy_from_slice(&w[..3]);
        b[27..30].copy_from_slice(&h[..3]);
        assert_eq!(image_dimensions(&b), Some((1920.0, 1280.0)));
    }

    #[test]
    fn webp_vp8_lossy_dimensions() {
        let mut b = vec![0u8; 40];
        b[0..4].copy_from_slice(b"RIFF");
        b[8..12].copy_from_slice(b"WEBP");
        b[12..16].copy_from_slice(b"VP8 ");
        b[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        b[26..28].copy_from_slice(&498u16.to_le_bytes());
        b[28..30].copy_from_slice(&332u16.to_le_bytes());
        assert_eq!(image_dimensions(&b), Some((498.0, 332.0)));
    }

    #[test]
    fn png_dimensions() {
        let mut b = vec![0u8; 33];
        b[0..4].copy_from_slice(&[0x89, b'P', b'N', b'G']);
        b[16..20].copy_from_slice(&640u32.to_be_bytes());
        b[20..24].copy_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_dimensions(&b), Some((640.0, 480.0)));
    }

    #[test]
    fn unknown_blob_is_none() {
        assert_eq!(image_dimensions(b"not an image"), None);
        assert_eq!(image_dimensions(&[]), None);
    }

    #[test]
    fn quota_reads_simplified_chinese_reset_line() {
        // 实测 Meta 面板原文（简体中文）：重置时间与用量分两行。
        let txt = "通用\nMeta 账户\n密码、安全、个人详情\n使用情况\n免费版\n\
                   周限额重置时间：12月5日\n已使用 82%\n升级\n兑现邀请码";
        let q = parse_quota(txt);
        assert_eq!(q["found"], json!(true));
        assert_eq!(q["weekly_used_pct"], json!(82.0));
        assert_eq!(q["weekly_reset"], json!("12月5日"));
        assert_eq!(q["plan"], json!("免费版"));
    }

    #[test]
    fn quota_reads_english_reset_lines() {
        for (txt, reset) in [
            (
                "Usage\nFree plan\nWeekly limit resets on Monday, December 5\n82% used",
                "Monday, December 5",
            ),
            (
                "Usage\nFree plan\nWeekly limit reset time: December 5\n82% used",
                "December 5",
            ),
        ] {
            let q = parse_quota(txt);
            assert_eq!(q["weekly_used_pct"], json!(82.0), "{txt}");
            assert_eq!(q["weekly_reset"], json!(reset), "{txt}");
        }
    }

    #[test]
    fn quota_reads_traditional_reset_line() {
        let q = parse_quota("用量\n免費版\n每週上限將於 12月5日 重設\n已使用 82%");
        assert_eq!(q["weekly_reset"], json!("12月5日"));
        assert_eq!(q["weekly_used_pct"], json!(82.0));
    }

    // ------------------------------------------------ 参考视频时长解析

    /// MP4 盒子：4 字节长度 + 4 字节类型 + 负载。
    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// 拼一个 moov/mvhd，版本 0 是 32 位时间字段，版本 1 是 64 位。
    fn mp4_with_mvhd(version: u8, timescale: u32, duration: u64) -> Vec<u8> {
        let mut mvhd = vec![version, 0, 0, 0];
        if version == 1 {
            mvhd.extend_from_slice(&0u64.to_be_bytes()); // creation
            mvhd.extend_from_slice(&0u64.to_be_bytes()); // modification
            mvhd.extend_from_slice(&timescale.to_be_bytes());
            mvhd.extend_from_slice(&duration.to_be_bytes());
        } else {
            mvhd.extend_from_slice(&0u32.to_be_bytes());
            mvhd.extend_from_slice(&0u32.to_be_bytes());
            mvhd.extend_from_slice(&timescale.to_be_bytes());
            mvhd.extend_from_slice(&(duration as u32).to_be_bytes());
        }
        mvhd.extend_from_slice(&[0u8; 80]); // 后续固定字段，解析器不读
        let mut file = mp4_box(b"ftyp", b"isomisom");
        file.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"mvhd", &mvhd)));
        file
    }

    /// EBML 元素：可变长标签 + 1 字节长度（<127）+ 负载。
    fn ebml(tag: &[u8], payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 127, "测试数据只支持单字节长度");
        let mut out = tag.to_vec();
        out.push(0x80 | payload.len() as u8);
        out.extend_from_slice(payload);
        out
    }

    fn webm_with_duration(timescale: u32, duration: f64) -> Vec<u8> {
        let header = ebml(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x86, 0x81, 0x01]);
        let scale_ns = timescale.to_be_bytes();
        let scale_bytes = &scale_ns[scale_ns.iter().position(|b| *b != 0).unwrap_or(3)..];
        let mut info_payload = ebml(&[0x2A, 0xD7, 0xB1], scale_bytes);
        info_payload.extend_from_slice(&ebml(&[0x44, 0x89], &duration.to_be_bytes()));
        let segment = ebml(&[0x18, 0x53, 0x80, 0x67], &ebml(&[0x15, 0x49, 0xA9, 0x66], &info_payload));
        let mut file = header;
        file.extend_from_slice(&segment);
        file
    }

    #[test]
    fn mp4_duration_reads_version0_mvhd() {
        // timescale 1000 × 6000 → 6 秒
        assert_eq!(mp4_duration(&mp4_with_mvhd(0, 1000, 6000)), Some(6.0));
        assert_eq!(mp4_duration(&mp4_with_mvhd(0, 90, 450)), Some(5.0));
    }

    #[test]
    fn mp4_duration_reads_version1_mvhd() {
        assert_eq!(mp4_duration(&mp4_with_mvhd(1, 1000, 12_000)), Some(12.0));
    }

    #[test]
    fn mp4_duration_rejects_truncated_and_garbage() {
        let full = mp4_with_mvhd(0, 1000, 6000);
        // 只给 ftyp，没有 moov
        assert_eq!(mp4_duration(&full[..16]), None);
        assert_eq!(mp4_duration(b"not an mp4"), None);
        assert_eq!(mp4_duration(&[]), None);
    }

    #[test]
    fn webm_duration_reads_info_and_timescale() {
        // Duration 以 TimecodeScale 为单位：1_000_000 ns/单位 × 6000 单位 = 6 秒
        let d = webm_duration(&webm_with_duration(1_000_000, 6000.0));
        assert!((d.unwrap() - 6.0).abs() < 1e-9, "got {d:?}");
        // TimecodeScale 缺省时按 1ms 处理
        let d = webm_duration(&webm_with_duration(1_000_000, 2500.0));
        assert!((d.unwrap() - 2.5).abs() < 1e-9, "got {d:?}");
    }

    #[test]
    fn webm_duration_rejects_garbage() {
        assert_eq!(webm_duration(b"not a webm"), None);
        assert_eq!(webm_duration(&[]), None);
    }

    // ------------------------------------------------ 成品扩展名判定

    fn ebml_head() -> Vec<u8> {
        let mut v = vec![0x1A, 0x45, 0xDF, 0xA3];
        v.extend_from_slice(&[0x80 | 4, 0x42, 0x86, 0x81, 0x01]);
        v
    }

    #[test]
    fn resolve_ext_uses_real_header_over_default() {
        let webm = ebml_head();
        let mp4 = mp4_with_mvhd(0, 1000, 6000);
        // blob.type 为空、URL 是 blob: 且没有扩展名 —— 这是 muse.ai 附件的真实现状
        let blob = "blob:https://muse.ai/6f1c2f0a-0000-4000-8000-000000000000";
        // 不看文件头时视频只能退化成默认 .mp4，WebM 就会被写错扩展名
        assert_eq!(resolve_ext("", blob, "video", &webm), ".webm");
        assert_eq!(resolve_ext("", blob, "video", &mp4), ".mp4");
        // 下载兜底的临时名可能猜成 .png，也必须按文件头纠正
        assert_eq!(resolve_ext(".png", "", "video", &webm), ".webm");
        // 图片仍然正常
        assert_eq!(resolve_ext("image/png", "", "image", b"\x89PNG\r\n\x1a\n"), ".png");
    }

    #[test]
    fn resolve_ext_falls_back_when_header_unknown() {
        // 认不出文件头时保留原有推断，不能凭空造扩展名
        assert_eq!(resolve_ext("", "", "video", b"garbage"), ".mp4");
        assert_eq!(resolve_ext(".webm", "", "video", b"garbage"), ".webm");
        assert_eq!(resolve_ext("", "", "image", b"garbage"), ".png");
    }
}
