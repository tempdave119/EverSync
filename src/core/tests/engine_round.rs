//! 同步轮次集成测试：全量首轮、增量二轮、删除剔除、失败继续、清单自洽（design §7.1/§7.2）。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::block::BlockKeys;
use eversync_core::chunker::FixedChunker;
use eversync_core::crypto::KEY_LEN;
use eversync_core::engine::manifest::open_manifest;
use eversync_core::engine::round::{sync_round, sync_round_cancellable, RoundError};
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
            "eversync-round-test-{}-{}-{}",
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
const K_BLOCK: [u8; KEY_LEN] = [0x33; KEY_LEN];
const K_ADDR: [u8; KEY_LEN] = [0x44; KEY_LEN];

struct Env {
    source: TempRoot,
    dest: TempRoot,
    /// 增量索引等本地状态：不能放源目录里，否则会被扫描进来。
    state: TempRoot,
}

impl Env {
    fn new(tag: &str) -> Self {
        Self {
            source: TempRoot::new(&format!("{tag}-src")),
            dest: TempRoot::new(&format!("{tag}-dst")),
            state: TempRoot::new(&format!("{tag}-state")),
        }
    }

    /// 三文件标准源：a.txt / b.txt / sub/c.txt。
    fn seed(&self) {
        fs::create_dir_all(self.source.0.join("sub")).unwrap();
        fs::write(self.source.0.join("a.txt"), b"alpha").unwrap();
        fs::write(self.source.0.join("b.txt"), b"beta").unwrap();
        fs::write(self.source.0.join("sub/c.txt"), b"gamma").unwrap();
    }

    fn round(&self, keys: Option<&BlockKeys>, index: &Index) -> eversync_core::engine::round::RoundStats {
        let store = LocalDirStore::new(&self.dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        let chunker = FixedChunker::new(1024);
        sync_round(
            &self.source.0,
            &ExcludeRules::default(),
            &store,
            &layout,
            keys,
            &chunker,
            index,
            None,
        )
        .unwrap()
    }

    fn read_manifest(&self, keys: Option<&BlockKeys>, name: &str) -> eversync_core::engine::manifest::Manifest {
        let store = LocalDirStore::new(&self.dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        let data = store.get(&layout.snapshot_key(name).unwrap()).unwrap();
        open_manifest(keys, name, &data).unwrap()
    }

    fn head_name(&self) -> Option<String> {
        let store = LocalDirStore::new(&self.dest.0).unwrap();
        let layout = TaskLayout::new(TASK_ID).unwrap();
        store.probe(&layout.head_key()).unwrap().map(|_| {
            String::from_utf8(store.get(&layout.head_key()).unwrap()).unwrap()
        })
    }
}

#[test]
fn test_round_首轮全量_提交成功_清单可解开且条目齐全() {
    let env = Env::new("first");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    let stats = env.round(Some(&keys), &index);
    assert_eq!(stats.scanned_files, 3);
    assert_eq!(stats.changed_files, 3);
    assert_eq!(stats.failed.len(), 0);
    assert!(stats.snapshot_name.is_some());

    let head = env.head_name().unwrap();
    assert_eq!(head, stats.snapshot_name.unwrap());

    let m = env.read_manifest(Some(&keys), &head);
    assert_eq!(m.parent, None, "首轮无 parent");
    let paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "b.txt", "sub/c.txt"]);
    let a = m.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(a.size, 5);
    assert_eq!(a.chunks.len(), 1);
}

#[test]
fn test_round_加密任务_清单对象不含明文路径() {
    let env = Env::new("sealed-manifest");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    let stats = env.round(Some(&keys), &index);
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let bytes = store.get(&layout.snapshot_key(&stats.snapshot_name.unwrap()).unwrap()).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("a.txt"), "加密清单密文不得出现明文路径");
}

