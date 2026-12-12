//! 源目录扫描器（design.md §7.1 管线第一步；FR-09 排除规则）。
//!
//! 输出相对路径（`/` 分隔）+ size + mtime_ns + mode，供增量索引 diff。
//! 排除规则为 glob 模式，三种语义：
//! - `*.tmp`——无 `/`，匹配任意层级的文件 / 目录名；
//! - `node_modules/`——以 `/` 结尾，路径段命中即剔除整棵子树；
//! - `logs/*.log`——含 `/`，按相对路径匹配。
//!
//! 不可访问的目录项与符号链接不静默丢弃，记入 skipped（FR-22 条目不静默）；
//! 符号链接不跟随（避免循环与越界，MVP 范围）。

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use glob::Pattern;

use crate::error::{Error, Result};

/// 扫描到的单个源文件（对应快照清单的 files 条目元数据，design.md §5.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedFile {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: u128,
    pub mode: u32,
}

/// 被跳过的条目：路径 + 可读原因，供进度与失败原因展示（FR-31 / FR-32）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEntry {
    pub rel_path: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct ScanOutput {
    pub files: Vec<ScannedFile>,
    pub skipped: Vec<SkippedEntry>,
}

/// 编译后的排除规则集（构建一次，整个任务生命周期复用）。
#[derive(Debug, Clone, Default)]
pub struct ExcludeRules {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
struct Rule {
    pattern: Pattern,
    /// 模式以 `/` 结尾：路径段命中即剔除整棵子树。
    dir_only: bool,
    /// 模式含 `/`（非目录模式）：按相对路径匹配而非 basename。
    path_mode: bool,
}

impl ExcludeRules {
    /// 编译规则；非法模式整体报错（配置错误不该被静默吞掉）。
    pub fn new(patterns: &[String]) -> Result<Self> {
        let mut rules = Vec::new();
        for p in patterns {
            let p = p.trim();
            if p.is_empty() {
                continue; // 空规则无意义，忽略
            }
            let (pattern_src, dir_only) = match p.strip_suffix('/') {
                Some(stripped) => (stripped, true),
                None => (p, false),
            };
            let pattern = Pattern::new(pattern_src)
                .map_err(|e| Error::Store(format!("排除规则非法 {p:?}：{e}")))?;
            let path_mode = !dir_only && pattern_src.contains('/');
            rules.push(Rule {
                pattern,
                dir_only,
                path_mode,
            });
        }
        Ok(Self { rules })
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// `rel_path` 以 `/` 分隔。
    pub fn excludes(&self, rel_path: &str) -> bool {
        let components: Vec<&str> = rel_path.split('/').collect();
        let basename = components.last().copied().unwrap_or(rel_path);
        for rule in &self.rules {
            if rule.dir_only {
                // 目录模式：任意路径段命中即剔除（整棵子树随之剪枝）
                if components.iter().any(|c| rule.pattern.matches(c)) {
                    return true;
                }
            } else if rule.path_mode {
                if rule.pattern.matches(rel_path) {
                    return true;
                }
            } else if rule.pattern.matches(basename) {
                return true;
            }
        }
        false
    }
}

/// 扫描源目录：递归收集文件元数据，返回结果按相对路径升序。
pub fn scan_directory(source: &Path, excludes: &ExcludeRules) -> Result<ScanOutput> {
    let meta = fs::symlink_metadata(source)
        .map_err(|e| Error::Store(format!("源目录不可访问 {}：{e}", source.display())))?;
    if !meta.is_dir() {
        return Err(Error::Store(format!("源路径不是目录：{}", source.display())));
    }

    let mut out = ScanOutput::default();
    walk(source, source, excludes, &mut out)?;
    out.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn walk(root: &Path, dir: &Path, excludes: &ExcludeRules, out: &mut ScanOutput) -> Result<()> {
    let entries = fs::read_dir(dir)
        .map_err(|e| Error::Store(format!("目录不可读 {}：{e}", dir.display())))?;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                out.skipped.push(SkippedEntry {
                    rel_path: dir.display().to_string(),
                    reason: format!("目录项枚举失败：{e}"),
                });
                continue;
            }
        };
        let path = entry.path();
        // symlink_metadata：不跟随符号链接
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                out.skipped.push(SkippedEntry {
                    rel_path: path.display().to_string(),
                    reason: format!("元数据读取失败：{e}"),
                });
                continue;
            }
        };

        let rel = path
            .strip_prefix(root)
            .map_err(|_| {
                Error::Store(format!("路径 {} 越出源根 {}", path.display(), root.display()))
            })?
            .to_string_lossy()
            .replace('\\', "/");

        if meta.file_type().is_symlink() {
            out.skipped.push(SkippedEntry {
                rel_path: rel,
                reason: "符号链接不跟随（MVP 范围）".into(),
            });
            continue;
        }

        // 命中排除即剪枝：目录不再下钻，子树整体剔除
        if excludes.excludes(&rel) {
            continue;
        }

        if meta.is_dir() {
            walk(root, &path, excludes, out)?;
        } else {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.files.push(ScannedFile {
                rel_path: rel,
                size: meta.len(),
                mtime_ns,
                mode: file_mode(&meta),
            });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0
}
