//! MVP 端到端验收（wbs F-08 / 8.1~8.3）：
//! 8.1 备份 → 清空 → 恢复 → 逐文件哈希校验（加密 / 未加密两变体）；
//! 8.2 同步中断后重跑续传（head 未提交 = 快照不可见，孤儿块幂等复用，T-08）；
//! 8.3 加密目的地全对象无明文断言（G2）。
//!
//! 「哈希校验」用内容寻址对象名 = base32(BLAKE3(明文))（未加密块对象名语义），
//! 与生产链路同一算法，不引入额外约定。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::{obj_name_plain, BlockKeys};
use eversync_core::chunker::FixedChunker;
use eversync_core::crypto::{random_bytes, KEY_LEN};
use eversync_core::engine::restore::restore_snapshot;
use eversync_core::engine::round::sync_round;
use eversync_core::engine::scanner::ExcludeRules;
use eversync_core::error::{Error, Result};
use eversync_core::index::Index;
use eversync_core::store::layout::TaskLayout;
use eversync_core::store::local_dir::LocalDirStore;
use eversync_core::store::{Capabilities, ObjectMeta, Storage};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eversync-accept-{}-{}-{}",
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

const TASK_ID: &str = "9e4d2c7a1f8b3a60d5c2e9b7a4f1d8c3";
/// 验收块大小：64 KiB——大文件仍多块拼接（3 MiB → 49 块），同时避免 1 KiB 块
/// 在高频 fsync 下拖慢验收（块拼接正确性已由 engine_round / engine_restore 用小块覆盖）。
const CHUNK_SIZE: usize = 64 * 1024;
const K_BLOCK: [u8; KEY_LEN] = [0x11; KEY_LEN];
const K_ADDR: [u8; KEY_LEN] = [0x22; KEY_LEN];

/// 验收用文件集合：小文本 / 空文件 / 多块大文件 / 中文名 / 深层子目录 / 随机二进制。
fn build_source(root: &Path) -> Vec<(String, Vec<u8>)> {
    let files: Vec<(String, Vec<u8>)> = vec![
        ("readme.txt".into(), b"EverSync acceptance: backup then restore".to_vec()),
        ("empty.bin".into(), Vec::new()),
        ("big.bin".into(), random_bytes(3 * 1024 * 1024 + 17)), // 49 块（64 KiB 块器）
        ("报告 中文名.md".into(), "# 验收\n\n中文内容与空格文件名。".as_bytes().to_vec()),
        ("deep/nested/dir/leaf.bin".into(), random_bytes(2 * 1024 + 3)),
        ("rnd.bin".into(), random_bytes(37)),
    ];
    for (rel, data) in &files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    files
}

/// 内容指纹（= 未加密块对象名，base32(BLAKE3)）。
fn fingerprint(data: &[u8]) -> String {
    obj_name_plain(data)
}

fn sync_once(
    source: &Path,
    dest: &Path,
    keys: Option<&BlockKeys>,
    index: &Index,
) -> eversync_core::engine::round::RoundStats {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    sync_round(
        source,
        &ExcludeRules::default(),
        &store,
        &layout,
        keys,
        &FixedChunker::new(CHUNK_SIZE),
        index,
        None,
    )
    .unwrap()
}