#[test]
fn test_round_二轮无变化_零上传_快照仍推进() {
    let env = Env::new("nochange");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    env.round(Some(&keys), &index);
    let first_head = env.head_name().unwrap();
    let first_manifest = env.read_manifest(Some(&keys), &first_head);

    let second = env.round(Some(&keys), &index);
    assert_eq!(second.changed_files, 0);
    assert_eq!(second.unchanged_files, 3);
    assert_eq!(second.uploaded_blocks, 0, "内容寻址 + unchanged：零实际写入");

    // snapshot_id 含随机数：同内容不同轮也推进 head，产生新快照（版本历史基础）
    let second_head = env.head_name().unwrap();
    assert_ne!(second_head, first_head);
    let second_manifest = env.read_manifest(Some(&keys), &second_head);
    assert_eq!(second_manifest.parent.as_deref(), Some(first_head.as_str()));
    // unchanged 文件条目复用 parent 的块引用
    assert_eq!(second_manifest.files, first_manifest.files);
}

#[test]
fn test_round_修改一个文件_新清单更新该条目_其余复用() {
    let env = Env::new("modify");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    let first = env.round(Some(&keys), &index);
    let first_manifest = env.read_manifest(Some(&keys), &first.snapshot_name.clone().unwrap());

    fs::write(env.source.0.join("b.txt"), b"beta-changed-longer").unwrap();
    let second = env.round(Some(&keys), &index);
    assert_eq!(second.changed_files, 1);
    assert_eq!(second.unchanged_files, 2);

    let second_manifest = env.read_manifest(Some(&keys), &second.snapshot_name.clone().unwrap());
    let old_b = first_manifest.files.iter().find(|f| f.path == "b.txt").unwrap();
    let new_b = second_manifest.files.iter().find(|f| f.path == "b.txt").unwrap();
    assert_ne!(new_b.chunks, old_b.chunks, "变更文件的块引用应更新");
    assert_eq!(new_b.size, 19);

    // 未变文件条目与旧快照一致（跨快照共享块）
    let old_a = first_manifest.files.iter().find(|f| f.path == "a.txt").unwrap();
    let new_a = second_manifest.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(new_a, old_a);
}

#[test]
fn test_round_删除文件_清单剔除_目的地块保留() {
    let env = Env::new("delete");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    let first = env.round(Some(&keys), &index);
    let first_manifest = env.read_manifest(Some(&keys), &first.snapshot_name.clone().unwrap());
    let b_chunks = first_manifest.files.iter().find(|f| f.path == "b.txt").unwrap().chunks.clone();

    fs::remove_file(env.source.0.join("b.txt")).unwrap();
    let second = env.round(Some(&keys), &index);
    assert_eq!(second.removed_files, 1);

    let second_manifest = env.read_manifest(Some(&keys), &second.snapshot_name.clone().unwrap());
    assert!(!second_manifest.files.iter().any(|f| f.path == "b.txt"), "新清单剔除删除文件");

    // FR-24 默认不传播删除：块对象仍在目的地（被首轮快照引用）
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert!(store.probe(&layout.block_key(&b_chunks[0]).unwrap()).unwrap().is_some());

    // 索引同步清理：下轮 diff 不再报 removed
    let third = env.round(Some(&keys), &index);
    assert_eq!(third.removed_files, 0);
    assert_eq!(third.changed_files, 0);
}

