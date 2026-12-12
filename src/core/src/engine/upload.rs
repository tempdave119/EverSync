//! 逐文件上传管线（design.md §7.1）：
//! 分块 → 压缩 → 加密 → 计算对象名 → 对象已存在即跳过（内容寻址幂等，FR-18 / T-05）。
//!
//! 已存在对象的校验（FR-25 覆盖检测）分两条路：
//! - 未加密块：字节确定（无随机 nonce），直接比 etag = base32(BLAKE3(块字节))；
//! - 加密块：每次封块 nonce 随机，密文字节不可复现，改取回后 `open_block` 校验——
//!   能解开且对象名一致 = 同一明文（HMAC 抗碰撞），判定为已存在。
//!
//! 目的地对象校验不过才以源为准覆盖并计数（外部篡改痕迹上报事件流）；
//! dataless / IO 错误一律上抛，不当作失配去覆盖云盘占位文件（R-01）；
//! 单文件失败上抛由轮次层记入失败清单并继续其他文件（FR-22，本层不吞错误）。

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use crate::block::{open_block, seal_block, seal_block_plain, BlockKeys};
use crate::chunker::Chunker;
use crate::engine::events::{EngineEvent, EventCallback};
use crate::error::{Error, Result};
use crate::store::layout::TaskLayout;
use crate::store::Storage;

/// 单文件上传结果：新清单 files 条目的素材（design.md §5.4）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileUploadOutcome {
    pub rel_path: String,
    /// 明文总字节数（分块读取累计）。
    pub plain_size: u64,
    /// 块对象名，按文件内顺序（空文件为空列表）。
    pub chunk_names: Vec<String>,
    /// 实际写入的块数（已存在跳过的不计）。
    pub uploaded_blocks: usize,
    /// 内容不符被覆盖的块数（FR-25）。
    pub overwritten_blocks: usize,
}

pub struct Uploader<'a> {
    store: &'a dyn Storage,
    layout: &'a TaskLayout,
    /// `None` = 未加密任务。
    keys: Option<&'a BlockKeys>,
    chunker: &'a dyn Chunker,
    /// 分块进度回调（design §9 FileProgress）；None = 静默。
    on_event: Option<&'a EventCallback<'a>>,
}

impl<'a> Uploader<'a> {
    pub fn new(
        store: &'a dyn Storage,
        layout: &'a TaskLayout,
        keys: Option<&'a BlockKeys>,
        chunker: &'a dyn Chunker,
        on_event: Option<&'a EventCallback<'a>>,
    ) -> Self {
        Self {
            store,
            layout,
            keys,
            chunker,
            on_event,
        }
    }

    /// 上传源根下 `rel_path` 一个文件，返回清单素材。
    pub fn upload_file(&self, source_root: &Path, rel_path: &str) -> Result<FileUploadOutcome> {
        let path = source_root.join(rel_path);
        let mut reader = BufReader::new(File::open(&path).map_err(|e| {
            Error::Store(format!("源文件打开失败 {rel_path}：{e}"))
        })?);

        let mut buf = Vec::new();
        let mut outcome = FileUploadOutcome {
            rel_path: rel_path.to_string(),
            ..Default::default()
        };

        loop {
            let n = self.chunker.read_chunk(&mut reader, &mut buf)?;
            if n == 0 {
                break;
            }
            let (name, block_bytes) = match self.keys {
                Some(keys) => seal_block(keys, &buf)?,
                None => seal_block_plain(&buf)?,
            };
            outcome.plain_size += n as u64;
            if let Some(cb) = self.on_event {
                cb(EngineEvent::FileProgress { rel_path, bytes_read: outcome.plain_size });
            }

            let key = self.layout.block_key(&name)?;
            let mut skip = false;
            if let Some(meta) = self.store.probe(&key)? {
                let identical = match self.keys {
                    // 明文块字节确定：etag 比对即可
                    None => self.store.etag_matches(&meta, &block_bytes),
                    // 加密块密文不可复现：取回解开，能对上对象名即同一明文
                    Some(keys) => {
                        let stored = self.store.get(&key)?;
                        open_block(keys, &name, &stored).is_ok()
                    }
                };
                if identical {
                    skip = true;
                } else {
                    // 对象名相同但内容不符 = 目的地被外部改动，以源为准覆盖（FR-25）
                    outcome.overwritten_blocks += 1;
                }
            }
            if !skip {
                self.store.put(&key, &block_bytes)?;
                outcome.uploaded_blocks += 1;
            }
            outcome.chunk_names.push(name);
        }

        Ok(outcome)
    }
}
