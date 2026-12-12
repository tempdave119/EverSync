use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("加密操作失败：{0}")]
    Aead(String),

    #[error("KDF 参数非法：{0}")]
    Kdf(String),

    #[error("块格式非法：{0}")]
    BlockFormat(String),

    #[error("完整性校验失败：{0}")]
    Integrity(String),

    #[error("凭据错误或密钥材料不匹配：{0}")]
    Credential(String),

    #[error("密钥文件格式非法：{0}")]
    KeyFile(String),

    #[error("压缩/解压失败：{0}")]
    Compress(String),

    #[error("存储错误：{0}")]
    Store(String),

    #[error("对象为云盘占位文件（dataless），需先由云客户端下载完整文件：{0}")]
    Dataless(String),

    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("序列化错误：{0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
