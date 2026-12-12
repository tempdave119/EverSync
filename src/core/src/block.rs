//! 块二进制格式与对象名（design.md §5.1 / §5.3）。
//!
//! 块格式（加密任务）：
//! ```text
//! magic "EVSB"(4) | version(1) | flags(1) | nonce(12) | AES-256-GCM 密文(含 16 字节 tag)
//! ```
//! flags：bit0 = zstd 压缩；bit1 = 未加密（块体为明文 + 可选压缩）。
//!
//! 对象名 = base32(HMAC-SHA256(K_addr, BLAKE3(明文)))：内容寻址（去重 / 幂等）+
//! 防存储方枚举比对（T-04）。未加密任务对象名 = base32(BLAKE3(明文))。

use data_encoding::BASE32_NOPAD;

use crate::crypto::{hmac_sha256, random_nonce, seal_aead, open_aead, MasterKey, KEY_LEN, NONCE_LEN};
use crate::error::{Error, Result};

pub const MAGIC: [u8; 4] = *b"EVSB";
pub const FORMAT_VERSION: u8 = 1;
pub const FLAG_COMPRESSED: u8 = 0x01;
pub const FLAG_UNENCRYPTED: u8 = 0x02;
/// magic(4) + version(1) + flags(1) + nonce(12)
pub const HEADER_LEN: usize = 4 + 1 + 1 + NONCE_LEN;

const ZSTD_LEVEL: i32 = 3;

/// 加密任务的块密钥对（由主密钥派生，T-03 域分离）。
pub struct BlockKeys {
    k_block: [u8; KEY_LEN],
    k_addr: [u8; KEY_LEN],
}

impl BlockKeys {
    pub fn from_master(mk: &MasterKey) -> Self {
        Self {
            k_block: mk.block_key(),
            k_addr: mk.addr_key(),
        }
    }

    pub fn new(k_block: [u8; KEY_LEN], k_addr: [u8; KEY_LEN]) -> Self {
        Self { k_block, k_addr }
    }

    /// 地址密钥（恢复后校验需重算对象名：obj_name(k_addr, plaintext)）。
    pub fn addr_key(&self) -> &[u8; KEY_LEN] {
        &self.k_addr
    }
}

/// 加密对象名：base32(HMAC(K_addr, BLAKE3(明文)))。
pub fn obj_name(k_addr: &[u8; KEY_LEN], plaintext: &[u8]) -> Result<String> {
    let digest = blake3::hash(plaintext);
    let tag = hmac_sha256(k_addr, digest.as_bytes())?;
    Ok(BASE32_NOPAD.encode(&tag))
}

/// 未加密对象名：base32(BLAKE3(明文))。
pub fn obj_name_plain(plaintext: &[u8]) -> String {
    BASE32_NOPAD.encode(blake3::hash(plaintext).as_bytes())
}

/// zstd-3 压缩；结果不小于原文时回退原文（T-09，不可压缩数据不倒贴）。
fn compress_auto(plaintext: &[u8]) -> Result<(bool, Vec<u8>)> {
    let compressed = zstd::stream::encode_all(plaintext, ZSTD_LEVEL)
        .map_err(|e| Error::Compress(format!("zstd 压缩失败：{e}")))?;
    if compressed.len() < plaintext.len() {
        Ok((true, compressed))
    } else {
        Ok((false, plaintext.to_vec()))
    }
}

fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    zstd::stream::decode_all(data)
        .map_err(|e| Error::Compress(format!("zstd 解压失败：{e}")))
}

/// 密封一个明文块（加密任务）：压缩 → 加密 → 计算对象名。
/// 返回 (对象名, 块字节)。
pub fn seal_block(keys: &BlockKeys, plaintext: &[u8]) -> Result<(String, Vec<u8>)> {
    let (compressed, body) = compress_auto(plaintext)?;
    let mut flags = 0u8;
    if compressed {
        flags |= FLAG_COMPRESSED;
    }
    let nonce = random_nonce();
    let ciphertext = seal_aead(&keys.k_block, &nonce, &body)?;

    let mut data = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    data.extend_from_slice(&MAGIC);
    data.push(FORMAT_VERSION);
    data.push(flags);
    data.extend_from_slice(&nonce);
    data.extend_from_slice(&ciphertext);

    let name = obj_name(&keys.k_addr, plaintext)?;
    Ok((name, data))
}

