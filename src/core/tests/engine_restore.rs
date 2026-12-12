//! 恢复管线集成测试：端到端恢复、校验、失败隔离、非空目录拒绝（design §8.1 / FR-43~46）。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::BlockKeys;
use eversync_core::chunker::FixedChunker;
use eversync_core::crypto::KEY_LEN;
use eversync_core::engine::events::EngineEvent;
use eversync_core::engine::restore::{
    deleted_files, list_snapshots, restore_snapshot, restore_snapshot_cancellable,
    restore_snapshot_filtered,
};
use eversync_core::engine::round::sync_round;
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::error::Error;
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
            "eversync-restore-test-{}-{}-{}",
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

const TASK_ID: &str = "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a41";
const K_BLOCK: [u8; KEY_LEN] = [0x55; KEY_LEN];
const K_ADDR: [u8; KEY_LEN] = [0x66; KEY_LEN];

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

    /// 同步一轮，返回最新快照名。
    fn round(&self, keys: Option<&BlockKeys>, index: &Index) -> String {
        let store = LocalDirStore::new(&self.dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        let chunker = FixedChunker::new(1024);
        let stats = sync_round(
            &self.source.0,
            &ExcludeRules::default(),
            &store,
            &layout,
            keys,
            &chunker,
            index,
            None,
        )
        .unwrap();
        stats.snapshot_name.unwrap()
    }
}

#[test]
fn test_restore_加密任务端到端_多文件多块_逐文件校验通过() {
    let env = Env::new("e2e");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::write(env.source.0.join("big.bin"), vec![0xAB; 2048]).unwrap(); // 2 块
    fs::create_dir_all(env.source.0.join("sub")).unwrap();
    fs::write(env.source.0.join("sub/nested.txt"), b"nested content").unwrap();
    let snap = env.round(Some(&keys), &index);

    // 加密任务目的地无明文：块字节中不得出现源文件明文片段
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let block_key = &store.list(&layout.block_prefix()).unwrap()[0];
    let block = store.get(block_key).unwrap();
    assert!(
        !block.windows(14).any(|w| w == b"nested content"),
        "加密块不应含明文片段"
    );

    // 离线副本恢复（FR-43）：同一目的地目录直接恢复
    let target = TempRoot::new("restore-out");
    let stats = restore_snapshot(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        None,
    )
    .unwrap();

    assert_eq!(stats.total_files, 2);
    assert_eq!(stats.restored, 2);
    assert_eq!(stats.verified, 2, "逐文件内容哈希校验应全部通过：{stats:?}");
    assert!(stats.failed.is_empty() && stats.mismatched.is_empty());

    assert_eq!(fs::read(target.0.join("big.bin")).unwrap(), vec![0xAB; 2048]);
    assert_eq!(
        fs::read(target.0.join("sub/nested.txt")).unwrap(),
        b"nested content"
    );
    // 不留半成品临时文件（FR-45）
    let leftovers: Vec<_> = fs::read_dir(&target.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".eversync-restore-"))
        .collect();
    assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
}

#[test]
fn test_restore_未加密任务_对象名重算校验通过() {
    let env = Env::new("plain");
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"plain alpha").unwrap();
    let snap = env.round(None, &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("plain-out");
    let stats = restore_snapshot(
        &store,
        &layout,
        None,
        &snap,
        &target.0,
        false,
        None,
    )
    .unwrap();
    assert_eq!(stats.verified, 1);
    assert_eq!(fs::read(target.0.join("a.txt")).unwrap(), b"plain alpha");
}

