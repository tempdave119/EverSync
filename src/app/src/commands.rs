//! Tauri commands：UI ↔ 引擎的薄适配层（design.md §3）。
//!
//! 任务创建管线（FR-06/07/10/35/40）：生成 task_id → 写目的地 task.json
//! →（加密任务）生成 MK 并包裹写 keys.bin →（记住口令）进 Keychain
//! → 登记本地注册表。任一步失败即中止并向 UI 报错，不留半建任务。

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::Manager;

use eversync_core::crypto::MasterKey;
use eversync_core::keys::TaskKeys;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::s3::{S3Config, S3Credentials, S3Store};
use eversync_core::store::Storage;
use eversync_core::task::{generate_task_id, TaskManifest};
use eversync_core::task_registry::{
    validate_source_dir, Destination, RetentionPolicy, TaskEntry, TaskRegistry,
};

use crate::logging::Logger;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskParams {
    name: String,
    source_path: String,
    destination: DestinationParams,
    excludes: Vec<String>,
    encryption: bool,
    /// 加密任务必须提供口令（MVP：密钥文件凭据后续迭代接入，core 已就绪）。
    password: Option<String>,
    remember_password: bool,
    /// 后台自动同步（FR-02，默认由 UI 勾选）。
    #[serde(default)]
    auto_sync: bool,
}

/// 向导提交的目的地参数（FR-12）：S3 变体含凭证，只在此链路里流转、落 Keychain。
/// `rename_all` 只管变体名，不管变体字段名——字段另需 `rename_all_fields`，
/// 否则前端发的 `accessKey` 会被当成缺失字段。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DestinationParams {
    Local {
        path: String,
    },
    S3 {
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(default)]
        prefix: String,
        access_key: String,
        secret_key: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskResult {
    task_id: String,
    /// 能力降级等非致命提示（FR-14），UI 创建后展示。
    warnings: Vec<String>,
}

/// S3 桶内任务前缀：`<用户前缀>/<task_id>`（任务隔离，FR-13）。
/// 注册表存用户原始前缀，派生拼接收敛在此处。
fn s3_task_prefix(user_prefix: &str, task_id: &str) -> String {
    let trimmed = user_prefix.trim().trim_matches('/');
    if trimmed.is_empty() {
        task_id.to_string()
    } else {
        format!("{trimmed}/{task_id}")
    }
}

/// 注册表路径：`Application Support/EverSync/tasks.json`（design.md §3 本地状态）。
fn registry_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法定位应用数据目录：{e}"))?;
    Ok(dir.join("tasks.json"))
}

/// 菜单栏摘要用：读取任务注册表（读失败视为空表，不阻断菜单构建）。
pub(crate) fn load_registry_tasks(app: &tauri::AppHandle) -> Result<Vec<TaskEntry>, String> {
    let registry = TaskRegistry::new(registry_path(app)?);
    registry.load().map_err(|e| e.to_string())
}

/// 应用日志器：`app_data_dir/logs`；定位失败退到临时目录（日志是旁路，绝不阻塞主链路）。
pub(crate) fn app_logger(app: &tauri::AppHandle) -> Logger {
    let dir = app
        .path()
        .app_data_dir()
        .map(|d| d.join("logs"))
        .unwrap_or_else(|_| std::env::temp_dir().join("eversync-logs"));
    Logger::new(dir)
}

/// 同步历史目录（`Application Support/EverSync/history`）。
fn history_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法定位应用数据目录：{e}"))?;
    Ok(dir.join("history"))
}

/// 记一轮同步历史（FR-32）：失败只记日志，不影响同步结果。
fn record_history(handle: &tauri::AppHandle, task_id: &str, stats: &RoundStats) {
    let dir = match history_dir(handle) {
        Ok(d) => d,
        Err(e) => {
            app_logger(handle).warn(&format!("同步历史目录不可用（{task_id}）：{e}"));
            return;
        }
    };
    let rec = crate::history::HistoryRecord {
        at: now_secs(),
        scanned_files: stats.scanned_files,
        changed_files: stats.changed_files,
        unchanged_files: stats.unchanged_files,
        uploaded_blocks: stats.uploaded_blocks,
        uploaded_bytes: stats.uploaded_bytes,
        failed_count: stats.failed.len(),
        snapshot: stats.snapshot_name.clone(),
    };
    if let Err(e) = crate::history::append(&dir, task_id, &rec) {
        app_logger(handle).warn(&format!("写入同步历史失败（{task_id}）：{e}"));
    }
}

/// 读取最近若干轮同步记录（FR-32）：最新的在前。
#[tauri::command]
pub fn list_sync_history(
    app: tauri::AppHandle,
    task_id: String,
    limit: Option<usize>,
) -> Result<Vec<crate::history::HistoryRecord>, String> {
    // task_id 会拼进文件名：复用布局校验，杜绝路径穿越
    TaskLayout::new(&task_id).map_err(|e| e.to_string())?;
    let dir = history_dir(&app)?;
    crate::history::read(&dir, &task_id, limit.unwrap_or(20).min(200))
        .map_err(|e| format!("读取同步历史失败：{e}"))
}

