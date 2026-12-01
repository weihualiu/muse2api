//! 视频缩略图：按需用 ffmpeg 抽一帧，缓存到 data/thumbnails。
//! 拿不到就明确报「不可用」，绝不像某些实现那样回退成整段视频。

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

pub const VIDEO_FORMATS: [(&str, &str); 3] = [
    (".mp4", "mov"),
    (".mov", "mov"),
    (".webm", "matroska"),
];

#[derive(Debug)]
pub enum ThumbError {
    NotFound,
    InvalidName(String),
    Unavailable(String),
}

fn prefix(name: &str) -> String {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn version_of(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{mtime:x}-{:x}", meta.len())
}

pub fn source_version(path: &Path) -> String {
    std::fs::metadata(path)
        .map(|m| version_of(&m))
        .unwrap_or_else(|_| "0".into())
}

pub fn clear_thumbnail(cache_dir: &Path, name: &str) {
    let p = prefix(name);
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for e in entries.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            if fname.starts_with(&p) && fname.ends_with(".jpg") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

pub async fn video_thumbnail(
    media_dir: &Path,
    cache_dir: &Path,
    name: &str,
) -> Result<PathBuf, ThumbError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(ThumbError::InvalidName("Invalid media name".into()));
    }
    let source = media_dir.join(name);
    let meta = std::fs::symlink_metadata(&source).map_err(|_| ThumbError::NotFound)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ThumbError::NotFound);
    }
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();
    let Some((_, fmt)) = VIDEO_FORMATS.iter().find(|(e, _)| *e == ext) else {
        return Err(ThumbError::InvalidName("Unsupported video format".into()));
    };
    let version = version_of(&meta);
    let target = cache_dir.join(format!("{}-{}.jpg", prefix(name), version));
    if target.is_file() {
        return Ok(target);
    }
    let _ = std::fs::create_dir_all(cache_dir);

    let output = tokio::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-protocol_whitelist",
            "file",
            "-f",
            fmt,
            "-threads",
            "1",
            "-i",
            &source.to_string_lossy(),
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-vf",
            "scale=w='min(480,iw)':h='min(300,ih)':force_original_aspect_ratio=decrease",
            "-threads",
            "1",
            "-q:v",
            "5",
            &target.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();

    let Ok(mut child) = output else {
        return Err(ThumbError::Unavailable("Video preview unavailable".into()));
    };
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
    match status {
        Ok(Ok(s)) if s.success() => {}
        _ => {
            let _ = std::fs::remove_file(&target);
            return Err(ThumbError::Unavailable("Video preview unavailable".into()));
        }
    }
    if std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0) == 0
        || source_version(&source) != version
    {
        let _ = std::fs::remove_file(&target);
        return Err(ThumbError::Unavailable(
            "Video changed or produced no frame".into(),
        ));
    }
    // 只保留当前版本，删掉旧缓存
    let p = prefix(name);
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for e in entries.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            if fname.starts_with(&p) && fname.ends_with(".jpg") && e.path() != target {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    Ok(target)
}
