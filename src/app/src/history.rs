//! 同步历史（FR-32 / wbs 18.3）：每轮结束追加一行 JSON，供 UI 回看。
//!
//! 为什么不用 `index.db`：索引是引擎的冷热缓存（删了能重建），历史是给人看的
//! 记录（重建不出来）。放独立 JSONL，只在轮次结束后追加，不进同步热路径。

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 单轮同步记录（FR-32：时间、文件数、字节数、结果）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    /// Unix 秒。
    pub at: u64,
    pub scanned_files: usize,
    pub changed_files: usize,
    pub unchanged_files: usize,
    pub uploaded_blocks: usize,
    pub uploaded_bytes: u64,
    pub failed_count: usize,
    pub snapshot: Option<String>,
}

/// 历史文件超过该大小就裁剪到最近 [`KEEP_LINES`] 行。
const MAX_BYTES: u64 = 512 * 1024;
const KEEP_LINES: usize = 200;

fn file_for(dir: &Path, task_id: &str) -> PathBuf {
    dir.join(format!("{task_id}.jsonl"))
}

/// 追加一轮记录。调用方负责决定失败时是否只记日志（历史不该影响同步结果）。
pub fn append(dir: &Path, task_id: &str, rec: &HistoryRecord) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = file_for(dir, task_id);
    let line = serde_json::to_string(rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        writeln!(f, "{line}")?;
    }
    trim_if_needed(&path)?;
    Ok(())
}

/// 读取最近 `limit` 条，最新的在前。单行损坏只跳过该行，不让整份历史不可读。
pub fn read(dir: &Path, task_id: &str, limit: usize) -> std::io::Result<Vec<HistoryRecord>> {
    let path = file_for(dir, task_id);
    if limit == 0 || !path.exists() {
        return Ok(Vec::new());
    }
    let f = fs::File::open(&path)?;
    let mut out: Vec<HistoryRecord> = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<HistoryRecord>(&line) {
            out.push(rec);
        }
    }
    out.reverse();
    out.truncate(limit);
    Ok(out)
}

/// 超过上限时保留最近 [`KEEP_LINES`] 行（重写临时文件再 rename，不留半个文件）。
fn trim_if_needed(path: &Path) -> std::io::Result<()> {
    if fs::metadata(path)?.len() <= MAX_BYTES {
        return Ok(());
    }
    let content = fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().collect();
    let keep_from = lines.len().saturating_sub(KEEP_LINES);
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        for line in &lines[keep_from..] {
            writeln!(f, "{line}")?;
        }
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(at: u64, changed: usize) -> HistoryRecord {
        HistoryRecord {
            at,
            scanned_files: changed + 1,
            changed_files: changed,
            unchanged_files: 1,
            uploaded_blocks: changed,
            uploaded_bytes: (changed as u64) * 1024,
            failed_count: 0,
            snapshot: Some(format!("SNAP{at}")),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-history-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_history_追加两轮_按时间倒序读回() {
        let dir = temp_dir("two");
        let task = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        append(&dir, task, &rec(100, 1)).unwrap();
        append(&dir, task, &rec(200, 2)).unwrap();

        let rows = read(&dir, task, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].at, 200, "最新的在前");
        assert_eq!(rows[0].changed_files, 2);
        assert_eq!(rows[1].at, 100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_history_无记录_返回空且不建文件() {
        let dir = temp_dir("empty");
        let task = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let rows = read(&dir, task, 10).unwrap();
        assert!(rows.is_empty());
        assert!(!dir.join(format!("{task}.jsonl")).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_history_坏行_跳过但不影响其他记录() {
        let dir = temp_dir("badline");
        let task = "cccccccccccccccccccccccccccccccc";
        append(&dir, task, &rec(100, 1)).unwrap();
        // 手工插入一行损坏数据
        let path = dir.join(format!("{task}.jsonl"));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{{not-json").unwrap();
        append(&dir, task, &rec(300, 3)).unwrap();

        let rows = read(&dir, task, 10).unwrap();
        assert_eq!(rows.len(), 2, "坏行应被跳过：{rows:?}");
        assert_eq!(rows[0].at, 300);
        assert_eq!(rows[1].at, 100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_history_超过上限_只保留最近若干行() {
        let dir = temp_dir("trim");
        let task = "dddddddddddddddddddddddddddddddd";
        let path = dir.join(format!("{task}.jsonl"));
        // 造一个超过 512 KiB 的文件（行长不固定，按字节数循环到超限）
        let line = serde_json::to_string(&rec(1, 1)).unwrap();
        let mut body = String::new();
        while (body.len() as u64) <= MAX_BYTES {
            body.push_str(&line);
            body.push('\n');
        }
        fs::write(&path, &body).unwrap();

        trim_if_needed(&path).unwrap();
        let left = fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(left, KEEP_LINES, "应只保留最近 {KEEP_LINES} 行");
        let _ = fs::remove_dir_all(&dir);
    }
}