#[test]
fn test_restore_单文件失败_其他文件继续且失败清单可见() {
    let env = Env::new("partial");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"alpha").unwrap();
    fs::write(env.source.0.join("b.txt"), b"beta").unwrap();
    let snap = env.round(Some(&keys), &index);

    // 外部破坏 a.txt 的某一个块：AEAD 解不开 → 该文件失败，b.txt 正常恢复
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    // 找到任一块破坏（两个文件各 1 块；破坏 list 第一个，逐个试到破坏生效）
    let block_keys = store.list(&layout.block_prefix()).unwrap();
    let mut broke_a = false;
    for key in &block_keys {
        let mut data = store.get(key).unwrap();
        let mid = data.len() / 2;
        data[mid] ^= 0xFF;
        store.put(key, &data).unwrap();
        // 验证这次破坏确实让某文件解不开：重试恢复
        let target = TempRoot::new(&format!("p-{}", broke_a));
        let stats = restore_snapshot(
            &store,
            &layout,
            Some(&keys),
            &snap,
            &target.0,
            true,
            None,
        );
        if let Ok(s) = &stats {
            if s.failed.len() == 1 {
                let (failed_path, _) = &s.failed[0];
                assert_eq!(s.restored, 1, "另一文件应恢复成功：{s:?}");
                assert_eq!(s.verified, 1);
                assert!(
                    failed_path == "a.txt" || failed_path == "b.txt",
                    "失败文件应可追踪：{failed_path}"
                );
                broke_a = true;
                // 目标里应只有成功那个文件 + 失败的不存在
                break;
            }
        }
        // 这次破坏没让任何文件失败（不可能——两个文件各引用一块），
        // 继续破坏下一块作为兜底
    }
    assert!(broke_a, "破坏密文后应恰好失败一个文件");
}

#[test]
fn test_restore_非空目录_默认拒绝_覆盖确认后允许() {
    let env = Env::new("nonempty");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"alpha").unwrap();
    let snap = env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("nonempty-out");
    fs::write(target.0.join("existing.txt"), b"keep me").unwrap();

    let err = restore_snapshot(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        None,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, Error::Store(_)));
    assert!(msg.contains("非空"), "应提示非空目录被拒绝：{msg}");
    assert_eq!(
        fs::read(target.0.join("existing.txt")).unwrap(),
        b"keep me",
        "拒绝后不得动目标目录"
    );

    // 显式确认覆盖后允许，同名不存在不覆盖已有文件
    let stats = restore_snapshot(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        true,
        None,
    )
    .unwrap();
    assert_eq!(stats.restored, 1);
    assert_eq!(
        fs::read(target.0.join("existing.txt")).unwrap(),
        b"keep me",
        "覆盖模式只写清单内文件"
    );
}

#[test]
fn test_restore_只恢复子目录_其余不写() {
    let env = Env::new("prefix-dir");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::write(env.source.0.join("root.txt"), b"root").unwrap();
    // 前缀近似的干扰项：subway.txt 不属于子目录 sub
    fs::write(env.source.0.join("subway.txt"), b"not-in-sub").unwrap();
    fs::create_dir_all(env.source.0.join("sub/deep")).unwrap();
    fs::write(env.source.0.join("sub/a.txt"), b"a").unwrap();
    fs::write(env.source.0.join("sub/deep/b.txt"), b"b").unwrap();
    let snap = env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("prefix-dir-out");
    let stats = restore_snapshot_filtered(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        Some("sub"),
        None,
    )
    .unwrap();

    assert_eq!(stats.total_files, 2, "只应匹配子目录下两个文件：{stats:?}");
    assert_eq!(stats.verified, 2, "全部应校验通过：{stats:?}");
    assert!(target.0.join("sub/a.txt").exists());
    assert!(target.0.join("sub/deep/b.txt").exists());
    assert!(!target.0.join("root.txt").exists(), "子目录外的文件不应恢复");
    assert!(
        !target.0.join("subway.txt").exists(),
        "前缀近似但非子目录的文件不应恢复"
    );
}

#[test]
fn test_restore_只恢复单文件_精确匹配() {
    let env = Env::new("prefix-file");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::create_dir_all(env.source.0.join("sub")).unwrap();
    fs::write(env.source.0.join("sub/a.txt"), b"a").unwrap();
    fs::write(env.source.0.join("sub/b.txt"), b"b").unwrap();
    let snap = env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("prefix-file-out");
    let stats = restore_snapshot_filtered(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        Some("sub/a.txt"),
        None,
    )
    .unwrap();

    assert_eq!(stats.total_files, 1);
    assert_eq!(stats.verified, 1);
    assert_eq!(fs::read(target.0.join("sub/a.txt")).unwrap(), b"a");
    assert!(!target.0.join("sub/b.txt").exists(), "其余文件不应恢复");
}

