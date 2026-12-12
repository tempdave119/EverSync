//! chunker 模块测试：固定块边界与流式读取。
#![allow(non_snake_case)]

use std::io::Cursor;

use eversync_core::chunker::{Chunker, FixedChunker, DEFAULT_CHUNK_SIZE};

#[test]
fn test_fixed_chunker_超过块大小数据_按块边界切分() {
    let chunker = FixedChunker::new(1024);
    let data = vec![0xABu8; 1024 + 1024 + 300];
    let mut reader = Cursor::new(&data);
    let mut buf = Vec::new();

    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 1024);
    assert_eq!(buf.len(), 1024);
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 1024);
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 300);
    assert_eq!(buf.len(), 300);
    // 数据结束
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 0);
}

#[test]
fn test_fixed_chunker_空数据_立即结束() {
    let chunker = FixedChunker::default();
    let mut reader = Cursor::new(Vec::<u8>::new());
    let mut buf = Vec::new();
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 0);
}

#[test]
fn test_fixed_chunker_数据恰为块大小整数倍_无多余空块() {
    let chunker = FixedChunker::new(64);
    let data = vec![1u8; 128];
    let mut reader = Cursor::new(&data);
    let mut buf = Vec::new();
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 64);
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 64);
    assert_eq!(chunker.read_chunk(&mut reader, &mut buf).unwrap(), 0);
}

#[test]
fn test_fixed_chunker_默认构造_块大小为默认值() {
    let chunker = FixedChunker::default();
    assert_eq!(chunker.chunk_size(), DEFAULT_CHUNK_SIZE);
}
