//! diff：扫描结果 × 增量索引 → 变更集（design.md §7.1，FR-18）。
//!
//! 判定规则：size + mtime_ns + mode 全部未变 = 跳过（增量）；
//! 任一变化或索引无记录 = 需走上传管线；索引有而源端无 = 源端消失。
//! 内容变更但 mtime 不变的罕见场景由手动全量校验兜底（design §7.1 既定取舍）。

use std::collections::HashSet;

use crate::engine::scanner::{ScanOutput, ScannedFile};
use crate::error::Result;
use crate::index::Index;

#[derive(Debug, Default)]
pub struct DiffResult {
    /// 新增 + 变更（内容或元数据），需走上传管线。
    pub changed: Vec<ScannedFile>,
    /// 源端消失的相对路径（升序）：索引清理 + 新清单剔除
    /// （FR-24 默认不传播删除，目的地块被旧快照引用故不动）。
    pub removed: Vec<String>,
    /// 元数据全部未变、本轮跳过的文件数。
    pub unchanged_count: usize,
}

pub fn diff(scan: &ScanOutput, index: &Index) -> Result<DiffResult> {
    let mut result = DiffResult::default();
    let mut scanned: HashSet<&str> = HashSet::with_capacity(scan.files.len());

    for f in &scan.files {
        scanned.insert(f.rel_path.as_str());
        let changed = match index.get(&f.rel_path)? {
            None => true,
            Some(rec) => {
                rec.size != f.size
                    || rec.mtime_ns != f.mtime_ns
                    || rec.mode != f.mode
            }
        };
        if changed {
            result.changed.push(f.clone());
        } else {
            result.unchanged_count += 1;
        }
    }

    for rec in index.all()? {
        if !scanned.contains(rec.rel_path.as_str()) {
            result.removed.push(rec.rel_path);
        }
    }
    result.removed.sort();
    Ok(result)
}
