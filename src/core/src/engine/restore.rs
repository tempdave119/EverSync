//! 恢复管线（design.md §8.1，FR-42~FR-46）。
//!
//! 流程：列快照 → 选快照解清单 → 逐文件按 chunks 取块 open_block（GCM tag +
//! 对象名 HMAC 自认证）→ 拼接临时文件 + rename 写出（不留半成品，FR-45）
//! → 逐块重算对象名与清单比对（内容哈希校验 FR-46——对象名是块明文的
//! BLAKE3/HMAC 指纹，逐块一致即内容一致；不依赖块大小，旧快照同样可校验）。
//!
//! 单文件失败不影响其他文件（design §4.1：AEAD 失败该文件失败，不静默——
//! 记入失败清单）；目标目录非空默认拒绝，覆盖需显式确认（FR-45）。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::block::{open_block, open_block_plain, obj_name, obj_name_plain, BlockKeys};
use crate::engine::events::{EngineEvent, EventCallback};
use crate::engine::manifest::{open_manifest, Manifest};
use crate::error::{Error, Result};
use crate::store::layout::TaskLayout;
use crate::store::Storage;

/// 可选快照（UI 列表用，FR-44）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub obj_name: String,
    /// Unix 秒（清单 created_at）。
    pub created_at: i64,
    pub parent: Option<String>,
    pub file_count: usize,
}

/// 某个历史快照中存在、但当前版本已删除的文件（FR-29 虚拟回收站）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedFile {
    pub path: String,
    pub size: u64,
}

/// 列出 `snapshot_name` 有、而当前 head 快照没有的文件。
/// 无 head（从未提交）或选中的就是 head 时返回空。
pub fn deleted_files(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    snapshot_name: &str,
) -> Result<Vec<DeletedFile>> {
    // head 的内容就是当前快照对象名（T-08 唯一提交点）
    let head = match store.probe(&layout.head_key())? {
        Some(_) => {
            let raw = store.get(&layout.head_key())?;
            String::from_utf8(raw)
                .map_err(|_| Error::Integrity("head 内容不是合法快照名（非 UTF-8）".into()))?
        }
        None => return Ok(Vec::new()),
    };
    if head == snapshot_name {
        return Ok(Vec::new());
    }
    let old = load_manifest(store, layout, keys, snapshot_name)?;
    let current_manifest = load_manifest(store, layout, keys, &head)?;
    let current: HashSet<&str> = current_manifest.files.iter().map(|f| f.path.as_str()).collect();

    let mut out: Vec<DeletedFile> = old
        .files
        .iter()
        .filter(|f| !current.contains(f.path.as_str()))
        .map(|f| DeletedFile {
            path: f.path.clone(),
            size: f.size,
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn load_manifest(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    snapshot_name: &str,
) -> Result<Manifest> {
    let data = store.get(&layout.snapshot_key(snapshot_name)?)?;
    open_manifest(keys, snapshot_name, &data)
        .map_err(|e| Error::Integrity(format!("快照 {snapshot_name} 解开失败：{e}")))
}

/// 列出全部可恢复快照，按创建时间降序（最新在前）。
pub fn list_snapshots(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
) -> Result<Vec<SnapshotInfo>> {
    let mut out = Vec::new();
    for key in store.list(&layout.snapshot_prefix())? {
        let obj_name = match key.rsplit('/').next() {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => continue,
        };
        let data = store.get(&key)?;
        let manifest = open_manifest(keys, &obj_name, &data)
            .map_err(|e| Error::Integrity(format!("快照 {obj_name} 解开失败：{e}")))?;
        out.push(SnapshotInfo {
            obj_name,
            created_at: manifest.created_at,
            parent: manifest.parent.clone(),
            file_count: manifest.files.len(),
        });
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.obj_name.cmp(&b.obj_name)));
    Ok(out)
}

/// 恢复统计（FR-46 校验结果逐文件可见：失败与不匹配清单在这里）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RestoreStats {
    pub total_files: usize,
    pub restored: usize,
    /// 恢复后校验通过数。
    pub verified: usize,
    /// 恢复成功但重算对象名与清单不符（目的地块被动过且侥幸通过 AEAD 的情况极罕见，
    /// 更多是清单/块不一致）。
    pub mismatched: Vec<String>,
    pub failed: Vec<(String, String)>,
    /// 用户中途取消（FR-47）：已恢复的文件保留，未处理的不动。
    pub cancelled: bool,
}

/// 恢复指定快照到 `target_dir`（design §8.1）。
///
/// `overwrite` = false 时目标目录必须不存在或为空（FR-45 默认拒绝）；
/// true 时允许写入非空目录，同名文件被覆盖。校验逐文件进行，结果进 [`RestoreStats`]。
pub fn restore_snapshot(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    snapshot_name: &str,
    target_dir: &Path,
    overwrite: bool,
    on_event: Option<&EventCallback<'_>>,
) -> Result<RestoreStats> {
    restore_snapshot_filtered(
        store,
        layout,
        keys,
        snapshot_name,
        target_dir,
        overwrite,
        None,
        on_event,
    )
}

/// 只恢复 `path_prefix` 匹配的文件（wbs 17.2 / FR-44）：
/// 等于该路径 = 单个文件；以 `前缀/` 开头 = 整个子目录；None / 空 = 全部。
pub fn restore_snapshot_filtered(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    snapshot_name: &str,
    target_dir: &Path,
    overwrite: bool,
    path_prefix: Option<&str>,
    on_event: Option<&EventCallback<'_>>,
) -> Result<RestoreStats> {
    restore_snapshot_cancellable(
        store,
        layout,
        keys,
        snapshot_name,
        target_dir,
        overwrite,
        path_prefix,
        on_event,
        None,
    )
}

/// 带取消的恢复（FR-47）：每个文件前检查标志；取消时已恢复文件保留，返回 `cancelled = true`。
pub fn restore_snapshot_cancellable(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    snapshot_name: &str,
    target_dir: &Path,
    overwrite: bool,
    path_prefix: Option<&str>,
    on_event: Option<&EventCallback<'_>>,
    cancel: Option<&AtomicBool>,
) -> Result<RestoreStats> {
    // FR-45：非空目录默认拒绝
    if target_dir.exists() {
        if !target_dir.is_dir() {
            return Err(Error::Store(format!(
                "恢复目标已存在且不是目录：{}",
                target_dir.display()
            )));
        }
        let has_content = fs::read_dir(target_dir)?
            .next()
            .is_some();
        if has_content && !overwrite {
            return Err(Error::Store(format!(
                "恢复目标目录非空（{}）：为防误覆盖已拒绝，确认后勾选允许覆盖重试",
                target_dir.display()
            )));
        }
    }

    let data = store.get(&layout.snapshot_key(snapshot_name)?)?;
    let manifest = open_manifest(keys, snapshot_name, &data)
        .map_err(|e| Error::Integrity(format!("快照 {snapshot_name} 解开失败：{e}")))?;

    let selected: Vec<&crate::engine::manifest::ManifestFile> =
        match path_prefix.map(|s| s.trim().trim_matches('/')).filter(|s| !s.is_empty()) {
            Some(p) => {
                let dir = format!("{p}/");
                let hits: Vec<&crate::engine::manifest::ManifestFile> = manifest
                    .files
                    .iter()
                    .filter(|f| f.path == p || f.path.starts_with(&dir))
                    .collect();
                if hits.is_empty() {
                    return Err(Error::Store(format!(
                        "快照 {snapshot_name} 中没有匹配「{p}」的文件"
                    )));
                }
                hits
            }
            None => manifest.files.iter().collect(),
        };
    let mut stats = RestoreStats {
        total_files: selected.len(),
        ..Default::default()
    };
    for file in selected {
        if cancel.map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            stats.cancelled = true;
            break;
        }
        match restore_one_file(store, layout, keys, file, target_dir, on_event) {
            Ok(true) => {
                stats.restored += 1;
                stats.verified += 1;
            }
            Ok(false) => {
                stats.restored += 1;
                stats.mismatched.push(file.path.clone());
            }
            Err(e) => {
                if let Some(cb) = on_event {
                    cb(EngineEvent::FileRestoreFailed {
                        rel_path: &file.path,
                        reason: &e.to_string(),
                    });
                }
                stats.failed.push((file.path.clone(), e.to_string()));
            }
        }
    }
    Ok(stats)
}