/// 事件广播失败必须留痕：静默失败会让 UI 永久停在「同步中」，且现场无从定位。
fn emit_ui(handle: &tauri::AppHandle, ev: UiEvent) {
    if let Err(e) = handle.emit("engine-event", ev) {
        app_logger(handle).error(&format!("[engine-event] 广播失败：{e}"));
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[tauri::command]
pub fn create_task(
    app: tauri::AppHandle,
    params: CreateTaskParams,
) -> Result<CreateTaskResult, String> {
    if params.name.trim().is_empty() {
        return Err("任务名称不能为空".into());
    }
    validate_source_dir(&params.source_path).map_err(|e| e.to_string())?;
    let password = if params.encryption {
        let pw = params
            .password
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or("加密任务需要设置口令")?;
        if pw.chars().count() < 8 {
            return Err("口令至少 8 个字符".into());
        }
        Some(pw.to_string())
    } else {
        None
    };

    // 目的地任务子树：随机 task_id 天然防冲突；布局/清单/凭据包裹逐项落盘
    let task_id = generate_task_id();
    let layout = TaskLayout::new(&task_id).map_err(|e| e.to_string())?;
    let mut warnings = Vec::new();

    let (store, destination): (Box<dyn Storage>, Destination) = match &params.destination {
        DestinationParams::Local { path } => {
            if !std::path::Path::new(path).is_dir() {
                return Err(format!("目的地目录不存在或不是目录：{path}"));
            }
            let store = LocalDirStore::new(path).map_err(|e| e.to_string())?;
            (Box::new(store), Destination::Local { path: path.clone() })
        }
        DestinationParams::S3 {
            endpoint,
            region,
            bucket,
            prefix,
            access_key,
            secret_key,
        } => {
            let endpoint = endpoint.trim();
            let region = region.trim();
            let bucket = bucket.trim();
            if endpoint.is_empty() || region.is_empty() || bucket.is_empty() {
                return Err("S3 目的地需要填写 endpoint / region / bucket".into());
            }
            if access_key.trim().is_empty() || secret_key.is_empty() {
                return Err("S3 目的地需要填写 Access Key 与 Secret Key".into());
            }
            let config = S3Config {
                endpoint: endpoint.to_string(),
                region: region.to_string(),
                bucket: bucket.to_string(),
                prefix: s3_task_prefix(prefix, &task_id),
            };
            // 构造即做连接与能力自检（FR-14）：连不上 / 凭证错在这里暴露
            let store = S3Store::new(
                config,
                S3Credentials::new(access_key.trim(), secret_key.clone()),
            )
            .map_err(|e| format!("S3 连接自检失败：{e}"))?;
            if !store.capabilities().conditional_put {
                warnings.push(
                    "该服务不支持条件写（If-None-Match 被忽略）：多写者检测降级，请确保同一任务只在一台机器上运行"
                        .to_string(),
                );
            }
            // 凭证落 Keychain；失败即中止（此时尚未在目的地写入任何对象）
            eversync_platform::keychain::save_s3_credentials(&task_id, access_key.trim(), secret_key)
                .map_err(|e| format!("S3 凭证保存到 Keychain 失败：{e}"))?;
            (
                Box::new(store),
                Destination::S3 {
                    endpoint: endpoint.to_string(),
                    region: region.to_string(),
                    bucket: bucket.to_string(),
                    prefix: prefix.trim().trim_matches('/').to_string(),
                },
            )
        }
    };

    if params.auto_sync {
        if let Err(e) = app
            .state::<crate::auto_sync::AutoSync>()
            .start(&app, &task_id, &params.source_path)
        {
            app_logger(&app).warn(&format!("自动同步启动失败（{task_id}）：{e}"));
        }
    }

    let manifest = TaskManifest::new(&task_id, env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    manifest.save(store.as_ref(), &layout).map_err(|e| e.to_string())?;

    if let Some(pw) = &password {
        let mk = MasterKey::generate();
        let keys = TaskKeys::create(&mk, Some(pw), None).map_err(|e| e.to_string())?;
        store
            .put(&layout.task_keys_key(), keys.to_json().map_err(|e| e.to_string())?.as_bytes())
            .map_err(|e| e.to_string())?;
    }

    if params.encryption && params.remember_password {
        // 口令进 Keychain 失败不回滚任务：UI 提示后可重试或改手动输入（FR-40 只要求不落明文）
        if let Err(e) = eversync_platform::keychain::save_password(&task_id, password.as_deref().expect("已校验")) {
            return Err(format!("任务已创建，但口令保存到 Keychain 失败：{e}"));
        }
    }

    app_logger(&app).info(&format!(
        "创建任务 {}（{}）：{} → {:?}{}",
        params.name,
        task_id,
        params.source_path,
        destination,
        if params.encryption { "（加密）" } else { "" }
    ));

    let registry = TaskRegistry::new(registry_path(&app)?);
    registry
        .add(TaskEntry {
            task_id: task_id.clone(),
            name: params.name,
            source_path: params.source_path,
            destination,
            excludes: params.excludes,
            encryption: params.encryption,
            password_in_keychain: params.encryption && params.remember_password,
            auto_sync: params.auto_sync,
            paused: false,
            retention: RetentionPolicy::default(),
            created_at: now_secs(),
        })
        .map_err(|e| e.to_string())?;

    app_logger(&app).info(&format!("自动同步已启用：{task_id}"));

    crate::tray::refresh(&app);

    // 新建后立即用内存口令同步一次：不读 Keychain（避免首次系统授权弹窗把首轮卡住），
    // 用户创建完就能看到备份开始。
    if let Err(e) = start_sync_with_keys(&app, &task_id, password.clone(), None, true) {
        app_logger(&app).warn(&format!("创建后首次同步未启动（{task_id}）：{e}"));
    }

    Ok(CreateTaskResult { task_id, warnings })
}

/// 按任务目的地构造存储后端：本地目录直接用；S3 从 Keychain 取凭证并自检。
/// S3 每次构造都会写两次探测对象再做一次清理——同步/恢复是低频手动操作，代价可接受。
fn task_store(entry: &TaskEntry) -> Result<Box<dyn Storage>, String> {
    match &entry.destination {
        Destination::Local { path } => {
            let store = LocalDirStore::new(path).map_err(|e| e.to_string())?;
            Ok(Box::new(store))
        }
        Destination::S3 {
            endpoint,
            region,
            bucket,
            prefix,
        } => {
            let (ak, sk) = eversync_platform::keychain::load_s3_credentials(&entry.task_id)
                .map_err(|e| format!("读取 S3 凭证失败：{e}"))?;
            let store = S3Store::new(
                S3Config {
                    endpoint: endpoint.clone(),
                    region: region.clone(),
                    bucket: bucket.clone(),
                    prefix: s3_task_prefix(prefix, &entry.task_id),
                },
                S3Credentials::new(ak, sk),
            )
            .map_err(|e| e.to_string())?;
            Ok(Box::new(store))
        }
    }
}

/// 任务条目的 UI 投影：camelCase 序列化（Tauri 前端约定），
/// 注册表文件仍保持 snake_case 内部格式，两者解耦。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskEntryDto {
    task_id: String,
    name: String,
    source_path: String,
    destination: Destination,
    excludes: Vec<String>,
    encryption: bool,
    password_in_keychain: bool,
    auto_sync: bool,
    paused: bool,
    retention: RetentionPolicy,
    created_at: u64,
}

impl From<TaskEntry> for TaskEntryDto {
    fn from(t: TaskEntry) -> Self {
        Self {
            task_id: t.task_id,
            name: t.name,
            source_path: t.source_path,
            destination: t.destination,
            excludes: t.excludes,
            encryption: t.encryption,
            password_in_keychain: t.password_in_keychain,
            auto_sync: t.auto_sync,
            paused: t.paused,
            retention: t.retention,
            created_at: t.created_at,
        }
    }
}

#[tauri::command]
pub fn list_tasks(app: tauri::AppHandle) -> Result<Vec<TaskEntryDto>, String> {
    let registry = TaskRegistry::new(registry_path(&app)?);
    Ok(registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(TaskEntryDto::from)
        .collect())
}

/// 调试与「目的地失联」诊断用：报告应用数据目录实际位置（不含任何凭据）。
#[tauri::command]
pub fn app_data_dir(app: tauri::AppHandle) -> Result<String, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法定位应用数据目录：{e}"))?;
    if let Err(e) = fs::create_dir_all(&dir) {
        return Err(format!("创建数据目录失败（{}）：{e}", dir.display()));
    }
    Ok(dir.to_string_lossy().into_owned())
}

// ---------- 7.3 手动触发同步（design.md §9 事件流） ----------

use std::sync::Mutex;

use tauri::{Emitter, State};

use eversync_core::block::BlockKeys;
use eversync_core::chunker::FixedChunker;
use eversync_core::engine::events::EngineEvent;
use eversync_core::engine::round::{sync_round_cancellable, RoundError, RoundStats};
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::index::Index;
use eversync_core::keys::Credential;

/// 运行中任务表：task_id → 取消标志（FR-47）。
/// 同任务不允许并发轮次（head 条件写会误判多写者）。
#[derive(Default)]
pub struct RunningTasks(Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>);

impl RunningTasks {
    /// 占位；已在运行返回 None（防重入）。返回的 flag 交给轮次线程检查。
    fn try_begin(&self, task_id: &str) -> Option<Arc<AtomicBool>> {
        let mut map = self.0.lock().unwrap();
        if map.contains_key(task_id) {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(task_id.to_string(), flag.clone());
        Some(flag)
    }

    fn finish(&self, task_id: &str) {
        self.0.lock().unwrap().remove(task_id);
    }

    fn is_running(&self, task_id: &str) -> bool {
        self.0.lock().unwrap().contains_key(task_id)
    }

    /// 置位取消标志；返回是否确有运行中的任务。
    fn cancel(&self, task_id: &str) -> bool {
        match self.0.lock().unwrap().get(task_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    fn ids(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

/// 主密钥内存缓存（**与进程生命周期一致**，不做 TTL）：
/// 未签名构建每次访问钥匙串都可能要求授权——缓存让同一进程只读一次 Keychain，
/// 自动同步轮次不再反复弹窗。进程退出即失效，不落盘；不设过期，
/// 常驻进程（菜单栏不退出）不会在运行中途重新打扰用户。
#[derive(Default)]
pub struct UnlockCache(Mutex<std::collections::HashMap<String, [u8; eversync_core::crypto::KEY_LEN]>>);

/// 同步状态快照（内存态）：前端轮询兜底用——即使事件通道异常，
/// 也能看到「是否在跑 / 最近一轮结果」，不依赖 Tauri 事件到达。
#[derive(Default)]
pub struct SyncStatus(Mutex<std::collections::HashMap<String, StoredStatus>>);

#[derive(Clone)]
struct StoredStatus {
    running: bool,
    message: String,
    stats: Option<RoundStatsDto>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatusDto {
    task_id: String,
    running: bool,
    message: String,
    stats: Option<RoundStatsDto>,
}

impl SyncStatus {
    fn set_running(&self, task_id: &str, running: bool, message: &str, stats: Option<RoundStatsDto>) {
        self.0.lock().unwrap().insert(
            task_id.to_string(),
            StoredStatus {
                running,
                message: message.to_string(),
                stats,
            },
        );
    }

    fn all(&self) -> Vec<SyncStatusDto> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| SyncStatusDto {
                task_id: k.clone(),
                running: v.running,
                message: v.message.clone(),
                stats: v.stats.clone(),
            })
            .collect()
    }
}

impl UnlockCache {
    fn get(&self, task_id: &str) -> Option<[u8; eversync_core::crypto::KEY_LEN]> {
        self.0.lock().unwrap().get(task_id).copied()
    }

    /// 本进程是否尚未解锁该任务（托盘「待解锁」状态用）。
    pub(crate) fn is_locked(&self, task_id: &str) -> bool {
        self.get(task_id).is_none()
    }

    fn put(&self, task_id: &str, mk: &MasterKey) {
        self.0.lock().unwrap().insert(task_id.to_string(), *mk.as_bytes());
    }

    fn clear(&self, task_id: &str) {
        self.0.lock().unwrap().remove(task_id);
    }
}

/// UI 侧事件负载（design §9：UI 与同步历史同一事件流）。
/// `rename_all` 只管变体名，不管变体字段名——字段另需 `rename_all_fields`，
/// 否则前端拿到的是 `task_id` 而非 `taskId`，所有进度都会写进 `runtime[undefined]`。
#[derive(Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum UiEvent {
    ScanStart { task_id: String },
    ScanDone { task_id: String, total_files: u64, total_bytes: u64 },
    FileProgress { task_id: String, rel_path: String, bytes_read: u64 },
    FileDone { task_id: String, rel_path: String, size: u64 },
    FileFailed { task_id: String, rel_path: String, reason: String },
    RoundDone { task_id: String, stats: RoundStatsDto },
    RoundError { task_id: String, message: String },
    /// 准备阶段（建存储 / 解锁，可能等待系统钥匙串授权）。
    Preparing { task_id: String },
    // ---- 恢复过程（design §8.1）----
    RestoreProgress { task_id: String, rel_path: String, bytes_written: u64 },
    FileRestored { task_id: String, rel_path: String },
    FileRestoreFailed { task_id: String, rel_path: String, reason: String },
    RestoreDone { task_id: String, stats: RestoreStatsDto },
}

/// RoundStats 的 JSON 形态（core 结构不派生 Serialize，薄转换层）。
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RoundStatsDto {
    scanned_files: usize,
    changed_files: usize,
    unchanged_files: usize,
    removed_files: usize,
    failed: Vec<(String, String)>,
    uploaded_blocks: usize,
    overwritten_blocks: usize,
    snapshot_name: Option<String>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreStatsDto {
    total_files: usize,
    restored: usize,
    verified: usize,
    mismatched: Vec<String>,
    failed: Vec<(String, String)>,
    /// 用户中途取消（FR-47）
    cancelled: bool,
}

fn restore_stats_dto(s: &eversync_core::engine::restore::RestoreStats) -> RestoreStatsDto {
    RestoreStatsDto {
        total_files: s.total_files,
        restored: s.restored,
        verified: s.verified,
        mismatched: s.mismatched.clone(),
        failed: s.failed.clone(),
        cancelled: s.cancelled,
    }
}

fn stats_dto(s: &RoundStats) -> RoundStatsDto {
    RoundStatsDto {
        scanned_files: s.scanned_files,
        changed_files: s.changed_files,
        unchanged_files: s.unchanged_files,
        removed_files: s.removed_files,
        failed: s.failed.iter().map(|f| (f.rel_path.clone(), f.reason.clone())).collect(),
        uploaded_blocks: s.uploaded_blocks,
        overwritten_blocks: s.overwritten_blocks,
        snapshot_name: s.snapshot_name.clone(),
    }
}

/// 解出任务块密钥：加密任务从目的地 keys.bin 读包裹，用口令（UI 传入或 Keychain）解锁。
/// 凭据来源：显式口令 → 密钥文件 → Keychain 记住的口令（FR-35 任一凭据）。
fn credential_from_inputs(
    task_id: &str,
    password: Option<&str>,
    keyfile_path: Option<&str>,
    allow_keychain: bool,
) -> Result<Credential, String> {
    if let Some(pw) = password.map(str::trim).filter(|p| !p.is_empty()) {
        return Ok(Credential::Password(pw.to_string()));
    }
    if let Some(path) = keyfile_path.map(str::trim).filter(|p| !p.is_empty()) {
        let bytes = fs::read(path).map_err(|e| format!("读取密钥文件失败（{path}）：{e}"))?;
        return Ok(Credential::KeyFile(bytes));
    }
    if !allow_keychain {
        // 自动同步不读系统钥匙串：未签名构建会反复弹授权，且无人值守无法响应
        return Err("需要口令解锁：请在任务行点「立即同步」输入口令（自动同步不读取系统钥匙串）".into());
    }
    let saved = eversync_platform::keychain::load_password(task_id)
        .map_err(|e| format!("读取 Keychain 口令失败：{e}"))?;
    Ok(Credential::Password(saved))
}

/// 读取并解析任务 keys.bin（结构明文，凭据包裹值均为密文）。
fn read_task_keys(store: &dyn Storage, layout: &TaskLayout) -> Result<TaskKeys, String> {
    let raw = store
        .get(&layout.task_keys_key())
        .map_err(|e| format!("读取 keys.bin 失败：{e}"))?;
    TaskKeys::from_json(std::str::from_utf8(&raw).map_err(|_| "keys.bin 不是合法 UTF-8")?)
        .map_err(|e| e.to_string())
}

/// 原子覆写 keys.bin（凭据变更的统一落盘口，FR-39）。
fn write_task_keys(store: &dyn Storage, layout: &TaskLayout, keys: &TaskKeys) -> Result<(), String> {
    store
        .put(
            &layout.task_keys_key(),
            keys.to_json().map_err(|e| e.to_string())?.as_bytes(),
        )
        .map_err(|e| format!("写入 keys.bin 失败：{e}"))
}

fn unlock_keys(
    store: &dyn Storage,
    layout: &TaskLayout,
    task_id: &str,
    password: Option<&str>,
    keyfile_path: Option<&str>,
    cache: &UnlockCache,
    allow_keychain: bool,
) -> Result<BlockKeys, String> {
    // 缓存命中直接复用主密钥，避免再次访问钥匙串（自动同步轮次不再反复弹授权）
    if let Some(mk_bytes) = cache.get(task_id) {
        return Ok(BlockKeys::from_master(&MasterKey::from_bytes(&mk_bytes)));
    }
    let keys = read_task_keys(store, layout)?;
    let credential = credential_from_inputs(task_id, password, keyfile_path, allow_keychain)?;
    let mk = keys.unlock(&credential).map_err(|e| e.to_string())?;
    cache.put(task_id, &mk);
    Ok(BlockKeys::from_master(&mk))
}

/// 手动触发一轮同步（UI 入口）。
#[tauri::command]
pub fn sync_task(
    app: tauri::AppHandle,
    task_id: String,
    password: Option<String>,
    keyfile_path: Option<String>,
) -> Result<(), String> {
    start_sync_with_keys(&app, &task_id, password, keyfile_path, true)
}

/// 同步统一入口（手动 / 自动触发共用）：后台线程执行，过程经 `engine-event` 广播。
/// 同任务运行中即拒绝（重入会让 head 条件写误判为多写者）。
/// 自动同步入口：不允许读系统钥匙串（无人值守，避免授权弹窗卡住）。
pub(crate) fn start_sync_auto(app: &tauri::AppHandle, task_id: &str) -> Result<(), String> {
    start_sync_with_keys(app, task_id, None, None, false)
}

/// 同步线程占位守卫：正常结束、提前返回或 panic 都会释放 RunningTasks，
/// 避免一次异常把任务永久锁在「同步中」。
struct RunningGuard {
    app: tauri::AppHandle,
    task_id: String,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.app.state::<RunningTasks>().finish(&self.task_id);
    }
}

/// 同步统一入口（手动 / 自动触发共用）。
///
/// 主线程只做防重入占位与注册表检查，随后立即返回；建存储、解锁（可能触发
/// Keychain 授权弹窗）、打开索引与整轮同步都在后台线程完成——未响应的授权
/// 弹窗不应让命令挂起、把任务永久锁在「同步中」。
pub(crate) fn start_sync_with_keys(
    app: &tauri::AppHandle,
    task_id: &str,
    password: Option<String>,
    keyfile_path: Option<String>,
    allow_keychain: bool,
) -> Result<(), String> {
    let task_id = task_id.to_string();
    let running = app.state::<RunningTasks>();
    let cancel = match running.try_begin(&task_id) {
        Some(flag) => flag,
        None => return Err("该任务正在同步中".into()),
    };

    // 轻量检查失败要归还占位
    let loaded = (|| -> Result<TaskEntry, String> {
        let registry = TaskRegistry::new(registry_path(app)?);
        registry
            .load()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|t| t.task_id == task_id)
            .ok_or_else(|| format!("任务不存在：{task_id}"))
    })();
    let entry = match loaded {
        Ok(e) => e,
        Err(e) => {
            running.finish(&task_id);
            return Err(e);
        }
    };
    if entry.paused {
        running.finish(&task_id);
        return Err("任务已暂停：先恢复任务再同步".into());
    }

    app_logger(app).info(&format!("开始同步任务 {}（{}）", entry.name, entry.task_id));
    crate::tray::record_health(app, &entry.task_id, crate::tray::HealthStatus::Running, "");

    // 准备阶段兜底：60s 内未进入扫描（多半卡在系统授权弹窗）→ 释放占位并提示。
    // 只看「扫描是否开始」，不误伤正在上传的大目录轮次。
    let scan_started = Arc::new(AtomicBool::new(false));
    {
        let handle = app.clone();
        let task_id = entry.task_id.clone();
        let started = scan_started.clone();
        std::thread::spawn(move || {
            for _ in 0..120 {
                std::thread::sleep(Duration::from_millis(500));
                if started.load(Ordering::SeqCst) {
                    return;
                }
                let running = handle.state::<RunningTasks>();
                if !running.is_running(&task_id) {
                    return;
                }
            }
            if !started.load(Ordering::SeqCst) {
                handle.state::<RunningTasks>().finish(&task_id);
                crate::tray::record_health(&handle, &task_id, crate::tray::HealthStatus::Error, "同步准备超时");
                handle
                    .state::<SyncStatus>()
                    .set_running(&task_id, false, "同步准备超时（可能在等待系统钥匙串授权）", None);
                emit_ui(
                    &handle,
                    UiEvent::RoundError {
                        task_id,
                        message: "同步准备超时（可能在等待系统钥匙串授权）。请检查系统弹窗：选择「始终允许」后可正常同步，取消授权则重试。"
                            .into(),
                    },
                );
            }
        });
    }

    let handle = app.clone();
    let started_flag = scan_started.clone();
    std::thread::spawn(move || {
        let _guard = RunningGuard {
            app: handle.clone(),
            task_id: entry.task_id.clone(),
        };
        let logger = app_logger(&handle);
        handle
            .state::<SyncStatus>()
            .set_running(&entry.task_id, true, "同步进行中…", None);
        emit_ui(&handle, UiEvent::Preparing { task_id: entry.task_id.clone() });

        // 准备阶段：建存储（S3 含能力自检）、解锁（Keychain 可能弹授权）、打开索引
        let prepared = (|| -> Result<_, String> {
            let store = task_store(&entry)?;
            let layout = TaskLayout::new(&entry.task_id).map_err(|e| e.to_string())?;
            let keys = if entry.encryption {
                let cache = handle.state::<UnlockCache>();
                Some(unlock_keys(
                    store.as_ref(),
                    &layout,
                    &entry.task_id,
                    password.as_deref(),
                    keyfile_path.as_deref(),
                    &cache,
                    allow_keychain,
                )?)
            } else {
                None
            };
            let state_dir = registry_path(&handle)?
                .parent()
                .expect("注册表必有父目录")
                .to_path_buf();
            let index = Index::open(&state_dir.join("index").join(format!("{}.db", entry.task_id)))
                .map_err(|e| e.to_string())?;
            let excludes = ExcludeRules::new(&entry.excludes).map_err(|e| e.to_string())?;
            Ok((store, layout, keys, index, excludes))
        })();

        let (store, layout, keys, index, excludes) = match prepared {
            Ok(p) => {
                // 自愈：用户手动输入的口令解锁成功且任务标记「记住口令」→ 更新 Keychain，
                // 避免下次启动自动解锁时用到已失效的旧口令。
                if let Some(pw) = password.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                    if entry.password_in_keychain {
                        if let Err(e) = eversync_platform::keychain::save_password(&entry.task_id, pw) {
                            logger.warn(&format!("更新 Keychain 口令失败（{}）：{e}", entry.task_id));
                        }
                    }
                }
                p
            }
            Err(e) => {
                logger.error(&format!("同步启动失败 {}：{e}", entry.task_id));
                handle
                    .state::<SyncStatus>()
                    .set_running(&entry.task_id, false, &format!("启动失败：{e}"), None);
                crate::tray::record_health(&handle, &entry.task_id, crate::tray::HealthStatus::Error, &e);
                emit_ui(
                    &handle,
                    UiEvent::RoundError { task_id: entry.task_id.clone(), message: e },
                );
                return;
            }
        };

        let finish = |handle: &tauri::AppHandle, ev: UiEvent| {
            emit_ui(handle, ev);
        };
        let tid = entry.task_id.clone();
        let emit_cb = |e: EngineEvent<'_>| {
            let ev = match e {
                EngineEvent::ScanStart => {
                    started_flag.store(true, Ordering::SeqCst);
                    UiEvent::ScanStart { task_id: tid.clone() }
                }
                EngineEvent::ScanDone { total_files, total_bytes } => {
                    UiEvent::ScanDone { task_id: tid.clone(), total_files, total_bytes }
                }
                EngineEvent::FileProgress { rel_path, bytes_read } => {
                    UiEvent::FileProgress { task_id: tid.clone(), rel_path: rel_path.into(), bytes_read }
                }
                EngineEvent::FileDone { rel_path, size } => {
                    UiEvent::FileDone { task_id: tid.clone(), rel_path: rel_path.into(), size }
                }
                EngineEvent::FileFailed { rel_path, reason } => {
                    UiEvent::FileFailed { task_id: tid.clone(), rel_path: rel_path.into(), reason: reason.into() }
                }
                // 恢复事件不该出现在同步轮里；忽略以保持类型完备
                _ => return,
            };
            emit_ui(&handle, ev);
        };

        let chunker = FixedChunker::default();
        let result = sync_round_cancellable(
            std::path::Path::new(&entry.source_path),
            &excludes,
            store.as_ref(),
            &layout,
            keys.as_ref(),
            &chunker,
            &index,
            Some(&emit_cb),
            Some(cancel.as_ref()),
        );

        match result {
            Ok(stats) => {
                logger.info(&format!(
                    "同步完成 {}：扫描 {} 变更 {} 未变 {} 移除 {} 上传块 {} 失败 {} 快照 {:?}",
                    entry.task_id,
                    stats.scanned_files,
                    stats.changed_files,
                    stats.unchanged_files,
                    stats.removed_files,
                    stats.uploaded_blocks,
                    stats.failed.len(),
                    stats.snapshot_name
                ));
                crate::tray::record_health(&handle, &entry.task_id, crate::tray::HealthStatus::Ok, "");
                handle.state::<SyncStatus>().set_running(
                    &entry.task_id,
                    false,
                    "",
                    Some(stats_dto(&stats)),
                );
                // 先报完成，再跑 GC（GC 可能扫大量块，不应阻塞「同步完成」反馈）
                finish(
                    &handle,
                    UiEvent::RoundDone {
                        task_id: entry.task_id.clone(),
                        stats: stats_dto(&stats),
                    },
                );
                record_history(&handle, &entry.task_id, &stats);
                // 快照保留策略 + GC（FR-27 / T-06）：每 24h 至多一次，失败只记日志
                maybe_collect_garbage(
                    store.as_ref(),
                    &layout,
                    keys.as_ref(),
                    entry.retention,
                    &logger,
                    &entry.task_id,
                );
            }
            Err(RoundError::Cancelled) => {
                logger.info(&format!("同步已取消 {}：本轮 head 未提交，已写块下轮复用", entry.task_id));
                crate::tray::record_health(
                    &handle,
                    &entry.task_id,
                    crate::tray::HealthStatus::Cancelled,
                    "",
                );
                handle.state::<SyncStatus>().set_running(&entry.task_id, false, "已取消", None);
                finish(
                    &handle,
                    UiEvent::RoundError {
                        task_id: entry.task_id.clone(),
                        message: "已取消本轮同步：快照未提交，已上传的块会在下轮复用。".into(),
                    },
                )
            }
            Err(RoundError::HeadConflict(c)) => {
                logger.warn(&format!(
                    "head 提交冲突（疑似多写者，FR-20）任务 {}：expected={:?} actual={:?}",
                    entry.task_id, c.expected, c.actual
                ));
                crate::tray::record_health(
                    &handle,
                    &entry.task_id,
                    crate::tray::HealthStatus::Error,
                    "head 提交冲突（疑似多写者）",
                );
                handle.state::<SyncStatus>().set_running(
                    &entry.task_id,
                    false,
                    "head 提交冲突（疑似多写者）",
                    None,
                );
                finish(
                    &handle,
                    UiEvent::RoundError {
                        task_id: entry.task_id.clone(),
                        message: format!(
                            "head 提交冲突（疑似另一台设备在写此任务，FR-20）：{:?} 。任务已暂停，请确认后重试。",
                            c.actual
                        ),
                    },
                )
            }
            Err(RoundError::Fatal(e)) => {
                logger.error(&format!("同步失败 {}：{e}", entry.task_id));
                crate::tray::record_health(&handle, &entry.task_id, crate::tray::HealthStatus::Error, &e.to_string());
                handle
                    .state::<SyncStatus>()
                    .set_running(&entry.task_id, false, &format!("同步失败：{e}"), None);
                finish(
                    &handle,
                    UiEvent::RoundError {
                        task_id: entry.task_id.clone(),
                        message: e.to_string(),
                    },
                )
            }
        }
        // 占位释放由 RunningGuard 负责
    });

    Ok(())
}

/// 供前端调试：当前索引目录（诊断索引 / 注册表位置）。
#[tauri::command]
pub fn engine_state_dir(app: tauri::AppHandle) -> Result<String, String> {
    let dir = registry_path(&app)?.parent().expect("注册表必有父目录").to_path_buf();
    Ok(dir.join("index").to_string_lossy().into_owned())
}

// ---------- 7.4 恢复向导（design.md §8.1，FR-43~FR-46） ----------

use eversync_core::engine::restore::{deleted_files, list_snapshots, restore_snapshot_cancellable};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfoDto {
    obj_name: String,
    created_at: i64,
    parent: Option<String>,
    file_count: usize,
}

/// 列出任务可恢复快照（加密任务需解锁 keys.bin）。
#[tauri::command]
pub fn list_task_snapshots(
    app: tauri::AppHandle,
    task_id: String,
    password: Option<String>,
    keyfile_path: Option<String>,
) -> Result<Vec<SnapshotInfoDto>, String> {
    let (store, layout, keys) =
        load_task_storage_with_keys(&app, &task_id, password.as_deref(), keyfile_path.as_deref())?;
    let snaps = list_snapshots(store.as_ref(), &layout, keys.as_ref()).map_err(|e| e.to_string())?;
    Ok(snaps
        .into_iter()
        .map(|s| SnapshotInfoDto {
            obj_name: s.obj_name,
            created_at: s.created_at,
            parent: s.parent,
            file_count: s.file_count,
        })
        .collect())
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedFileDto {
    path: String,
    size: u64,
}

/// 列出某历史快照中有、当前版本已删除的文件（FR-29 虚拟回收站）。
#[tauri::command]
pub fn list_deleted_files(
    app: tauri::AppHandle,
    task_id: String,
    snapshot_name: String,
    password: Option<String>,
    keyfile_path: Option<String>,
) -> Result<Vec<DeletedFileDto>, String> {
    let (store, layout, keys) =
        load_task_storage_with_keys(&app, &task_id, password.as_deref(), keyfile_path.as_deref())?;
    let files = deleted_files(store.as_ref(), &layout, keys.as_ref(), &snapshot_name)
        .map_err(|e| e.to_string())?;
    Ok(files
        .into_iter()
        .map(|f| DeletedFileDto { path: f.path, size: f.size })
        .collect())
}

/// 任务存储三件套：目的地 store + 布局 +（加密任务）解出的块密钥。
pub(crate) fn load_task_storage(
    app: &tauri::AppHandle,
    task_id: &str,
    password: Option<&str>,
) -> Result<(Box<dyn Storage>, TaskLayout, Option<BlockKeys>), String> {
    load_task_storage_with_keys(app, task_id, password, None)
}

fn load_task_storage_with_keys(
    app: &tauri::AppHandle,
    task_id: &str,
    password: Option<&str>,
    keyfile_path: Option<&str>,
) -> Result<(Box<dyn Storage>, TaskLayout, Option<BlockKeys>), String> {
    let registry = TaskRegistry::new(registry_path(app)?);
    let entry = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    let store = task_store(&entry)?;
    let layout = TaskLayout::new(task_id).map_err(|e| e.to_string())?;
    let keys = if entry.encryption {
        let cache = app.state::<UnlockCache>();
        Some(unlock_keys(store.as_ref(), &layout, task_id, password, keyfile_path, &cache, true)?)
    } else {
        None
    };
    Ok((store, layout, keys))
}

/// 恢复指定快照到本地目标目录：后台线程执行，过程与统计经 `engine-event` 广播。
#[tauri::command]
pub fn restore_task(
    app: tauri::AppHandle,
    running: State<'_, RunningTasks>,
    task_id: String,
    snapshot_name: String,
    target_dir: String,
    overwrite: bool,
    password: Option<String>,
    keyfile_path: Option<String>,
    // 只恢复该子目录或单个文件（留空 = 整个快照）
    path_prefix: Option<String>,
) -> Result<(), String> {
    if target_dir.trim().is_empty() {
        return Err("恢复目标目录不能为空".into());
    }
    let cancel = match running.try_begin(&task_id) {
        Some(flag) => flag,
        None => return Err("该任务正在同步或恢复中".into()),
    };

    // 建存储/解锁失败也要释放占位，否则任务会永久停在「运行中」
    let (store, layout, keys) = match load_task_storage_with_keys(
        &app,
        &task_id,
        password.as_deref(),
        keyfile_path.as_deref(),
    ) {
        Ok(v) => v,
        Err(e) => {
            running.finish(&task_id);
            return Err(e);
        }
    };
    app_logger(&app).info(&format!(
        "开始恢复任务 {task_id}：快照 {snapshot_name} → {target_dir}"
    ));
    let handle = app.clone();
    let target = target_dir.clone();
    let tid = task_id.clone();

    std::thread::spawn(move || {
        let finish = |ev: UiEvent| {
            emit_ui(&handle, ev);
        };
        let t = tid.clone();
        let emit_cb = |e: EngineEvent<'_>| {
            let ev = match e {
                EngineEvent::RestoreProgress { rel_path, bytes_written } => UiEvent::RestoreProgress {
                    task_id: t.clone(),
                    rel_path: rel_path.into(),
                    bytes_written,
                },
                EngineEvent::FileRestored { rel_path } => {
                    UiEvent::FileRestored { task_id: t.clone(), rel_path: rel_path.into() }
                }
                EngineEvent::FileRestoreFailed { rel_path, reason } => UiEvent::FileRestoreFailed {
                    task_id: t.clone(),
                    rel_path: rel_path.into(),
                    reason: reason.into(),
                },
                // 同步事件不该出现在恢复轮里；忽略以保持类型完备
                _ => return,
            };
            emit_ui(&handle, ev);
        };

        let result = restore_snapshot_cancellable(
            store.as_ref(),
            &layout,
            keys.as_ref(),
            &snapshot_name,
            std::path::Path::new(&target),
            overwrite,
            path_prefix.as_deref(),
            Some(&emit_cb),
            Some(cancel.as_ref()),
        );

        let logger = app_logger(&handle);
        match result {
            Ok(stats) => {
                if stats.cancelled {
                    logger.info(&format!(
                        "恢复已取消 {}：已完成 {}/{}，其余未处理",
                        tid, stats.restored, stats.total_files
                    ));
                    crate::tray::record_health(
                        &handle,
                        &tid,
                        crate::tray::HealthStatus::Cancelled,
                        "",
                    );
                } else {
                    logger.info(&format!(
                        "恢复完成 {}：快照 {} 恢复 {}/{} 校验通过 {} 不符 {} 失败 {}",
                        tid,
                        snapshot_name,
                        stats.restored,
                        stats.total_files,
                        stats.verified,
                        stats.mismatched.len(),
                        stats.failed.len()
                    ));
                    crate::tray::record_health(&handle, &tid, crate::tray::HealthStatus::Ok, "");
                }
                finish(UiEvent::RestoreDone {
                    task_id: tid.clone(),
                    stats: restore_stats_dto(&stats),
                })
            }
            Err(e) => {
                // 非空目录拒绝（FR-45）等启动级错误
                logger.warn(&format!("恢复失败 {}：{e}", tid));
                crate::tray::record_health(
                    &handle,
                    &tid,
                    crate::tray::HealthStatus::Error,
                    "恢复失败",
                );
                finish(UiEvent::RoundError { task_id: tid.clone(), message: e.to_string() })
            }
        }

        handle.state::<RunningTasks>().finish(&tid);
    });

    Ok(())
}

// ---------- 10.2 日志导出（FR-34） ----------

/// 导出诊断包到用户选择目录：日志（脱敏）+ 任务注册表副本 + 环境摘要。
/// 不含 keys.bin / Keychain 内容 / 口令等凭据材料。
#[tauri::command]
pub fn export_diagnostics(app: tauri::AppHandle, target_dir: String) -> Result<String, String> {
    if target_dir.trim().is_empty() {
        return Err("导出目录不能为空".into());
    }
    let logger = app_logger(&app);
    let registry = registry_path(&app)?;
    let out = logger
        .export_diagnostics(
            std::path::Path::new(&target_dir),
            Some(&registry),
            env!("CARGO_PKG_VERSION"),
        )
        .map_err(|e| format!("导出诊断包失败：{e}"))?;
    let out_str = out.to_string_lossy().into_owned();
    logger.info(&format!("导出诊断包 → {out_str}"));
    Ok(out_str)
}

/// 编辑任务（FR-08 / wbs 17.3）：名称、源目录、排除规则。
/// 目的地与加密开关不可改：变更目的地等价于全量重传，切换加密等价于新建（D-05）。
#[tauri::command]
pub fn update_task(
    app: tauri::AppHandle,
    task_id: String,
    name: String,
    source_path: String,
    excludes: Vec<String>,
) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("任务名称不能为空".into());
    }
    validate_source_dir(&source_path).map_err(|e| e.to_string())?;
    ExcludeRules::new(&excludes).map_err(|e| e.to_string())?;

    let registry = TaskRegistry::new(registry_path(&app)?);
    let before = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    let source_changed = before.source_path != source_path;

    let entry = registry
        .update(&task_id, |t| {
            t.name = name.to_string();
            t.source_path = source_path.clone();
            t.excludes = excludes;
        })
        .map_err(|e| e.to_string())?;

    // 源目录变了：监听必须重建，否则会继续盯旧目录
    if source_changed && entry.auto_sync && !entry.paused {
        let auto = app.state::<crate::auto_sync::AutoSync>();
        auto.stop(&entry.task_id);
        if let Err(e) = auto.start(&app, &entry.task_id, &entry.source_path) {
            app_logger(&app).warn(&format!("编辑后重启监听失败（{}）：{e}", entry.task_id));
        }
    }
    app_logger(&app).info(&format!(
        "编辑任务 {}（{}）：源 {} → {}，排除 {} 条",
        entry.task_id,
        entry.name,
        before.source_path,
        entry.source_path,
        entry.excludes.len()
    ));
    crate::tray::refresh(&app);
    Ok(())
}

