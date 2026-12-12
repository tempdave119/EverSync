//! 同步轮次（design.md §7.1 / §7.2）：
//! 扫描 → diff → 逐文件上传（失败记清单继续）→ 组装全量清单 → put manifest
//! → `commit_head` 条件写（唯一提交点，T-08）。
//!
//! 崩溃恢复语义（FR-26）：块与清单都是内容寻址对象，重跑即幂等续传；
//! head 未动 = 本轮快照不可见（调用方重跑 diff 自然续传），孤儿块由 GC 回收；
//! head 条件写冲突 = 疑似多写者（FR-20），上层告警并暂停任务。
//!
//! 清单自洽性：单文件失败时该文件的块可能不完整——旧文件保留 parent 旧条目
//! （旧块完整），新文件不进本轮清单；已提交清单引用的块一定完整。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::block::BlockKeys;
use crate::chunker::Chunker;
use crate::engine::diff::diff;
use crate::engine::manifest::{open_manifest, seal_manifest, Manifest, ManifestFile};
use crate::engine::events::{EngineEvent, EventCallback};
use crate::engine::scanner::{scan_directory, ExcludeRules};
use crate::engine::upload::{FileUploadOutcome, Uploader};
use crate::error::{Error, Result};
use crate::index::{FileRecord, Index};
use crate::store::layout::{commit_head, TaskLayout};
use crate::store::{Conflict, Storage};

/// 单文件失败记录（FR-22 失败清单，条目不静默）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedFile {
    pub rel_path: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct RoundStats {
    pub scanned_files: usize,
    pub changed_files: usize,
    pub unchanged_files: usize,
    pub removed_files: usize,
    pub failed: Vec<FailedFile>,
    pub uploaded_blocks: usize,
    pub overwritten_blocks: usize,
    /// 本轮成功上传的明文总字节（同步历史与速率展示用）。
    pub uploaded_bytes: u64,
    /// 提交成功的快照对象名（head 新指向）；冲突时为 None。
    pub snapshot_name: Option<String>,
}

/// 轮次终止错误：单文件失败不终止轮次（进 `RoundStats::failed`），
/// 只有影响整轮的失败才走这里。
#[derive(Debug)]
pub enum RoundError {
    /// head 条件写冲突 = 疑似另一写者（FR-20 / D-06），上层告警并暂停任务。
    HeadConflict(Conflict),
    /// 用户取消（FR-47）：head 不提交，本轮快照不可见，已写块下轮幂等复用。
    Cancelled,
    /// 其他本轮无法继续的错误（扫描 / 读 parent 清单 / 写清单对象等）。
    Fatal(Error),
}

/// 取消标志是否已置位（None = 不支持取消）。
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false)
}

/// 单文件上传的最大尝试次数（FR-22）。
const UPLOAD_ATTEMPTS: u32 = 3;

/// 上传一个文件：存储类错误按 200ms / 400ms 退避重试，其余错误立即返回。
/// 内容寻址保证重试幂等——已成功的块会被跳过。
fn upload_with_retry(
    uploader: &Uploader<'_>,
    source_root: &Path,
    rel_path: &str,
) -> Result<FileUploadOutcome> {
    let mut attempt = 0u32;
    loop {
        match uploader.upload_file(source_root, rel_path) {
            Ok(o) => return Ok(o),
            Err(e) => {
                attempt += 1;
                // 加密 / 完整性 / 凭据错误是确定性的，重试没有意义
                if !matches!(e, Error::Store(_)) || attempt >= UPLOAD_ATTEMPTS {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(200u64 << (attempt - 1)));
            }
        }
    }
}

impl From<Error> for RoundError {
    fn from(e: Error) -> Self {
        RoundError::Fatal(e)
    }
}

/// 跑一轮同步；成功返回统计与快照名。
///
/// `on_event`：过程事件回调（design §9；None = 静默）——
/// ScanStart / FileProgress / FileDone / FileFailed；
/// RoundDone(统计) 不走回调，随返回值一次性给到调用方。
pub fn sync_round(
    source_root: &Path,
    excludes: &ExcludeRules,
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    chunker: &dyn Chunker,
    index: &Index,
    on_event: Option<&EventCallback<'_>>,
) -> std::result::Result<RoundStats, RoundError> {
    sync_round_cancellable(
        source_root, excludes, store, layout, keys, chunker, index, on_event, None,
    )
}