#[test]
fn test_restore_路径不存在_报错不静默() {
    let env = Env::new("prefix-miss");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"a").unwrap();
    let snap = env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("prefix-miss-out");
    let err = restore_snapshot_filtered(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        Some("nope"),
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("没有匹配"), "实际：{err}");
}

#[test]
fn test_restore_中途取消_保留已恢复文件() {
    let env = Env::new("cancel");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::write(env.source.0.join("a.txt"), b"a").unwrap();
    fs::write(env.source.0.join("b.txt"), b"b").unwrap();
    fs::write(env.source.0.join("c.txt"), b"c").unwrap();
    let snap = env.round(Some(&keys), &index);

    // 恢复完第一个文件后置位取消：后续文件不再处理
    let flag = Arc::new(AtomicBool::new(false));
    let trip = flag.clone();
    let cb = move |e: EngineEvent<'_>| {
        if let EngineEvent::FileRestored { .. } = e {
            trip.store(true, Ordering::SeqCst);
        }
    };

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let target = TempRoot::new("cancel-out");
    let stats = restore_snapshot_cancellable(
        &store,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        None,
        Some(&cb),
        Some(flag.as_ref()),
    )
    .unwrap();

    assert!(stats.cancelled, "应标记为已取消：{stats:?}");
    assert_eq!(stats.total_files, 3);
    assert_eq!(stats.restored, 1, "只应恢复第一个文件：{stats:?}");
    let restored_now = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .filter(|n| target.0.join(n).exists())
        .count();
    assert_eq!(restored_now, 1, "目标目录应只留下已恢复的那一个文件");
}

#[test]
fn test_deleted_files_旧快照有而当前无_可单文件找回() {
    let env = Env::new("deleted");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::write(env.source.0.join("keep.txt"), b"keep").unwrap();
    fs::write(env.source.0.join("gone.txt"), b"gone-content").unwrap();
    let snap_old = env.round(Some(&keys), &index);

    // 删掉一个文件再同步：新清单不再包含 gone.txt
    fs::remove_file(env.source.0.join("gone.txt")).unwrap();
    let snap_new = env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    let deleted = deleted_files(&store, &layout, Some(&keys), &snap_old).unwrap();
    assert_eq!(deleted.len(), 1, "应只列出被删的一个文件：{deleted:?}");
    assert_eq!(deleted[0].path, "gone.txt");

    // 与 head 同一快照时没有差集
    assert!(
        deleted_files(&store, &layout, Some(&keys), &snap_new)
            .unwrap()
            .is_empty(),
        "当前快照自身不应有已删文件"
    );

    // 从旧快照只恢复这个文件（FR-29 找回）
    let target = TempRoot::new("deleted-out");
    let stats = restore_snapshot_filtered(
        &store,
        &layout,
        Some(&keys),
        &snap_old,
        &target.0,
        false,
        Some("gone.txt"),
        None,
    )
    .unwrap();
    assert_eq!(stats.restored, 1);
    assert_eq!(
        fs::read(target.0.join("gone.txt")).unwrap(),
        b"gone-content"
    );
    assert!(
        !target.0.join("keep.txt").exists(),
        "只恢复选中的文件"
    );
}

#[test]
fn test_restore_快照列表_按时间降序且条目完整() {
    let env = Env::new("list");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    fs::write(env.source.0.join("a.txt"), b"v1").unwrap();
    env.round(Some(&keys), &index);
    fs::write(env.source.0.join("a.txt"), b"v2-longer").unwrap();
    env.round(Some(&keys), &index);

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let snaps = list_snapshots(&store, &layout, Some(&keys)).unwrap();
    assert_eq!(snaps.len(), 2, "两轮两个快照：{snaps:?}");
    // 首尾关系由 parent 链确定（同秒内按名排序，先后不代表时间）
    let first = snaps.iter().find(|s| s.parent.is_none()).expect("首个快照无 parent");
    let second = snaps.iter().find(|s| s.parent.is_some()).expect("第二个快照有 parent");
    assert!(second.created_at >= first.created_at);
    assert_eq!(second.parent.as_deref(), Some(first.obj_name.as_str()), "parent 指向首快照");
    // 列表按时间降序：created_at 不同时新的在前
    if snaps[0].created_at != snaps[1].created_at {
        assert!(snaps[0].created_at > snaps[1].created_at);
    }
}