/// 更新快照保留策略（FR-27 / wbs 17.1）：只影响 GC，不触发同步。
#[tauri::command]
pub fn set_task_retention(
    app: tauri::AppHandle,
    task_id: String,
    policy: RetentionPolicy,
) -> Result<(), String> {
    // 0 值等价于「什么都不保留」，但 head 永远保留，语义混乱：直接拒绝
    match &policy {
        RetentionPolicy::Count { keep } if *keep == 0 => {
            return Err("保留数量至少为 1".into())
        }
        RetentionPolicy::Days { days } if *days == 0 => {
            return Err("保留天数至少为 1".into())
        }
        _ => {}
    }
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .update(&task_id, |t| t.retention = policy)
        .map_err(|e| e.to_string())?;
    app_logger(&app).info(&format!("更新保留策略 {}：{:?}", entry.task_id, entry.retention));
    crate::tray::refresh(&app);
    Ok(())
}

/// 切换任务的后台自动同步（FR-02）：落盘开关并启停监听；开启时立即补一轮增量。
#[tauri::command]
pub fn set_task_auto_sync(
    app: tauri::AppHandle,
    task_id: String,
    enabled: bool,
) -> Result<(), String> {
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .update(&task_id, |t| t.auto_sync = enabled)
        .map_err(|e| e.to_string())?;
    let auto = app.state::<crate::auto_sync::AutoSync>();
    if enabled {
        if entry.paused {
            return Err("任务已暂停：请先恢复任务再开启自动同步".into());
        }
        auto.start(&app, &entry.task_id, &entry.source_path)?;
        // 开启即补一轮（不等文件变化）；失败只记日志（可能正同步中 / 需口令）
        if let Err(e) = start_sync_auto(&app, &entry.task_id) {
            app_logger(&app).warn(&format!("自动同步开启时补扫跳过（{}）：{e}", entry.task_id));
        }
    } else {
        auto.stop(&task_id);
    }
    crate::tray::refresh(&app);
    Ok(())
}

