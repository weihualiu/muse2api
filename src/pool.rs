//! 并发调度：槽位信号量 + 账号互斥租约 + 生成重试/对冲策略。
//!
//! 对应 Python 版的 `ConcurrencyLock` / `AccountPoolManager` / `_run_generation*`。
//! 区别在于：这里的「等待」是 `.await` 而不是占线程的 `Condition.wait`，
//! 所以 200 个排队请求也只是 200 个 future，不占 200 个线程栈。

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify, Semaphore};

use crate::config::Config;
use crate::engine::{Engine, ErrorKind, GenOutput, MuseError, Session};
use crate::model::QueueSettings;
use crate::store::{now_ts, Account, Store};

pub type ProgressFn = Arc<dyn Fn(u32) + Send + Sync>;
pub type AccountFn = Arc<dyn Fn(&str, u32) + Send + Sync>;
pub type QueueFn = Arc<dyn Fn(f64) + Send + Sync>;
pub type ErrorFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type VoidFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Default, Clone)]
pub struct Callbacks {
    pub on_progress: Option<ProgressFn>,
    pub on_acquired: Option<VoidFn>,
    pub on_account: Option<AccountFn>,
    pub on_queue: Option<QueueFn>,
    pub on_error: Option<ErrorFn>,
}

pub struct Service {
    pub cfg: &'static Config,
    pub store: Arc<Store>,
    pub engine: Arc<Engine>,
    sem: Arc<Semaphore>,
    busy: StdMutex<HashSet<String>>,
    notify: Arc<Notify>,
    overload: StdMutex<Option<Instant>>,
    queue: StdMutex<QueueSettings>,
}

/// 账号租约：Drop 时自动归还，避免异常路径漏释放。
pub struct Lease {
    pub account: Account,
    service: Arc<Service>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.service.busy.lock() {
            busy.remove(&self.account.id);
        }
        self.service.notify.notify_waiters();
    }
}

impl Service {
    pub fn new(cfg: &'static Config, store: Arc<Store>, engine: Arc<Engine>) -> Arc<Self> {
        let queue = std::fs::read_to_string(cfg.queue_file())
            .ok()
            .and_then(|t| serde_json::from_str::<QueueSettings>(&t).ok())
            .unwrap_or_default();
        Arc::new(Service {
            cfg,
            store,
            engine,
            sem: Arc::new(Semaphore::new(cfg.max_concurrency)),
            busy: StdMutex::new(HashSet::new()),
            notify: Arc::new(Notify::new()),
            overload: StdMutex::new(None),
            queue: StdMutex::new(queue),
        })
    }

    // ------------------------------------------------------------ 队列设置

    pub fn queue_settings(&self) -> QueueSettings {
        self.queue.lock().unwrap().clone()
    }

    pub fn save_queue_settings(&self, value: QueueSettings) -> QueueSettings {
        *self.queue.lock().unwrap() = value.clone();
        let path = self.cfg.queue_file();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(
            &path,
            serde_json::to_string(&value).unwrap_or_else(|_| "{}".into()),
        );
        value
    }

    /// 管理页展示用：当前繁忙账号数 / 槽位占用。
    pub fn busy_ids(&self) -> Vec<String> {
        self.busy.lock().unwrap().iter().cloned().collect()
    }

    pub fn is_busy(&self, aid: &str) -> bool {
        self.busy.lock().unwrap().contains(aid)
    }

    pub fn idle_accounts(&self) -> usize {
        let busy = self.busy_ids();
        self.store.idle_account_ids(&busy)
    }

    // ------------------------------------------------------------ 槽位

    /// 排队拿生成槽位；`queue_timeout` 为 0 表示不限。
    async fn acquire_slot(&self, queue_timeout: i64, cb: &Callbacks) -> Result<tokio::sync::OwnedSemaphorePermit, MuseError> {
        let t0 = Instant::now();
        let permit = if queue_timeout <= 0 {
            self.sem.clone().acquire_owned().await
        } else {
            tokio::time::timeout(
                Duration::from_secs(queue_timeout as u64),
                self.sem.clone().acquire_owned(),
            )
            .await
            .map_err(|_| {
                MuseError::generation("排队时限已到，尚未开始生成；请稍后重试或调整独立排队时限")
            })?
        }
        .map_err(|_| MuseError::generation("生成槽位已关闭"))?;
        if let Some(cb) = &cb.on_queue {
            cb(t0.elapsed().as_secs_f64());
        }
        Ok(permit)
    }

