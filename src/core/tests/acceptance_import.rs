//! 换机导入验收（FR-42 / wbs 16.3）：
//! 删掉本机索引与注册表（模拟新机器），只凭目的地数据仍能：
//! 发现任务 → 看到版本数 → 恢复最新版本与历史版本。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::BlockKeys;
use eversync_core::chunker::FixedChunker;
use eversync_core::crypto::{random_bytes, MasterKey, KEY_LEN};
use eversync_core::engine::restore::restore_snapshot;
use eversync_core::engine::round::{sync_round, RoundStats};
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::import::scan_local_destination;
use eversync_core::index::Index;
use eversync_core::keys::TaskKeys;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::Storage;
use eversync_core::task::TaskManifest;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-import-acc-{tag}-{}-{nanos}",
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

const TASK_ID: &str = "d1e2f3a4b5c60718293a4b5c6d7e8f90";

fn sync_with(source: &Path, dest: &Path, keys: &BlockKeys, index: &Index) -> RoundStats {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    sync_round(
        source,
        &ExcludeRules::default(),
        &store,
        &layout,
        Some(keys),
        &FixedChunker::default(),
        index,
        None,
    )
    .unwrap()
}

fn restore_all(dest: &Path, keys: &BlockKeys, snap: &str, target: &Path) {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let stats = restore_snapshot(&store, &layout, Some(keys), snap, target, false, None).unwrap();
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
fn test_acceptance_换机导入_仅凭目的地发现任务并恢复两个版本() {
    let source = TempRoot::new("src");
    let dest = TempRoot::new("dst");
    let state = TempRoot::new("state");
    let keys = {
        // 真实主密钥 + keys.bin：与生产一致（扫描只判断 keys.bin 是否存在）
        let mut mk_bytes = [0u8; KEY_LEN];
        mk_bytes.copy_from_slice(&random_bytes(KEY_LEN));
        let mk = MasterKey::from_bytes(&mk_bytes);
        let store = LocalDirStore::new(&dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        // 真实任务在创建时写 task.json 与 keys.bin（sync_round 不写）
        TaskManifest::new(TASK_ID, "0.1.0")
            .unwrap()
            .save(&store, &layout)
            .unwrap();
        let keys_json = TaskKeys::create(&mk, Some("import-test-password"), None)
            .unwrap()
            .to_json()
            .unwrap();
        store
            .put(&layout.task_keys_key(), keys_json.as_bytes())
            .unwrap();
        BlockKeys::from_master(&mk)
    };
    let index = Index::open(&state.0.join("index.db")).unwrap();

    // 第一轮：v1 内容
    write(&source.0, "notes/a.txt", b"version 1");
    write(&source.0, "b.bin", &random_bytes(1024));
    let first = sync_with(&source.0, &dest.0, &keys, &index);
    assert!(first.failed.is_empty(), "{first:?}");
    let snap_v1 = first.snapshot_name.clone().expect("首轮应产出快照");

    // 第二轮：修改 a.txt，产出 v2
    write(&source.0, "notes/a.txt", b"version 2, longer content");
    let second = sync_with(&source.0, &dest.0, &keys, &index);
    assert!(second.failed.is_empty(), "{second:?}");
    assert_eq!(second.changed_files, 1, "只应有一个文件变化：{second:?}");
    let snap_v2 = second.snapshot_name.clone().expect("次轮应产出快照");

    // 模拟新机器：本机索引与注册表全部不存在，只剩目的地
    drop(index);
    fs::remove_dir_all(&state.0).unwrap();

    // 发现：不解锁、不碰 keys.bin 内容即可列出
    let report = scan_local_destination(&dest.0).unwrap();
    assert!(report.skipped.is_empty(), "不应有跳过：{:?}", report.skipped);
    assert_eq!(report.candidates.len(), 1, "应恰好发现一个任务");
    let c = &report.candidates[0];
    assert_eq!(c.task_id, TASK_ID);
    assert!(c.encrypted, "有 keys.bin 应判定为加密任务");
    assert_eq!(c.snapshot_count, 2, "应看到两个可恢复版本");
    assert!(c.has_head, "已提交过快照");

    // 最新版本恢复
    let out_v2 = TempRoot::new("out2");
    restore_all(&dest.0, &keys, &snap_v2, &out_v2.0);
    assert_eq!(fs::read(out_v2.0.join("notes/a.txt")).unwrap(), b"version 2, longer content");

    // 历史版本恢复（换机后同样能做时间点恢复）
    let out_v1 = TempRoot::new("out1");
    restore_all(&dest.0, &keys, &snap_v1, &out_v1.0);
    assert_eq!(fs::read(out_v1.0.join("notes/a.txt")).unwrap(), b"version 1");
}