#[test]
fn test_round_新文件上传失败_不进清单_失败清单可见_其余照常提交() {
    let env = Env::new("fail-new");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    env.round(Some(&keys), &index);

    // 新文件 + 无读权限 → 上传失败但轮次继续（FR-22）
    fs::write(env.source.0.join("broken.txt"), b"unreachable").unwrap();
    fs::set_permissions(env.source.0.join("broken.txt"), fs::Permissions::from_mode(0o000)).unwrap();

    let stats = env.round(Some(&keys), &index);
    assert_eq!(stats.failed.len(), 1);
    assert_eq!(stats.failed[0].rel_path, "broken.txt");
    assert!(stats.snapshot_name.is_some(), "单文件失败不终止轮次");

    let m = env.read_manifest(Some(&keys), &stats.snapshot_name.clone().unwrap());
    assert!(!m.files.iter().any(|f| f.path == "broken.txt"), "新文件失败不进清单");
    assert_eq!(m.files.len(), 3, "原有三文件照常在清单");

    // 恢复权限，下轮补上
    fs::set_permissions(env.source.0.join("broken.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    let next = env.round(Some(&keys), &index);
    assert_eq!(next.changed_files, 1);
    assert_eq!(next.failed.len(), 0);
    let m2 = env.read_manifest(Some(&keys), &next.snapshot_name.clone().unwrap());
    assert!(m2.files.iter().any(|f| f.path == "broken.txt"));
}

#[test]
fn test_round_旧文件上传失败_清单保留旧条目_快照仍自洽() {
    let env = Env::new("fail-old");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    let first = env.round(Some(&keys), &index);
    let first_manifest = env.read_manifest(Some(&keys), &first.snapshot_name.clone().unwrap());

    // 修改已有文件并撤销读权限 → changed 且上传失败
    fs::write(env.source.0.join("a.txt"), b"alpha-v2").unwrap();
    fs::set_permissions(env.source.0.join("a.txt"), fs::Permissions::from_mode(0o000)).unwrap();

    let stats = env.round(Some(&keys), &index);
    assert_eq!(stats.failed.len(), 1);
    assert_eq!(stats.failed[0].rel_path, "a.txt");

    let m = env.read_manifest(Some(&keys), &stats.snapshot_name.clone().unwrap());
    let kept = m.files.iter().find(|f| f.path == "a.txt").unwrap();
    let prev = first_manifest.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(kept, prev, "失败文件保留 parent 旧条目（旧块完整，快照自洽）");
}

#[test]
fn test_round_未加密任务_端到端_清单可解() {
    let env = Env::new("plain");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    let stats = env.round(None, &index);
    let m = env.read_manifest(None, &stats.snapshot_name.clone().unwrap());
    assert_eq!(m.files.len(), 3);
    let a = m.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(a.size, 5);
}

#[test]
fn test_round_parent清单损坏_本轮报错不静默提交() {
    let env = Env::new("corrupt-parent");
    env.seed();
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);

    env.round(Some(&keys), &index);
    let head = env.head_name().unwrap();

    // 外部破坏 parent 清单对象
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    store.put(&layout.snapshot_key(&head).unwrap(), b"corrupted garbage").unwrap();

    let result = sync_round(
        &env.source.0,
        &ExcludeRules::default(),
        &store,
        &layout,
        Some(&keys),
        &FixedChunker::new(1024),
        &index,
        None,
    );
    match result {
        Err(RoundError::Fatal(e)) => {
            let msg = e.to_string();
            assert!(msg.contains("清单"), "应报 parent 清单相关错误：{msg}");
        }
        other => panic!("parent 损坏应终止本轮，实际：{other:?}"),
    }
}

/// 前 `fail_puts` 次 put 失败，之后正常：模拟临时 IO / 网络抖动（FR-22 重试）。
struct FailFirstStore {
    inner: LocalDirStore,
    remaining: AtomicUsize,
}

impl FailFirstStore {
    fn new(inner: LocalDirStore, fail_puts: usize) -> Self {
        Self {
            inner,
            remaining: AtomicUsize::new(fail_puts),
        }
    }
}

impl Storage for FailFirstStore {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        if self
            .remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(Error::Store("模拟临时失败".into()));
        }
        self.inner.put(key, data)
    }

    fn put_conditional(
        &self,
        key: &str,
        data: &[u8],
        expect: Option<&str>,
    ) -> std::result::Result<(), eversync_core::store::Conflict> {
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
fn test_round_取消标志已置位_本轮不提交快照() {
    let env = Env::new("cancel");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"a").unwrap();

    // 一开始就取消：扫描后第一个文件前退出
    let cancel = AtomicBool::new(true);
    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let err = sync_round_cancellable(
        &env.source.0,
        &ExcludeRules::default(),
        &store,
        &layout,
        Some(&keys),
        &chunker,
        &index,
        None,
        Some(&cancel),
    )
    .unwrap_err();

    assert!(matches!(err, RoundError::Cancelled), "应为取消：{err:?}");
    // head 是唯一提交点（T-08）：取消后本轮不可见，下轮自然续传
    assert!(
        store.probe(&layout.head_key()).unwrap().is_none(),
        "取消后不应提交 head"
    );
}

