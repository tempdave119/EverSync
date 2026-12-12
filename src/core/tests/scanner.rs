//! 源目录扫描器集成测试：递归收集、glob 排除三语义、符号链接跳过（FR-09）。

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::engine::scanner::{scan_directory, ExcludeRules};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-scan-test-{}-{}-{}",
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

/// 搭一棵标准测试树：
/// ```text
/// a.txt  b.tmp  照片/中文.png
/// node_modules/x/y.js  logs/app.log
/// ```
fn build_tree(root: &PathBuf) {
    fs::create_dir_all(root.join("照片")).unwrap();
    fs::create_dir_all(root.join("node_modules/x")).unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("a.txt"), b"root-file").unwrap();
    fs::write(root.join("b.tmp"), b"tmp").unwrap();
    fs::write(root.join("照片/中文.png"), b"png-bytes").unwrap();
    fs::write(root.join("node_modules/x/y.js"), b"js").unwrap();
    fs::write(root.join("logs/app.log"), b"log").unwrap();
}

fn rules(patterns: &[&str]) -> ExcludeRules {
    let owned: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
    ExcludeRules::new(&owned).unwrap()
}

#[test]
fn test_scan_空目录_返回空列表() {
    let root = TempRoot::new("empty");
    let out = scan_directory(&root.0, &ExcludeRules::default()).unwrap();
    assert!(out.files.is_empty());
    assert!(out.skipped.is_empty());
}

#[test]
fn test_scan_递归收集_相对路径升序_元数据完整() {
    let root = TempRoot::new("recurse");
    build_tree(&root.0);

    let out = scan_directory(&root.0, &ExcludeRules::default()).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["a.txt", "b.tmp", "logs/app.log", "node_modules/x/y.js", "照片/中文.png"],
        "相对路径以 / 分隔且升序"
    );

    let a = out.files.iter().find(|f| f.rel_path == "a.txt").unwrap();
    assert_eq!(a.size, b"root-file".len() as u64);
    assert!(a.mtime_ns > 0, "mtime_ns 应取到修改时间");
    assert_ne!(a.mode, 0, "unix 下 mode 应为真实权限位");
}

#[test]
fn test_scan_排除basename模式_任意层级命中() {
    let root = TempRoot::new("exclude-base");
    build_tree(&root.0);

    let out = scan_directory(&root.0, &rules(&["*.tmp"])).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert!(!paths.contains(&"b.tmp"));
    assert!(paths.contains(&"a.txt"));
    // 深层同名后缀同样命中
    fs::create_dir_all(root.0.join("deep/nest")).unwrap();
    fs::write(root.0.join("deep/nest/c.tmp"), b"x").unwrap();
    let out2 = scan_directory(&root.0, &rules(&["*.tmp"])).unwrap();
    assert!(!out2.files.iter().any(|f| f.rel_path.ends_with(".tmp")));
}

#[test]
fn test_scan_排除目录模式_整棵子树剔除() {
    let root = TempRoot::new("exclude-dir");
    build_tree(&root.0);

    let out = scan_directory(&root.0, &rules(&["node_modules/"])).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert!(!paths.iter().any(|p| p.starts_with("node_modules")), "目录模式应剪枝整棵子树：{paths:?}");
    assert!(paths.contains(&"a.txt"), "未命中的文件不受影响");
}

#[test]
fn test_scan_排除含斜杠模式_按相对路径匹配() {
    let root = TempRoot::new("exclude-path");
    build_tree(&root.0);

    let out = scan_directory(&root.0, &rules(&["logs/*.log"])).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert!(!paths.contains(&"logs/app.log"));
    assert!(paths.contains(&"a.txt"));
}

#[test]
fn test_scan_排除规则命中目录名_子树剔除且其他同名文件不受影响() {
    let root = TempRoot::new("exclude-basename-dir");
    fs::create_dir_all(root.0.join("cache")).unwrap();
    fs::create_dir_all(root.0.join("keep")).unwrap();
    fs::write(root.0.join("cache/blob.bin"), b"x").unwrap();
    fs::write(root.0.join("keep/cache.txt"), b"y").unwrap();

    // 无尾斜杠的 basename 模式：目录名命中即剪枝；其余目录下同名文件名不误伤
    let out = scan_directory(&root.0, &rules(&["cache"])).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["keep/cache.txt"]);
}

#[test]
fn test_scan_符号链接_跳过且记录不静默() {
    let root = TempRoot::new("symlink");
    fs::write(root.0.join("real.txt"), b"real").unwrap();
    // 目录符号链接：不跟随（避免循环）
    symlink("/etc", root.0.join("etc-link")).unwrap();
    // 文件符号链接：不当作内容收集
    symlink("real.txt", root.0.join("file-link")).unwrap();

    let out = scan_directory(&root.0, &ExcludeRules::default()).unwrap();
    let paths: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["real.txt"], "符号链接不进文件清单");
    assert_eq!(out.skipped.len(), 2, "两个符号链接都应记录在 skipped");
    assert!(out.skipped.iter().any(|s| s.rel_path == "etc-link"));
    assert!(out.skipped.iter().any(|s| s.rel_path == "file-link"));
}

#[test]
fn test_scan_源目录不存在或不是目录_报错() {
    let root = TempRoot::new("bad-source");
    let err = scan_directory(&root.0.join("nope"), &ExcludeRules::default()).unwrap_err();
    assert!(matches!(err, eversync_core::Error::Store(_)));

    let file = root.0.join("afile");
    fs::write(&file, b"x").unwrap();
    let err = scan_directory(&file, &ExcludeRules::default()).unwrap_err();
    assert!(matches!(err, eversync_core::Error::Store(_)));
}

#[test]
fn test_scan_排除规则非法_构建时报错不静默() {
    let err = ExcludeRules::new(&["[invalid".to_string()]).unwrap_err();
    assert!(matches!(err, eversync_core::Error::Store(_)));
}

#[test]
fn test_scan_空规则串_忽略() {
    let r = rules(&["", "   "]);
    assert!(r.is_empty(), "空规则应被忽略而非报错");
}
