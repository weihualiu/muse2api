//! 配置：与 Python 版 `config.py` 的 .env / 环境变量完全对齐，方便原地替换。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_i64(key: &str, default: i64) -> i64 {
    env(key, &default.to_string()).parse().unwrap_or(default)
}

fn env_f64(key: &str, default: f64) -> f64 {
    env(key, &default.to_string()).parse().unwrap_or(default)
}

fn env_flag(key: &str, default: bool) -> bool {
    let v = env(key, if default { "1" } else { "0" });
    !(v.trim() == "0" || v.trim().eq_ignore_ascii_case("false"))
}

/// 极简 .env 解析（不覆盖已存在的系统环境变量）。
pub fn load_dotenv(base: &Path) {
    let path = base.join(".env");
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || !s.contains('=') {
            continue;
        }
        let (k, v) = s.split_once('=').unwrap();
        let k = k.trim();
        if k.is_empty() || std::env::var_os(k).is_some() {
            continue;
        }
        let v = v.trim().trim_matches('"').trim_matches('\'');
        std::env::set_var(k, v);
    }
}

fn detect_chromium() -> String {
    let configured = env("MUSE2API_CHROMIUM", "");
    if !configured.trim().is_empty() {
        let p = Path::new(&configured);
        if p.is_file() || which(&configured) {
            return configured;
        }
    }
    let candidates = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "chromium",
        "chromium-browser",
        "google-chrome",
        "chrome",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ];
    for c in candidates {
        if Path::new(c).is_file() || which(c) {
            return c.to_string();
        }
    }
    if configured.is_empty() {
        "chromium".to_string()
    } else {
        configured
    }
}