/// 暂停 / 恢复任务（FR-23）：暂停期间停止自动同步（不自动写入），重启后保持；
/// 手动同步不受影响（用户明确动作）。
#[tauri::command]
pub fn set_task_paused(
    app: tauri::AppHandle,
    task_id: String,
    paused: bool,
) -> Result<(), String> {
    if app.state::<RunningTasks>().is_running(&task_id) {
        return Err("任务正在同步或恢复中，请稍后再切换暂停".into());
    }
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .update(&task_id, |t| t.paused = paused)
        .map_err(|e| e.to_string())?;
    let auto = app.state::<crate::auto_sync::AutoSync>();
    if paused {
        auto.stop(&task_id);
        app_logger(&app).info(&format!("任务已暂停：{}", entry.name));
    } else if entry.auto_sync {
        if let Err(e) = auto.start(&app, &entry.task_id, &entry.source_path) {
            app_logger(&app).warn(&format!("恢复自动同步失败（{}）：{e}", entry.name));
        }
        app_logger(&app).info(&format!("任务已恢复：{}", entry.name));
    }
    crate::tray::refresh(&app);
    Ok(())
}

// ---------- F-13 快照保留与 GC（FR-27 / T-06） ----------

/// 自动 GC：每 24h 至多一次（`gc/last-run` 节流）；失败只记日志，不影响同步结果。
fn maybe_collect_garbage(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    policy: RetentionPolicy,
    logger: &Logger,
    task_id: &str,
) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let last = store
        .get(&layout.gc_last_run_key())
        .ok()
        .and_then(|raw| String::from_utf8(raw).ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if now - last < 86_400 {
        return;
    }
    match eversync_core::engine::gc::collect_garbage(
        store,
        layout,
        keys,
        &policy,
        now,
        eversync_core::engine::gc::DEFAULT_GRACE_SECS,
    ) {
        Ok(stats) => {
            logger.info(&format!(
                "GC 完成（{task_id}）：现存快照 {}，新标记快照 {} / 孤儿块 {}，删除快照 {} / 孤儿块 {}",
                stats.kept_snapshots,
                stats.snapshots_marked,
                stats.blocks_marked,
                stats.snapshots_deleted,
                stats.blocks_deleted
            ));
            let _ = store.put(&layout.gc_last_run_key(), now.to_string().as_bytes());
        }
        Err(e) => logger.warn(&format!("GC 失败（{task_id}）：{e}")),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcStatsDto {
    kept_snapshots: usize,
    snapshots_marked: usize,
    snapshots_deleted: usize,
    blocks_marked: usize,
    blocks_deleted: usize,
}

/// 手动跑一轮 GC（FR-27）：按任务保留策略标记 + 清扫已过宽限期的对象。
#[tauri::command]
pub fn run_gc(
    app: tauri::AppHandle,
    task_id: String,
    password: Option<String>,
) -> Result<GcStatsDto, String> {
    let (store, layout, keys) = load_task_storage(&app, &task_id, password.as_deref())?;
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let stats = eversync_core::engine::gc::collect_garbage(
        store.as_ref(),
        &layout,
        keys.as_ref(),
        &entry.retention,
        now,
        eversync_core::engine::gc::DEFAULT_GRACE_SECS,
    )
    .map_err(|e| e.to_string())?;
    // 手动运行同样计入节流：刚清理过就不重复自动跑
    let _ = store.put(&layout.gc_last_run_key(), now.to_string().as_bytes());
    app_logger(&app).info(&format!(
        "手动 GC（{}）：现存快照 {}，新标记 {} / {}，删除 {} / {}",
        entry.name,
        stats.kept_snapshots,
        stats.snapshots_marked,
        stats.blocks_marked,
        stats.snapshots_deleted,
        stats.blocks_deleted
    ));
    Ok(GcStatsDto {
        kept_snapshots: stats.kept_snapshots,
        snapshots_marked: stats.snapshots_marked,
        snapshots_deleted: stats.snapshots_deleted,
        blocks_marked: stats.blocks_marked,
        blocks_deleted: stats.blocks_deleted,
    })
}

// ---------- F-14 口令变更与密钥文件（FR-39 / FR-41） ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskKeysInfoDto {
    /// 配置了口令凭据。
    has_password: bool,
    /// 配置了密钥文件凭据。
    has_keyfile: bool,
    /// 口令已存 Keychain（「记住口令」）。
    password_in_keychain: bool,
}

/// 读取任务凭据配置状态（读 keys.bin 结构，不需要解锁）。
#[tauri::command]
pub fn task_keys_info(app: tauri::AppHandle, task_id: String) -> Result<TaskKeysInfoDto, String> {
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    let store = task_store(&entry)?;
    let layout = TaskLayout::new(&entry.task_id).map_err(|e| e.to_string())?;
    let (has_password, has_keyfile) = if entry.encryption {
        match read_task_keys(store.as_ref(), &layout) {
            Ok(keys) => (keys.has_password(), keys.has_keyfile()),
            Err(_) => (false, false),
        }
    } else {
        (false, false)
    };
    Ok(TaskKeysInfoDto {
        has_password,
        has_keyfile,
        password_in_keychain: entry.password_in_keychain,
    })
}

/// 口令变更（FR-39）：验证旧凭据（口令或密钥文件或 Keychain）→ 重包 keys.bin → 更新 Keychain。
/// 数据块零重加密、零重传；密钥文件包裹原样保留（旧密钥文件继续有效）。
#[tauri::command]
pub fn change_password_task(
    app: tauri::AppHandle,
    task_id: String,
    old_password: Option<String>,
    keyfile_path: Option<String>,
    new_password: String,
) -> Result<(), String> {
    if new_password.chars().count() < 8 {
        return Err("新口令至少 8 个字符".into());
    }
    // 同步中改 keys.bin 会与进行中轮次的解锁窗口重叠：直接拒绝，语义清晰
    if app.state::<RunningTasks>().is_running(&task_id) {
        return Err("任务正在同步中，请稍后再改口令".into());
    }
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    if !entry.encryption {
        return Err("未加密任务没有口令".into());
    }
    let store = task_store(&entry)?;
    let layout = TaskLayout::new(&entry.task_id).map_err(|e| e.to_string())?;
    let mut keys = read_task_keys(store.as_ref(), &layout)?;
    let credential =
        credential_from_inputs(&task_id, old_password.as_deref(), keyfile_path.as_deref(), true)?;
    keys.change_password(&credential, &new_password)
        .map_err(|e| e.to_string())?;
    write_task_keys(store.as_ref(), &layout, &keys)?;

    // Keychain 同步：之前记住过口令 → 更新为新口令（失败不回滚 keys.bin，提示手动输入）
    if entry.password_in_keychain {
        if let Err(e) = eversync_platform::keychain::save_password(&task_id, &new_password) {
            app_logger(&app).warn(&format!("口令已变更但 Keychain 更新失败（{}）：{e}", entry.name));
            return Err(format!("口令已变更，但 Keychain 更新失败：{e}（下次同步请手动输入新口令）"));
        }
    }
    app_logger(&app).info(&format!("口令已变更：{}", entry.name));
    Ok(())
}

/// 生成并保存密钥文件（FR-39 密钥文件侧）：验证现有凭据 → 重包密钥文件包裹 →
/// 原子覆写 keys.bin → 把新密钥文件写到用户选定路径（0600）。重新生成即轮换，旧文件作废。
#[tauri::command]
pub fn generate_task_keyfile(
    app: tauri::AppHandle,
    task_id: String,
    password: Option<String>,
    keyfile_path: Option<String>,
    save_to: String,
) -> Result<String, String> {
    if save_to.trim().is_empty() {
        return Err("密钥文件保存路径不能为空".into());
    }
    if app.state::<RunningTasks>().is_running(&task_id) {
        return Err("任务正在同步中，请稍后再生成密钥文件".into());
    }
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.task_id == task_id)
        .ok_or_else(|| format!("任务不存在：{task_id}"))?;
    if !entry.encryption {
        return Err("未加密任务没有凭据".into());
    }
    let store = task_store(&entry)?;
    let layout = TaskLayout::new(&entry.task_id).map_err(|e| e.to_string())?;
    let mut keys = read_task_keys(store.as_ref(), &layout)?;
    let credential =
        credential_from_inputs(&task_id, password.as_deref(), keyfile_path.as_deref(), true)?;
    let file_bytes = keys.set_keyfile(&credential).map_err(|e| e.to_string())?;
    write_task_keys(store.as_ref(), &layout, &keys)?;
    fs::write(&save_to, &file_bytes)
        .map_err(|e| format!("写入密钥文件失败（{save_to}）：{e}"))?;
    // 密钥文件含解密能力：权限收窄到仅本人可读写（Unix）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&save_to, fs::Permissions::from_mode(0o600));
    }
    app_logger(&app).info(&format!("密钥文件已生成：{} → {save_to}", entry.name));
    Ok(save_to)
}