#[test]
fn test_round_存储临时失败_退避重试后本轮成功() {
    let env = Env::new("retry");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();
    fs::write(env.source.0.join("a.txt"), b"hello").unwrap();

    // 第一次 put 失败（模拟临时 IO 抖动）：应在退避后重试成功
    let store = FailFirstStore::new(LocalDirStore::new(&env.dest.0).unwrap(), 1);
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let stats = sync_round(
        &env.source.0,
        &ExcludeRules::default(),
        &store,
        &layout,
        Some(&keys),
        &chunker,
        &index,
        None,
    )
    .unwrap();

    assert!(stats.failed.is_empty(), "重试后不应有失败：{stats:?}");
    assert!(stats.snapshot_name.is_some(), "应正常提交快照");
}

#[test]
fn test_round_事件回调_序列齐全且含进度与失败原因() {
    let env = Env::new("events");
    let keys = BlockKeys::new(K_BLOCK, K_ADDR);
    let index = Index::open(&env.state.0.join("index.db")).unwrap();

    // 两个文件：a(>1 块，有进度) / b
    fs::write(env.source.0.join("a.txt"), &[0xAB; 2048]).unwrap();
    fs::write(env.source.0.join("b.txt"), b"hello").unwrap();

    use std::sync::{Arc, Mutex};
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let cb = move |e: eversync_core::engine::events::EngineEvent<'_>| {
        let s = match e {
            eversync_core::engine::events::EngineEvent::ScanStart => "ScanStart".into(),
            eversync_core::engine::events::EngineEvent::ScanDone { total_files, total_bytes } => {
                format!("ScanDone:{total_files}:{total_bytes}")
            }
            eversync_core::engine::events::EngineEvent::FileProgress { rel_path, bytes_read } => {
                format!("Progress:{rel_path}:{bytes_read}")
            }
            eversync_core::engine::events::EngineEvent::FileDone { rel_path, .. } => {
                format!("Done:{rel_path}")
            }
            eversync_core::engine::events::EngineEvent::FileFailed { rel_path, reason } => {
                format!("Failed:{rel_path}:{reason}")
            }
            // 同步轮不应出现恢复事件，出现即失败（保类型穷尽）
            eversync_core::engine::events::EngineEvent::RestoreProgress { .. }
            | eversync_core::engine::events::EngineEvent::FileRestored { .. }
            | eversync_core::engine::events::EngineEvent::FileRestoreFailed { .. } => {
                "UnexpectedRestoreEvent".into()
            }
        };
        sink.lock().unwrap().push(s);
    };

    let store = LocalDirStore::new(&env.dest.0).unwrap();
    let layout = TaskLayout::new(TASK_ID).unwrap();
    let chunker = FixedChunker::new(1024);
    let stats = sync_round(
        &env.source.0,
        &ExcludeRules::default(),
        &store,
        &layout,
        Some(&keys),
        &chunker,
        &index,
        Some(&cb),
    )
    .unwrap();

    let log = events.lock().unwrap();
    assert_eq!(log[0], "ScanStart");
    // 扫描事件应同时给出文件数与总字节（速率与剩余量的分母）
    assert!(
        log.contains(&"ScanDone:2:2053".to_string()),
        "扫描事件应带总字节：{log:?}"
    );
    // a.txt 两个块：进度单调递增且最终 2048
    let a_progress: Vec<u64> = log
        .iter()
        .filter_map(|s| s.strip_prefix("Progress:a.txt:").map(String::from))
        .map(|s| s.parse::<u64>().unwrap())
        .collect();
    assert_eq!(a_progress, vec![1024, 2048], "进度应逐块累计：{log:?}");
    assert!(log.contains(&"Done:a.txt".to_string()));
    assert!(log.contains(&"Done:b.txt".to_string()));
    // 不该有 Failed：全部成功
    assert!(!log.iter().any(|s| s.starts_with("Failed:")), "不应有失败事件：{log:?}");
    assert_eq!(stats.changed_files, 2);
}
