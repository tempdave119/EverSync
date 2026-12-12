//! 垃圾回收（design.md §5.5 / T-06 / FR-27）。
//!
//! 两阶段回收：
//! 1. **标记**：按保留策略淘汰的旧快照、以及不被任何现存快照引用的块，
//!    各写一条待删标记（`gc/snapshots/*` / `gc/orphans/*`，值为标记时间）。
//! 2. **清扫**：标记时间超过宽限期（默认 24h）的才真正删除——防「删除发生在恢复过程中」
//!    与误删；崩溃恢复遗留的孤儿块走同一机制（design §8.1）。
//!
//! 保护规则：
//! - 当前 head 指向的快照永不淘汰；
//! - 仍在宽限期的待删快照仍保护其引用的块（下一轮才真的失去引用）；
//! - 引用某块的快照清单解不开（密钥错 / 损坏）→ 整轮 GC 报错，不删任何块（宁可留垃圾）。
//!
//! 恢复任意保留快照（FR-28）依赖快照清单为全量而非 delta（T-05）——删除旧快照
//! 不破坏其余快照的可恢复性。

use std::collections::HashSet;

use crate::block::BlockKeys;
use crate::engine::manifest::open_manifest;
use crate::engine::restore::{list_snapshots, SnapshotInfo};
use crate::error::{Error, Result};
use crate::store::layout::TaskLayout;
use crate::store::Storage;
use crate::task_registry::RetentionPolicy;

/// 默认宽限期：24h（design §5.5）。
pub const DEFAULT_GRACE_SECS: i64 = 24 * 3600;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    /// 现存快照总数（策略评估前）。
    pub kept_snapshots: usize,
    /// 本轮新标记的待删快照数。
    pub snapshots_marked: usize,
    /// 本轮真正删除的快照数（标记已过期）。
    pub snapshots_deleted: usize,
    /// 本轮新标记的孤儿块数。
    pub blocks_marked: usize,
    /// 本轮真正删除的孤儿块数。
    pub blocks_deleted: usize,
}

/// 按保留策略选出应淘汰的快照（降序输入；至少保留 1 个，head 由调用方再剔除）。
pub fn plan_retention(
    snapshots: &[SnapshotInfo],
    policy: &RetentionPolicy,
    now: i64,
) -> Vec<String> {
    if snapshots.is_empty() {
        return Vec::new();
    }
    match policy {
        RetentionPolicy::Unlimited => Vec::new(),
        RetentionPolicy::Count { keep } => {
            let keep = (*keep).max(1);
            snapshots.iter().skip(keep).map(|s| s.obj_name.clone()).collect()
        }
        RetentionPolicy::Days { days } => {
            let cutoff = now - (*days as i64) * 86_400;
            snapshots
                .iter()
                .enumerate()
                .filter(|(i, s)| *i > 0 && s.created_at < cutoff)
                .map(|(_, s)| s.obj_name.clone())
                .collect()
        }
    }
}

