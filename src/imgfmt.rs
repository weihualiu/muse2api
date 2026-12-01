//! 输出格式转码：把 muse 产出的图片转成 OpenAI `output_format` 要求的形式。
//!
//! muse 网页给的成品主要是 WebP/Png，而 OpenAI 的 `output_format` 允许
//! `png` / `jpeg` / `webp`。不转码就会出现「客户端按 .png 存盘、内容其实是 webp」
//! 这种隐性错配，所以这里按请求格式重新编码。
//!
//! 约束：`image` crate 的 WebP 编码器只做**无损**（`new_lossless`），因此
//! `output_compression` 只对 jpeg 生效；webp 目标在源已是 webp 时直接透传。

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType as ResizeFilterType;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat};

/// OpenAI 允许的 `output_format` 取值。
pub const OPENAI_OUTPUT_FORMATS: [&str; 5] = ["png", "webp", "jpeg", "gif", "svg"];

/// 本网关真正能产出的格式（gif/svg 需要动画/矢量能力，muse 不提供）。
pub const SUPPORTED_OUTPUT_FORMATS: [&str; 3] = ["png", "jpeg", "webp"];

#[allow(dead_code)]
pub fn is_known_output_format(v: &str) -> bool {
    OPENAI_OUTPUT_FORMATS.contains(&v)
}

pub fn is_supported_output_format(v: &str) -> bool {
    SUPPORTED_OUTPUT_FORMATS.contains(&v)
}

/// 从文件头判断真实格式名（与扩展名无关，下载兜底时扩展名可能是猜的）。
pub fn sniff_format(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        ImageFormat::Png => Some("png"),
        ImageFormat::Jpeg => Some("jpeg"),
        ImageFormat::WebP => Some("webp"),
        ImageFormat::Gif => Some("gif"),
        _ => None,
    }
}

/// 扩展名（下载保存与 `/v1/media` 的 Content-Type 都用它）。
pub fn ext_of(format: &str) -> &'static str {
    match format {
        "jpeg" => ".jpg",
        "png" => ".png",
        "webp" => ".webp",
        "gif" => ".gif",
        _ => ".bin",
    }
}

/// 把图片转成 `target` 格式。
///
/// - `source`：按文件头嗅探出的真实格式（`sniff_format` 的结果）
/// - `compression`：`output_compression`，0–100，仅 jpeg 生效
///
/// 源已经是目标格式且没要求压缩时原样返回，避免无意义的重编码掉画质。
pub fn to_format(
    bytes: &[u8],
    source: &str,
    target: &str,
    compression: Option<u8>,
) -> Result<Vec<u8>, String> {
    if !is_supported_output_format(target) {
        return Err(format!("不支持输出为 {target}（仅支持 png / jpeg / webp）"));
    }
    let recompress = matches!(target, "jpeg" | "webp") && compression.is_some();
    if source == target && !recompress {
        return Ok(bytes.to_vec());
    }

    let img = image::load_from_memory(bytes).map_err(|e| format!("图片解码失败: {e}"))?;
    match target {
        "png" => encode_png(&img),
        "jpeg" => encode_jpeg(&img, compression),
        "webp" => encode_webp(&img),
        other => Err(format!("不支持输出为 {other}")),
    }
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let rgba = img.to_rgba8();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("PNG 编码失败: {e}"))?;
    Ok(out)
}

fn encode_jpeg(img: &DynamicImage, compression: Option<u8>) -> Result<Vec<u8>, String> {
    // JPEG 没有 alpha 通道：白底铺一层，避免透明区域变黑。
    let flattened = flatten_on_white(img);
    let quality = compression.unwrap_or(90).clamp(1, 100);
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode(
            flattened.as_raw(),
            flattened.width(),
            flattened.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    Ok(out)
}

fn encode_webp(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let rgba = img.to_rgba8();
    WebPEncoder::new_lossless(&mut out)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("WebP 编码失败: {e}"))?;
    Ok(out)
}

/// 把带 alpha 的图铺到白底上（JPEG 只能存 RGB）。
fn flatten_on_white(img: &DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    let mut rgb = image::RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as u32;
        let blend = |c: u8| -> u8 {
            // c*a/255 + 255*(255-a)/255
            (((c as u32 * a) + 255 * (255 - a)) / 255) as u8
        };
        rgb.put_pixel(x, y, image::Rgb([blend(px[0]), blend(px[1]), blend(px[2])]));
    }
    rgb
}

/// 按最长边缩放（暂未暴露给 API，留给后续 `size` 精确输出用）。
#[allow(dead_code)]
pub fn fit_within(img: &DynamicImage, max_edge: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    let longest = w.max(h);
    if longest <= max_edge || longest == 0 {
        return img.clone();
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = (w as f32 * scale).round().max(1.0) as u32;
    let nh = (h as f32 * scale).round().max(1.0) as u32;
    img.resize(nw, nh, ResizeFilterType::Lanczos3)
}

/// 演示用：把任意图编码成 PNG（测试与文档示例都走它）。
#[allow(dead_code)]
pub fn encode_png_raw(img: &DynamicImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok();
    out.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut img = image::RgbaImage::new(4, 3);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 60) as u8, (y * 80) as u8, 40, 255]);
        }
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), 4, 3, ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn sniffs_real_format_ignoring_extension() {
        let png = sample();
        assert_eq!(sniff_format(&png), Some("png"));
        assert_eq!(sniff_format(b"not an image"), None);
    }

    #[test]
    fn passthrough_when_target_matches_and_no_compression() {
        let png = sample();
        let out = to_format(&png, "png", "png", None).unwrap();
        assert_eq!(out, png, "同格式应原样返回，不做无意义重编码");
    }

    #[test]
    fn converts_png_to_jpeg_with_magic_bytes() {
        let png = sample();
        let jpg = to_format(&png, "png", "jpeg", Some(80)).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8], "JPEG 必须以 SOI 开头");
        assert_eq!(sniff_format(&jpg), Some("jpeg"));
    }

    #[test]
    fn converts_png_to_webp_with_riff_header() {
        let png = sample();
        let webp = to_format(&png, "png", "webp", None).unwrap();
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert_eq!(sniff_format(&webp), Some("webp"));
    }

    #[test]
    fn jpeg_quality_changes_size_and_stays_decodable() {
        let png = sample();
        let low = to_format(&png, "png", "jpeg", Some(20)).unwrap();
        let high = to_format(&png, "png", "jpeg", Some(95)).unwrap();
        assert!(low.len() < high.len(), "低质量应更小: {} vs {}", low.len(), high.len());
        assert!(image::load_from_memory(&low).is_ok());
    }

    #[test]
    fn rejects_unproducible_formats_and_garbage() {
        let png = sample();
        assert!(to_format(&png, "png", "gif", None).is_err());
        assert!(to_format(&png, "png", "svg", None).is_err());
        assert!(to_format(b"garbage", "png", "jpeg", None).is_err());
    }

    #[test]
    fn format_lists_are_consistent() {
        for f in SUPPORTED_OUTPUT_FORMATS {
            assert!(is_known_output_format(f), "{f} 应属于 OpenAI 允许集合");
        }
        assert!(!is_supported_output_format("gif"));
        assert_eq!(ext_of("jpeg"), ".jpg");
    }
}