// ---------- 任务删除（D-12：默认保留目的地数据） ----------

/// 删除任务：移除注册表与本地索引，清理 Keychain 凭据，停止自动同步；
/// **目的地备份数据一律保留**（D-12）——重新创建任务即可指向同一目的地继续使用。
#[tauri::command]
pub fn delete_task(app: tauri::AppHandle, task_id: String, force: bool) -> Result<(), String> {
    if app.state::<RunningTasks>().is_running(&task_id) {
        if !force {
            return Err("任务正在同步或恢复中：可等待本轮结束，或强制删除（进行中的写入可能持续到本轮结束）".into());
        }
        app.state::<RunningTasks>().finish(&task_id);
    }
    let registry = TaskRegistry::new(registry_path(&app)?);
    let entry = registry.remove(&task_id).map_err(|e| e.to_string())?;

    app.state::<crate::auto_sync::AutoSync>().stop(&task_id);
    app.state::<UnlockCache>().clear(&task_id);

    // 凭据清理失败不阻断删除（宁可留条目也不让删除半途而废），仅记日志
    if let Err(e) = eversync_platform::keychain::delete_password(&task_id) {
        app_logger(&app).warn(&format!("删除任务时清理 Keychain 口令失败（{task_id}）：{e}"));
    }
    if let Err(e) = eversync_platform::keychain::delete_s3_credentials(&task_id) {
        app_logger(&app).warn(&format!("删除任务时清理 S3 凭证失败（{task_id}）：{e}"));
    }

    // 本地索引属任务私有状态，随任务删除
    let state_dir = registry_path(&app)?
        .parent()
        .expect("注册表必有父目录")
        .to_path_buf();
    let index_path = state_dir
        .join("index")
        .join(format!("{}.db", entry.task_id));
    if index_path.exists() {
        if let Err(e) = std::fs::remove_file(&index_path) {
            app_logger(&app).warn(&format!("删除任务索引失败（{}）：{e}", index_path.display()));
        }
    }

    crate::tray::forget(&app, &task_id);
    app_logger(&app).info(&format!(
        "任务已删除：{}（{}）；目的地数据保留：{:?}",
        entry.name, entry.task_id, entry.destination
    ));
    Ok(())
}