/// 带取消的轮次（FR-47）：每处理一个文件前检查标志；取消时 head 不提交，
/// 已写块由下轮幂等复用，不产生半成品快照。
pub fn sync_round_cancellable(
    source_root: &Path,
    excludes: &ExcludeRules,
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    chunker: &dyn Chunker,
    index: &Index,
    on_event: Option<&EventCallback<'_>>,
    cancel: Option<&AtomicBool>,
) -> std::result::Result<RoundStats, RoundError> {
    // 1. 读 head：内容 = parent 快照对象名，etag = 本次提交的 expect（T-08）
    let head_meta = store.probe(&layout.head_key())?;
    let (parent_name, head_etag) = match &head_meta {
        Some(meta) => {
            let raw = store.get(&layout.head_key())?;
            let name = String::from_utf8(raw)
                .map_err(|_| Error::Integrity("head 内容不是合法快照名（非 UTF-8）".into()))?;
            (Some(name), Some(meta.etag.clone()))
        }
        None => (None, None),
    };
    // parent 清单损坏 / 解不开 = 目的地状态不可信，本轮终止（不做静默降级）
    let parent = match &parent_name {
        Some(name) => {
            let data = store.get(&layout.snapshot_key(name)?)?;
            Some(open_manifest(keys, name, &data)
                .map_err(|e| Error::Integrity(format!("parent 清单 {name} 解开失败：{e}")))?)
        }
        None => None,
    };

    // 2. 扫描 + diff
    if let Some(cb) = on_event {
        cb(EngineEvent::ScanStart);
    }
    let scan = scan_directory(source_root, excludes)?;
    if let Some(cb) = on_event {
        let total_bytes: u64 = scan.files.iter().map(|f| f.size).sum();
        cb(EngineEvent::ScanDone {
            total_files: scan.files.len() as u64,
            total_bytes,
        });
    }
    let d = diff(&scan, index)?;

    // 3. 逐文件上传：失败记入失败清单并继续（FR-22）；成功者元数据回写索引
    let uploader = Uploader::new(store, layout, keys, chunker, on_event);
    let mut outcomes: Vec<FileUploadOutcome> = Vec::new();
    let mut failed: Vec<FailedFile> = Vec::new();
    let mut synced_meta: Vec<FileRecord> = Vec::new();
    for f in &d.changed {
        if is_cancelled(cancel) {
            return Err(RoundError::Cancelled);
        }
        match upload_with_retry(&uploader, source_root, &f.rel_path) {
            Ok(o) => {
                if let Some(cb) = on_event {
                    cb(EngineEvent::FileDone { rel_path: &f.rel_path, size: f.size });
                }
                synced_meta.push(FileRecord {
                    rel_path: f.rel_path.clone(),
                    size: f.size,
                    mtime_ns: f.mtime_ns,
                    mode: f.mode,
                    hash: None, // hash 回填留给全量校验，不在上传热路径上算
                });
                outcomes.push(o);
            }
            Err(e) => {
                if let Some(cb) = on_event {
                    cb(EngineEvent::FileFailed { rel_path: &f.rel_path, reason: &e.to_string() });
                }
                failed.push(FailedFile {
                    rel_path: f.rel_path.clone(),
                    reason: e.to_string(),
                })
            }
        }
    }
    let outcome_by_path: HashMap<&str, &FileUploadOutcome> =
        outcomes.iter().map(|o| (o.rel_path.as_str(), o)).collect();
    let changed_paths: HashSet<&str> =
        d.changed.iter().map(|f| f.rel_path.as_str()).collect();
    let parent_files: HashMap<&str, &ManifestFile> = parent
        .as_ref()
        .map(|m| m.files.iter().map(|f| (f.path.as_str(), f)).collect())
        .unwrap_or_default();

    // 4. 组装全量清单（design §5.4 全量而非 delta）
    let mut extra_uploaded = 0usize;
    let mut extra_overwritten = 0usize;
    let mut files: Vec<ManifestFile> = Vec::with_capacity(scan.files.len());
    for f in &scan.files {
        if is_cancelled(cancel) {
            return Err(RoundError::Cancelled);
        }
        if let Some(o) = outcome_by_path.get(f.rel_path.as_str()) {
            // 本轮上传成功：新条目
            files.push(ManifestFile {
                path: o.rel_path.clone(),
                size: o.plain_size,
                mtime_ns: u64::try_from(f.mtime_ns).unwrap_or(u64::MAX),
                mode: f.mode,
                chunks: o.chunk_names.clone(),
            });
            continue;
        }
        if changed_paths.contains(f.rel_path.as_str()) {
            // changed 但失败：旧文件保留 parent 旧条目（旧块完整，快照自洽）；
            // parent 没有的新文件本轮不进清单，失败清单可见
            if let Some(prev) = parent_files.get(f.rel_path.as_str()) {
                files.push((*prev).clone());
            }
        } else {
            // unchanged：复用 parent 条目；parent 缺条目 = 索引与清单不一致，补传
            match parent_files.get(f.rel_path.as_str()) {
                Some(prev) => files.push((*prev).clone()),
                None => match upload_with_retry(&uploader, source_root, &f.rel_path) {
                    Ok(o) => {
                        // 补传结果单独计数：outcome_by_path 正借用 outcomes，不再回填
                        if let Some(cb) = on_event {
                            cb(EngineEvent::FileDone { rel_path: &f.rel_path, size: f.size });
                        }
                        extra_uploaded += o.uploaded_blocks;
                        extra_overwritten += o.overwritten_blocks;
                        synced_meta.push(FileRecord {
                            rel_path: f.rel_path.clone(),
                            size: f.size,
                            mtime_ns: f.mtime_ns,
                            mode: f.mode,
                            hash: None,
                        });
                        files.push(ManifestFile {
                            path: o.rel_path.clone(),
                            size: o.plain_size,
                            mtime_ns: u64::try_from(f.mtime_ns).unwrap_or(u64::MAX),
                            mode: f.mode,
                            chunks: o.chunk_names.clone(),
                        });
                    }
                    Err(e) => {
                        if let Some(cb) = on_event {
                            cb(EngineEvent::FileFailed { rel_path: &f.rel_path, reason: &e.to_string() });
                        }
                        failed.push(FailedFile {
                            rel_path: f.rel_path.clone(),
                            reason: e.to_string(),
                        })
                    }
                },
            }
        }
    }

    // 5. 源端消失的文件清出索引（FR-24：目的地块被旧快照引用，不动）
    if !d.removed.is_empty() {
        let removed: Vec<&str> = d.removed.iter().map(String::as_str).collect();
        index.remove(&removed)?;
    }

    // 6. 清单对象 → snapshots/ → head 条件写（唯一提交点）
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let manifest = Manifest::new(parent_name.clone(), files, created_at)?;
    let (name, bytes) = seal_manifest(keys, &manifest)?;
    store.put(&layout.snapshot_key(&name)?, &bytes)?;
    commit_head(store, layout, &name, head_etag.as_deref())
        .map_err(RoundError::HeadConflict)?;

    // 7. 提交成功后更新本地索引（design §7.1 最后一步）：
    //    只写本轮成功同步的文件——失败文件不写，下轮 diff 才会重试；
    //    removed 已在上方清出
    if !synced_meta.is_empty() {
        index.upsert(&synced_meta)?;
    }

    Ok(RoundStats {
        scanned_files: scan.files.len(),
        changed_files: d.changed.len(),
        unchanged_files: d.unchanged_count,
        removed_files: d.removed.len(),
        failed,
        uploaded_blocks: outcomes.iter().map(|o| o.uploaded_blocks).sum::<usize>()
            + extra_uploaded,
        overwritten_blocks: outcomes.iter().map(|o| o.overwritten_blocks).sum::<usize>()
            + extra_overwritten,
        uploaded_bytes: synced_meta.iter().map(|r| r.size).sum(),
        snapshot_name: Some(name),
    })
}
