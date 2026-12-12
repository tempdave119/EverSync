//! diff 集成测试：扫描结果 × 索引 → 变更集（FR-18）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::engine::diff::diff;
use eversync_core::engine::scanner::{ScanOutput, ScannedFile};
use eversync_core::index::{FileRecord, Index};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-diff-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn index(&self) -> Index {
        Index::open(&self.0.join("index.db")).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scanned(rel: &str, size: u64, mtime_ns: u128, mode: u32) -> ScannedFile {
    ScannedFile {
        rel_path: rel.to_string(),
        size,
        mtime_ns,
        mode,
    }
}

fn record(f: &ScannedFile, hash: Option<&str>) -> FileRecord {
    FileRecord {
        rel_path: f.rel_path.clone(),
        size: f.size,
        mtime_ns: f.mtime_ns,
        mode: f.mode,
        hash: hash.map(str::to_string),
    }
}

#[test]
fn test_diff_空扫描空索引_三类全空() {
    let root = TempRoot::new("empty");
    let idx = root.index();
    let out = diff(&ScanOutput::default(), &idx).unwrap();
    assert!(out.changed.is_empty());
    assert!(out.removed.is_empty());
    assert_eq!(out.unchanged_count, 0);
}

#[test]
fn test_diff_索引有记录且元数据一致_计入unchanged() {
    let root = TempRoot::new("unchanged");
    let idx = root.index();
    let f = scanned("a.txt", 10, 111, 0o644);
    idx.upsert(&[record(&f, Some("h"))]).unwrap();

    let out = diff(&ScanOutput { files: vec![f], skipped: vec![] }, &idx).unwrap();
    assert!(out.changed.is_empty());
    assert_eq!(out.unchanged_count, 1);
}

#[test]
fn test_diff_新增文件_进changed() {
    let root = TempRoot::new("added");
    let idx = root.index();
    let f = scanned("new.txt", 10, 111, 0o644);

    let out = diff(&ScanOutput { files: vec![f], skipped: vec![] }, &idx).unwrap();
    assert_eq!(out.changed.len(), 1);
    assert_eq!(out.changed[0].rel_path, "new.txt");
}

#[test]
fn test_diff_size_mtime_mode任一变化_计入changed() {
    let root = TempRoot::new("modified");
    let idx = root.index();
    let base = scanned("a.txt", 10, 111, 0o644);
    idx.upsert(&[record(&base, None)]).unwrap();

    for variant in [
        scanned("a.txt", 11, 111, 0o644), // size 变
        scanned("a.txt", 10, 222, 0o644), // mtime 变
        scanned("a.txt", 10, 111, 0o755), // mode 变
    ] {
        let out = diff(&ScanOutput { files: vec![variant], skipped: vec![] }, &idx).unwrap();
        assert_eq!(out.changed.len(), 1, "元数据任一变化应触发重传：{:?}", out);
        assert_eq!(out.unchanged_count, 0);
    }
}

#[test]
fn test_diff_索引有而扫描无_进removed升序() {
    let root = TempRoot::new("removed");
    let idx = root.index();
    idx.upsert(&[
        record(&scanned("b.txt", 2, 2, 0o644), None),
        record(&scanned("a.txt", 1, 1, 0o644), None),
        record(&scanned("照片/中.png", 3, 3, 0o644), None),
    ])
    .unwrap();

    let keep = scanned("照片/中.png", 3, 3, 0o644);
    let out = diff(&ScanOutput { files: vec![keep], skipped: vec![] }, &idx).unwrap();
    assert_eq!(out.removed, vec!["a.txt", "b.txt"], "removed 升序");
    assert_eq!(out.changed.len(), 0);
    assert_eq!(out.unchanged_count, 1);
}

#[test]
fn test_diff_混合场景_三类齐全() {
    let root = TempRoot::new("mixed");
    let idx = root.index();

    let kept = scanned("keep.txt", 1, 1, 0o644);
    let modified = scanned("mod.txt", 1, 1, 0o644);
    idx.upsert(&[
        record(&kept, None),
        record(&modified, None),
        record(&scanned("gone.txt", 9, 9, 0o644), None),
    ])
    .unwrap();

    let files = vec![kept, scanned("mod.txt", 2, 1, 0o644), scanned("new.txt", 5, 5, 0o644)];
    let out = diff(&ScanOutput { files, skipped: vec![] }, &idx).unwrap();

    let changed: Vec<&str> = out.changed.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(changed, vec!["mod.txt", "new.txt"]);
    assert_eq!(out.removed, vec!["gone.txt"]);
    assert_eq!(out.unchanged_count, 1);
}
