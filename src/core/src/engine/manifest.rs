//! 快照清单（manifest，design.md §5.4 / T-05）。
//!
//! 全量清单而非 delta 树：清单列出该快照全部文件的元数据与块引用，
//! 块跨快照共享——任意快照可独立解密恢复（G3）。
//!
//! 清单对象复用 EVSB 块格式封包（加密任务 seal_block / 未加密 seal_block_plain）：
//! 对象名 = HMAC(K_addr, BLAKE3(清单 JSON))，内容寻址——相同清单天然去重，
//! head 存的快照名即清单对象名（design §5.2 snapshots/）。

use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::block::{open_block, open_block_plain, seal_block, seal_block_plain, BlockKeys};
use crate::error::{Error, Result};

/// 清单内单个文件条目（与 design §5.4 JSON 字段一一对应）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    /// 纳秒时间戳（ns 级现实时间恒在 u64 内）。
    pub mtime_ns: u64,
    pub mode: u32,
    /// 块对象名，按文件内顺序。
    pub chunks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// 创建时间 + 随机数派生（BLAKE3 截断 hex），保证同内容不同轮也推进 head。
    pub snapshot_id: String,
    /// 上一快照对象名；首轮为 null。
    pub parent: Option<String>,
    /// unix 秒。
    pub created_at: i64,
    pub files: Vec<ManifestFile>,
}

impl Manifest {
    /// 组装新清单并派生 snapshot_id（design §5.4：创建时间 + 随机数）。
    pub fn new(parent: Option<String>, files: Vec<ManifestFile>, created_at: i64) -> Result<Self> {
        let mut rnd = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut rnd);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&created_at.to_le_bytes());
        hasher.update(&rnd);
        let id = data_encoding::HEXLOWER.encode(&hasher.finalize().as_bytes()[..16]);
        Ok(Self {
            snapshot_id: id,
            parent,
            created_at,
            files,
        })
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|e| Error::Store(format!("清单序列化失败：{e}")))
    }

    pub fn from_json(data: &[u8]) -> Result<Self> {
        serde_json::from_slice(data).map_err(|e| Error::Store(format!("清单解析失败：{e}")))
    }
}

/// 清单封包：返回 (快照对象名, 清单对象字节)。
pub fn seal_manifest(keys: Option<&BlockKeys>, m: &Manifest) -> Result<(String, Vec<u8>)> {
    let json = m.to_json()?;
    match keys {
        Some(k) => seal_block(k, &json),
        None => seal_block_plain(&json),
    }
}

/// 解开并校验清单对象（对象名与内容的一致性由 open_block 保证）。
pub fn open_manifest(keys: Option<&BlockKeys>, name: &str, data: &[u8]) -> Result<Manifest> {
    let json = match keys {
        Some(k) => open_block(k, name, data)?,
        None => open_block_plain(name, data)?,
    };
    Manifest::from_json(&json)
}