// ---- 换机导入（FR-42 / wbs 16.1~16.2）----

/// 目的地里发现的候选任务（仅元信息，不含凭据）。
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidateDto {
    task_id: String,
    created_at: u64,
    app_version: String,
    encrypted: bool,
    snapshot_count: usize,
    has_head: bool,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportScanDto {
    candidates: Vec<ImportCandidateDto>,
    /// (目录名, 跳过原因)：坏数据不静默
    skipped: Vec<(String, String)>,
}

/// 扫描本地目录目的地：新机器没有任何本机任务记录时，列出「这里有哪些备份可用」。
#[tauri::command]
pub fn scan_importable_tasks(destination_path: String) -> Result<ImportScanDto, String> {
    let path = destination_path.trim();
    if path.is_empty() {
        return Err("目的地目录不能为空".into());
    }
    let report = eversync_core::import::scan_local_destination(std::path::Path::new(path))
        .map_err(|e| e.to_string())?;
    Ok(ImportScanDto {
        candidates: report
            .candidates
            .into_iter()
            .map(|c| ImportCandidateDto {
                task_id: c.task_id,
                created_at: c.created_at,
                app_version: c.app_version,
                encrypted: c.encrypted,
                snapshot_count: c.snapshot_count,
                has_head: c.has_head,
            })
            .collect(),
        skipped: report.skipped,
    })
}

/// 导入参数：名称与源目录由用户重填——task.json 不含这些信息（见 core::import 注释）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportTaskParams {
    destination_path: String,
    task_id: String,
    name: String,
    source_path: String,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default)]
    auto_sync: bool,
    password: Option<String>,
    keyfile_path: Option<String>,
    #[serde(default)]
    remember_password: bool,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportTaskResult {
    task_id: String,
    snapshot_count: usize,
    /// 非致命提示（如密钥文件凭据无法记住）。
    warnings: Vec<String>,
}

