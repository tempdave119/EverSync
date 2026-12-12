//! 后台自动同步（FR-02 / O-02）：源目录监听（notify 去抖）+ 定时兜底触发。
//!
//! - 事件只是「该同步了」的信号：真正增量由引擎扫描 + diff 决定（design §7）。
//! - 兜底定时 5 分钟（O-02 定：FSEvents 可能丢事件，尤其外置盘/网络盘）。
//! - 触发走与手动同步同一入口（`commands::start_sync`），共用 RunningTasks 防重入——
//!   任务正在跑时触发会被拒绝，属正常。
//! - 加密任务未记住口令时自动触发会失败（拿不到口令）：记日志跳过，不打扰用户；
//!   手动同步会提示输入口令。
//! - 监听/兜底线程 Drop 即停（不 join，最多 5s 内自然退出，避免阻塞命令线程）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use eversync_platform::watcher::{watch_recursive, WatchSession, DEFAULT_DEBOUNCE};
use tauri::{AppHandle, Manager};

use crate::commands;

/// 兜底周期：5 分钟（O-02：FSEvents 可能丢事件，定时全量兜底）。
const FALLBACK_INTERVAL: Duration = Duration::from_secs(300);
const FALLBACK_TICK: Duration = Duration::from_secs(5);

struct Session {
    _watch: WatchSession,
    fallback_stop: Arc<AtomicBool>,
    _fallback: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // 不 join：线程在下一个 tick 退出；join 会阻塞调用方最多 5s
        self.fallback_stop.store(true, Ordering::SeqCst);
    }
}

/// 任务 → 监听会话。移除条目即停止该任务的自动同步。
#[derive(Default)]
pub struct AutoSync(Mutex<HashMap<String, Session>>);

impl AutoSync {
    /// 启动（或重启）一个任务的监听 + 兜底。源目录不存在会返回错误（调用方决定提示）。
    pub fn start(&self, app: &AppHandle, task_id: &str, source_root: &str) -> Result<(), String> {
        let mut map = self.0.lock().unwrap();
        map.remove(task_id);
        if !Path::new(source_root).is_dir() {
            return Err(format!("源目录不存在，自动同步未启用：{source_root}"));
        }
        let trigger = Trigger {
            app: app.clone(),
            task_id: task_id.to_string(),
        };
        let watch_cb = {
            let trigger = trigger.clone();
            move || trigger.fire()
        };
        let watch = watch_recursive(Path::new(source_root), DEFAULT_DEBOUNCE, watch_cb)?;

        let fallback_stop = Arc::new(AtomicBool::new(false));
        let stop_flag = fallback_stop.clone();
        let fallback = std::thread::spawn(move || loop {
            let mut waited = Duration::ZERO;
            while waited < FALLBACK_INTERVAL {
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(FALLBACK_TICK);
                waited += FALLBACK_TICK;
            }
            trigger.fire();
        });

        map.insert(
            task_id.to_string(),
            Session {
                _watch: watch,
                fallback_stop,
                _fallback: fallback,
            },
        );
        Ok(())
    }

    pub fn stop(&self, task_id: &str) {
        self.0.lock().unwrap().remove(task_id);
    }
}

/// 触发一次同步：放到独立线程（读注册表 / 解锁 / S3 自检都不该占用监听线程），
/// 结果只进日志——自动触发没有 UI 交互面，失败不打扰用户。
#[derive(Clone)]
struct Trigger {
    app: AppHandle,
    task_id: String,
}

impl Trigger {
    fn fire(&self) {
        let app = self.app.clone();
        let task_id = self.task_id.clone();
        std::thread::spawn(move || {
            let logger = crate::commands::app_logger(&app);
            match commands::start_sync_auto(&app, &task_id) {
                Ok(()) => logger.info(&format!("自动同步已触发：{task_id}")),
                Err(e) => logger.warn(&format!("自动同步跳过（{task_id}）：{e}")),
            }
        });
    }
}

/// 应用启动时尝试解锁所有加密任务并立即跑首轮（setup 调用，在 restore_all 之后）。
///
/// 用户刚打开应用、多半在场：此时读取 Keychain 触发的系统授权框可以响应
/// （点「始终允许」后，签名构建即永久静默）。解锁成功 → 本进程全自动；
/// 取消/失败 → 顶部解锁引导兜底（locked_task_ids）。
pub fn unlock_and_sync_on_start(app: &AppHandle) {
    for task in commands::load_registry_tasks(app).unwrap_or_default() {
        if !task.auto_sync || task.paused {
            continue;
        }
        let handle = app.clone();
        std::thread::spawn(move || {
            if task.encryption {
                // 读 Keychain 建立内存缓存（可能弹一次授权框）；失败由 UI 引导兜底
                if commands::load_task_storage(&handle, &task.task_id, None).is_err() {
                    return;
                }
            }
            let _ = commands::start_sync_auto(&handle, &task.task_id);
        });
    }
}

/// 应用启动时按注册表恢复全部自动同步任务（setup 调用）。
pub fn restore_all(app: &AppHandle) {
    let auto = app.state::<AutoSync>();
    let logger = crate::commands::app_logger(app);
    for task in commands::load_registry_tasks(app).unwrap_or_default() {
        if !task.auto_sync || task.paused {
            continue;
        }
        if let Err(e) = auto.start(app, &task.task_id, &task.source_path) {
            logger.warn(&format!("自动同步启动失败（{}）：{e}", task.name));
        }
    }
}