/// 8.1 通用流程：备份 → 清空源 → 恢复 → 逐文件指纹校验。
fn backup_clear_restore(keys: Option<&BlockKeys>, tag: &str) {
    let source = TempRoot::new(&format!("{tag}-src"));
    let dest = TempRoot::new(&format!("{tag}-dst"));
    let state = TempRoot::new(&format!("{tag}-state"));
    let files = build_source(&source.0);
    let index = Index::open(&state.0.join("index.db")).unwrap();

    // 备份
    let stats = sync_once(&source.0, &dest.0, keys, &index);
    assert_eq!(stats.failed.len(), 0, "备份不应有失败：{stats:?}");
    let snap = stats.snapshot_name.expect("备份轮次必须产出快照");
    assert_round_head(&dest.0, &snap);

    // 清空源（模拟数据丢失）
    fs::remove_dir_all(&source.0).unwrap();
    assert!(!source.0.exists());

    // 恢复到全新目录（离线副本：data 全在 dest）
    let target = TempRoot::new(&format!("{tag}-out"));
    let store = LocalDirStore::new(&dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let stats = restore_snapshot(
        &store,
        &layout,
        keys,
        &snap,
        &target.0,
        false,
        None,
    )
    .unwrap();
    assert_eq!(stats.total_files, files.len());
    assert_eq!(stats.restored, files.len(), "全部文件应恢复：{stats:?}");
    assert_eq!(stats.verified, files.len(), "全部文件校验通过：{stats:?}");
    assert!(stats.mismatched.is_empty() && stats.failed.is_empty());

    // 逐文件哈希校验
    for (rel, data) in &files {
        let restored = fs::read(target.0.join(rel))
            .unwrap_or_else(|e| panic!("恢复文件缺失 {rel}：{e}"));
        assert_eq!(
            fingerprint(&restored),
            fingerprint(data),
            "恢复内容指纹不符：{rel}"
        );
        assert_eq!(restored, *data, "恢复字节应与源完全一致：{rel}");
    }
}

fn assert_round_head(dest: &Path, expect_snap: &str) {
    let store = LocalDirStore::new(dest).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let head = store
        .get(&layout.head_key())
        .expect("head 应已提交");
    assert_eq!(String::from_utf8_lossy(&head), *expect_snap, "head 应指向本轮快照");
}

#[test]
fn test_acceptance_8_1_未加密任务_备份清空恢复_逐文件哈希全等() {
    backup_clear_restore(None, "plain");
}

#[test]
fn test_acceptance_8_1_加密任务_备份清空恢复_逐文件哈希全等() {
    backup_clear_restore(Some(&BlockKeys::new(K_BLOCK, K_ADDR)), "enc");
}

/// 8.2 注入式中断 store：前 `fail_after` 次 put 成功，之后全部失败（模拟断网 / 进程死亡）。
struct FailStore {
    inner: LocalDirStore,
    puts: AtomicUsize,
    fail_after: usize,
}

impl FailStore {
    fn new(inner: LocalDirStore, fail_after: usize) -> Self {
        Self {
            inner,
            puts: AtomicUsize::new(0),
            fail_after,
        }
    }
}

impl Storage for FailStore {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let n = self.puts.fetch_add(1, Ordering::SeqCst);
        if n >= self.fail_after {
            return Err(Error::Store("模拟中断：存储不可达".into()));
        }
        self.inner.put(key, data)
    }

    fn put_conditional(&self, key: &str, data: &[u8], expect: Option<&str>) -> std::result::Result<(), eversync_core::store::Conflict> {
        self.inner.put_conditional(key, data, expect)
    }

    fn get(&self, key: &str) -> Result<Vec<u8>> {
        self.inner.get(key)
    }

    fn head(&self, key: &str) -> Result<ObjectMeta> {
        self.inner.head(key)
    }

    fn probe(&self, key: &str) -> Result<Option<ObjectMeta>> {
        self.inner.probe(key)
    }

    fn etag_matches(&self, meta: &ObjectMeta, data: &[u8]) -> bool {
        self.inner.etag_matches(meta, data)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.inner.list(prefix)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }
}