/// 最简 PATH 查找（避免引入 which crate）。
pub fn which(cmd: &str) -> bool {
    if cmd.contains('/') {
        return Path::new(cmd).is_file();
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    path.split(':').any(|dir| {
        let p = Path::new(dir).join(cmd);
        p.is_file()
    })
}

#[derive(Debug, Clone)]
pub struct Config {
    pub base_dir: PathBuf,
    pub host: String,
    pub port: u16,

    // 浏览器
    pub chromium: String,
    pub cdp_port: u16,
    pub home_dir: PathBuf,
    pub extra_path: String,
    pub site_url: String,
    pub login_wait: u64,
    pub profile_root: PathBuf,

    // 鉴权
    pub api_key: String,
    pub public_base: String,
    /// 保留以兼容旧 .env；实际 CORS 放行所有来源（与 Python 版一致，见 api.rs）。
    #[allow(dead_code)]
    pub cors_origins: String,

    // 生成
    pub image_timeout: u64,
    pub video_timeout: u64,
    /// 排障用：置 1 时跳过 blob 直取，强制走下载兜底，用来验证兜底链路是否仍然可用。
    pub force_download: bool,
    pub chat_timeout: u64,
    pub max_concurrency: usize,

    pub ref_image_local_files: bool,
    pub ref_image_private_fetch: bool,
    pub tool_protocol: bool,
    pub estimate_usage: bool,
    pub keepalive_disabled_accounts: bool,
    /// 生成成品（图片/视频）是否永久落盘到 data/media/。
    /// false（默认）：生成后收进内存缓存并删除磁盘文件，接口仍可下载，过 TTL 即释放。
    pub persist_media: bool,

    // 与 Python 版一致的重试/对冲参数
    pub busy_retries: u32,
    pub busy_retry_delay: f64,
    pub busy_retry_min_remaining: f64,
    pub video_hedge: bool,
    pub video_hedge_window: f64,
    pub video_hedge_lease_timeout: f64,
}

impl Config {
    pub fn load() -> Self {
        let base = std::env::var("MUSE2API_HOME")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        load_dotenv(&base);

        let home = env(
            "MUSE2API_HOME_DIR",
            &std::env::var("HOME").unwrap_or_else(|_| "/root".into()),
        );

        Config {
            base_dir: base,
            host: env("MUSE2API_HOST", "0.0.0.0"),
            port: env_i64("MUSE2API_PORT", 18610) as u16,
            chromium: detect_chromium(),
            cdp_port: env_i64("MUSE2API_CDP_PORT", 19210) as u16,
            home_dir: PathBuf::from(home),
            extra_path: env("MUSE2API_EXTRA_PATH", "/snap/bin"),
            site_url: env("MUSE2API_SITE", "https://muse.ai/"),
            login_wait: env_i64("MUSE2API_LOGIN_WAIT", 60) as u64,
            profile_root: env(
                "MUSE2API_PROFILE_ROOT",
                &format!(
                    "{}/muse2api-profiles",
                    std::env::var("HOME").unwrap_or_else(|_| "/root".into())
                ),
            )
            .into(),
            api_key: env("MUSE2API_KEY", ""),
            public_base: env("MUSE2API_PUBLIC_BASE", ""),
            cors_origins: env(
                "MUSE2API_CORS_ORIGINS",
                "https://muse.ai,https://www.muse.ai",
            ),
            image_timeout: env_i64("MUSE2API_IMAGE_TIMEOUT", 240) as u64,
            force_download: env_flag("MUSE2API_FORCE_DOWNLOAD", false),
            video_timeout: env_i64("MUSE2API_VIDEO_TIMEOUT", 600) as u64,
            chat_timeout: env_i64("MUSE2API_CHAT_TIMEOUT", 300) as u64,
            max_concurrency: env_i64("MUSE2API_CONCURRENCY", 8).max(1) as usize,
            ref_image_local_files: env_flag("MUSE2API_REF_IMAGE_LOCAL_FILES", false),
            ref_image_private_fetch: env_flag("MUSE2API_REF_IMAGE_PRIVATE_FETCH", false),
            tool_protocol: env_flag("MUSE2API_TOOL_PROTOCOL", false),
            estimate_usage: env_flag("MUSE2API_ESTIMATE_USAGE", false),
            keepalive_disabled_accounts: env_flag("MUSE2API_KEEPALIVE_DISABLED_ACCOUNTS", false),
            persist_media: env_flag("MUSE2API_PERSIST_MEDIA", false),
            busy_retries: env_i64("MUSE2API_BUSY_RETRIES", 3).max(0) as u32,
            busy_retry_delay: env_f64("MUSE2API_BUSY_RETRY_DELAY", 20.0).max(0.0),
            busy_retry_min_remaining: env_f64("MUSE2API_BUSY_RETRY_MIN_REMAINING", 180.0).max(0.0),
            video_hedge: env_flag("MUSE2API_VIDEO_HEDGE", true),
            video_hedge_window: env_f64("MUSE2API_VIDEO_HEDGE_WINDOW", 1200.0).max(0.0),
            video_hedge_lease_timeout: env_f64("MUSE2API_VIDEO_HEDGE_LEASE_TIMEOUT", 5.0).max(0.1),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.base_dir.join("data")
    }
    pub fn media_dir(&self) -> PathBuf {
        self.data_dir().join("media")
    }
    pub fn download_dir(&self) -> PathBuf {
        self.data_dir().join("downloads")
    }
    pub fn thumb_dir(&self) -> PathBuf {
        self.data_dir().join("thumbnails")
    }
    pub fn profile_dir(&self) -> PathBuf {
        self.profile_root.join("generate")
    }
    pub fn accounts_file(&self) -> PathBuf {
        self.data_dir().join("accounts.json")
    }
    pub fn tasks_file(&self) -> PathBuf {
        self.data_dir().join("tasks.json")
    }
    pub fn queue_file(&self) -> PathBuf {
        self.data_dir().join("generation-queue.json")
    }

    pub fn ensure_dirs(&self) {
        for d in [
            self.base_dir.clone(),
            self.data_dir(),
            self.media_dir(),
            self.download_dir(),
            self.profile_dir(),
        ] {
            let _ = std::fs::create_dir_all(d);
        }
    }

    pub fn public_base(&self) -> String {
        self.public_base.trim_end_matches('/').to_string()
    }
}

static CFG: OnceLock<Config> = OnceLock::new();

pub fn init() -> &'static Config {
    CFG.get_or_init(Config::load)
}
