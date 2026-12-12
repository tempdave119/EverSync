//! store 模块集成测试：Storage trait 语义与 local_dir 后端行为（FR-11 / FR-13 / FR-15）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::error::Error;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::{Conflict, Storage};

/// 每个测试独占的临时目录，测试结束自清理（对外部环境零残留）。
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-store-test-{}-{}-{}",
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

#[test]
fn test_store_put_get_roundtrip_内容一致() {
    let root = TempRoot::new("roundtrip");
    let store = root.store();

    store.put("blocks/ab/name1", b"hello eversync").unwrap();
    assert_eq!(store.get("blocks/ab/name1").unwrap(), b"hello eversync");
}

#[test]
fn test_store_put_同key覆盖_读到新内容且无临时文件残留() {
    let root = TempRoot::new("overwrite");
    let store = root.store();

    store.put("blocks/ab/name1", b"v1").unwrap();
    store.put("blocks/ab/name1", b"v2-longer").unwrap();
    assert_eq!(store.get("blocks/ab/name1").unwrap(), b"v2-longer");

    // 原子写入不留临时文件：目录里只剩目标对象（FR-15 读者只见完整对象）
    let dir = root.0.join("blocks/ab");
    let entries: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["name1".to_string()]);
}

#[test]
fn test_store_get_对象不存在_报存储错误() {
    let root = TempRoot::new("missing");
    let store = root.store();

    let err = store.get("blocks/ab/nothing").unwrap_err();
    assert!(matches!(err, Error::Store(_)), "实际错误：{err:?}");
}

#[test]
fn test_store_head_返回大小与etag_内容变化etag必变() {
    let root = TempRoot::new("head");
    let store = root.store();

    store.put("blocks/ab/name1", b"0123456789").unwrap();
    let meta = store.head("blocks/ab/name1").unwrap();
    assert_eq!(meta.size, 10);
    assert!(!meta.etag.is_empty());

    store.put("blocks/ab/name1", b"0123456789ABCDEF").unwrap();
    let meta2 = store.head("blocks/ab/name1").unwrap();
    assert_eq!(meta2.size, 16);
    assert_ne!(meta.etag, meta2.etag, "内容变化后 etag 必须变化（FR-25 覆盖检测依据）");
}

#[test]
fn test_store_put_conditional_期望none但对象已存在_冲突携带实际etag() {
    let root = TempRoot::new("cond-exists");
    let store = root.store();

    store.put("config/head", b"old").unwrap();
    let err = store.put_conditional("config/head", b"new", None).unwrap_err();
    assert!(err.expected.is_none());
    assert!(err.actual.is_some(), "冲突必须携带实际 etag（T-08 多写者检测依据）");
    // 冲突时对象未被改写
    assert_eq!(store.get("config/head").unwrap(), b"old");
}

#[test]
fn test_store_put_conditional_期望etag匹配_更新成功() {
    let root = TempRoot::new("cond-match");
    let store = root.store();

    store.put("config/head", b"old").unwrap();
    let etag = store.head("config/head").unwrap().etag;
    store.put_conditional("config/head", b"new", Some(&etag)).unwrap();
    assert_eq!(store.get("config/head").unwrap(), b"new");
}

#[test]
fn test_store_put_conditional_期望etag不匹配_冲突且不写入() {
    let root = TempRoot::new("cond-mismatch");
    let store = root.store();

    store.put("config/head", b"actual").unwrap();
    let err = store
        .put_conditional("config/head", b"new", Some("definitely-wrong-etag"))
        .unwrap_err();
    let Conflict { expected, actual } = err;
    assert_eq!(expected.as_deref(), Some("definitely-wrong-etag"));
    assert_eq!(
        store.head("config/head").unwrap().etag,
        actual.unwrap(),
        "冲突携带的实际 etag 必须等于当前对象 etag"
    );
}

#[test]
fn test_store_put_conditional_期望none对象不存在_创建成功() {
    let root = TempRoot::new("cond-create");
    let store = root.store();

    store.put_conditional("config/head", b"first", None).unwrap();
    assert_eq!(store.get("config/head").unwrap(), b"first");
}