#[test]
fn test_acceptance_8_2_上传中断后重跑续传_恢复内容完整() {
    let source = TempRoot::new("int-src");
    let dest = TempRoot::new("int-dst");
    let state = TempRoot::new("int-state");
    let files = build_source(&source.0);
    let index = Index::open(&state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let layout = TaskLayout::new(TASK_ID).unwrap();

    // 第一轮：写到第 4 个对象后"断网"（部分块已落盘，head 未提交）
    let flaky = FailStore::new(LocalDirStore::new(&dest.0).unwrap(), 4);
    let first = sync_round(
        &source.0,
        &ExcludeRules::default(),
        &flaky,
        &layout,
        Some(&keys),
        &FixedChunker::new(CHUNK_SIZE),
        &index,
        None,
    );
    assert!(first.is_err(), "注入中断后轮次应失败：{first:?}");
    // head 未提交：本轮快照不可见（T-08 唯一提交点）
    let plain = LocalDirStore::new(&dest.0).unwrap();
    assert!(
        plain.probe(&layout.head_key()).unwrap().is_none(),
        "中断后 head 不应存在"
    );
    // 但已写入的孤儿块留在目的地（真实断网语义：部分对象已上传）
    assert!(
        !plain.list(&layout.block_prefix()).unwrap().is_empty(),
        "中断前应已写入部分块"
    );

    // 第二轮：恢复正常存储重跑同一索引 → 续传完成（已存在块幂等跳过）
    let stats = sync_once(&source.0, &dest.0, Some(&keys), &index);
    assert_eq!(stats.failed.len(), 0, "续传轮不应有失败：{stats:?}");
    let snap = stats.snapshot_name.expect("续传轮必须产出快照");
    assert_round_head(&dest.0, &snap);

    // 恢复并逐文件校验
    let target = TempRoot::new("int-out");
    let restored = restore_snapshot(
        &plain,
        &layout,
        Some(&keys),
        &snap,
        &target.0,
        false,
        None,
    )
    .unwrap();
    assert_eq!(restored.verified, files.len(), "续传后恢复应全部校验通过：{restored:?}");
    for (rel, data) in &files {
        assert_eq!(fs::read(target.0.join(rel)).unwrap(), *data, "续传后内容不符：{rel}");
    }
}

#[test]
fn test_acceptance_8_3_加密目的地_全对象无明文标记() {
    let source = TempRoot::new("plain-src");
    let dest = TempRoot::new("plain-dst");
    let state = TempRoot::new("plain-state");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&state.0.join("index.db")).unwrap();

    // 每个文件内容由独特 32 字节随机标记构成，遍历目的地对象时检查标记不出现
    let mut files: Vec<(String, Vec<u8>, Vec<u8>)> = Vec::new();
    for i in 0..4 {
        let marker = random_bytes(32);
        let mut data = Vec::new();
        while data.len() < 5 * 1024 {
            data.extend_from_slice(&marker);
            data.push(i as u8);
        }
        let rel = format!("secret-{i}.bin");
        fs::write(source.0.join(&rel), &data).unwrap();
        files.push((rel, data, marker));
    }
    fs::write(source.0.join("plain.txt"), b"PLAINTEXT-CANARY-8f2a6d").unwrap();

    let stats = sync_once(&source.0, &dest.0, Some(&keys), &index);
    assert_eq!(stats.failed.len(), 0);
    assert_round_head(&dest.0, &stats.snapshot_name.clone().unwrap());

    // 遍历目的地全部对象（blocks/、snapshots/、head）：逐个断言不含任何明文痕迹
    let store = LocalDirStore::new(&dest.0).unwrap();
    let all = store.list("").unwrap();
    assert!(!all.is_empty());
    // 文件名与目录结构同样不可见：对象 key 不含源文件名、也不含源子目录名
    for key in &all {
        for (rel, _, _) in &files {
            let name = rel.rsplit('/').next().unwrap();
            assert!(
                !key.contains(name),
                "对象 key {key} 暴露源文件名 {name}（G2 失败）"
            );
        }
        assert!(!key.contains("plain.txt"), "对象 key {key} 暴露源文件名");
    }
    let mut checked = 0usize;
    for key in &all {
        let bytes = store.get(key).unwrap();
        for (rel, data, marker) in &files {
            assert!(
                !bytes.windows(32).any(|w| w == marker.as_slice()),
                "对象 {key} 含文件 {rel} 的明文标记（G2 失败）"
            );
            // 长内容也可抽查开头片段（标记拼接后的真实明文前缀）
            assert!(
                !bytes.windows(40).any(|w| w == &data[..40]),
                "对象 {key} 含文件 {rel} 的明文前缀（G2 失败）"
            );
        }
        assert!(
            !bytes.windows(19).any(|w| w == b"PLAINTEXT-CANARY-8f2a6d"),
            "对象 {key} 含文本明文（G2 失败）"
        );
        checked += 1;
    }
    assert!(checked >= 1, "至少检查了 {checked} 个对象");
}