/// 导入目的地里已有的任务（换机恢复第一步）：校验凭据后落本机注册表。
#[tauri::command]
pub fn import_task(
    app: tauri::AppHandle,
    params: ImportTaskParams,
) -> Result<ImportTaskResult, String> {
    let dest = params.destination_path.trim();
    if dest.is_empty() {
        return Err("目的地目录不能为空".into());
    }
    let name = params.name.trim();
    if name.is_empty() {
        return Err("任务名称不能为空".into());
    }
    let task_id = params.task_id.trim();
    let layout = TaskLayout::new(task_id).map_err(|e| e.to_string())?;
    if !std::path::Path::new(dest).is_dir() {
        return Err(format!("目的地目录不存在或不是目录：{dest}"));
    }
    let store = LocalDirStore::new(dest).map_err(|e| e.to_string())?;
    // 目的地必须自证身份：task.json 在、且 task_id 与目录一致（防冒充）
    let manifest = TaskManifest::load(&store, &layout).map_err(|e| e.to_string())?;
    if manifest.task_id != task_id {
        return Err(format!("目录与 task.json 的 task_id 不符：{}", manifest.task_id));
    }
    validate_source_dir(&params.source_path).map_err(|e| e.to_string())?;
    ExcludeRules::new(&params.excludes).map_err(|e| e.to_string())?;

    let encrypted = store
        .probe(&layout.task_keys_key())
        .map_err(|e| e.to_string())?
        .is_some();
    let mut warnings = Vec::new();
    let mut password_in_keychain = false;

    if encrypted {
        let has_pw = params.password.as_deref().map(str::trim).filter(|p| !p.is_empty()).is_some();
        let has_kf = params.keyfile_path.as_deref().map(str::trim).filter(|p| !p.is_empty()).is_some();
        if !has_pw && !has_kf {
            return Err("该任务是加密任务：导入需要提供口令或密钥文件".into());
        }
        let keys = read_task_keys(&store, &layout)?;
        let cred = credential_from_inputs(
            task_id,
            params.password.as_deref(),
            params.keyfile_path.as_deref(),
            false,
        )?;
        let mk = keys.unlock(&cred).map_err(|e| e.to_string())?;
        // 用户刚输入过凭据：放进进程缓存，导入后本进程内自动同步无需再问
        app.state::<UnlockCache>().put(task_id, &mk);
        if params.remember_password {
            match &cred {
                Credential::Password(pw) => {
                    eversync_platform::keychain::save_password(task_id, pw)
                        .map_err(|e| format!("口令保存到 Keychain 失败：{e}"))?;
                    password_in_keychain = true;
                }
                Credential::KeyFile(_) => warnings.push(
                    "密钥文件凭据无法存入 Keychain：下次启动需重新选择密钥文件".into(),
                ),
            }
        }
    }

    let registry = TaskRegistry::new(registry_path(&app)?);
    registry
        .add(TaskEntry {
            task_id: task_id.to_string(),
            name: name.to_string(),
            source_path: params.source_path.clone(),
            destination: Destination::Local { path: dest.to_string() },
            excludes: params.excludes.clone(),
            encryption: encrypted,
            password_in_keychain,
            auto_sync: params.auto_sync,
            paused: false,
            retention: RetentionPolicy::default(),
            created_at: manifest.created_at,
        })
        .map_err(|e| e.to_string())?;

    let snapshot_count = store
        .list(&layout.snapshot_prefix())
        .map_err(|e| e.to_string())?
        .len();
    if params.auto_sync {
        if let Err(e) = app
            .state::<crate::auto_sync::AutoSync>()
            .start(&app, task_id, &params.source_path)
        {
            warnings.push(format!("自动同步监听启动失败：{e}"));
        }
    }
    app_logger(&app).info(&format!(
        "导入任务 {task_id}（{name}）：目的地 {dest}，加密 {encrypted}，可恢复版本 {snapshot_count}"
    ));
    crate::tray::refresh(&app);
    Ok(ImportTaskResult {
        task_id: task_id.to_string(),
        snapshot_count,
        warnings,
    })
}

