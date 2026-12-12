//! 源目录变化监听（design.md §3 platform 层 / FR-02，O-02 落地：notify 后端 + 去抖）。
//!
//! - 后端用 `notify`：macOS 走 FSEvents，跨平台边界留给 notify（design 技术选型表）。
//! - 去抖：连续事件停止 `debounce` 后触发一次回调（200ms 轮询，Drop 后 ≤200ms 退出线程）。
//! - 只关心 Create / Modify / Remove / Any；Access（读）事件忽略，否则自身扫描会无限自触发。
//! - 事件只是「该同步了」的信号，不做增量解释——真正的增量由引擎扫描 + diff 决定（design §7）。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// 默认去抖窗口：连续写入停止 2s 后触发（O-02 经验值，写盘/编译等批量操作常见）。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(2);

const POLL: Duration = Duration::from_millis(200);

/// 监听会话：Drop 即停止监听并回收线程（任务关闭自动同步 / 应用退出时释放）。
pub struct WatchSession {
    _watcher: Option<RecommendedWatcher>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for WatchSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 先释放 watcher：回调通道随之断开，线程必然退出
        drop(self._watcher.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 递归监听 `root`，去抖后调用 `on_change`（在监听线程上执行，调用方不要做长阻塞操作）。
pub fn watch_recursive(
    root: &Path,
    debounce: Duration,
    on_change: impl Fn() + Send + 'static,
) -> Result<WatchSession, String> {
    let (tx, rx) = mpsc::channel::<()>();
    let mut watcher = notify::recommended_watcher(
        move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                // 读事件不触发同步（否则扫描本身会无限自触发）
                if matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
                ) {
                    let _ = tx.send(());
                }
            }
        },
    )
    .map_err(|e| format!("创建文件监听失败（{}）：{e}", root.display()))?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(|e| format!("监听目录失败（{}）：{e}", root.display()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut last_event: Option<Instant> = None;
        while !stop_thread.load(Ordering::SeqCst) {
            match rx.recv_timeout(POLL) {
                Ok(()) => last_event = Some(Instant::now()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if let Some(t) = last_event {
                if t.elapsed() >= debounce {
                    last_event = None;
                    on_change();
                }
            }
        }
    });

    Ok(WatchSession {
        _watcher: Some(watcher),
        stop,
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-watch-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_watcher_写入文件_去抖后触发一次() {
        let dir = temp_dir("write");
        let (tx, rx) = mpsc::channel::<()>();
        let _session = watch_recursive(&dir, Duration::from_millis(300), move || {
            let _ = tx.send(());
        })
        .unwrap();

        // 等 watcher 就绪（FSEvents 注册有极短延迟）
        std::thread::sleep(Duration::from_millis(300));
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join("b.txt"), b"world").unwrap();

        rx.recv_timeout(Duration::from_secs(5))
            .expect("写入后应触发一次回调");
        // 去抖窗口内不应再次触发
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            rx.try_recv().is_err(),
            "去抖窗口内不应重复触发"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_watcher_不存在的目录_报错不静默() {
        let missing = std::env::temp_dir().join("eversync-watch-missing-no-such-dir");
        let err = match watch_recursive(&missing, Duration::from_millis(100), || {}) {
            Ok(_) => panic!("不存在的目录应报错"),
            Err(e) => e,
        };
        assert!(err.contains("监听目录失败"), "{err}");
    }
}
