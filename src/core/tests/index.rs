//! SQLite 增量索引集成测试：建库、roundtrip、覆盖、删除、持久化（FR-18）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::index::{FileRecord, Index};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-index-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("index.db")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn record(rel: &str, size: u64, mtime_ns: u128, hash: Option<&str>) -> FileRecord {
    FileRecord {
        rel_path: rel.to_string(),
        size,
        mtime_ns,
        mode: 0o644,
        hash: hash.map(str::to_string),
    }
}

#[test]
fn test_index_open_新文件_创建库与父目录() {
    let root = TempRoot::new("open");
    // 父目录不存在也要能打开（上层传入的任务状态路径）
    let db = root.0.join("nested/dir/index.db");
    Index::open(&db).unwrap();
    assert!(db.exists());
}

#[test]
fn test_index_upsert_get_roundtrip_字段一致() {
    let root = TempRoot::new("roundtrip");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[record("a.txt", 123, 1_700_000_000_000_000_000, Some("abcd"))]).unwrap();
    let got = idx.get("a.txt").unwrap().unwrap();
    assert_eq!(got, record("a.txt", 123, 1_700_000_000_000_000_000, Some("abcd")));
}

#[test]
fn test_index_hash为空_可存取() {
    let root = TempRoot::new("null-hash");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[record("fresh.bin", 10, 42, None)]).unwrap();
    let got = idx.get("fresh.bin").unwrap().unwrap();
    assert_eq!(got.hash, None, "未回填的 hash 应保持 None");
}

#[test]
fn test_index_同路径覆盖_取到新值() {
    let root = TempRoot::new("overwrite");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[record("a.txt", 1, 100, Some("old"))]).unwrap();
    idx.upsert(&[record("a.txt", 9, 200, Some("new"))]).unwrap();
    let got = idx.get("a.txt").unwrap().unwrap();
    assert_eq!(got.size, 9);
    assert_eq!(got.mtime_ns, 200);
    assert_eq!(got.hash.as_deref(), Some("new"));
}

#[test]
fn test_index_批量写入与全量读取_按路径升序() {
    let root = TempRoot::new("batch");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[
        record("b.txt", 2, 20, None),
        record("a.txt", 1, 10, None),
        record("照片/中.png", 3, 30, None),
    ])
    .unwrap();
    let all = idx.all().unwrap();
    let paths: Vec<&str> = all.iter().map(|r| r.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "b.txt", "照片/中.png"]);
}

#[test]
fn test_index_remove_删除后get为none_重复删除幂等() {
    let root = TempRoot::new("remove");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[record("gone.txt", 1, 1, None), record("keep.txt", 2, 2, None)]).unwrap();
    idx.remove(&["gone.txt", "不存在的路径"]).unwrap();
    assert!(idx.get("gone.txt").unwrap().is_none());
    assert!(idx.get("keep.txt").unwrap().is_some());
    // 再删一次不报错
    idx.remove(&["gone.txt"]).unwrap();
}

#[test]
fn test_index_重开连接_数据仍在且可写() {
    let root = TempRoot::new("reopen");
    {
        let idx = Index::open(&root.db()).unwrap();
        idx.upsert(&[record("a.txt", 7, 70, Some("h"))]).unwrap();
    }
    let idx2 = Index::open(&root.db()).unwrap();
    assert_eq!(idx2.get("a.txt").unwrap().unwrap().size, 7);
    idx2.upsert(&[record("b.txt", 8, 80, None)]).unwrap();
    assert_eq!(idx2.all().unwrap().len(), 2);
}

#[test]
fn test_index_clear_清空后为空() {
    let root = TempRoot::new("clear");
    let idx = Index::open(&root.db()).unwrap();

    idx.upsert(&[record("a.txt", 1, 1, None), record("b.txt", 2, 2, None)]).unwrap();
    idx.clear().unwrap();
    assert!(idx.all().unwrap().is_empty());
    assert!(idx.get("a.txt").unwrap().is_none());
}

#[test]
fn test_index_空批量与空删除_无操作不报错() {
    let root = TempRoot::new("empty-op");
    let idx = Index::open(&root.db()).unwrap();
    idx.upsert(&[]).unwrap();
    idx.remove(&[]).unwrap();
    assert!(idx.all().unwrap().is_empty());
}

#[test]
fn test_index_中文与斜杠路径_roundtrip() {
    let root = TempRoot::new("unicode");
    let idx = Index::open(&root.db()).unwrap();

    let r = record("照片/旅行/2026/风景 图.png", 99, 123456789, Some("ff00"));
    idx.upsert(&[r.clone()]).unwrap();
    assert_eq!(idx.get(r.rel_path.as_str()).unwrap().unwrap(), r);
}
