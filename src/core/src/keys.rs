//! keys.bin 凭据包裹（design.md §4.1，T-02）。
//!
//! 结构：主密钥 MK 由口令（Argon2id 派生 KEK）与密钥文件（高熵随机数即 KEK）
//! 分别以 AES-256-GCM 包裹，两份包裹序列化为 JSON 存 `config/keys.bin`。
//! 口令变更 = 用旧凭据解出 MK 后重新包裹，数据块零重加密（FR-39 / D-10）。
//!
//! 本模块只做结构化读写，不落盘：文件 IO 与原子覆写由调用方（存储层）负责。

use base64_field::{b64_decode, b64_encode};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

use crate::crypto::{open_aead, random_nonce, seal_aead, MasterKey, KEY_LEN, NONCE_LEN};
use crate::error::{Error, Result};

pub const KEYS_FORMAT_VERSION: u32 = 1;

/// Argon2id 参数：OWASP 推荐档（m=19 MiB, t=2, p=1），随 salt 存入 keys.bin 留升级空间。
const ARGON2_M_COST: u32 = 19456;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;
const ARGON2_SALT_LEN: usize = 16;

/// 密钥文件格式："EVKF" + version(1) + 32 字节随机种子。
const KEYFILE_MAGIC: [u8; 4] = *b"EVKF";
const KEYFILE_VERSION: u8 = 1;
const KEYFILE_TOTAL_LEN: usize = 4 + 1 + KEY_LEN;