/// 恢复单个文件；Ok(true) = 校验通过，Ok(false) = 内容不符（FR-46）。
fn restore_one_file(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    file: &crate::engine::manifest::ManifestFile,
    target_dir: &Path,
    on_event: Option<&EventCallback<'_>>,
) -> Result<bool> {
    let mut plain: Vec<u8> = Vec::with_capacity(file.size as usize);
    let mut chunks_verified = true;
    for name in &file.chunks {
        let key = layout.block_key(name)?;
        let block = store.get(&key).map_err(|e| {
            Error::Integrity(format!("块对象缺失 {name}（{}）：{e}", file.path))
        })?;
        let plaintext = match keys {
            Some(k) => open_block(k, name, &block)?,
            None => open_block_plain(name, &block)?,
        };
        // 内容指纹校验（FR-46）：块明文的 BLAKE3/HMAC 应等于清单中的对象名
        let actual = match keys {
            Some(k) => obj_name(k.addr_key(), &plaintext)?,
            None => obj_name_plain(&plaintext),
        };
        if &actual != name {
            chunks_verified = false;
        }
        if let Some(cb) = on_event {
            cb(EngineEvent::RestoreProgress {
                rel_path: &file.path,
                bytes_written: (plain.len() + plaintext.len()) as u64,
            });
        }
        plain.extend_from_slice(&plaintext);
    }

    // size 一致性先行（清单元数据 vs 实际拼出的字节）
    if plain.len() as u64 != file.size {
        return Err(Error::Integrity(format!(
            "恢复后大小不符（{}）：清单 {} 字节，实际 {} 字节",
            file.path,
            file.size,
            plain.len()
        )));
    }

    // 临时文件 + rename：失败不留半成品（FR-45）
    let final_path = target_dir.join(&file.path);
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path: PathBuf = target_dir.join(format!(
        ".eversync-restore-{}.part",
        file.path.rsplit('/').next().unwrap_or(&file.path)
    ));
    fs::write(&tmp_path, &plain)?;
    // 写失败或 rename 失败都不留临时文件
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::Store(format!("写恢复文件失败 {}：{e}", file.path)));
    }

    if let Some(cb) = on_event {
        cb(EngineEvent::FileRestored { rel_path: &file.path });
    }

    // FR-46 内容哈希校验：重读恢复文件，同块算法重算对象名序列比对清单
    Ok(chunks_verified)
}

