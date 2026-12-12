//! crypto 模块测试：主密钥派生、AEAD roundtrip、篡改检测。
#![allow(non_snake_case)]

use eversync_core::crypto::{open_aead, random_nonce, seal_aead, MasterKey};

#[test]
fn test_master_key_derive_不同域信息_子密钥互异() {
    let mk = MasterKey::generate();
    let k_block = mk.block_key();
    let k_manifest = mk.manifest_key();
    let k_addr = mk.addr_key();
    assert_ne!(k_block, k_manifest);
    assert_ne!(k_block, k_addr);
    assert_ne!(k_manifest, k_addr);
    // 同一 info 派生确定
    assert_eq!(k_block, mk.block_key());
}

#[test]
fn test_aead_seal_open_roundtrip_加解密还原明文() {
    let key = MasterKey::generate().block_key();
    let nonce = random_nonce();
    let plain = "hello everSync 块内容".as_bytes();
    let ct = seal_aead(&key, &nonce, plain).unwrap();
    assert_eq!(open_aead(&key, &nonce, &ct).unwrap(), plain);
}

#[test]
fn test_aead_open_篡改密文_解密失败() {
    let key = MasterKey::generate().block_key();
    let nonce = random_nonce();
    let mut ct = seal_aead(&key, &nonce, b"payload").unwrap();
    let last = ct.len() - 1;
    ct[last] ^= 0xFF;
    assert!(open_aead(&key, &nonce, &ct).is_err());
}

#[test]
fn test_aead_open_错误密钥_解密失败() {
    let key = MasterKey::generate().block_key();
    let other = MasterKey::generate().block_key();
    let nonce = random_nonce();
    let ct = seal_aead(&key, &nonce, b"payload").unwrap();
    assert!(open_aead(&other, &nonce, &ct).is_err());
}
