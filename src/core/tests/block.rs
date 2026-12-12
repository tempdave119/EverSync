//! block 模块测试：密封/打开 roundtrip、压缩回退、对象名性质、篡改检测。
#![allow(non_snake_case)]

use eversync_core::block::{
    block_flags, obj_name, obj_name_plain, open_block, open_block_plain, seal_block,
    seal_block_plain, BlockKeys, FLAG_COMPRESSED,
};
use eversync_core::crypto::{random_bytes, MasterKey};

fn compressible_data() -> Vec<u8> {
    // 高重复数据，zstd-3 必有收益
    vec![b'A'; 64 * 1024]
}

#[test]
fn test_seal_block_可压缩数据roundtrip_解密还原明文且对象名一致() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let plain = compressible_data();
    let (name, data) = seal_block(&keys, &plain).unwrap();
    assert!(block_flags(&data).unwrap() & FLAG_COMPRESSED != 0);
    assert_eq!(open_block(&keys, &name, &data).unwrap(), plain);
}

#[test]
fn test_seal_block_不可压缩数据_回退原文不压缩() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let plain = random_bytes(64 * 1024);
    let (name, data) = seal_block(&keys, &plain).unwrap();
    assert!(block_flags(&data).unwrap() & FLAG_COMPRESSED == 0);
    assert_eq!(open_block(&keys, &name, &data).unwrap(), plain);
}

#[test]
fn test_seal_block_空块roundtrip_正常处理() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let (name, data) = seal_block(&keys, b"").unwrap();
    assert_eq!(open_block(&keys, &name, &data).unwrap(), Vec::<u8>::new());
}

#[test]
fn test_obj_name_相同明文_对象名一致且不同明文互异() {
    let mk = MasterKey::generate();
    let a = b"same content".as_slice();
    let b = b"different content".as_slice();
    assert_eq!(obj_name(&keys_addr(&mk), a).unwrap(), obj_name(&keys_addr(&mk), a).unwrap());
    assert_ne!(obj_name(&keys_addr(&mk), a).unwrap(), obj_name(&keys_addr(&mk), b).unwrap());
}

#[test]
fn test_obj_name_跨任务相同明文_对象名互异() {
    // HMAC 的意义：不同任务的相同明文产生不同对象名，存储方无法跨任务比对
    let mk1 = MasterKey::generate();
    let mk2 = MasterKey::generate();
    let plain = b"cross-task dedup probe".as_slice();
    assert_ne!(
        obj_name(&keys_addr(&mk1), plain).unwrap(),
        obj_name(&keys_addr(&mk2), plain).unwrap()
    );
    // 未加密对象名是全局确定的（内容寻址）
    assert_eq!(obj_name_plain(plain), obj_name_plain(plain));
}

#[test]
fn test_open_block_篡改密文_解密失败() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let (name, mut data) = seal_block(&keys, b"payload").unwrap();
    let last = data.len() - 1;
    data[last] ^= 0xFF;
    assert!(open_block(&keys, &name, &data).is_err());
}

#[test]
fn test_open_block_对象名与数据不配_完整性失败() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let (name_a, _) = seal_block(&keys, b"original").unwrap();
    let (name_b, data_b) = seal_block(&keys, b"other").unwrap();
    // B 的块本身合法
    assert!(open_block(&keys, &name_b, &data_b).is_ok());
    // 用 A 的名字打开 B 的数据：解密成功但对象名与明文不匹配，必须报 Integrity 错
    assert!(open_block(&keys, &name_a, &data_b).is_err());
}

#[test]
fn test_open_block_错误主密钥_解密失败() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let (name, data) = seal_block(&keys, b"payload").unwrap();
    let wrong = BlockKeys::from_master(&MasterKey::generate());
    assert!(open_block(&wrong, &name, &data).is_err());
}

#[test]
fn test_seal_block_plain_未加密roundtrip_还原明文() {
    let plain = compressible_data();
    let (name, data) = seal_block_plain(&plain).unwrap();
    assert_eq!(open_block_plain(&name, &data).unwrap(), plain);
}

#[test]
fn test_open_block_plain_篡改数据_完整性失败() {
    let (name, mut data) = seal_block_plain(b"plain payload").unwrap();
    let last = data.len() - 1;
    data[last] ^= 0xFF;
    assert!(open_block_plain(&name, &data).is_err());
}

#[test]
fn test_open_block_加密与未加密格式互斥_报错() {
    let mk = MasterKey::generate();
    let keys = BlockKeys::from_master(&mk);
    let (plain_name, plain_data) = seal_block_plain(b"plain").unwrap();
    // 加密任务打开未加密块
    assert!(open_block(&keys, &plain_name, &plain_data).is_err());
    // 未加密任务打开加密块
    let (enc_name, enc_data) = seal_block(&keys, b"enc").unwrap();
    assert!(open_block_plain(&enc_name, &enc_data).is_err());
}

/// 从主密钥取 addr key 的测试辅助。
fn keys_addr(mk: &MasterKey) -> [u8; 32] {
    mk.addr_key()
}
