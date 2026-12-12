//! 存储后端抽象（design.md §6，T-07）。
//!
//! 本地目录与（v1 的）S3 兼容对象存储共用同一语义；后端差异通过
//! [`Capabilities`] 显式声明，不支持的能力由上层降级并告警（FR-14）。
//!
//! key 为任务前缀内的相对路径（`/` 分隔）；任务前缀隔离（FR-13）由上层组装，
//! 本层只保证单个 key 的原子写入与安全校验。

pub mod layout;
pub mod local_dir;
pub mod s3;

use data_encoding::BASE32_NOPAD;

use crate::error::Result;

/// 后端能力声明（FR-14 能力探测与降级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// 支持条件写。不支持时上层降级为「时间戳影子文件 + 启动时检测」识别多写者（design.md §8.2）。
    pub conditional_put: bool,
    /// 支持分片上传（大块）。当前块固定 8 MiB（单 PUT 足够），暂未用到；超大块策略启用时接入。
    pub multipart: bool,
}

/// 对象元数据：etag + size。
///
/// local_dir 的 etag = base32(BLAKE3(内容))：内容变化 etag 必变，
/// 用于覆盖检测（FR-25：目的地被外部改动后下次同步覆盖并留日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    /// 后端真实版本标识（条件写的 expect 口径）。local_dir 用内容指纹兼任；
    /// S3 用 HTTP ETag（单 PUT = MD5，multipart 为 "hash-N" 形式，不可当内容指纹）。
    pub etag: String,
    pub size: u64,
    /// 内容指纹 base32(BLAKE3)（覆盖检测口径，FR-25）。local_dir 不填（etag 即指纹）；
    /// S3 从对象 metadata `eversync-fingerprint` 读回，外部写入的对象可能缺失。
    pub fingerprint: Option<String>,
}

/// 内容指纹：base32(BLAKE3(内容))。local_dir 的 etag 与 S3 的指纹 metadata 共用此算法。
pub(crate) fn content_fingerprint(data: &[u8]) -> String {
    BASE32_NOPAD.encode(blake3::hash(data).as_bytes())
}

/// key 合法性校验（防路径穿越 / 穿越到桶外，各后端共用）。
pub(crate) fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(crate::error::Error::Store("key 不能为空".into()));
    }
    if key.starts_with('/') {
        return Err(crate::error::Error::Store(format!("key 不能是绝对路径：{key}")));
    }
    if key.contains('\0') {
        return Err(crate::error::Error::Store("key 不能包含 NUL 字符".into()));
    }
    for comp in key.split('/') {
        if comp.is_empty() {
            return Err(crate::error::Error::Store(format!(
                "key 含空路径段（连续或末尾 '/' ）：{key}"
            )));
        }
        if comp == "." || comp == ".." {
            return Err(crate::error::Error::Store(format!(
                "key 不能包含 \".\" 或 \"..\" 路径段：{key}"
            )));
        }
    }
    Ok(())
}

/// 条件写冲突（T-08：head 条件写是唯一提交点，也是多写者检测手段，FR-20 / D-06）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// 期望的 etag；`None` 表示期望对象不存在（创建语义）。
    pub expected: Option<String>,
    /// 实际 etag；`None` 表示对象实际不存在。
    pub actual: Option<String>,
}

/// 存储后端 trait。
pub trait Storage: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    /// 写入对象（覆盖语义）：临时文件 + fsync + rename，读者只见完整对象（FR-15 / FR-26）。
    fn put(&self, key: &str, data: &[u8]) -> Result<()>;

    /// 条件写：`expect = Some(etag)` 时对象当前 etag 必须一致；
    /// `expect = None` 时对象必须不存在。冲突返回 [`Conflict`]（携带实际 etag，
    /// 供上层区分「内容已变」与「疑似多写者」）。
    fn put_conditional(&self, key: &str, data: &[u8], expect: Option<&str>) -> std::result::Result<(), Conflict>;

    /// 读取对象完整内容；对象不存在报存储错误，云盘占位文件报 dataless 错误。
    fn get(&self, key: &str) -> Result<Vec<u8>>;

    /// 读取对象元数据；对象不存在报存储错误。
    fn head(&self, key: &str) -> Result<ObjectMeta>;

    /// 探测对象：`None` = 不存在；dataless / IO 错误一律 Err——不当作不存在，
    /// 防止把云盘占位文件误判为缺失而覆盖（FR-25 覆盖检测的前置）。
    fn probe(&self, key: &str) -> Result<Option<ObjectMeta>>;

    /// etag 是否等于 `data` 的内容指纹（FR-25 覆盖检测的后端语义：
    /// local_dir 的 etag 即内容哈希，S3 v1 需另行约定指纹头）。
    fn etag_matches(&self, meta: &ObjectMeta, data: &[u8]) -> bool;

    /// 列出前缀下全部对象 key（升序）；临时文件与云盘占位文件不出现。
    fn list(&self, prefix: &str) -> Result<Vec<String>>;

    /// 删除对象；对象不存在视为成功（GC 幂等，T-06）。
    fn delete(&self, key: &str) -> Result<()>;
}