/// 密封一个明文块（未加密任务）：压缩 → 明文存储。
pub fn seal_block_plain(plaintext: &[u8]) -> Result<(String, Vec<u8>)> {
    let (compressed, body) = compress_auto(plaintext)?;
    let mut flags = FLAG_UNENCRYPTED;
    if compressed {
        flags |= FLAG_COMPRESSED;
    }
    let mut data = Vec::with_capacity(HEADER_LEN + body.len());
    data.extend_from_slice(&MAGIC);
    data.push(FORMAT_VERSION);
    data.push(flags);
    // 未加密块不使用 nonce，补零占位保持头部定长，格式统一
    data.extend_from_slice(&[0u8; NONCE_LEN]);
    data.extend_from_slice(&body);
    let name = obj_name_plain(plaintext);
    Ok((name, data))
}

fn parse_header(data: &[u8]) -> Result<(u8 /*flags*/, usize /*body 起始偏移*/)> {
    if data.len() < HEADER_LEN {
        return Err(Error::BlockFormat(format!(
            "块过短：{} 字节，小于头部 {} 字节",
            data.len(),
            HEADER_LEN
        )));
    }
    if data[..4] != MAGIC {
        return Err(Error::BlockFormat("magic 不符，不是 EVSB 块".into()));
    }
    if data[4] != FORMAT_VERSION {
        return Err(Error::BlockFormat(format!(
            "版本不支持：{}（当前支持 {}）",
            data[4], FORMAT_VERSION
        )));
    }
    Ok((data[5], HEADER_LEN))
}

/// 打开加密块并校验对象名与明文一致（内容寻址完整性）。
pub fn open_block(keys: &BlockKeys, expected_name: &str, data: &[u8]) -> Result<Vec<u8>> {
    let (flags, body_off) = parse_header(data)?;
    if flags & FLAG_UNENCRYPTED != 0 {
        return Err(Error::BlockFormat(
            "加密任务遇到未加密块（块格式与任务加密配置不符）".into(),
        ));
    }
    let nonce: [u8; NONCE_LEN] = data[6..HEADER_LEN]
        .try_into()
        .expect("头部偏移 6..18 恰为 12 字节 nonce");
    let body = open_aead(&keys.k_block, &nonce, &data[body_off..])?;
    let plaintext = if flags & FLAG_COMPRESSED != 0 {
        decompress(&body)?
    } else {
        body
    };
    let expect = obj_name(&keys.k_addr, &plaintext)?;
    if expect != expected_name {
        return Err(Error::Integrity(format!(
            "对象名不匹配：期望由明文重新计算为 {expect}，实际为 {expected_name}"
        )));
    }
    Ok(plaintext)
}

/// 打开未加密块并校验对象名。
pub fn open_block_plain(expected_name: &str, data: &[u8]) -> Result<Vec<u8>> {
    let (flags, body_off) = parse_header(data)?;
    if flags & FLAG_UNENCRYPTED == 0 {
        return Err(Error::BlockFormat(
            "未加密任务遇到加密块（块格式与任务加密配置不符）".into(),
        ));
    }
    let body = &data[body_off..];
    let plaintext = if flags & FLAG_COMPRESSED != 0 {
        decompress(body)?
    } else {
        body.to_vec()
    };
    let expect = obj_name_plain(&plaintext);
    if expect != expected_name {
        return Err(Error::Integrity(format!(
            "对象名不匹配：期望由明文重新计算为 {expect}，实际为 {expected_name}"
        )));
    }
    Ok(plaintext)
}

/// 读取块 flags（测试与诊断用）。
pub fn block_flags(data: &[u8]) -> Result<u8> {
    let (flags, _) = parse_header(data)?;
    Ok(flags)
}
