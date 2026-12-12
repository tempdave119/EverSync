//! v1 块大小验收：`acceptance_mvp.rs` 用 64 KiB 块器，生产默认 8 MiB 下的真实路径
//! 从未被端到端覆盖。本文件补两条真实风险：
//!
//! 1. 8 MiB 块下跨块大文件（> 8 MiB）备份 → 清空 → 恢复 → 逐文件字节校验；
//! 2. 块大小变更后的混合状态：未变化文件沿用旧块、变化文件按新块上传，
//!    旧快照与新快照都必须可恢复（FR-28 时间点恢复）。
//!
//! 背景：块大小调整只影响**本轮发生变化的文件**——diff 按 size/mtime/mode 判定，
//! 未变化文件继续引用旧块。因此同一任务的目的地里会长期存在多种块大小的对象，
//! 恢复不依赖块大小是必须成立的前提（restore 逐块按清单取，与块大小无关）。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::BlockKeys;
use eversync_core::chunker::{Chunker, FixedChunker};
use eversync_core::crypto::{random_bytes, KEY_LEN};
use eversync_core::engine::restore::restore_snapshot;
use eversync_core::engine::round::{sync_round, RoundStats};
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::index::Index;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-chunk-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const TASK_ID: &str = "c1a2b3d4e5f60718293a4b5c6d7e8f90";
const K_BLOCK: [u8; KEY_LEN] = [0x31; KEY_LEN];
const K_ADDR: [u8; KEY_LEN] = [0x42; KEY_LEN];

fn sync_with(
    chunker: &dyn Chunker,
    source: &Path,
    dest: &Path,
    keys: Option<&BlockKeys>,
    index: &Index,
) -> RoundStats {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    sync_round(
        source,
        &ExcludeRules::default(),
        &store,
        &layout,
        keys,
        chunker,
        index,
        None,
    )
    .unwrap()
}

/// 恢复并断言「无失败、无不符、全部校验通过」。
fn restore_all(dest: &Path, keys: Option<&BlockKeys>, snap: &str, target: &Path) {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let stats = restore_snapshot(&store, &layout, keys, snap, target, false, None).unwrap();
    assert!(stats.failed.is_empty(), "恢复不应有失败：{stats:?}");
    assert!(stats.mismatched.is_empty(), "不应有内容不符：{stats:?}");
    assert_eq!(stats.verified, stats.total_files, "全部文件应校验通过：{stats:?}");
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

#[test]
fn test_acceptance_生产块大小_跨块大文件_备份清空恢复字节全等() {
    let source = TempRoot::new("big-src");
    let dest = TempRoot::new("big-dst");
    let state = TempRoot::new("big-state");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&state.0.join("index.db")).unwrap();

    let files: Vec<(String, Vec<u8>)> = vec![
        // 20 MiB → 8 + 8 + 4 MiB 三块
        ("archive-20m.bin".into(), random_bytes(20 * 1024 * 1024)),
        // 恰好整块边界
        ("exact-8m.bin".into(), random_bytes(8 * 1024 * 1024)),
        // 边界差一字节（末块仅 8 MiB - 1）
        ("under-8m.bin".into(), random_bytes(8 * 1024 * 1024 - 1)),
        ("tiny.bin".into(), random_bytes(37)),
        ("empty.bin".into(), Vec::new()),
    ];
    for (rel, data) in &files {
        write(&source.0, rel, data);
    }

    let chunker = FixedChunker::default();
    assert_eq!(chunker.chunk_size(), 8 * 1024 * 1024, "验收必须走生产默认块大小");
    let stats = sync_with(&chunker, &source.0, &dest.0, Some(&keys), &index);
    assert!(stats.failed.is_empty(), "同步不应有失败：{stats:?}");
    // 20 MiB(3) + 8 MiB(1) + (8 MiB - 1)(1) + tiny(1) = 6 块；空文件不产生块
    assert_eq!(stats.uploaded_blocks, 6, "块数应与 8 MiB 分块一致：{stats:?}");
    let snap = stats.snapshot_name.clone().expect("应产出快照");

    fs::remove_dir_all(&source.0).unwrap();
    let target = TempRoot::new("big-out");
    restore_all(&dest.0, Some(&keys), &snap, &target.0);
    for (rel, data) in &files {
        let restored = fs::read(target.0.join(rel))
            .unwrap_or_else(|e| panic!("恢复缺失 {rel}：{e}"));
        assert_eq!(restored.len(), data.len(), "恢复大小不符：{rel}");
        assert_eq!(&restored, data, "恢复字节应与源完全一致：{rel}");
    }
}

#[test]
fn test_acceptance_块大小变更_混合块可恢复且旧快照仍可用() {
    let source = TempRoot::new("mix-src");
    let dest = TempRoot::new("mix-dst");
    let state = TempRoot::new("mix-state");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&state.0.join("index.db")).unwrap();

    // 首轮用 64 KiB（模拟历史任务的小块数据）
    let a_v1 = random_bytes(1024 * 1024 + 9); // 17 块
    let b_v1 = random_bytes(300 * 1024); // 5 块
    write(&source.0, "a.bin", &a_v1);
    write(&source.0, "b.bin", &b_v1);

    let old = FixedChunker::new(64 * 1024);
    let first = sync_with(&old, &source.0, &dest.0, Some(&keys), &index);
    assert!(first.failed.is_empty(), "首轮不应有失败：{first:?}");
    assert_eq!(first.uploaded_blocks, 17 + 5, "首轮块数不符：{first:?}");
    let snap_v1 = first.snapshot_name.clone().expect("首轮应产出快照");

    // 只改 b.bin（大小也变，确保 diff 判定为变更）
    let b_v2 = random_bytes(300 * 1024 + 1);
    write(&source.0, "b.bin", &b_v2);

    // 次轮切到生产默认 8 MiB
    let new = FixedChunker::default();
    let second = sync_with(&new, &source.0, &dest.0, Some(&keys), &index);
    assert!(second.failed.is_empty(), "次轮不应有失败：{second:?}");
    assert_eq!(second.changed_files, 1, "只有 b.bin 变化：{second:?}");
    assert_eq!(second.unchanged_files, 1, "a.bin 应跳过并沿用旧块：{second:?}");
    assert_eq!(second.uploaded_blocks, 1, "变化文件按 8 MiB 分块只上传 1 块：{second:?}");
    let snap_v2 = second.snapshot_name.clone().expect("次轮应产出快照");

    // 旧快照恢复：两份内容都是首轮版本
    let out_v1 = TempRoot::new("mix-out1");
    restore_all(&dest.0, Some(&keys), &snap_v1, &out_v1.0);
    assert_eq!(fs::read(out_v1.0.join("a.bin")).unwrap(), a_v1);
    assert_eq!(fs::read(out_v1.0.join("b.bin")).unwrap(), b_v1);

    // 新快照恢复：a.bin 仍来自旧的 64 KiB 块，b.bin 来自新的 8 MiB 块
    let out_v2 = TempRoot::new("mix-out2");
    restore_all(&dest.0, Some(&keys), &snap_v2, &out_v2.0);
    assert_eq!(fs::read(out_v2.0.join("a.bin")).unwrap(), a_v1);
    assert_eq!(fs::read(out_v2.0.join("b.bin")).unwrap(), b_v2);
}
