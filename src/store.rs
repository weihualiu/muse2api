//! 账号池与任务存储。落盘格式与 Python 版逐字段兼容（原子写 + 同名 JSON），
//! 因此可以直接接管已有的 `data/accounts.json` / `data/tasks.json`。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::proxy::{public_proxy, ProxyCfg};

pub const ESSENTIAL_COOKIES: [&str; 1] = ["hatch_sess"];
/// hatch_vml 固定约 2 天，且不因使用而延长 —— 它就是决定账号寿命的那条 cookie。
pub const VML_TTL: i64 = 2 * 86400;

fn exp_of(cookies_exp: &BTreeMap<String, i64>, name: &str) -> Option<i64> {
    cookies_exp.get(name).copied().filter(|v| *v > 0)
}

pub fn min_expiry(cookies_exp: &BTreeMap<String, i64>) -> Option<i64> {
    let mut vals: Vec<i64> = ESSENTIAL_COOKIES
        .iter()
        .filter_map(|n| exp_of(cookies_exp, n))
        .collect();
    if vals.is_empty() {
        vals = cookies_exp.values().copied().filter(|v| *v > 0).collect();
    }
    vals.into_iter().min()
}

pub fn account_expiry(cookies_exp: &BTreeMap<String, i64>, base_ts: Option<i64>) -> Option<i64> {
    if let Some(v) = exp_of(cookies_exp, "hatch_vml") {
        return Some(v);
    }
    if let Some(base) = base_ts.filter(|b| *b > 0) {
        return Some(base + VML_TTL);
    }
    min_expiry(cookies_exp)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Account {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies_exp: BTreeMap<String, i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expiry_anchor: Option<i64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub last_used: Option<f64>,
    #[serde(default)]
    pub last_keepalive: Option<i64>,
    #[serde(default)]
    pub use_count: i64,
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub synced_at: Option<i64>,
    #[serde(default)]
    pub checked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyCfg>,
    #[serde(default)]
    pub quota: Option<Value>,
    #[serde(default)]
    pub proxy_status: Option<Value>,
    /// 保留未知字段，避免 Rust 版把 Python 版写入的扩展信息抹掉。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_true() -> bool {
    true
}

impl Account {
    pub fn enabled(&self) -> bool {
        self.enabled && !self.cookies.is_empty()
    }

    /// 管理端展示用：剔除 cookie 明文，代理只留脱敏信息。
    pub fn public(&self) -> Value {
        let mut map = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Value::Object(ref mut obj) = map {
            obj.remove("cookies");
            obj.remove("proxy");
            obj.insert("proxy".into(), public_proxy(self.proxy.as_ref()).unwrap_or(Value::Null));
            obj.insert("cookie_count".into(), json!(self.cookies.len()));
        }
        map
    }

    pub fn expires_at_now(&self) -> Option<i64> {
        exp_of(&self.cookies_exp, "hatch_vml")
            .or(self.expires_at)
            .or_else(|| account_expiry(&self.cookies_exp, self.expiry_anchor.or(self.created_at)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    #[serde(default)]
    pub object: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(path) else {
        return T::default();
    };
    match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            // 解析失败绝不能静默 —— 内存里变成空表，下一次写入就会把历史数据整个覆盖掉。
            // 原文件改名留档，然后以空表启动，至少数据还在磁盘上。
            let backup = path.with_extension(format!(
                "{}.corrupt",
                path.extension().and_then(|s| s.to_str()).unwrap_or("json")
            ));
            tracing::error!(
                file = %path.display(),
                error = %e,
                backup = %backup.display(),
                "数据文件解析失败，已改名留档并以空数据启动"
            );
            let _ = std::fs::rename(path, &backup);
            T::default()
        }
    }
}

/// 原子写：先写临时文件再 rename，避免进程被 OOM 杀掉时留下半截 JSON。
fn write_json<T: Serialize>(path: &Path, value: &T) {
    let Some(dir) = path.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("data"),
        uuid::Uuid::new_v4().simple()
    ));
    let ok = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            use std::io::Write;
            let body = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into());
            f.write_all(body.as_bytes())?;
            f.sync_all()
        })
        .is_ok()
        && std::fs::rename(&tmp, path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub struct Store {
    cfg: &'static Config,
    pub accounts: Mutex<Vec<Account>>,
    pub tasks: Mutex<BTreeMap<String, Task>>,
}

impl Store {
    pub fn load(cfg: &'static Config) -> Self {
        let mut accounts: Vec<Account> = read_json(&cfg.accounts_file());
        for a in accounts.iter_mut() {
            if let Some(v) = exp_of(&a.cookies_exp, "hatch_vml") {
                a.expires_at = Some(v);
            }
        }
        let tasks: BTreeMap<String, Task> = read_json(&cfg.tasks_file());
        Store {
            cfg,
            accounts: Mutex::new(accounts),
            tasks: Mutex::new(tasks),
        }
    }

    fn persist_accounts(&self, accounts: &[Account]) {
        write_json(&self.cfg.accounts_file(), &accounts);
    }

    fn persist_tasks(&self, tasks: &BTreeMap<String, Task>) {
        // 兜底：`extra` 里若混进了结构体自有字段名，序列化会写出重复 key，
        // 下次启动 serde 会因 duplicate field 丢掉整个任务表。这里统一剔一遍。
        const OWNED: [&str; 9] = [
            "id",
            "object",
            "kind",
            "prompt",
            "status",
            "created_at",
            "updated_at",
            "result",
            "error",
        ];
        let clean: BTreeMap<&String, Task> = tasks
            .iter()
            .map(|(k, t)| {
                let mut t = t.clone();
                t.extra.retain(|key, _| !OWNED.contains(&key.as_str()));
                (k, t)
            })
            .collect();
        write_json(&self.cfg.tasks_file(), &clean);
    }

    // ---------------------------------------------------------------- 账号

    pub fn add_account(
        &self,
        cookies: BTreeMap<String, String>,
        label: &str,
        cookies_exp: BTreeMap<String, i64>,
    ) -> Account {
        let mut accounts = self.accounts.lock().unwrap();
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let now = now_ts();
        let exp: BTreeMap<String, i64> = cookies_exp.into_iter().filter(|(_, v)| *v > 0).collect();
        let acc = Account {
            id: id.clone(),
            label: if label.is_empty() { id } else { label.to_string() },
            expires_at: account_expiry(&exp, Some(now)),
            expiry_anchor: None,
            enabled: true,
            created_at: Some(now),
            use_count: 0,
            note: String::new(),
            cookies,
            cookies_exp: exp,
            ..Default::default()
        };
        accounts.push(acc.clone());
        self.persist_accounts(&accounts);
        acc
    }

    pub fn get_account(&self, aid: &str) -> Option<Account> {
        self.accounts
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.id == aid)
            .cloned()
    }

    pub fn list_accounts(&self) -> Vec<Value> {
        let accounts = self.accounts.lock().unwrap();
        accounts
            .iter()
            .map(|a| {
                let mut item = a.public();
                if let Value::Object(ref mut obj) = item {
                    obj.insert("cookie_count".into(), json!(a.cookies.len()));
                    obj.insert(
                        "essential_ok".into(),
                        json!(ESSENTIAL_COOKIES.iter().all(|n| a.cookies.get(*n).is_some())),
                    );
                    obj.insert(
                        "expires_estimated".into(),
                        json!(exp_of(&a.cookies_exp, "hatch_vml").is_none()),
                    );
                    if let Some(exp) = a.expires_at_now() {
                        obj.insert("expires_at".into(), json!(exp));
                    }
                }
                item
            })
            .collect()
    }

    pub fn delete_account(&self, aid: &str) -> bool {
        let mut accounts = self.accounts.lock().unwrap();
        let before = accounts.len();
        accounts.retain(|a| a.id != aid);
        let changed = accounts.len() != before;
        if changed {
            self.persist_accounts(&accounts);
        }
        changed
    }

    /// 选号：优先热账号，其次最久未用；`exclude` 收藏忙账号。
    pub fn pick_account(
        &self,
        preferred_id: Option<&str>,
        rotate: bool,
        force_rotate: bool,
        exclude: &[String],
        record_use: bool,
    ) -> Option<Account> {
        let mut accounts = self.accounts.lock().unwrap();
        let live: Vec<usize> = accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.enabled() )
            .map(|(i, _)| i)
            .collect();
        if live.is_empty() {
            return None;
        }
        let mut candidates: Vec<usize> = if exclude.is_empty() {
            live.clone()
        } else {
            let filtered: Vec<usize> = live
                .iter()
                .copied()
                .filter(|i| !exclude.contains(&accounts[*i].id))
                .collect();
            if !filtered.is_empty() {
                filtered
            } else if live.len() > 1 {
                live.clone()
            } else {
                return None;
            }
        };
        if let Some(pref) = preferred_id.filter(|_| !rotate && !force_rotate) {
            if let Some(i) = candidates.iter().copied().find(|i| {
                accounts[*i].id == pref && accounts[*i].ok != Some(false)
            }) {
                return Some(self.touch(&mut accounts, i, record_use));
            }
        }
        // 健康账号优先，其次 (last_used, use_count) 升序 —— 冷号先用，避免单号被烧穿。
        candidates.sort_by(|a, b| {
            let aa = &accounts[*a];
            let bb = &accounts[*b];
            (aa.ok == Some(false))
                .cmp(&(bb.ok == Some(false)))
                .then(
                    aa.last_used
                        .unwrap_or(0.0)
                        .partial_cmp(&bb.last_used.unwrap_or(0.0))
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then(aa.use_count.cmp(&bb.use_count))
        });
        // 排序后如果健康账号存在，就排除掉坏号
        let healthy: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|i| accounts[*i].ok != Some(false))
            .collect();
        let pick = if healthy.is_empty() {
            candidates[0]
        } else {
            healthy[0]
        };
        Some(self.touch(&mut accounts, pick, record_use))
    }

    fn touch(&self, accounts: &mut Vec<Account>, idx: usize, record_use: bool) -> Account {
        if record_use {
            accounts[idx].last_used = Some(now_f64());
            accounts[idx].use_count += 1;
            let snapshot = accounts.clone();
            self.persist_accounts(&snapshot);
        }
        accounts[idx].clone()
    }

    /// ok=None 只记录「检测未确认」，保留上次状态与有效期。
    pub fn touch_keepalive(&self, aid: &str, ok: Option<bool>, note: &str) {
        let mut accounts = self.accounts.lock().unwrap();
        let now = now_ts();
        for a in accounts.iter_mut() {
            if a.id != aid {
                continue;
            }
            if let Some(v) = ok {
                a.ok = Some(v);
            }
            if ok == Some(true) {
                a.last_keepalive = Some(now);
                a.expires_at = account_expiry(&a.cookies_exp, a.expiry_anchor.or(a.created_at));
            }
            if !note.is_empty() {
                a.note = truncate_chars(note, 300);
            }
            a.checked_at = Some(now);
        }
        let snapshot = accounts.clone();
        self.persist_accounts(&snapshot);
    }

    pub fn mark(&self, aid: &str, ok: bool, note: &str) {
        let mut accounts = self.accounts.lock().unwrap();
        for a in accounts.iter_mut() {
            if a.id == aid {
                a.ok = Some(ok);
                a.note = truncate_chars(note, 300);
                a.checked_at = Some(now_ts());
            }
        }
        let snapshot = accounts.clone();
        self.persist_accounts(&snapshot);
    }

    /// 通用字段更新。`patch` 里给 `None` 表示「不动这个字段」。
    pub fn update_account(&self, aid: &str, patch: AccountPatch) -> Option<Account> {
        let mut accounts = self.accounts.lock().unwrap();
        let idx = accounts.iter().position(|a| a.id == aid)?;
        {
            let a = &mut accounts[idx];
            if let Some(v) = patch.label {
                a.label = v;
            }
            if let Some(v) = patch.enabled {
                a.enabled = v;
            }
            if let Some(v) = patch.ok {
                a.ok = v;
            }
            if let Some(v) = patch.note {
                a.note = truncate_chars(&v, 300);
            }
            if let Some(v) = patch.proxy {
                a.proxy = v;
            }
            if let Some(v) = patch.proxy_status {
                a.proxy_status = Some(v);
            }
            if let Some(v) = patch.quota {
                a.quota = Some(v);
            }
            if let Some(v) = patch.checked_at {
                a.checked_at = Some(v);
            }
            if let Some(v) = patch.synced_at {
                a.synced_at = Some(v);
            }
            if let Some(v) = patch.last_keepalive {
                a.last_keepalive = Some(v);
            }
            if let Some(v) = patch.expiry_anchor {
                a.expiry_anchor = Some(v);
            }
            if let Some(v) = patch.cookies {
                a.cookies = v;
            }
            if let Some(v) = patch.cookies_exp {
                let ce = v.into_iter().filter(|(_, x)| *x > 0).collect::<BTreeMap<_, _>>();
                a.cookies_exp = ce;
                if exp_of(&a.cookies_exp, "hatch_vml").is_some() {
                    a.expiry_anchor = None;
                } else if a.expiry_anchor.unwrap_or(0) == 0 {
                    a.expiry_anchor = Some(now_ts());
                }
                a.expires_at = account_expiry(&a.cookies_exp, a.expiry_anchor.or(a.created_at));
            }
        }
        let snapshot = accounts.clone();
        let out = accounts[idx].clone();
        self.persist_accounts(&snapshot);
        Some(out)
    }

    pub fn stats(&self) -> Value {
        let accounts = self.accounts.lock().unwrap();
        let now = now_ts();
        let total = accounts.len();
        let enabled = accounts.iter().filter(|a| a.enabled).count();
        let bad = accounts
            .iter()
            .filter(|a| a.enabled && a.ok == Some(false))
            .count();
        let healthy = accounts
            .iter()
            .filter(|a| a.enabled && a.ok == Some(true))
            .count();
        let expiring = accounts
            .iter()
            .filter(|a| {
                a.enabled
                    && a.expires_at_now()
                        .map(|e| e - now < 3 * 86400 && e > now)
                        .unwrap_or(false)
            })
            .count();
        let expired = accounts
            .iter()
            .filter(|a| a.enabled && a.expires_at_now().map(|e| e <= now).unwrap_or(false))
            .count();
        json!({
            "total": total,
            "enabled": enabled,
            "disabled": total - enabled,
            "healthy": healthy,
            "error": bad,
            "expiring": expiring,
            "expired": expired,
        })
    }

    pub fn idle_account_ids(&self, busy: &[String]) -> usize {
        self.accounts
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.enabled() && !busy.contains(&a.id))
            .count()
    }

    // ---------------------------------------------------------------- 任务

    pub fn create_task(&self, kind: &str, prompt: &str) -> Task {
        let mut tasks = self.tasks.lock().unwrap();
        let now = now_ts();
        let task = Task {
            id: format!("task_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]),
            object: "task".into(),
            kind: kind.into(),
            prompt: prompt.into(),
            status: "queued".into(),
            created_at: now,
            updated_at: now,
            result: None,
            error: None,
            extra: Map::new(),
        };
        tasks.insert(task.id.clone(), task.clone());
        self.persist_tasks(&tasks);
        task
    }

    pub fn update_task(&self, tid: &str, fields: &[(&str, Value)]) -> Option<Task> {
        let mut tasks = self.tasks.lock().unwrap();
        let out = {
            let task = tasks.get_mut(tid)?;
            let mut stamp: Option<i64> = None;
            for (k, v) in fields {
                // 关键：`extra` 是 `#[serde(flatten)]` 的兜底表，若把结构体自有字段名写进去，
                // 序列化时同一 key 会出现两次，下次启动 serde 直接报 duplicate field 整个文件
                // 解析失败 —— 必须按已知字段分派，未知字段才进 extra。
                match *k {
                    "status" => task.status = v.as_str().unwrap_or_default().to_string(),
                    "kind" => task.kind = v.as_str().unwrap_or_default().to_string(),
                    "object" => task.object = v.as_str().unwrap_or_default().to_string(),
                    "prompt" => task.prompt = v.as_str().unwrap_or_default().to_string(),
                    "result" => task.result = if v.is_null() { None } else { Some(v.clone()) },
                    "error" => task.error = if v.is_null() { None } else { Some(v.clone()) },
                    "created_at" => {
                        task.created_at = v.as_i64().unwrap_or(task.created_at);
                    }
                    "updated_at" => {
                        stamp = v.as_i64();
                    }
                    other => {
                        task.extra.insert(other.to_string(), v.clone());
                    }
                }
            }
            task.updated_at = stamp.unwrap_or_else(now_ts);
            task.clone()
        };
        let snapshot = tasks.clone();
        self.persist_tasks(&snapshot);
        Some(out)
    }

    /// 启动时把上一个进程遗留的排队/执行中任务标为失败（与 Python 版同名逻辑）。
    /// 这些任务的内存态上下文已经随进程消失，留在 queued/processing 只会让管理端永远转圈。
    pub fn fail_interrupted_tasks(&self) -> usize {
        let mut tasks = self.tasks.lock().unwrap();
        let mut n = 0usize;
        for t in tasks.values_mut() {
            if matches!(t.kind.as_str(), "image" | "video")
                && matches!(t.status.as_str(), "queued" | "processing")
            {
                t.status = "failed".into();
                t.error = Some(Value::String("服务重启中断了任务，请重新提交".into()));
                t.updated_at = now_ts();
                n += 1;
            }
        }
        if n > 0 {
            let snapshot = tasks.clone();
            drop(tasks);
            self.persist_tasks(&snapshot);
        }
        n
    }

    pub fn get_task(&self, tid: &str) -> Option<Task> {
        self.tasks.lock().unwrap().get(tid).cloned()
    }

    pub fn list_tasks(&self, limit: usize) -> Vec<Value> {
        let tasks = self.tasks.lock().unwrap();
        let mut items: Vec<&Task> = tasks.values().collect();
        items.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        items
            .into_iter()
            .take(limit)
            .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
            .collect()
    }

    /// 队列准入用：统计处于 queued/processing 的同类任务数。
    pub fn active_task_count(&self, kind: &str) -> usize {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.kind == kind && matches!(t.status.as_str(), "queued" | "processing"))
            .count()
    }

    pub fn find_task_by_extra(&self, key: &str, value: &Value) -> Option<Task> {
        self.tasks
            .lock()
            .unwrap()
            .values()
            .find(|t| t.extra.get(key) == Some(value))
            .cloned()
    }

    pub fn delete_task(&self, tid: &str) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        let removed = tasks.remove(tid).is_some();
        if removed {
            self.persist_tasks(&tasks);
        }
        removed
    }

    pub fn clear_tasks(&self, keep: usize) -> usize {
        let mut tasks = self.tasks.lock().unwrap();
        let mut items: Vec<(i64, String)> = tasks
            .values()
            .map(|t| (t.created_at, t.id.clone()))
            .collect();
        items.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
        let keep_ids: Vec<String> = items.into_iter().take(keep).map(|(_, id)| id).collect();
        let before = tasks.len();
        tasks.retain(|k, _| keep_ids.contains(k));
        let removed = before - tasks.len();
        self.persist_tasks(&tasks);
        removed
    }
}

#[derive(Default)]
pub struct AccountPatch {
    pub label: Option<String>,
    pub enabled: Option<bool>,
    pub ok: Option<Option<bool>>,
    pub note: Option<String>,
    pub proxy: Option<Option<ProxyCfg>>,
    pub proxy_status: Option<Value>,
    pub quota: Option<Value>,
    pub checked_at: Option<i64>,
    pub synced_at: Option<i64>,
    pub last_keepalive: Option<i64>,
    pub expiry_anchor: Option<i64>,
    pub cookies: Option<BTreeMap<String, String>>,
    pub cookies_exp: Option<BTreeMap<String, i64>>,
}

pub fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn truncate_chars(s: &str, limit: usize) -> String {
    if s.chars().count() <= limit {
        return s.to_string();
    }
    s.chars().take(limit).collect()
}
