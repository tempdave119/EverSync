//! 快照保留与 GC 验收（FR-27 / T-06 / design §5.5）：
//! 保留策略（数量/天数/无限）、两阶段回收（标记 → 宽限期 → 删除）、head 保护、
//! 待删快照在宽限期内仍保护其块、最新快照恢复不受影响。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::chunker::FixedChunker;
use eversync_core::engine::gc::{collect_garbage, plan_retention, DEFAULT_GRACE_SECS};
use eversync_core::engine::restore::{list_snapshots, restore_snapshot, SnapshotInfo};
use eversync_core::engine::round::sync_round;
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::index::Index;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::Storage;
use eversync_core::task_registry::RetentionPolicy;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-gc-test-{tag}-{}-{nanos}",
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

const TASK_ID: &str = "9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a";

struct Env {
    source: TempRoot,
    dest: TempRoot,
    state: TempRoot,
}

impl Env {
    fn new(tag: &str) -> Self {
        Self {
            source: TempRoot::new(&format!("{tag}-src")),
            dest: TempRoot::new(&format!("{tag}-dst")),
            state: TempRoot::new(&format!("{tag}-state")),
        }
    }

    fn round(&self, index: &Index) -> String {
        let store = LocalDirStore::new(&self.dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        let stats = sync_round(
            &self.source.0,
            &ExcludeRules::default(),
            &store,
            &layout,
            None,
            &FixedChunker::new(64 * 1024),
            index,
            None,
        )
        .unwrap();
        assert!(stats.failed.is_empty());
        stats.snapshot_name.expect("每轮应有快照")
    }
}

fn snapshot_info(name: &str, created_at: i64) -> SnapshotInfo {
    SnapshotInfo {
        obj_name: name.to_string(),
        created_at,
        parent: None,
        file_count: 1,
    }
}

#[test]
fn test_gc_保留策略_按数量天数与无限() {
    let snaps = vec![
        snapshot_info("NEWEST", 3000),
        snapshot_info("MID", 2000),
        snapshot_info("OLD", 1000),
    ];
    // 降序输入；Count 保留前 N
    assert_eq!(
        plan_retention(&snaps, &RetentionPolicy::Count { keep: 2 }, 4000),
        vec!["OLD".to_string()]
    );
    assert_eq!(
        plan_retention(&snaps, &RetentionPolicy::Count { keep: 1 }, 4000),
        vec!["MID".to_string(), "OLD".to_string()]
    );
    // Count 0 也至少保留 1 个（防止策略误配清空全部）
    assert_eq!(
        plan_retention(&snaps, &RetentionPolicy::Count { keep: 0 }, 4000),
        vec!["MID".to_string(), "OLD".to_string()]
    );
    // Days：只淘汰超期且非最新的
    assert_eq!(
        plan_retention(&snaps, &RetentionPolicy::Days { days: 1 }, 3000 + 86_400 * 2),
        vec!["MID".to_string(), "OLD".to_string()]
    );
    assert_eq!(
        plan_retention(&snaps, &RetentionPolicy::Unlimited, 999_999),
        Vec::<String>::new()
    );
}

#[test]
fn test_gc_两阶段回收_宽限期保护快照与其块_过期后删除() {
    let env = Env::new("grace");
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    // 两轮不同内容：v1 的块只被旧快照引用
    fs::write(env.source.0.join("a.txt"), b"version-one").unwrap();
    env.round(&index);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(env.source.0.join("a.txt"), b"version-two-longer").unwrap();
    let snap_v2 = env.round(&index);
    assert_eq!(list_snapshots(&store, &layout, None).unwrap().len(), 2);

    let policy = RetentionPolicy::Count { keep: 1 };
    let t0 = 1_800_000_000;

    // 第一轮：只标记，不删（宽限期 24h 未到）；旧快照仍保护其块
    let stats = collect_garbage(&store, &layout, None, &policy, t0, DEFAULT_GRACE_SECS).unwrap();
    assert_eq!(stats.snapshots_marked, 1);
    assert_eq!(stats.snapshots_deleted, 0);
    assert_eq!(stats.blocks_marked, 0, "待删快照仍引用旧块，不应标孤儿：{stats:?}");
    assert_eq!(list_snapshots(&store, &layout, None).unwrap().len(), 2);

    // 第二轮（宽限期已过）：删旧快照；旧块此时成孤儿 → 只标记
    let stats = collect_garbage(
        &store,
        &layout,
        None,
        &policy,
        t0 + DEFAULT_GRACE_SECS + 1,
        DEFAULT_GRACE_SECS,
    )
    .unwrap();
    assert_eq!(stats.snapshots_deleted, 1);
    assert!(stats.blocks_marked >= 1, "旧块应被标记：{stats:?}");
    assert_eq!(stats.blocks_deleted, 0, "块也要过宽限期才删");
    assert_eq!(list_snapshots(&store, &layout, None).unwrap().len(), 1);

    // 第三轮（块标记也已过期）：删孤儿块
    let stats = collect_garbage(
        &store,
        &layout,
        None,
        &policy,
        t0 + DEFAULT_GRACE_SECS * 2 + 2,
        DEFAULT_GRACE_SECS,
    )
    .unwrap();
    assert!(stats.blocks_deleted >= 1, "孤儿块应被删除：{stats:?}");

    // 最新快照仍可恢复且内容正确
    let target = TempRoot::new("grace-out");
    let restored = restore_snapshot(
        &store,
        &layout,
        None,
        &snap_v2,
        &target.0,
        false,
        None,
    )
    .unwrap();
    assert_eq!(restored.verified, 1);
    assert_eq!(fs::read(target.0.join("a.txt")).unwrap(), b"version-two-longer");
}

#[test]
fn test_gc_head保护_策略过激也不淘汰当前提交点() {
    let env = Env::new("head");
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    fs::write(env.source.0.join("a.txt"), b"one").unwrap();
    env.round(&index);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(env.source.0.join("b.txt"), b"two").unwrap();
    let head = env.round(&index);

    // keep=0：理论上想全淘汰，但 head 必须保留
    let stats = collect_garbage(
        &store,
        &layout,
        None,
        &RetentionPolicy::Count { keep: 0 },
        1_900_000_000,
        0,
    )
    .unwrap();
    assert_eq!(stats.snapshots_marked, 1, "只应淘汰非 head 的旧快照");
    assert_eq!(stats.snapshots_deleted, 1);
    let remaining = list_snapshots(&store, &layout, None).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].obj_name, head, "head 快照必须保留");
}

#[test]
fn test_gc_立即清理_宽限为0时同轮标记并删除() {
    let env = Env::new("immediate");
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    for i in 0..3 {
        fs::write(env.source.0.join("a.txt"), format!("content-{i}")).unwrap();
        env.round(&index);
        if i < 2 {
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
    }
    let stats = collect_garbage(
        &store,
        &layout,
        None,
        &RetentionPolicy::Count { keep: 1 },
        2_000_000_000,
        0,
    )
    .unwrap();
    assert_eq!(stats.snapshots_marked, 2);
    assert_eq!(stats.snapshots_deleted, 2);
    assert_eq!(list_snapshots(&store, &layout, None).unwrap().len(), 1);
    // 快照标记目录已清空
    assert!(store.list(&layout.gc_snapshot_mark_prefix()).unwrap().is_empty());
}
