//! 多任务并行与隔离验收（FR-06 / G5）：同一目的地根下两个任务并发同步，
//! 索引、对象前缀、快照互不干扰，各自可独立恢复。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::chunker::FixedChunker;
use eversync_core::engine::restore::restore_snapshot;
use eversync_core::engine::round::sync_round;
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::index::Index;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::Storage;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-parallel-{tag}-{}-{nanos}",
            std::process::id()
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

const TASK_A: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const TASK_B: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";

fn sync_rounds(source: &std::path::Path, root: &std::path::Path, state: &std::path::Path, task_id: &str) -> String {
    let store = LocalDirStore::new(root).unwrap();
    let layout = TaskLayout::new(task_id).unwrap();
    let chunker = FixedChunker::new(64 * 1024);
    let index = Index::open(&state.join(format!("{task_id}.db"))).unwrap();
    let mut last = String::new();
    for _ in 0..3 {
        let stats = sync_round(
            source,
            &ExcludeRules::default(),
            &store,
            &layout,
            None,
            &chunker,
            &index,
            None,
        )
        .unwrap();
        assert!(stats.failed.is_empty());
        last = stats.snapshot_name.expect("每轮都应有新快照");
    }
    last
}

#[test]
fn test_parallel_两任务同一目的地根_并发同步与恢复互不干扰() {
    let root = TempRoot::new("root"); // 两个任务共享的目的地根
    let state = TempRoot::new("state");
    let src_a = TempRoot::new("src-a");
    let src_b = TempRoot::new("src-b");

    // 同名文件不同内容 + 各自独有文件
    fs::write(src_a.0.join("shared.txt"), b"content-from-A").unwrap();
    fs::write(src_a.0.join("only-a.bin"), vec![0xAA; 70 * 1024]).unwrap();
    fs::write(src_b.0.join("shared.txt"), b"content-from-B-longer").unwrap();
    fs::write(src_b.0.join("only-b.bin"), vec![0xBB; 40 * 1024]).unwrap();

    // 并发：两线程各跑 3 轮（任务 A / B，独立索引与 prefix）
    let (root_a, state_a, src_a_path) = (root.0.clone(), state.0.clone(), src_a.0.clone());
    let (root_b, state_b, src_b_path) = (root.0.clone(), state.0.clone(), src_b.0.clone());
    let ha = std::thread::spawn(move || sync_rounds(&src_a_path, &root_a, &state_a, TASK_A));
    let hb = std::thread::spawn(move || sync_rounds(&src_b_path, &root_b, &state_b, TASK_B));
    let snap_a = ha.join().expect("任务 A 线程不应 panic");
    let snap_b = hb.join().expect("任务 B 线程不应 panic");
    assert_ne!(snap_a, snap_b, "两任务快照对象名不应相同（内容不同）");

    let store = LocalDirStore::new(&root.0).unwrap();
    let layout_a = TaskLayout::new(TASK_A).unwrap();
    let layout_b = TaskLayout::new(TASK_B).unwrap();

    // head 各区其主：A 的 head 指向 A 快照，B 的指向 B 快照
    assert_eq!(
        String::from_utf8(store.get(&layout_a.head_key()).unwrap()).unwrap(),
        snap_a
    );
    assert_eq!(
        String::from_utf8(store.get(&layout_b.head_key()).unwrap()).unwrap(),
        snap_b
    );

    // 对象前缀隔离：两任务的块/快照集合无交集
    let blocks_a = store.list(&layout_a.block_prefix()).unwrap();
    let blocks_b = store.list(&layout_b.block_prefix()).unwrap();
    assert!(!blocks_a.is_empty() && !blocks_b.is_empty());
    assert!(
        blocks_a.iter().all(|k| !blocks_b.contains(k)),
        "两任务块对象不应重叠"
    );

    // 各自恢复，与各自源一致
    for (layout, snap, src, expect_shared, expect_only) in [
        (&layout_a, &snap_a, &src_a.0, b"content-from-A".as_slice(), "only-a.bin"),
        (&layout_b, &snap_b, &src_b.0, b"content-from-B-longer".as_slice(), "only-b.bin"),
    ] {
        let target = TempRoot::new("out");
        let stats = restore_snapshot(
            &store,
            layout,
            None,
            snap,
            &target.0,
            false,
            None,
        )
        .unwrap();
        assert_eq!(stats.verified, 2, "两文件都应校验通过：{stats:?}");
        assert_eq!(fs::read(target.0.join("shared.txt")).unwrap(), expect_shared);
        assert!(target.0.join(expect_only).exists(), "独有文件应恢复：{expect_only}");
        assert_eq!(
            fs::read(target.0.join("only-a.bin")).is_err(),
            expect_only != "only-a.bin",
            "不应混入另一任务的文件"
        );
        // 与源完整比对（含另一任务独有的文件不存在）
        let src_files = src.read_dir().unwrap().count();
        let out_files = target.0.read_dir().unwrap().count();
        assert_eq!(src_files, out_files, "恢复目录应恰为源的文件集");
    }
}