/// 当前运行中的任务 id 列表（UI 挂载/刷新时恢复「同步中」状态用）。
#[tauri::command]
pub fn running_task_ids(app: tauri::AppHandle) -> Vec<String> {
    app.state::<RunningTasks>().ids()
}

/// 取消运行中的同步 / 恢复（FR-47）：置位标志，轮次在下一个文件边界退出。
#[tauri::command]
pub fn cancel_task(app: tauri::AppHandle, task_id: String) -> Result<(), String> {
    if app.state::<RunningTasks>().cancel(&task_id) {
        app_logger(&app).info(&format!("取消请求已发出：{task_id}"));
        Ok(())
    } else {
        Err("该任务没有在运行的同步或恢复".into())
    }
}

/// 全部任务的同步状态快照（前端轮询兜底，不依赖事件通道）。
#[tauri::command]
pub fn sync_statuses(app: tauri::AppHandle) -> Vec<SyncStatusDto> {
    app.state::<SyncStatus>().all()
}

/// UI 诊断日志入口：webview 无法直接写盘，事件通道排查只能经此回传后落日志。
#[tauri::command]
pub fn ui_log(app: tauri::AppHandle, message: String) {
    app_logger(&app).info(&format!("[ui] {message}"));
}

/// 事件通道探针：前端监听 `ui-probe` 成功后调用，后端立即广播一次。
/// 两端各留一条日志，用于区分「后端没发出」与「前端没收到」。
#[tauri::command]
pub fn ui_probe(app: tauri::AppHandle) -> Result<(), String> {
    let at = now_secs();
    // 真实同步事件是枚举负载、从后台线程发出：探针走同一路径（新建线程 + 延迟 100ms），
    // 才能覆盖「简单负载 + 命令线程」测不出的差异。
    {
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            emit_ui(
                &handle,
                UiEvent::ScanDone { task_id: "ui-probe".into(), total_files: 0, total_bytes: 0 },
            );
        });
    }
    match app.emit("ui-probe", UiProbe { at }) {
        Ok(()) => {
            app_logger(&app).info(&format!("[ui-probe] 后端已广播探针 at={at}"));
            Ok(())
        }
        Err(e) => {
            let msg = format!("探针广播失败：{e}");
            app_logger(&app).error(&format!("[ui-probe] {msg}"));
            Err(msg)
        }
    }
}

#[derive(Clone, serde::Serialize)]
struct UiProbe {
    at: u64,
}

/// 需要解锁（输入口令）才能自动同步的任务：加密 + 自动同步开启 + 未暂停 + 进程内无缓存。
/// UI 据此提示用户解锁一次，解锁后本进程周期内自动同步全自动运行。
#[tauri::command]
pub fn locked_task_ids(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let registry = TaskRegistry::new(registry_path(&app)?);
    let cache = app.state::<UnlockCache>();
    Ok(registry
        .load()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| t.encryption && t.auto_sync && !t.paused && cache.get(&t.task_id).is_none())
        .map(|t| t.task_id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：`rename_all` 不覆盖变体字段名，前端曾因收到 `task_id` 而非 `taskId`
    /// 把全部进度写进 `runtime[undefined]`，界面永不更新。
    #[test]
    fn ui_event_payload_uses_camel_case_fields() {
        let ev = UiEvent::ScanDone { task_id: "t-1".into(), total_files: 3, total_bytes: 5 };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["kind"], "scanDone");
        assert_eq!(json["taskId"], "t-1");
        assert_eq!(json["totalFiles"], 3);
        assert!(json.get("task_id").is_none(), "不得再出现 snake_case 字段名");
    }

    /// 回归：S3 向导发的是 `accessKey` / `secretKey`，字段名不一致会让创建直接报缺失字段。
    #[test]
    fn destination_params_accepts_camel_case_s3_fields() {
        let p: DestinationParams = serde_json::from_value(serde_json::json!({
            "kind": "s3",
            "endpoint": "https://example.com",
            "region": "us-east-1",
            "bucket": "b",
            "prefix": "p",
            "accessKey": "ak",
            "secretKey": "sk",
        }))
        .unwrap();
        match p {
            DestinationParams::S3 { access_key, secret_key, .. } => {
                assert_eq!(access_key, "ak");
                assert_eq!(secret_key, "sk");
            }
            DestinationParams::Local { .. } => panic!("应解析为 S3 变体"),
        }
    }
}