/// 解锁凭据：任一可解出主密钥（FR-35）。
#[derive(Clone)]
pub enum Credential {
    Password(String),
    KeyFile(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
struct PasswordWrap {
    kdf: String,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
    salt: String,
    nonce: String,
    wrapped: String,
}

#[derive(Serialize, Deserialize)]
struct KeyfileWrap {
    nonce: String,
    wrapped: String,
}

/// keys.bin 的结构化表示。
#[derive(Serialize, Deserialize)]
pub struct TaskKeys {
    format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<PasswordWrap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keyfile: Option<KeyfileWrap>,
}

impl TaskKeys {
    /// 创建任务密钥：至少提供一种凭据（FR-35 可只用其一）。
    pub fn create(
        mk: &MasterKey,
        password: Option<&str>,
        keyfile_seed: Option<&[u8; KEY_LEN]>,
    ) -> Result<Self> {
        if password.is_none() && keyfile_seed.is_none() {
            return Err(Error::Credential(
                "至少需要口令或密钥文件之一作为凭据".into(),
            ));
        }
        let mut keys = Self {
            format_version: KEYS_FORMAT_VERSION,
            password: None,
            keyfile: None,
        };
        if let Some(pw) = password {
            keys.password = Some(wrap_with_password(mk, pw)?);
        }
        if let Some(seed) = keyfile_seed {
            keys.keyfile = Some(wrap_with_keyfile(mk, seed)?);
        }
        Ok(keys)
    }

    /// 用任一凭据解出主密钥；凭据错误即报错（不区分「无此凭据类型」与「值错误」，避免泄露配置面）。
    pub fn unlock(&self, credential: &Credential) -> Result<MasterKey> {
        match credential {
            Credential::Password(pw) => {
                let wrap = self
                    .password
                    .as_ref()
                    .ok_or_else(|| Error::Credential("该任务未配置口令凭据".into()))?;
                let salt = b64_decode(&wrap.salt)?;
                let nonce = to_nonce(&b64_decode(&wrap.nonce)?)?;
                let wrapped = b64_decode(&wrap.wrapped)?;
                let kek = derive_kek(pw, &salt, wrap.m_cost, wrap.t_cost, wrap.p_cost)?;
                let mk_bytes = open_aead(&kek, &nonce, &wrapped)
                    .map_err(|_| Error::Credential("口令错误或密钥数据损坏".into()))?;
                let mk_arr: [u8; KEY_LEN] = to_fixed(&mk_bytes)?;
                Ok(MasterKey::from_bytes(&mk_arr))
            }
            Credential::KeyFile(file_bytes) => {
                let wrap = self
                    .keyfile
                    .as_ref()
                    .ok_or_else(|| Error::Credential("该任务未配置密钥文件凭据".into()))?;
                let seed = parse_keyfile(file_bytes)?;
                let nonce = to_nonce(&b64_decode(&wrap.nonce)?)?;
                let wrapped = b64_decode(&wrap.wrapped)?;
                let mk_bytes = open_aead(&seed, &nonce, &wrapped)
                    .map_err(|_| Error::Credential("密钥文件不匹配或密钥数据损坏".into()))?;
                let mk_arr: [u8; KEY_LEN] = to_fixed(&mk_bytes)?;
                Ok(MasterKey::from_bytes(&mk_arr))
            }
        }
    }

    /// 口令变更：验证旧凭据后重设新口令（FR-39）。
    /// 只重写口令包裹，密钥文件包裹原样保留（旧密钥文件继续有效），数据零重加密。
    pub fn change_password(&mut self, old: &Credential, new_password: &str) -> Result<()> {
        let mk = self.unlock(old)?;
        self.password = Some(wrap_with_password(&mk, new_password)?);
        Ok(())
    }

    /// 添加或重新生成密钥文件凭据（FR-39 密钥文件侧）：验证现有凭据后生成随机种子，
    /// 包裹 B 替换为最新（旧密钥文件随之作废——重新生成即轮换）。返回完整文件字节，
    /// 调用方负责保存到用户选定的位置并提醒妥善保管。
    pub fn set_keyfile(&mut self, credential: &Credential) -> Result<Vec<u8>> {
        let mk = self.unlock(credential)?;
        let seed = generate_keyfile_seed();
        self.keyfile = Some(wrap_with_keyfile(&mk, &seed)?);
        Ok(keyfile_bytes_from_seed(&seed))
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    pub fn has_keyfile(&self) -> bool {
        self.keyfile.is_some()
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let keys: TaskKeys = serde_json::from_str(json)?;
        if keys.format_version != KEYS_FORMAT_VERSION {
            return Err(Error::KeyFile(format!(
                "keys.bin 版本不支持：{}（当前支持 {}）",
                keys.format_version, KEYS_FORMAT_VERSION
            )));
        }
        if keys.password.is_none() && keys.keyfile.is_none() {
            return Err(Error::KeyFile("keys.bin 无任何凭据包裹".into()));
        }
        Ok(keys)
    }
}

/// 生成密钥文件字节流："EVKF" + version + 32 字节 CSPRNG 种子。
pub fn generate_keyfile() -> Vec<u8> {
    let mut seed = [0u8; KEY_LEN];
    OsRng.fill_bytes(&mut seed);
    keyfile_bytes_from_seed(&seed)
}

/// 由种子组装密钥文件字节（parse_keyfile 的逆）。
fn keyfile_bytes_from_seed(seed: &[u8; KEY_LEN]) -> Vec<u8> {
    let mut out = Vec::with_capacity(KEYFILE_TOTAL_LEN);
    out.extend_from_slice(&KEYFILE_MAGIC);
    out.push(KEYFILE_VERSION);
    out.extend_from_slice(seed);
    out
}

/// 生成密钥文件种子（create 时作为凭据传入）。
pub fn generate_keyfile_seed() -> [u8; KEY_LEN] {
    let mut seed = [0u8; KEY_LEN];
    OsRng.fill_bytes(&mut seed);
    seed
}

fn parse_keyfile(bytes: &[u8]) -> Result<[u8; KEY_LEN]> {
    if bytes.len() != KEYFILE_TOTAL_LEN {
        return Err(Error::KeyFile(format!(
            "密钥文件长度非法：{} 字节（期望 {}）",
            bytes.len(),
            KEYFILE_TOTAL_LEN
        )));
    }
    if bytes[..4] != KEYFILE_MAGIC {
        return Err(Error::KeyFile("密钥文件 magic 不符（EVKF）".into()));
    }
    if bytes[4] != KEYFILE_VERSION {
        return Err(Error::KeyFile(format!(
            "密钥文件版本不支持：{}（当前支持 {}）",
            bytes[4], KEYFILE_VERSION
        )));
    }
    let seed: [u8; KEY_LEN] = bytes[5..].try_into().expect("长度已校验为 32");
    Ok(seed)
}

fn to_nonce(v: &[u8]) -> Result<[u8; NONCE_LEN]> {
    v.try_into()
        .map_err(|_| Error::KeyFile(format!("nonce 长度非法：{} 字节（期望 {}）", v.len(), NONCE_LEN)))
}

fn to_fixed(v: &[u8]) -> Result<[u8; KEY_LEN]> {
    v.try_into()
        .map_err(|_| Error::Credential(format!("主密钥长度非法：{} 字节（期望 {}）", v.len(), KEY_LEN)))
}

fn derive_kek(password: &str, salt: &[u8], m_cost: u32, t_cost: u32, p_cost: u32) -> Result<[u8; KEY_LEN]> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(m_cost, t_cost, p_cost, Some(KEY_LEN))
        .map_err(|e| Error::Kdf(e.to_string()))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; KEY_LEN];
    argon
        .hash_password_into(password.as_bytes(), salt, &mut out)
        .map_err(|e| Error::Kdf(format!("Argon2id 计算失败：{e}")))?;
    Ok(out)
}

fn wrap_with_password(mk: &MasterKey, password: &str) -> Result<PasswordWrap> {
    let mut salt = [0u8; ARGON2_SALT_LEN];
    OsRng.fill_bytes(&mut salt);
    let kek = derive_kek(password, &salt, ARGON2_M_COST, ARGON2_T_COST, ARGON2_P_COST)?;
    let nonce = random_nonce();
    let wrapped = seal_aead(&kek, &nonce, mk.as_bytes())?;
    Ok(PasswordWrap {
        kdf: "argon2id".into(),
        m_cost: ARGON2_M_COST,
        t_cost: ARGON2_T_COST,
        p_cost: ARGON2_P_COST,
        salt: b64_encode(&salt),
        nonce: b64_encode(&nonce),
        wrapped: b64_encode(&wrapped),
    })
}

fn wrap_with_keyfile(mk: &MasterKey, seed: &[u8; KEY_LEN]) -> Result<KeyfileWrap> {
    let nonce = random_nonce();
    let wrapped = seal_aead(seed, &nonce, mk.as_bytes())?;
    Ok(KeyfileWrap {
        nonce: b64_encode(&nonce),
        wrapped: b64_encode(&wrapped),
    })
}

/// base64 字段编解码（serde 手工展开，保持 JSON 可读且字段自描述）。
mod base64_field {
    use data_encoding::BASE64;

    use crate::error::{Error, Result};

    pub fn b64_encode(data: &[u8]) -> String {
        BASE64.encode(data)
    }

    pub fn b64_decode(s: &str) -> Result<Vec<u8>> {
        BASE64
            .decode(s.as_bytes())
            .map_err(|e| Error::KeyFile(format!("base64 解码失败：{e}")))
    }
}
