//! 目的地任务发现（wbs 16.1 / FR-42）：
//! 新机器在没有本地注册表时，也能从备份目录列出可导入的任务。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::import::scan_local_destination;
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
            "eversync-import-{tag}-{}-{nanos}",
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

const ID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// 在目的地里造一个任务：task.json +（可选）keys.bin / head / 快照对象。
fn seed_task(root: &std::path::Path, task_id: &str, created_at: u64, encrypted: bool, snaps: usize) {
    let store = LocalDirStore::new(root).unwrap();
    let layout = TaskLayout::new(task_id).unwrap();
    let manifest = TaskManifest {
        format_version: 1,
        task_id: task_id.to_string(),
        created_at,
        app_version: "0.1.0".into(),
    };
    manifest.save(&store, &layout).unwrap();
    if encrypted {
        store.put(&layout.task_keys_key(), b"stub-keys").unwrap();
    }
    if snaps > 0 {
        store.put(&layout.head_key(), b"snap-head").unwrap();
        for i in 0..snaps {
            store
                .put(&format!("{}{i}", layout.snapshot_prefix()), b"stub-snapshot")
                .unwrap();
        }
    }
}

#[test]
fn test_scan_目的地目录不存在_报错不静默() {
    let root = TempRoot::new("missing");
    let path = root.0.join("not-created");
    let err = scan_local_destination(&path).unwrap_err();
    assert!(err.to_string().contains("不存在或不是目录"), "实际：{err}");
}

#[test]
fn test_scan_空目录_返回空候选() {
    let root = TempRoot::new("empty");
    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.candidates.is_empty());
    assert!(report.skipped.is_empty());
}

#[test]
fn test_scan_加密与未加密任务_字段正确且按时间降序() {
    let root = TempRoot::new("two");
    seed_task(&root.0, ID_A, 100, true, 3);
    seed_task(&root.0, ID_B, 200, false, 0);

    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.skipped.is_empty(), "不应有跳过：{:?}", report.skipped);
    assert_eq!(report.candidates.len(), 2);
    // 新的在前
    assert_eq!(report.candidates[0].task_id, ID_B);
    assert_eq!(report.candidates[1].task_id, ID_A);

    let enc = &report.candidates[1];
    assert_eq!(enc.created_at, 100);
    assert_eq!(enc.app_version, "0.1.0");
    assert!(enc.encrypted, "有 keys.bin 应判定为加密任务");
    assert_eq!(enc.snapshot_count, 3);
    assert!(enc.has_head);

    let plain = &report.candidates[0];
    assert!(!plain.encrypted);
    assert_eq!(plain.snapshot_count, 0);
    assert!(!plain.has_head, "从未同步过的任务没有 head");
}

#[test]
fn test_scan_非法task_id目录_跳过且记录原因() {
    let root = TempRoot::new("badid");
    let store = LocalDirStore::new(&root.0).unwrap();
    store
        .put("eversync/NOT-A-HEX/config/task.json", b"{}")
        .unwrap();

    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.candidates.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, "NOT-A-HEX");
    assert!(!report.skipped[0].1.is_empty());
}

#[test]
fn test_scan_目录缺task_json_跳过并记录() {
    let root = TempRoot::new("nocfg");
    let store = LocalDirStore::new(&root.0).unwrap();
    // 只有块数据，没有 task.json：备份不完整，必须报出来而不是静默消失
    store
        .put(&format!("eversync/{ID_A}/blocks/aa/bb"), b"block")
        .unwrap();

    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.candidates.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.skipped[0].1.contains("task.json"),
        "实际：{:?}",
        report.skipped
    );
}

#[test]
fn test_scan_task_json版本不支持_跳过且记录原因() {
    let root = TempRoot::new("ver");
    let store = LocalDirStore::new(&root.0).unwrap();
    let layout = TaskLayout::new(ID_A).unwrap();
    let manifest = TaskManifest {
        format_version: 99,
        task_id: ID_A.into(),
        created_at: 1,
        app_version: "9.9.9".into(),
    };
    manifest.save(&store, &layout).unwrap();

    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.candidates.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].1.contains("版本不支持"), "实际：{:?}", report.skipped);
}

#[test]
fn test_scan_task_id与目录不符_跳过() {
    let root = TempRoot::new("mismatch");
    let store = LocalDirStore::new(&root.0).unwrap();
    let layout = TaskLayout::new(ID_A).unwrap();
    // 往 A 的目录里写一份自称是 B 的清单
    let manifest = TaskManifest {
        format_version: 1,
        task_id: ID_B.into(),
        created_at: 1,
        app_version: "0.1.0".into(),
    };
    manifest.save(&store, &layout).unwrap();

    let report = scan_local_destination(&root.0).unwrap();
    assert!(report.candidates.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].1.contains("不符"), "实际：{:?}", report.skipped);
}
