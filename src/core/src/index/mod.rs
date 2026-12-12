//! SQLite 增量索引（design.md §3 / §7.1；FR-18）。
//!
//! 本地缓存源文件元数据（path → size, mtime_ns, mode, hash）：
//! size+mtime 未变即跳过重算；hash 为文件级内容哈希的回填缓存
//! （首轮处理成功后写入，供下轮 diff 与全量校验复用）。
//! 索引是纯缓存——损坏 / 丢失时删掉重建即可，不影响正确性。
//! 索引文件位置由上层决定（design §3：`~/Library/Application Support/EverSync/`）。

use std::path::Path;

use rusqlite::Connection;

use crate::error::{Error, Result};

/// 缓存记录；`hash` 为 None 表示该文件尚未算过内容哈希。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: u128,
    pub mode: u32,
    pub hash: Option<String>,
}

pub struct Index {
    conn: Connection,
}

impl Index {
    /// 打开（不存在则创建）索引库；父目录一并创建。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Error::Store(format!("索引目录创建失败 {}：{e}", parent.display()))
            })?;
        }
        let conn = Connection::open(path)
            .map_err(|e| Error::Store(format!("索引打开失败 {}：{e}", path.display())))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS files (
                 rel_path TEXT PRIMARY KEY,
                 size     INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL,
                 mode     INTEGER NOT NULL,
                 hash     TEXT
             );",
        )
        .map_err(index_err)?;
        Ok(Self { conn })
    }

    pub fn get(&self, rel_path: &str) -> Result<Option<FileRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT rel_path, size, mtime_ns, mode, hash FROM files WHERE rel_path = ?1")
            .map_err(index_err)?;
        let mut rows = stmt
            .query_map([rel_path], row_to_record)
            .map_err(index_err)?;
        match rows.next() {
            Some(row) => Ok(Some(row.map_err(index_err)?)),
            None => Ok(None),
        }
    }

    /// 批量写入（单事务）；同路径覆盖。空列表为无操作。
    pub fn upsert(&self, records: &[FileRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction().map_err(index_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO files (rel_path, size, mtime_ns, mode, hash)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(rel_path) DO UPDATE SET
                         size = excluded.size,
                         mtime_ns = excluded.mtime_ns,
                         mode = excluded.mode,
                         hash = excluded.hash",
                )
                .map_err(index_err)?;
            for r in records {
                stmt.execute(rusqlite::params![
                    r.rel_path,
                    r.size as i64,
                    mtime_ns_to_i64(r.mtime_ns),
                    r.mode,
                    r.hash,
                ])
                .map_err(index_err)?;
            }
        }
        tx.commit().map_err(index_err)
    }

    /// 删除条目（源端文件消失时清理）；不存在的路径静默忽略。
    pub fn remove(&self, rel_paths: &[&str]) -> Result<()> {
        if rel_paths.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction().map_err(index_err)?;
        {
            let mut stmt = tx
                .prepare("DELETE FROM files WHERE rel_path = ?1")
                .map_err(index_err)?;
            for p in rel_paths {
                stmt.execute([p]).map_err(index_err)?;
            }
        }
        tx.commit().map_err(index_err)
    }

    /// 全量条目（重建索引 / 全量校验用）。
    pub fn all(&self) -> Result<Vec<FileRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT rel_path, size, mtime_ns, mode, hash FROM files ORDER BY rel_path")
            .map_err(index_err)?;
        let rows = stmt
            .query_map([], row_to_record)
            .map_err(index_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(index_err)?;
        Ok(rows)
    }

    /// 清空全部条目（全量重扫 / 缓存重建）。
    pub fn clear(&self) -> Result<()> {
        self.conn.execute("DELETE FROM files", []).map_err(index_err)?;
        Ok(())
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    Ok(FileRecord {
        rel_path: row.get(0)?,
        size: row.get::<_, i64>(1)? as u64,
        mtime_ns: i64_to_mtime_ns(row.get(2)?),
        mode: row.get::<_, i64>(3)? as u32,
        hash: row.get(4)?,
    })
}

/// mtime_ns 恒 < i64::MAX（ns 级时间戳约 1.7e18），溢出即数据非法，钳到 i64::MAX。
fn mtime_ns_to_i64(v: u128) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn i64_to_mtime_ns(v: i64) -> u128 {
    u128::try_from(v).unwrap_or(0)
}

fn index_err(e: rusqlite::Error) -> Error {
    Error::Store(format!("索引操作失败：{e}"))
}
