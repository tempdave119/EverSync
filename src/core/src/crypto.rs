//! 主密钥与密码学原语封装（design.md §4）。
//!
//! - `MasterKey`：任务级主密钥，加密所有数据的唯一密钥（T-02）。
//! - HKDF-SHA256 域分离派生：block / manifest / addr 三个用途互异（T-03）。
//! - AEAD 封装：AES-256-GCM，12 字节随机 nonce，密文含 16 字节 tag。

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use hkdf::Hkdf;
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;

use crate::error::{Error, Result};

pub const INFO_BLOCK: &[u8] = b"eversync/block";
pub const INFO_MANIFEST: &[u8] = b"eversync/manifest";
pub const INFO_ADDR: &[u8] = b"eversync/addr";

pub const NONCE_LEN: usize = 12;
pub const KEY_LEN: usize = 32;

/// 任务主密钥：创建任务时随机生成，由双凭据（口令 / 密钥文件）包裹保护。
/// 直接序列化到任何存储都是错误——只能通过 `keys` 模块包裹后落地。
#[derive(Clone)]
pub struct MasterKey([u8; KEY_LEN]);

impl MasterKey {
    pub fn generate() -> Self {
        let mut buf = [0u8; KEY_LEN];
        OsRng.fill_bytes(&mut buf);
        Self(buf)
    }

    pub fn from_bytes(bytes: &[u8; KEY_LEN]) -> Self {
        Self(*bytes)
    }

    pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// HKDF-SHA256 域分离派生子密钥：不同 info 派生结果互异且不可互相推导。
    pub fn derive(&self, info: &[u8]) -> [u8; KEY_LEN] {
        let hk = Hkdf::<Sha256>::new(None, &self.0);
        let mut okm = [0u8; KEY_LEN];
        // 32 字节输出远低于 HKDF 上限（255×哈希长度），不会失败
        hk.expand(info, &mut okm)
            .expect("HKDF 输出 32 字节不会超限");
        okm
    }

    pub fn block_key(&self) -> [u8; KEY_LEN] {
        self.derive(INFO_BLOCK)
    }

    pub fn addr_key(&self) -> [u8; KEY_LEN] {
        self.derive(INFO_ADDR)
    }

    pub fn manifest_key(&self) -> [u8; KEY_LEN] {
        self.derive(INFO_MANIFEST)
    }
}

pub fn random_nonce() -> [u8; NONCE_LEN] {
    let mut buf = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut buf);
    buf
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    OsRng.fill_bytes(&mut buf);
    buf
}

/// AES-256-GCM 加密，返回密文（含 16 字节认证 tag）。
pub fn seal_aead(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| Error::Aead(e.to_string()))?;
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .map_err(|e| Error::Aead(format!("加密失败：{e}")))
}

/// AES-256-GCM 解密；tag 校验失败（篡改 / 损坏 / 密钥不符）即报错。
pub fn open_aead(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| Error::Aead(e.to_string()))?;
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| Error::Aead("解密失败：密文被篡改、损坏或密钥不匹配".into()))
}

/// HMAC-SHA256，用于对象名派生（block::obj_name）。
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .map_err(|e| Error::Aead(format!("HMAC 密钥长度非法：{e}")))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}
