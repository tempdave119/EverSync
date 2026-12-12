//! 分块（design.md §5 / T-10）：MVP 固定块，Chunker trait 预留 P1 FastCDC 升级。

use std::io::Read;

use crate::error::Result;

/// 默认块大小：8 MiB。
///
/// 依据（2026-10 定）：用户数据以几百 KB~几 MB 小文件为主（≤ 块大小即单块，不受影响），
/// 大文件为 4~8 GB 归档类（一次性写入、极少局部修改）——8 MiB 使 8 GB 文件仅约 1024 块，
/// 大幅减少本地 fsync 次数与 S3 请求数；改 1 字节重传 8 MiB 的代价在归档场景可接受。
/// 频繁局部修改的大文件场景待 v1 FastCDC（内容定义分块）解决。
pub const DEFAULT_CHUNK_SIZE: usize = 8 * 1024 * 1024;

/// 分块器接口：P1 引入 FastCDC 时提供第二个实现，引擎不感知具体算法。
/// 方法取 `&mut dyn Read`（而非泛型），保证 trait 可作 `dyn` 对象传入引擎。
pub trait Chunker {
    /// 从 reader 读入下一块写入 `buf`（清空后复用容量），返回读取字节数；0 表示数据结束。
    fn read_chunk(&self, reader: &mut dyn Read, buf: &mut Vec<u8>) -> Result<usize>;
}

/// 固定大小分块器（T-10）。
pub struct FixedChunker {
    size: usize,
}

impl FixedChunker {
    /// `size` 为 0 视为非法，由调用方避免；此处按默认值兜底。
    pub fn new(size: usize) -> Self {
        Self {
            size: if size == 0 { DEFAULT_CHUNK_SIZE } else { size },
        }
    }

    pub fn chunk_size(&self) -> usize {
        self.size
    }
}

impl Default for FixedChunker {
    fn default() -> Self {
        Self::new(DEFAULT_CHUNK_SIZE)
    }
}

impl Chunker for FixedChunker {
    fn read_chunk(&self, reader: &mut dyn Read, buf: &mut Vec<u8>) -> Result<usize> {
        buf.clear();
        reader.take(self.size as u64).read_to_end(buf)?;
        Ok(buf.len())
    }
}
