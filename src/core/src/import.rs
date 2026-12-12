//! 目的地任务发现（FR-42 换机导入，wbs 16.1）。
//!
//! 只读目的地的 `config/task.json` 与目录结构，**不解锁、不碰 keys.bin 内容**：
//! 新机器在没有任何本地注册表的情况下，也能回答「这里有哪些任务的备份可用」。
//!
//! 设计约束：`task.json` 只存格式版本、task_id、创建时间与应用版本——名称、源路径、
//! 排除规则只在本机注册表（避免目的地泄露元信息）。所以导入只能恢复「任务身份」，
//! 名称与源目录必须由用户在向导里重新填写，不能假装能从目的地还原。

use std::collections::HashSet;
use std::path::Path;

use crate::error::{Error, Result};
use crate::store::layout::TaskLayout;
use crate::store::local_dir::LocalDirStore;
use crate::store::Storage;
use crate::task::TaskManifest;

/// 目的地里发现的一个可导入任务（仅元信息，不含任何凭据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCandidate {
    pub task_id: String,
    /// task.json 的创建时间（Unix 秒）。
    pub created_at: u64,
    pub app_version: String,
    /// 存在 `config/keys.bin`：导入时必须提供口令或密钥文件。
    pub encrypted: bool,
    /// `snapshots/` 下的对象数（可恢复的版本数量）。
    pub snapshot_count: usize,
    /// 是否已提交过快照（`config/head` 存在）；false 表示从未成功同步过。
    pub has_head: bool,
}

/// 扫描结果。坏数据不静默吞掉：跳过的目录与原因一并返回，由 UI 展示。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub candidates: Vec<ImportCandidate>,
    /// (目录名, 跳过原因)
    pub skipped: Vec<(String, String)>,
}

/// 扫描本地目录目的地根下的全部任务，按创建时间降序。
///
/// 布局：`<root>/eversync/<32 位小写 hex>/config/task.json`（与 [`TaskLayout`] 一致）。
pub fn scan_local_destination(root: &Path) -> Result<ScanReport> {
    // 先判存在：LocalDirStore::new 会创建目录，笔误路径不该被就地创建
    if !root.is_dir() {
        return Err(Error::Store(format!(
            "目的地目录不存在或不是目录：{}",
            root.display()
        )));
    }
    let store = LocalDirStore::new(root)?;
    let mut report = ScanReport::default();
    let mut seen: HashSet<String> = HashSet::new();

    for key in store.list("eversync")? {
        // 以第一层目录名为任务身份：即使 task.json 丢了也要能报告出来
        let Some(task_id) = first_level_dir(&key) else {
            continue;
        };
        if !seen.insert(task_id.to_string()) {
            continue;
        }
        let layout = match TaskLayout::new(task_id) {
            Ok(l) => l,
            Err(e) => {
                report.skipped.push((task_id.to_string(), e.to_string()));
                continue;
            }
        };
        if store.probe(&layout.task_config_key())?.is_none() {
            report.skipped.push((
                task_id.to_string(),
                "缺少 config/task.json，无法识别任务身份（备份数据可能不完整）".into(),
            ));
            continue;
        }
        let manifest = match TaskManifest::load(&store, &layout) {
            Ok(m) => m,
            Err(e) => {
                report.skipped.push((task_id.to_string(), e.to_string()));
                continue;
            }
        };
        // 目录名与清单自述必须一致：防止把一个任务的数据冒充成另一个
        if manifest.task_id != task_id {
            report.skipped.push((
                task_id.to_string(),
                format!("目录名与 task.json 的 task_id 不符：{}", manifest.task_id),
            ));
            continue;
        }
        let encrypted = store.probe(&layout.task_keys_key())?.is_some();
        let has_head = store.probe(&layout.head_key())?.is_some();
        let snapshot_count = store.list(&layout.snapshot_prefix())?.len();
        report.candidates.push(ImportCandidate {
            task_id: task_id.to_string(),
            created_at: manifest.created_at,
            app_version: manifest.app_version,
            encrypted,
            snapshot_count,
            has_head,
        });
    }

    report
        .candidates
        .sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.task_id.cmp(&b.task_id)));
    Ok(report)
}

/// `eversync/<task-id>/...` → `<task-id>`。
fn first_level_dir(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("eversync/")?;
    let (id, _) = rest.split_once('/')?;
    Some(id)
}
