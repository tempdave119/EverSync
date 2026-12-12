//! 任务清单集成测试：写入/读回/版本与 id 校验（design.md §5.2）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::error::Error;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::Storage;
use eversync_core::task::{TaskManifest, TASK_FORMAT_VERSION};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-task-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> LocalDirStore {
        LocalDirStore::new(&self.0).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const TASK_ID: &str = "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a41";

#[test]
fn test_task_创建清单_字段齐全且task_id合法() {
    let m = TaskManifest::new(TASK_ID, "0.1.0").unwrap();
    assert_eq!(m.task_id, TASK_ID);
    assert_eq!(m.format_version, TASK_FORMAT_VERSION);
    assert_eq!(m.app_version, "0.1.0");
    assert!(m.created_at > 0);
}

#[test]
fn test_task_task_id非法_创建拒绝() {
    for bad in ["", "short", "3F9C8A2E1B7D4C6F0A5E9D3C8B2F7A41", "zz"] {
        assert!(TaskManifest::new(bad, "0.1.0").is_err(), "非法 id 应拒绝：{bad:?}");
    }
}

#[test]
fn test_task_保存后读回_内容一致() {
    let root = TempRoot::new("roundtrip");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let m = TaskManifest::new(TASK_ID, "0.1.0").unwrap();

    m.save(&store, &layout).unwrap();
    let loaded = TaskManifest::load(&store, &layout).unwrap();
    assert_eq!(loaded, m);

    // 落盘位置即布局约定的 config/task.json
    assert!(root.0.join(&layout.task_config_key()).is_file());
}

#[test]
fn test_task_读回时task_id被篡改_拒绝加载() {
    let root = TempRoot::new("tampered");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let m = TaskManifest::new(TASK_ID, "0.1.0").unwrap();
    m.save(&store, &layout).unwrap();

    // 目的地 task.json 被改成非法 id（路径注入形态）
    let tampered = format!(
        r#"{{"format_version":{},"task_id":"../../escape0123456789abcdef","created_at":{},"app_version":"0.1.0"}}"#,
        TASK_FORMAT_VERSION,
        m.created_at
    );
    store
        .put(&layout.task_config_key(), tampered.as_bytes())
        .unwrap();

    let err = TaskManifest::load(&store, &layout).unwrap_err();
    assert!(matches!(err, Error::Store(_)));
}

#[test]
fn test_task_版本不支持_报错不静默兼容() {
    let root = TempRoot::new("version");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let future = format!(
        r#"{{"format_version":999,"task_id":"{TASK_ID}","created_at":0,"app_version":"9.9.9"}}"#
    );
    store
        .put(&layout.task_config_key(), future.as_bytes())
        .unwrap();

    let err = TaskManifest::load(&store, &layout).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("版本不支持"), "应报版本错误：{msg}");
}

#[test]
fn test_task_清单不存在_报对象缺失而非静默() {
    let root = TempRoot::new("missing");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert!(TaskManifest::load(&store, &layout).is_err());
}
