//! muse2api（Rust 版）入口。

mod api;
mod cdp;
mod config;
mod engine;
mod imgfmt;
mod model;
mod oa_images;
mod pool;
mod prompt;
mod proxy;
mod store;
mod thumbnails;

use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cfg = config::init();
    cfg.ensure_dirs();

    let api_key = if cfg.api_key.is_empty() {
        use rand::RngCore;
        let mut buf = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut buf);
        let key = format!(
            "m2a_{}",
            buf.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        api::persist_env(&cfg.base_dir, "MUSE2API_KEY", &key);
        tracing::warn!("未配置 MUSE2API_KEY，已自动生成并写入 .env: {key}");
        key
    } else {
        cfg.api_key.clone()
    };

    let store = Arc::new(store::Store::load(cfg));
    let engine = Arc::new(engine::Engine::new(cfg));
    let interrupted = store.fail_interrupted_tasks();
    if interrupted > 0 {
        tracing::warn!(
            count = interrupted,
            "上次进程遗留的排队/执行中任务已标记为失败"
        );
    }
    let service = pool::Service::new(cfg, store.clone(), engine.clone());
    service.seed_overload_from_tasks();

    let state = Arc::new(api::AppState {
        cfg,
        store: store.clone(),
        engine: engine.clone(),
        service: service.clone(),
        api_key: std::sync::RwLock::new(api_key),
        media_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
    });

    // 后台保活：每 15 分钟把全池会话续一次，避免 48h 到期后集体掉线。
    {
        let service = service.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(900)).await;
                let summary = service.keepalive_all(false).await;
                tracing::info!("【自动保活】{summary}");
            }
        });
    }
    // 预热浏览器：避免第一个请求额外等 Chromium 冷启动。
    {
        let engine = engine.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Err(e) = engine.start().await {
                tracing::warn!("【浏览器预热】失败: {}", e.msg);
            } else {
                tracing::info!("【浏览器预热】完成");
            }
        });
    }

    let app = api::router(state.clone());
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("muse2api (rust) listening on http://{addr}");
    tracing::info!(
        "管理面板: http://127.0.0.1:{}/admin  ·  接口: http://127.0.0.1:{}/v1",
        cfg.port,
        cfg.port
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    engine.stop().await;
    Ok(())
}

/// Ctrl-C 与 SIGTERM 都要优雅退出：容器里 systemd/docker stop 发的是 SIGTERM，
/// 不接的话 Chromium 子进程会变成孤儿。
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("收到退出信号，正在关闭 Chromium…");
}