    // ------------------------------------------------------------ 账号租约

    async fn acquire_account(
        self: &Arc<Self>,
        account_id: Option<&str>,
        force_rotate: bool,
        timeout: Option<Duration>,
    ) -> Result<Lease, MuseError> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let available = {
                let mut busy = self.busy.lock().unwrap();
                if let Some(aid) = account_id {
                    match self.store.get_account(aid) {
                        Some(acc) if acc.enabled => {
                            if busy.contains(aid) {
                                None
                            } else {
                                busy.insert(aid.to_string());
                                Some(acc)
                            }
                        }
                        _ => {
                            return Err(MuseError::auth(format!(
                                "指定账号 {aid} 不存在或已禁用"
                            )))
                        }
                    }
                } else {
                    let exclude: Vec<String> = busy.iter().cloned().collect();
                    match self
                        .store
                        .pick_account(None, true, force_rotate, &exclude, true)
                    {
                        Some(acc) => {
                            busy.insert(acc.id.clone());
                            Some(acc)
                        }
                        None => None,
                    }
                }
            };
            if let Some(account) = available {
                return Ok(Lease {
                    account,
                    service: self.clone(),
                });
            }
            let live = self
                .store
                .accounts
                .lock()
                .unwrap()
                .iter()
                .any(|a| a.enabled());
            if !live {
                return Err(MuseError::auth("没有可用账号，请先在管理页面导入 cookie"));
            }
            let wait = match deadline {
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(MuseError::generation(
                            "等待空闲账号超时，当前所有账号均处于繁忙中",
                        ));
                    }
                    left.min(Duration::from_millis(500))
                }
                None => Duration::from_millis(500),
            };
            let _ = tokio::time::timeout(wait, self.notify.notified()).await;
        }
    }

    // ------------------------------------------------------------ 会话续签

    /// 调 /api/session 续签并写回账号池；10 分钟内续过就跳过。
    pub async fn renew_and_persist(
        &self,
        aid: &str,
        wake_vm: bool,
        force: bool,
    ) -> Result<Option<Account>, MuseError> {
        let Some(acc) = self.store.get_account(aid) else {
            return Ok(None);
        };
        if acc.cookies.is_empty() {
            return Ok(Some(acc));
        }
        let last_sync = acc
            .synced_at
            .unwrap_or(0)
            .max(acc.last_keepalive.unwrap_or(0));
        if !force && acc.ok == Some(true) && (now_ts() - last_sync) < 600 {
            self.engine.mark_renewed(aid);
            return Ok(Some(acc));
        }
        match self
            .engine
            .renew_session_http(&acc.cookies, &acc.cookies_exp, wake_vm, acc.proxy.as_ref())
            .await
        {
            Ok(res) => {
                self.engine.mark_renewed(aid);
                // 冷启动 VM 是账号「假死」时最常见的现象，值得留一条日志。
                if res.wake_requested || res.wake_ok {
                    tracing::info!(
                        account = aid,
                        wake_requested = res.wake_requested,
                        wake_ok = res.wake_ok,
                        vm_state = ?res.vm_state,
                        "续签时唤醒了 VM"
                    );
                }
                let mut patch = crate::store::AccountPatch {
                    cookies: Some(res.cookies),
                    cookies_exp: Some(res.cookies_exp),
                    synced_at: Some(now_ts()),
                    ..Default::default()
                };
                if res.ok {
                    patch.ok = Some(Some(true));
                }
                let updated = self.store.update_account(aid, patch);
                self.store.touch_keepalive(
                    aid,
                    Some(true),
                    &format!(
                        "会话正常 (VM: {})",
                        res.vm_state.clone().unwrap_or_else(|| "RUNNING".into())
                    ),
                );
                Ok(updated.or(Some(acc)))
            }
            Err(e) if e.kind == ErrorKind::Auth => {
                self.store.mark(aid, false, &e.msg);
                Err(e)
            }
            Err(e) if e.kind == ErrorKind::Proxy => Err(e),
            Err(e) if e.kind == ErrorKind::SessionUnavailable => {
                if let Some(d) = e.detail {
                    self.persist_rotated(aid, d.cookies, d.cookies_exp);
                }
                self.engine.mark_renewed(aid);
                tracing::warn!("HTTP 预续签账号 {aid} 未分配工作区: {}", e.msg);
                Ok(self.store.get_account(aid))
            }
            Err(e) => {
                tracing::warn!("HTTP 预续签账号 {aid} 异常: {}", e.msg);
                Ok(self.store.get_account(aid))
            }
        }
    }

    /// 只合并 muse.ai 轮换下发的 cookie，不据此认定会话有效。
    pub fn persist_rotated(
        &self,
        aid: &str,
        cookies: BTreeMap<String, String>,
        cookies_exp: BTreeMap<String, i64>,
    ) {
        let Some(acc) = self.store.get_account(aid) else {
            return;
        };
        if cookies.is_empty() {
            return;
        }
        let mut merged = acc.cookies.clone();
        merged.extend(cookies.into_iter().filter(|(_, v)| !v.is_empty()));
        let mut exps = acc.cookies_exp.clone();
        exps.extend(cookies_exp.into_iter().filter(|(_, v)| *v > 0));
        if merged == acc.cookies && exps == acc.cookies_exp {
            return;
        }
        self.store.update_account(
            aid,
            crate::store::AccountPatch {
                cookies: Some(merged),
                cookies_exp: Some(exps),
                ..Default::default()
            },
        );
    }

    /// 生成完成后从浏览器读回 cookie（包含 httpOnly），失败绝不影响本次结果。
    pub fn sync_cookies(&self, aid: &str, live: BTreeMap<String, (String, i64)>) {
        if live.is_empty() {
            return;
        }
        let Some(acc) = self.store.get_account(aid) else {
            return;
        };
        let mut cookies = acc.cookies.clone();
        for (k, (v, _)) in &live {
            if !v.is_empty() {
                cookies.insert(k.clone(), v.clone());
            }
        }
        let mut exps = acc.cookies_exp.clone();
        for (k, (_, e)) in &live {
            if *e > 0 {
                exps.insert(k.clone(), *e);
            }
        }
        self.store.update_account(
            aid,
            crate::store::AccountPatch {
                cookies: Some(cookies),
                cookies_exp: Some(exps),
                synced_at: Some(now_ts()),
                ..Default::default()
            },
        );
    }

    // ------------------------------------------------------------ 过载对冲

    pub fn note_overload(&self) {
        *self.overload.lock().unwrap() = Some(Instant::now());
    }

    pub fn overload_recent(&self) -> bool {
        self.overload
            .lock()
            .unwrap()
            .map(|t| t.elapsed().as_secs_f64() <= self.cfg.video_hedge_window)
            .unwrap_or(false)
    }

    pub fn seed_overload_from_tasks(&self) {
        let now = now_ts() as f64;
        let tasks = self.store.list_tasks(200);
        let mut newest = 0f64;
        for t in tasks {
            let text = format!(
                "{} {}",
                t.get("error").and_then(|v| v.as_str()).unwrap_or(""),
                t.get("last_error").and_then(|v| v.as_str()).unwrap_or("")
            );
            if !text.contains("媒体服务暂时不可用") {
                continue;
            }
            if let Some(updated) = t.get("updated_at").and_then(|v| v.as_f64()) {
                newest = newest.max(updated);
            }
        }
        let age = now - newest;
        if newest > 0.0 && (0.0..=self.cfg.video_hedge_window).contains(&age) {
            *self.overload.lock().unwrap() = Some(Instant::now() - Duration::from_secs_f64(age));
        }
    }

    // ------------------------------------------------------------ 生成主流程

    pub async fn run_generation(
        self: &Arc<Self>,
        prompt: &str,
        kind: &str,
        timeout: u64,
        account_id: Option<String>,
        refs: Vec<String>,
        cb: Callbacks,
    ) -> Result<(GenOutput, Option<String>), MuseError> {
        let has_account = self
            .store
            .accounts
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.enabled());
        if !has_account {
            return Err(MuseError::generation("没有可用的生成账号，请检查账号池"));
        }
        let queue_timeout = self.queue_settings().queue_timeout;
        let permit = self.acquire_slot(queue_timeout, &cb).await?;

        // 视频 + 上游刚过载 + 有空闲号：两路同时跑，先出片者为准。
        if kind == "video"
            && account_id.is_none()
            && self.cfg.video_hedge
            && self.overload_recent()
            && self.idle_accounts() >= 2
        {
            let queue_timeout2 = queue_timeout;
            if let Ok(permit2) = tokio::time::timeout(
                Duration::from_millis(1),
                self.sem.clone().acquire_owned(),
            )
            .await
            .map_err(|_| ())
            .and_then(|r| r.map_err(|_| ()))
            {
                let (p1, p2) = (permit, permit2);
                let queued = 0.0f64;
                return self
                    .run_hedged(
                        prompt,
                        kind,
                        timeout,
                        refs,
                        cb,
                        queued,
                        queue_timeout2,
                        Some(p1),
                        Some(p2),
                    )
                    .await;
            }
            // 没有第二个槽位：退回单路，但要把已拿到的 permit 继续用上。
            return self
                .run_locked(
                    prompt,
                    kind,
                    timeout,
                    account_id,
                    refs,
                    cb,
                    0.0,
                    queue_timeout,
                    None,
                    Some(permit),
                )
                .await;
        }

        self.run_locked(
            prompt,
            kind,
            timeout,
            account_id,
            refs,
            cb,
            0.0,
            queue_timeout,
            None,
            Some(permit),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_hedged(
        self: &Arc<Self>,
        prompt: &str,
        kind: &str,
        timeout: u64,
        refs: Vec<String>,
        cb: Callbacks,
        queued: f64,
        queue_timeout: i64,
        permit_a: Option<tokio::sync::OwnedSemaphorePermit>,
        permit_b: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<(GenOutput, Option<String>), MuseError> {
        tracing::warn!(
            "【并行生成】muse.ai 近 {:.0} 分钟内出现过载，本次视频同时在 2 个账号上生成，先出片者为准",
            self.cfg.video_hedge_window / 60.0
        );
        let stop_a = Arc::new(AtomicBool::new(false));
        let stop_b = Arc::new(AtomicBool::new(false));
        let progress = {
            let cb = cb.clone();
            let best = Arc::new(StdMutex::new(0u32));
            let best2 = best.clone();
            Arc::new(move |v: u32| {
                let mut b = best2.lock().unwrap();
                if v <= *b {
                    return;
                }
                *b = v;
                if let Some(f) = &cb.on_progress {
                    f(v);
                }
            }) as ProgressFn
        };
        let acquired = {
            let cb = cb.clone();
            let sent = Arc::new(AtomicBool::new(false));
            Arc::new(move || {
                if sent.swap(true, Ordering::SeqCst) {
                    return;
                }
                if let Some(f) = &cb.on_acquired {
                    f();
                }
            }) as VoidFn
        };

        let mut branch_cb = cb.clone();
        branch_cb.on_progress = Some(progress.clone());
        branch_cb.on_acquired = Some(acquired.clone());
        let cb_b = branch_cb.clone();

        let fut_a = self.run_locked(
            prompt,
            kind,
            timeout,
            None,
            refs.clone(),
            branch_cb,
            queued,
            queue_timeout,
            Some(stop_a.clone()),
            permit_a,
        );
        let fut_b = self.run_locked(
            prompt,
            kind,
            timeout,
            None,
            refs,
            cb_b,
            0.0,
            self.cfg.video_hedge_lease_timeout as i64,
            Some(stop_b.clone()),
            permit_b,
        );
        tokio::pin!(fut_a, fut_b);

        let mut errors: Vec<MuseError> = Vec::new();
        let mut done_a = false;
        let mut done_b = false;
        loop {
            tokio::select! {
                r = &mut fut_a, if !done_a => {
                    done_a = true;
                    match r {
                        Ok(v) => { stop_b.store(true, Ordering::SeqCst);
                            tracing::info!("【并行生成】第 1 路先出片，已取消另一路"); return Ok(v); }
                        Err(e) => errors.push(e),
                    }
                }
                r = &mut fut_b, if !done_b => {
                    done_b = true;
                    match r {
                        Ok(v) => { stop_a.store(true, Ordering::SeqCst);
                            tracing::info!("【并行生成】第 2 路先出片，已取消另一路"); return Ok(v); }
                        Err(e) => errors.push(e),
                    }
                }
                else => break,
            }
        }
        Err(pick_hedge_error(errors))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_locked(
        self: &Arc<Self>,
        prompt: &str,
        kind: &str,
        timeout: u64,
        account_id: Option<String>,
        refs: Vec<String>,
        cb: Callbacks,
        queued: f64,
        queue_timeout: i64,
        stop: Option<Arc<AtomicBool>>,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<(GenOutput, Option<String>), MuseError> {
        let stop = stop.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let mut lease = self
            .acquire_account(
                account_id.as_deref(),
                false,
                if queue_timeout > 0 {
                    Some(Duration::from_secs(queue_timeout.max(1) as u64))
                } else {
                    None
                },
            )
            .await?;
        if let Some(f) = &cb.on_acquired {
            f();
        }
        let deadline = Instant::now() + Duration::from_secs(timeout.max(1));
        let mut last_exc: Option<MuseError> = None;
        let mut first_busy: Option<MuseError> = None;
        let mut attempt: u32 = 0;
        let mut busy_used: u32 = 0;
        let mut attempt_limit: u32 = 2;
        let mut queued = queued;

        let _permit = permit;
        loop {
            attempt += 1;
            let busy = last_exc.as_ref().map(|e| e.is_busy()).unwrap_or(false);
            if busy {
                if first_busy.is_none() {
                    first_busy = last_exc.clone();
                }
                if busy_used < self.cfg.busy_retries {
                    busy_used += 1;
                    attempt_limit += 1;
                }
            }
            if attempt >= attempt_limit {
                break;
            }
            if stop.load(Ordering::SeqCst) {
                return Err(MuseError::cancelled("另一路并行生成已先出片，本路已取消"));
            }
            let is_refusal = last_exc
                .as_ref()
                .map(|e| e.kind == ErrorKind::Refusal)
                .unwrap_or(false);
            if is_refusal || Instant::now() >= deadline {
                if last_exc.is_some() {
                    break;
                }
                return Err(MuseError::generation("生成时限已到（不含排队时间），已停止等待"));
            }
            if busy {
                let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
                if left < self.cfg.busy_retry_delay + self.cfg.busy_retry_min_remaining {
                    break;
                }
                tracing::warn!(
                    "Muse 媒体服务暂时不可用，{:.0} 秒后第 {} 次重试",
                    self.cfg.busy_retry_delay,
                    attempt + 1
                );
                tokio::time::sleep(Duration::from_secs_f64(self.cfg.busy_retry_delay)).await;
            }
            if attempt > 1 {
                let old_id = lease.account.id.clone();
                drop(lease);
                queued += 0.0;
                match self
                    .acquire_account(
                        None,
                        true,
                        if queue_timeout > 0 {
                            Some(Duration::from_secs((queue_timeout as f64 - queued).max(1.0) as u64))
                        } else {
                            None
                        },
                    )
                    .await
                {
                    Ok(l) => {
                        if l.account.id == old_id && !busy {
                            break;
                        }
                        lease = l;
                    }
                    Err(e) => {
                        return Err(last_exc.unwrap_or(e));
                    }
                }
            }
            if let Some(f) = &cb.on_account {
                f(&lease.account.id, attempt + 1);
            }

            let acc = lease.account.clone();
            let result = self
                .attempt_once(&acc, prompt, kind, deadline, &refs, &cb, &stop)
                .await;
            match result {
                Ok((out, aid, live)) => {
                    if let Some((aid, live)) = aid.and_then(|a| live.map(|l| (a, l))) {
                        self.sync_cookies(&aid, live);
                    }
                    return Ok((out, Some(acc.id.clone())));
                }
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        return Err(MuseError::cancelled("另一路并行生成已先出片，本路已取消"));
                    }
                    if e.is_busy() {
                        self.note_overload();
                    }
                    last_exc = Some(self.record_failure(&acc, e));
                }
            }
            if let (Some(f), Some(err)) = (&cb.on_error, &last_exc) {
                f(&err.msg);
            }
        }

        if let (Some(fb), Some(last)) = (first_busy, last_exc.as_ref()) {
            if !matches!(
                last.kind,
                ErrorKind::Busy | ErrorKind::Refusal | ErrorKind::Auth
            ) {
                return Err(fb);
            }
        }
        Err(last_exc.unwrap_or_else(|| MuseError::generation("生成失败")))
    }

    async fn attempt_once(
        &self,
        acc: &Account,
        prompt: &str,
        kind: &str,
        deadline: Instant,
        refs: &[String],
        cb: &Callbacks,
        stop: &Arc<AtomicBool>,
    ) -> Result<(GenOutput, Option<String>, Option<BTreeMap<String, (String, i64)>>), MuseError> {
        let refreshed = self.renew_and_persist(&acc.id, true, false).await?;
        let account = refreshed.unwrap_or_else(|| acc.clone());
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(MuseError::generation(
                "生成准备超时（不含排队时间），尚未发送本次提示词",
            ));
        }
        let mut session: Session = self
            .engine
            .ensure_session(
                &account.cookies,
                &account.cookies_exp,
                Some(&account.id),
                account.proxy.as_ref(),
                None,
            )
            .await?;
        let result = self
            .engine
            .generate(
                &session,
                prompt,
                kind,
                remaining.as_secs().max(1),
                refs,
                cb.on_progress.as_ref().map(|f| f.as_ref() as &(dyn Fn(u32) + Send + Sync)),
                stop.clone(),
            )
            .await;
        let live = match &result {
            Ok(_) => Some(self.engine.read_cookies(&session.conn).await),
            Err(_) => None,
        };
        session.close().await;
        match result {
            Ok(out) => {
                self.store.mark(&account.id, true, "");
                Ok((out, Some(account.id.clone()), live))
            }
            Err(e) => Err(e),
        }
    }

    fn record_failure(&self, acc: &Account, e: MuseError) -> MuseError {
        match e.kind {
            ErrorKind::Auth => {
                self.store.mark(&acc.id, false, &e.msg);
                e
            }
            ErrorKind::Proxy => {
                self.store
                    .touch_keepalive(&acc.id, None, &format!("代理异常: {}", truncate(&e.msg, 160)));
                e
            }
            _ => {
                self.store
                    .mark(&acc.id, true, &format!("任务异常: {}", truncate(&e.msg, 200)));
                e
            }
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    crate::store::truncate_chars(s, n)
}

fn pick_hedge_error(errors: Vec<MuseError>) -> MuseError {
    let real: Vec<MuseError> = {
        let filtered: Vec<MuseError> = errors
            .iter()
            .filter(|e| !e.is_cancelled())
            .cloned()
            .collect();
        if filtered.is_empty() {
            errors.clone()
        } else {
            filtered
        }
    };
    for kind in [ErrorKind::Refusal, ErrorKind::Busy] {
        if let Some(e) = real.iter().find(|e| e.kind == kind) {
            return e.clone();
        }
    }
    real.into_iter()
        .next()
        .unwrap_or_else(|| MuseError::generation("并行生成失败"))
}

// ---------------------------------------------------------------- 对话

impl Service {
    /// 对话：拿槽位 -> 租账号 -> 流式取字；失败时自动换号重试一次。
    pub async fn chat_collect(
        self: &Arc<Self>,
        prompt: &str,
        timeout: u64,
        tx: mpsc::Sender<String>,
        stop: Arc<AtomicBool>,
    ) -> Result<(), MuseError> {
        let _permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MuseError::generation("生成槽位已关闭"))?;

        let mut current = self
            .store
            .pick_account(None, true, false, &[], true)
            .ok_or_else(|| MuseError::generation("没有可用账号，请先在管理页面导入 cookie"))?;
        let mut last_err: Option<MuseError> = None;
        let yielded = Arc::new(AtomicBool::new(false));

        for attempt in 0..2u32 {
            let lease = match self
                .acquire_account(Some(&current.id), false, Some(Duration::from_secs(timeout)))
                .await
            {
                Ok(l) => l,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            };
            let account = match self
                .renew_and_persist(&lease.account.id, true, attempt > 0)
                .await
            {
                Ok(Some(a)) => a,
                Ok(None) => lease.account.clone(),
                Err(e) => {
                    last_err = Some(e);
                    drop(lease);
                    if yielded.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Some(next) = self.store.pick_account(
                        None,
                        true,
                        true,
                        &[current.id.clone()],
                        true,
                    ) {
                        current = next;
                        continue;
                    }
                    break;
                }
            };
            let mut session = match self
                .engine
                .ensure_session(
                    &account.cookies,
                    &account.cookies_exp,
                    Some(&account.id),
                    account.proxy.as_ref(),
                    None,
                )
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    if e.is_auth() {
                        self.store.mark(&account.id, false, &e.msg);
                    }
                    last_err = Some(e);
                    drop(lease);
                    if yielded.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Some(next) = self.store.pick_account(
                        None,
                        true,
                        true,
                        &[account.id.clone()],
                        true,
                    ) {
                        current = next;
                        continue;
                    }
                    break;
                }
            };

            let result = self
                .engine
                .chat_stream(
                    &session,
                    prompt,
                    timeout,
                    tx.clone(),
                    stop.clone(),
                    yielded.clone(),
                )
                .await;
            let live = self.engine.read_cookies(&session.conn).await;
            session.close().await;
            drop(lease);

            match result {
                Ok(()) => {
                    self.store.mark(&account.id, true, "");
                    self.sync_cookies(&account.id, live);
                    return Ok(());
                }
                Err(e) => {
                    if e.is_auth() {
                        self.store.mark(&account.id, false, &e.msg);
                    }
                    last_err = Some(e);
                    if yielded.load(Ordering::SeqCst) {
                        break;
                    }
                    if attempt == 0 {
                        if let Some(next) = self.store.pick_account(
                            None,
                            true,
                            true,
                            &[account.id.clone()],
                            true,
                        ) {
                            tracing::info!(
                                "【对话自动切号】切换到备用账号 {} ({}) 重试...",
                                next.label,
                                next.id
                            );
                            current = next;
                            continue;
                        }
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| MuseError::generation("对话失败")))
    }

    /// 管理端「测试账号」：真开浏览器验证会话，并顺手读一次额度。
    pub async fn probe_account(self: &Arc<Self>, aid: &str, with_quota: bool) -> serde_json::Value {
        use serde_json::json;
        if self.is_busy(aid) {
            return json!({"ok": false, "message": "账号正在执行任务或检测，请稍后再试"});
        }
        let Some(acc) = self.store.get_account(aid) else {
            return json!({"ok": false, "message": "账号不存在"});
        };
        if acc.cookies.is_empty() {
            return json!({"ok": false, "message": "该账号没有 cookie"});
        }
        let lease = match self
            .acquire_account(Some(aid), false, Some(Duration::from_secs(30)))
            .await
        {
            Ok(l) => l,
            Err(e) => return json!({"ok": false, "message": e.msg}),
        };
        let account = lease.account.clone();
        let mut session = match self
            .engine
            .ensure_session(
                &account.cookies,
                &account.cookies_exp,
                Some(&account.id),
                account.proxy.as_ref(),
                None,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                drop(lease);
                if e.is_auth() {
                    self.store.mark(aid, false, &e.msg);
                    return json!({"ok": false, "message": e.msg});
                }
                self.store
                    .touch_keepalive(aid, None, &format!("测试未确认（保留账号状态）: {}", crate::store::truncate_chars(&e.msg, 200)));
                return json!({"ok": false, "message": e.msg});
            }
        };
        let live = self.engine.read_cookies(&session.conn).await;
        self.sync_cookies(aid, live);

        let (quota, quota_error) = if with_quota {
            match self.engine.quota(&session).await {
                Ok(q) => {
                    let mut q = q;
                    if let Some(obj) = q.as_object_mut() {
                        obj.insert("checked_at".into(), json!(now_ts()));
                    }
                    self.store.update_account(
                        aid,
                        crate::store::AccountPatch {
                            quota: Some(q.clone()),
                            ..Default::default()
                        },
                    );
                    (q, serde_json::Value::Null)
                }
                Err(e) => (
                    serde_json::Value::Null,
                    serde_json::Value::String(format!("{}；额度缓存未更新", e.msg)),
                ),
            }
        } else {
            (serde_json::Value::Null, serde_json::Value::Null)
        };
        session.close().await;
        drop(lease);

        let note = if quota_error.is_null() {
            "会话有效".to_string()
        } else {
            "会话有效；额度读取失败".to_string()
        };
        self.store.mark(aid, true, &note);
        json!({"ok": true, "message": "会话有效，可正常生成", "quota": quota, "quota_error": quota_error})
    }

    /// 只走 HTTP 的全池保活（不占浏览器），返回汇总。
    pub async fn keepalive_all(self: &Arc<Self>, force: bool) -> serde_json::Value {
        use serde_json::json;
        let accounts: Vec<Account> = self
            .store
            .accounts
            .lock()
            .unwrap()
            .iter()
            .filter(|a| {
                (a.enabled || self.cfg.keepalive_disabled_accounts) && !a.cookies.is_empty()
            })
            .cloned()
            .collect();
        let mut ok = 0;
        let mut failed = 0;
        let mut items = Vec::new();
        for acc in accounts {
            if !force {
                // 距上次保活不足 6 小时的跳过，避免无意义的 2 秒往返。
                if let Some(last) = acc.last_keepalive {
                    if now_ts() - last < 6 * 3600 && acc.ok == Some(true) {
                        continue;
                    }
                }
            }
            match self
                .engine
                .renew_session_http(
                    &acc.cookies,
                    &acc.cookies_exp,
                    true,
                    acc.proxy.as_ref(),
                )
                .await
            {
                Ok(res) => {
                    self.engine.mark_renewed(&acc.id);
                    self.store.update_account(
                        &acc.id,
                        crate::store::AccountPatch {
                            cookies: Some(res.cookies),
                            cookies_exp: Some(res.cookies_exp),
                            ok: Some(Some(true)),
                            synced_at: Some(now_ts()),
                            ..Default::default()
                        },
                    );
                    self.store.touch_keepalive(
                        &acc.id,
                        Some(true),
                        &format!(
                            "会话有效 · 自动保活 (VM: {})",
                            res.vm_state.unwrap_or_else(|| "RUNNING".into())
                        ),
                    );
                    ok += 1;
                    items.push(json!({"id": acc.id, "label": acc.label, "ok": true}));
                }
                Err(e) => {
                    failed += 1;
                    self.store.touch_keepalive(
                        &acc.id,
                        None,
                        &format!("保活未确认（保留账号状态）: {}", crate::store::truncate_chars(&e.msg, 200)),
                    );
                    items.push(json!({"id": acc.id, "label": acc.label, "ok": false, "error": e.msg}));
                }
            }
        }
        json!({"ok": true, "checked": ok + failed, "alive": ok, "failed": failed, "items": items})
    }
}
