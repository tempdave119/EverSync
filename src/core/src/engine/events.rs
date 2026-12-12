//! 引擎事件流（design.md §9）：UI 与同步历史消费同一事件流，不存在两套口径。
//!
//! 引擎侧是纯回调（平台无关，不依赖任何 UI 概念）；app 层把回调转成
//! Tauri 事件广播。RoundDone(统计) 不走回调——统计随 `sync_round` 返回值
//! 一次性给到调用方，避免双份口径。

/// 单轮同步过程中发射的事件（生命周期借用，回调内即用即弃）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent<'a> {
    ScanStart,
    /// 扫描完成：本轮需处理的总文件数与总明文字节（UI 进度分母）。
    ScanDone { total_files: u64, total_bytes: u64 },
    /// 分块读取进度：`bytes_read` 为该文件已读明文累计字节。
    FileProgress { rel_path: &'a str, bytes_read: u64 },
    /// 单文件完成；`size` 为该文件明文大小（速率与剩余量按字节累计）。
    FileDone { rel_path: &'a str, size: u64 },
    FileFailed { rel_path: &'a str, reason: &'a str },
    // ---- 恢复过程（design §8.1）----
    /// 恢复写出进度：bytes_written 为该文件已拼明文累计字节。
    RestoreProgress { rel_path: &'a str, bytes_written: u64 },
    FileRestored { rel_path: &'a str },
    FileRestoreFailed { rel_path: &'a str, reason: &'a str },
}

/// 事件回调类型；`Option<&dyn Fn>`，不关心事件的调用方传 `None`。
pub type EventCallback<'a> = dyn Fn(EngineEvent<'_>) + 'a;