#[test]
fn test_store_list_前缀过滤_递归分桶目录_升序() {
    let root = TempRoot::new("list");
    let store = root.store();

    store.put("blocks/ab/ccc", b"3").unwrap();
    store.put("blocks/aa/aaa", b"1").unwrap();
    store.put("blocks/aa/aab", b"2").unwrap();
    store.put("snapshots/zzz", b"9").unwrap();
    // 临时文件与占位文件不是对象，不得出现在 list 结果
    fs::write(root.0.join("blocks/ab/.eversync-tmp-999-1"), b"tmp").unwrap();
    fs::write(root.0.join("blocks/ab/.hidden-bin.icloud"), b"placeholder").unwrap();

    let all = store.list("blocks/").unwrap();
    assert_eq!(
        all,
        vec![
            "blocks/aa/aaa".to_string(),
            "blocks/aa/aab".to_string(),
            "blocks/ab/ccc".to_string()
        ]
    );

    let single = store.list("blocks/aa/").unwrap();
    assert_eq!(single, vec!["blocks/aa/aaa".to_string(), "blocks/aa/aab".to_string()]);

    let snapshots = store.list("snapshots/").unwrap();
    assert_eq!(snapshots, vec!["snapshots/zzz".to_string()]);
}

#[test]
fn test_store_list_空前缀与不存在前缀_不报错() {
    let root = TempRoot::new("list-empty");
    let store = root.store();

    assert!(store.list("").unwrap().is_empty(), "空存储空前缀应返回空列表");
    assert!(store.list("blocks/").unwrap().is_empty(), "不存在的前缀不是错误（首轮同步）");

    store.put("config/task.json", b"{}").unwrap();
    assert_eq!(store.list("").unwrap(), vec!["config/task.json".to_string()]);
}

#[test]
fn test_store_delete_删除后get失败_重复删除幂等() {
    let root = TempRoot::new("delete");
    let store = root.store();

    store.put("blocks/ab/name1", b"data").unwrap();
    store.delete("blocks/ab/name1").unwrap();
    assert!(matches!(store.get("blocks/ab/name1").unwrap_err(), Error::Store(_)));

    // GC 幂等（T-06）：重复删除与删除不存在的对象都不报错
    store.delete("blocks/ab/name1").unwrap();
    store.delete("blocks/ab/never-existed").unwrap();
}

#[test]
fn test_store_key_路径穿越与绝对路径_一律拒绝() {
    let root = TempRoot::new("key-escape");
    let store = root.store();

    for bad in [
        "../escape",
        "blocks/../../escape",
        "/absolute/path",
        "blocks//double-slash",
        "blocks/trailing/",
        "",
        "blocks/ab/..",
    ] {
        let err = store.put(bad, b"x").unwrap_err();
        assert!(matches!(err, Error::Store(_)), "key {bad:?} 应被拒绝，实际：{err:?}");
        assert!(matches!(store.get(bad).unwrap_err(), Error::Store(_)));
    }
    // 非法 key 不应在存储根外留下任何文件
}

#[test]
fn test_store_icloud占位文件_get报dataless可读错误() {
    let root = TempRoot::new("dataless");
    let store = root.store();

    // 模拟 iCloud Drive 占位命名：原名 a.bin → .a.bin.icloud（内容不在本地）
    let dir = root.0.join("blocks/ab");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(".a.bin.icloud"), b"placeholder stub").unwrap();

    let err = store.get("blocks/ab/a.bin").unwrap_err();
    match &err {
        Error::Dataless(msg) => {
            assert!(msg.contains("占位文件"), "错误信息应可读并给出指引：{msg}");
        }
        other => panic!("应报 Dataless 错误，实际：{other:?}"),
    }
}

#[test]
fn test_store_中文与深嵌套key_roundtrip与list一致() {
    let root = TempRoot::new("unicode");
    let store = root.store();

    let key = "snapshots/中文目录/快照-清单";
    store.put(key, "中文内容".as_bytes()).unwrap();
    assert_eq!(store.get(key).unwrap(), "中文内容".as_bytes());
    assert_eq!(store.list("snapshots/").unwrap(), vec![key.to_string()]);
}

#[test]
fn test_store_capabilities_本地后端_支持条件写不支持分片() {
    let root = TempRoot::new("caps");
    let store = root.store();

    let caps = store.capabilities();
    assert!(caps.conditional_put);
    assert!(!caps.multipart);
}