/// 执行一轮 GC（标记 + 清扫；宽限期按 `grace_secs`）。
/// `now` 由调用方传入（测试可注入；生产用当前 Unix 秒）。
pub fn collect_garbage(
    store: &dyn Storage,
    layout: &TaskLayout,
    keys: Option<&BlockKeys>,
    policy: &RetentionPolicy,
    now: i64,
    grace_secs: i64,
) -> Result<GcStats> {
    let mut stats = GcStats::default();
    let snaps = list_snapshots(store, layout, keys)?;
    stats.kept_snapshots = snaps.len();

    // head 保护：无论策略如何，当前提交点永不淘汰
    let head_name = store
        .probe(&layout.head_key())?
        .map(|_| {
            store
                .get(&layout.head_key())
                .map_err(|e| Error::Integrity(format!("读取 head 失败：{e}")))
                .and_then(|raw| {
                    String::from_utf8(raw)
                        .map_err(|_| Error::Integrity("head 内容不是合法 UTF-8".into()))
                })
        })
        .transpose()?;

    let doomed: Vec<String> = plan_retention(&snaps, policy, now)
        .into_iter()
        .filter(|n| head_name.as_deref() != Some(n.as_str()))
        .collect();

    // 阶段 1：标记待删快照（已有标记保留原时间，不重置宽限期）
    for name in &doomed {
        let mark_key = layout.gc_snapshot_mark_key(name)?;
        if store.probe(&mark_key)?.is_none() {
            store.put(&mark_key, now.to_string().as_bytes())?;
            stats.snapshots_marked += 1;
        }
    }

    // 阶段 2：清扫过期待删快照
    for key in store.list(&layout.gc_snapshot_mark_prefix())? {
        let Some(name) = last_segment(&key) else { continue };
        let marked_at = read_marked_at(store, &key, now)?;
        if now - marked_at < grace_secs {
            continue;
        }
        let snap_key = layout.snapshot_key(&name)?;
        if store.probe(&snap_key)?.is_some() {
            store.delete(&snap_key)?;
            stats.snapshots_deleted += 1;
        }
        store.delete(&key)?;
    }

    // 引用并集：现存快照（含宽限期内待删的）全部保护其块
    let mut referenced: HashSet<String> = HashSet::new();
    for key in store.list(&layout.snapshot_prefix())? {
        let Some(name) = last_segment(&key) else { continue };
        let data = store.get(&key)?;
        let manifest = open_manifest(keys, &name, &data).map_err(|e| {
            Error::Integrity(format!(
                "GC 中止：快照 {name} 解开失败（{e}）——不删除任何块以免误删"
            ))
        })?;
        for file in &manifest.files {
            for chunk in &file.chunks {
                referenced.insert(chunk.clone());
            }
        }
    }

    // 现代块集合 vs 引用并集 → 孤儿
    let mut orphan_names: HashSet<String> = HashSet::new();
    for key in store.list(&layout.block_prefix())? {
        let Some(name) = block_name_from_key(&key) else { continue };
        if !referenced.contains(&name) {
            orphan_names.insert(name);
        }
    }

    // 阶段 1：标记孤儿块
    for name in &orphan_names {
        let mark_key = layout.gc_orphan_mark_key(name)?;
        if store.probe(&mark_key)?.is_none() {
            store.put(&mark_key, now.to_string().as_bytes())?;
            stats.blocks_marked += 1;
        }
    }

    // 阶段 2：清扫过期孤儿块；又被引用的块撤销标记
    for key in store.list(&layout.gc_orphan_mark_prefix())? {
        let Some(name) = last_segment(&key) else { continue };
        if !orphan_names.contains(&name) {
            store.delete(&key)?;
            continue;
        }
        let marked_at = read_marked_at(store, &key, now)?;
        if now - marked_at < grace_secs {
            continue;
        }
        store.delete(&layout.block_key(&name)?)?;
        store.delete(&key)?;
        stats.blocks_deleted += 1;
    }

    Ok(stats)
}

/// `blocks/<n0n1>/<n2..>` → 对象名（`n0n1` + 其余）。
fn block_name_from_key(key: &str) -> Option<String> {
    let idx = key.find("/blocks/")? + "/blocks/".len();
    let (bucket, rest) = key[idx..].split_once('/')?;
    Some(format!("{bucket}{rest}"))
}

fn last_segment(key: &str) -> Option<String> {
    key.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string)
}

/// 读标记时间；解析失败按「刚刚标记」处理（保守：延迟删除而不是立即删）。
fn read_marked_at(store: &dyn Storage, key: &str, now: i64) -> Result<i64> {
    let raw = store.get(key)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| Error::Integrity(format!("GC 标记不是合法 UTF-8：{key}")))?;
    Ok(text.trim().parse::<i64>().unwrap_or(now))
}
