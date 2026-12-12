//! 上传管线集成测试：分块封块、内容寻址幂等跳过、FR-25 篡改覆盖（design §7.1）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::{block_flags, open_block, FLAG_UNENCRYPTED};
use eversync_core::chunker::FixedChunker;
use eversync_core::crypto::KEY_LEN;
use eversync_core::engine::upload::Uploader;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::Storage;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-upload-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const TASK_ID: &str = "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a41";
const K_BLOCK: [u8; KEY_LEN] = [0x11; KEY_LEN];
const K_ADDR: [u8; KEY_LEN] = [0x22; KEY_LEN];

struct Fixture {
    source: TempRoot,
    dest: TempRoot,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self {
            source: TempRoot::new(&format!("{tag}-src")),
            dest: TempRoot::new(&format!("{tag}-dst")),
        }
    }
}

#[test]
fn test_upload_加密小文件单块_块可解出原内容() {
    let f = Fixture::new("single");
    fs::write(f.source.0.join("a.txt"), b"hello eversync").unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let keys = eversync_core::block::BlockKeys::new(K_BLOCK, K_ADDR);
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, Some(&keys), &chunker, None);

    let out = up.upload_file(&f.source.0, "a.txt").unwrap();
    assert_eq!(out.rel_path, "a.txt");
    assert_eq!(out.plain_size, 14);
    assert_eq!(out.chunk_names.len(), 1);
    assert_eq!(out.uploaded_blocks, 1);
    assert_eq!(out.overwritten_blocks, 0);

    // 从目的地取回并解开，内容一致（加密路径 roundtrip）
    let block = store.get(&layout.block_key(&out.chunk_names[0]).unwrap()).unwrap();
    let plain = open_block(&keys, &out.chunk_names[0], &block).unwrap();
    assert_eq!(plain, b"hello eversync");
}

#[test]
fn test_upload_多块文件_对象名按序且逐块可解() {
    let f = Fixture::new("multi");
    let data: Vec<u8> = (0..20u8).collect();
    fs::write(f.source.0.join("big.bin"), &data).unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let keys = eversync_core::block::BlockKeys::new(K_BLOCK, K_ADDR);
    let chunker = FixedChunker::new(8);
    let up = Uploader::new(&store, &layout, Some(&keys), &chunker, None);

    let out = up.upload_file(&f.source.0, "big.bin").unwrap();
    assert_eq!(out.chunk_names.len(), 3, "20 字节按 8 字节分块 = 3 块");
    assert_eq!(out.uploaded_blocks, 3);

    let mut joined = Vec::new();
    for (i, name) in out.chunk_names.iter().enumerate() {
        let block = store.get(&layout.block_key(name).unwrap()).unwrap();
        joined.extend_from_slice(&open_block(&keys, name, &block).unwrap());
        let _ = i;
    }
    assert_eq!(joined, data, "逐块解出拼接后与原文件一致");
}

#[test]
fn test_upload_重复上传_幂等零写入() {
    let f = Fixture::new("idempotent");
    fs::write(f.source.0.join("a.txt"), b"same content").unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let keys = eversync_core::block::BlockKeys::new(K_BLOCK, K_ADDR);
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, Some(&keys), &chunker, None);

    let first = up.upload_file(&f.source.0, "a.txt").unwrap();
    assert_eq!(first.uploaded_blocks, 1);

    // 内容寻址：同名 = 同内容，第二轮全部跳过（FR-18 断点续传的实现基础）
    let second = up.upload_file(&f.source.0, "a.txt").unwrap();
    assert_eq!(second.uploaded_blocks, 0);
    assert_eq!(second.overwritten_blocks, 0);
    assert_eq!(second.chunk_names, first.chunk_names);
}

#[test]
fn test_upload_目的地对象被篡改_覆盖以源为准() {
    let f = Fixture::new("tamper");
    fs::write(f.source.0.join("a.txt"), b"original").unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let keys = eversync_core::block::BlockKeys::new(K_BLOCK, K_ADDR);
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, Some(&keys), &chunker, None);

    let first = up.upload_file(&f.source.0, "a.txt").unwrap();
    let key = layout.block_key(&first.chunk_names[0]).unwrap();

    // 外部把目的地对象改成垃圾内容（对象名不变）
    store.put(&key, b"garbage from outside").unwrap();

    let second = up.upload_file(&f.source.0, "a.txt").unwrap();
    assert_eq!(second.overwritten_blocks, 1, "FR-25：内容不符以源为准覆盖");
    assert_eq!(second.uploaded_blocks, 1);
    let block = store.get(&key).unwrap();
    assert_eq!(open_block(&keys, &first.chunk_names[0], &block).unwrap(), b"original");
}

#[test]
fn test_upload_未加密任务_块为明文格式() {
    let f = Fixture::new("plain");
    fs::write(f.source.0.join("a.txt"), b"plain bytes").unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, None, &chunker, None);

    let out = up.upload_file(&f.source.0, "a.txt").unwrap();
    let block = store.get(&layout.block_key(&out.chunk_names[0]).unwrap()).unwrap();
    assert_ne!(
        block_flags(&block).unwrap() & FLAG_UNENCRYPTED,
        0,
        "未加密任务块应带 FLAG_UNENCRYPTED"
    );
}

#[test]
fn test_upload_空文件_零块零字节() {
    let f = Fixture::new("empty-file");
    fs::write(f.source.0.join("empty.txt"), b"").unwrap();

    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, None, &chunker, None);

    let out = up.upload_file(&f.source.0, "empty.txt").unwrap();
    assert!(out.chunk_names.is_empty(), "空文件零块，清单条目靠 size=0 表达");
    assert_eq!(out.plain_size, 0);
    assert_eq!(out.uploaded_blocks, 0);
}

#[test]
fn test_upload_源文件缺失_报错不静默() {
    let f = Fixture::new("missing-src");
    let store = LocalDirStore::new(&f.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let up = Uploader::new(&store, &layout, None, &chunker, None);

    let err = up.upload_file(&f.source.0, "nope.txt").unwrap_err();
    assert!(matches!(err, eversync_core::Error::Store(_)));
}
