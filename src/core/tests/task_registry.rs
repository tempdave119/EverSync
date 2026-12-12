//! 任务注册表集成测试：空注册表、追加、重复 id 拒绝、原子落盘（FR-06）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::task_registry::{Destination, TaskEntry, TaskRegistry};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-registry-test-{}-{}-{}",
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

fn entry(id: &str, name: &str) -> TaskEntry {
    TaskEntry {
        task_id: id.to_string(),
        name: name.to_string(),
        source_path: "/tmp/src".into(),
        destination: Destination::Local { path: "/tmp/dst".into() },
        excludes: vec!["node_modules/".into()],
        encryption: true,
        password_in_keychain: true,
        auto_sync: false,
        paused: false,
        retention: Default::default(),
        created_at: 0,
    }
}

#[test]
fn test_registry_v1旧格式_旧字段迁移为本地目的地() {
    let root = TempRoot::new("migrate");
    let path = root.0.join("tasks.json");
    // v1 注册表：无 destination，只有 destination_path
    fs::write(
        &path,
        r#"{
  "format_version": 1,
  "tasks": [{
    "task_id": "cccccccccccccccccccccccccccccccc",
    "name": "旧任务",
    "source_path": "/tmp/src",
    "destination_path": "/tmp/dst",
    "excludes": [],
    "encryption": false,
    "password_in_keychain": false,
    "created_at": 1
  }]
}"#,
    )
    .unwrap();
    let reg = TaskRegistry::new(path.clone());
    let loaded = reg.load().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(
        loaded[0].destination,
        Destination::Local { path: "/tmp/dst".into() },
        "旧格式应迁移为 Local 目的地"
    );
    // 迁移后再写入即落为 v2（格式版本升位）
    reg.add(entry(&"d".repeat(32), "新任务")).unwrap();
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"format_version\": 2"), "应落为新格式：{raw}");
    assert!(!raw.contains("destination_path"), "不应再保留旧字段：{raw}");
}

#[test]
fn test_registry_未来版本号_报错不静默() {
    let root = TempRoot::new("future");
    let path = root.0.join("tasks.json");
    fs::write(&path, r#"{"format_version": 99, "tasks": []}"#).unwrap();
    let err = TaskRegistry::new(path).load().unwrap_err();
    assert!(err.to_string().contains("版本不支持"), "{err}");
}

#[test]
fn test_registry_文件不存在_读出空注册表() {
    let root = TempRoot::new("empty");
    let reg = TaskRegistry::new(root.0.join("tasks.json"));
    assert!(reg.load().unwrap().is_empty());
}

#[test]
fn test_registry_追加后读回_内容一致() {
    let root = TempRoot::new("add");
    let reg = TaskRegistry::new(root.0.join("nested").join("tasks.json"));
    let e = entry(&"a".repeat(32), "我的备份");
    reg.add(e.clone()).unwrap();
    assert_eq!(reg.load().unwrap(), vec![e]);
    // 父目录自动创建
    assert!(root.0.join("nested").is_dir());
}

#[test]
fn test_registry_task_id重复_拒绝且不落盘() {
    let root = TempRoot::new("dup");
    let reg = TaskRegistry::new(root.0.join("tasks.json"));
    let id = "b".repeat(32);
    reg.add(entry(&id, "第一个")).unwrap();
    let err = reg.add(entry(&id, "第二个")).unwrap_err();
    assert!(err.to_string().contains("任务已存在"));
    assert_eq!(reg.load().unwrap().len(), 1);
}

#[test]
fn test_registry_多个任务_顺序保留() {
    let root = TempRoot::new("multi");
    let reg = TaskRegistry::new(root.0.join("tasks.json"));
    let ids: Vec<String> = (0..3).map(|i| format!("{:032x}", i)).collect();
    for (i, id) in ids.iter().enumerate() {
        reg.add(entry(id, &format!("任务{i}"))).unwrap();
    }
    let loaded = reg.load().unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[0].name, "任务0");
}

#[test]
fn test_registry_损坏的json_报错不静默() {
    let root = TempRoot::new("broken");
    let path = root.0.join("tasks.json");
    fs::write(&path, "{ not json").unwrap();
    let reg = TaskRegistry::new(path);
    assert!(reg.load().is_err());
}

#[test]
fn test_registry_旧文件缺auto_sync字段_按关闭处理() {
    let root = TempRoot::new("autosync-default");
    let path = root.0.join("tasks.json");
    fs::write(
        &path,
        r#"{
  "format_version": 2,
  "tasks": [{
    "task_id": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
    "name": "旧任务",
    "source_path": "/tmp/src",
    "destination": {"kind": "local", "path": "/tmp/dst"},
    "excludes": [],
    "encryption": false,
    "password_in_keychain": false,
    "created_at": 1
  }]
}"#,
    )
    .unwrap();
    let loaded = TaskRegistry::new(path).load().unwrap();
    assert!(!loaded[0].auto_sync, "缺字段应按关闭处理");
}

#[test]
fn test_registry_update_改写字段并落盘() {
    let root = TempRoot::new("update");
    let reg = TaskRegistry::new(root.0.join("tasks.json"));
    let id = "f".repeat(32);
    reg.add(entry(&id, "任务")).unwrap();

    let updated = reg.update(&id, |t| t.auto_sync = true).unwrap();
    assert!(updated.auto_sync);
    assert!(reg.load().unwrap()[0].auto_sync, "更新应已落盘");

    let err = reg.update(&"0".repeat(32), |t| t.auto_sync = true).unwrap_err();
    assert!(err.to_string().contains("任务不存在"), "{err}");
}

#[test]
fn test_registry_删除任务_移除并落盘_不存在报错() {
    let root = TempRoot::new("remove");
    let reg = TaskRegistry::new(root.0.join("tasks.json"));
    let id = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6";
    reg.add(entry(&id, "待删除")).unwrap();
    reg.add(entry(&"b".repeat(32), "保留")).unwrap();

    let removed = reg.remove(&id).unwrap();
    assert_eq!(removed.name, "待删除");
    let left = reg.load().unwrap();
    assert_eq!(left.len(), 1, "只应删除目标任务");
    assert_ne!(left[0].task_id, id);

    let err = reg.remove(&id).unwrap_err();
    assert!(err.to_string().contains("任务不存在"), "{err}");
}
