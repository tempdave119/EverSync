//! keys 模块测试：双凭据解锁、口令变更不重加密、密钥文件格式、错误路径。
#![allow(non_snake_case)]

use eversync_core::crypto::MasterKey;
use eversync_core::keys::{
    generate_keyfile, generate_keyfile_seed, Credential, TaskKeys,
};

fn make_keys(password: Option<&str>, with_keyfile: bool) -> (MasterKey, TaskKeys, Vec<u8>) {
    let mk = MasterKey::generate();
    let seed = generate_keyfile_seed();
    let keys = TaskKeys::create(&mk, password, with_keyfile.then_some(&seed)).unwrap();
    (mk, keys, seed.to_vec())
}

#[test]
fn test_task_keys_create_仅口令_口令可解锁同一主密钥() {
    let (mk, keys, _) = make_keys(Some("correct horse"), false);
    let unlocked = keys.unlock(&Credential::Password("correct horse".into())).unwrap();
    assert_eq!(unlocked.as_bytes(), mk.as_bytes());
}

#[test]
fn test_task_keys_create_仅密钥文件_可解锁同一主密钥() {
    let (mk, keys, seed) = make_keys(None, true);
    // 密钥文件字节流 = magic + version + seed
    let mut kf_bytes = vec![b'E', b'V', b'K', b'F', 1];
    kf_bytes.extend_from_slice(&seed);
    assert_eq!(kf_bytes.len(), 37);
    let unlocked = keys.unlock(&Credential::KeyFile(kf_bytes)).unwrap();
    assert_eq!(unlocked.as_bytes(), mk.as_bytes());
}

#[test]
fn test_task_keys_create_双凭据_任一可解锁同一主密钥() {
    let (mk, keys, seed) = make_keys(Some("pw"), true);
    let unlocked_pw = keys.unlock(&Credential::Password("pw".into())).unwrap();
    let mut kf_bytes = vec![b'E', b'V', b'K', b'F', 1];
    kf_bytes.extend_from_slice(&seed);
    let unlocked_kf = keys.unlock(&Credential::KeyFile(kf_bytes)).unwrap();
    assert_eq!(unlocked_pw.as_bytes(), mk.as_bytes());
    assert_eq!(unlocked_kf.as_bytes(), mk.as_bytes());
}

#[test]
fn test_task_keys_create_无凭据_拒绝创建() {
    let mk = MasterKey::generate();
    assert!(TaskKeys::create(&mk, None, None).is_err());
}

#[test]
fn test_task_keys_unlock_错误口令_失败() {
    let (_, keys, _) = make_keys(Some("correct horse"), false);
    assert!(keys.unlock(&Credential::Password("wrong".into())).is_err());
}

#[test]
fn test_task_keys_unlock_错误密钥文件_失败() {
    let (_, keys, _) = make_keys(None, true);
    let wrong = generate_keyfile();
    assert!(keys.unlock(&Credential::KeyFile(wrong)).is_err());
}

#[test]
fn test_task_keys_change_password_新口令可解锁且主密钥不变() {
    // T-02 核心断言：口令变更后主密钥不变（数据块零重加密的基础）
    let (mk, mut keys, _) = make_keys(Some("old-pw"), true);
    keys.change_password(&Credential::Password("old-pw".into()), "new-pw")
        .unwrap();
    let unlocked = keys.unlock(&Credential::Password("new-pw".into())).unwrap();
    assert_eq!(unlocked.as_bytes(), mk.as_bytes());
    // 旧口令失效
    assert!(keys.unlock(&Credential::Password("old-pw".into())).is_err());
}

#[test]
fn test_task_keys_change_password_密钥文件包裹保留_旧密钥文件仍有效() {
    let (mk, mut keys, seed) = make_keys(Some("old-pw"), true);
    keys.change_password(&Credential::Password("old-pw".into()), "new-pw")
        .unwrap();
    let mut kf_bytes = vec![b'E', b'V', b'K', b'F', 1];
    kf_bytes.extend_from_slice(&seed);
    let unlocked = keys.unlock(&Credential::KeyFile(kf_bytes)).unwrap();
    assert_eq!(unlocked.as_bytes(), mk.as_bytes());
}

#[test]
fn test_task_keys_change_password_凭据验证失败_拒绝变更() {
    let (_, mut keys, _) = make_keys(Some("old-pw"), false);
    assert!(keys
        .change_password(&Credential::Password("wrong".into()), "new-pw")
        .is_err());
    // 变更失败后原口令仍然有效
    assert!(keys.unlock(&Credential::Password("old-pw".into())).is_ok());
}

#[test]
fn test_task_keys_json_roundtrip_序列化后凭据仍可解锁() {
    let (mk, keys, seed) = make_keys(Some("pw"), true);
    let json = keys.to_json().unwrap();
    // keys.bin 不得包含主密钥明文
    let mk_hex = hex(mk.as_bytes());
    assert!(!json.contains(&mk_hex));
    let restored = TaskKeys::from_json(&json).unwrap();
    assert_eq!(
        restored.unlock(&Credential::Password("pw".into())).unwrap().as_bytes(),
        mk.as_bytes()
    );
    let mut kf_bytes = vec![b'E', b'V', b'K', b'F', 1];
    kf_bytes.extend_from_slice(&seed);
    assert_eq!(
        restored.unlock(&Credential::KeyFile(kf_bytes)).unwrap().as_bytes(),
        mk.as_bytes()
    );
}

#[test]
fn test_generate_keyfile_格式合法() {
    let kf = generate_keyfile();
    assert_eq!(kf.len(), 4 + 1 + 32);
    assert_eq!(&kf[..4], b"EVKF");
    assert_eq!(kf[4], 1);
}

/// 主密钥 hex 表示（用于断言 keys.bin 不泄露）。
fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn test_task_keys_set_keyfile_添加后可解锁_重新生成后旧文件作废() {
    let (mk, mut keys, _) = make_keys(Some("pw-1"), false);
    assert!(!keys.has_keyfile());

    let kf1 = keys.set_keyfile(&Credential::Password("pw-1".into())).unwrap();
    assert!(keys.has_keyfile());
    assert_eq!(
        keys.unlock(&Credential::KeyFile(kf1.clone())).unwrap().as_bytes(),
        mk.as_bytes(),
        "新密钥文件应解出同一主密钥"
    );

    // 重新生成即轮换：旧文件作废、新文件有效
    let kf2 = keys.set_keyfile(&Credential::Password("pw-1".into())).unwrap();
    assert!(keys.unlock(&Credential::KeyFile(kf1)).is_err(), "旧密钥文件应作废");
    assert!(keys.unlock(&Credential::KeyFile(kf2)).is_ok());
    // 口令凭据不受影响
    assert!(keys.unlock(&Credential::Password("pw-1".into())).is_ok());
}

#[test]
fn test_task_keys_set_keyfile_凭据错误_拒绝且包裹不变() {
    let (_, mut keys, _) = make_keys(Some("pw-1"), false);
    let err = keys.set_keyfile(&Credential::Password("wrong".into())).unwrap_err();
    assert!(err.to_string().contains("口令错误"), "{err}");
    assert!(!keys.has_keyfile(), "失败不应写入包裹");
}
