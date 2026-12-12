//! 任务存储布局集成测试：key 生成、分桶、head 条件写提交点（design.md §5.2 / T-08）。

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::error::Error;
use eversync_core::store::layout::{commit_head, TaskLayout};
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
            "eversync-layout-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> LocalDirStore {
        LocalDirStore::new(&self.0).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const TASK_ID: &str = "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a41";
// 52 字符 base32（base32 编码 32 字节的标准长度），合法对象名形态
const OBJ_A: &str = "AB3DEFHJKLMNPQRSTUVWXYZ23456789AB3DEFHJKLMNPQR";
const OBJ_B: &str = "XY3DEFHJKLMNPQRSTUVWXYZ23456789AB3DEFHJKLMNPQR";

#[test]
fn test_layout_合法32位小写hex_构造成功且前缀正确() {
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert_eq!(layout.prefix(), format!("eversync/{TASK_ID}"));
}

#[test]
fn test_layout_task_id非法_长度非hex大写_一律拒绝() {
    for bad in [
        "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a4",      // 31 位
        "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7a411",    // 33 位
        "3F9C8A2E1B7D4C6F0A5E9D3C8B2F7A41",     // 大写
        "3f9c8a2e1b7d4c6f0a5e9d3c8b2f7ag1",     // 非 hex（g）
        "",                                      // 空
        "../../escape0123456789abcdef01234",     // 路径注入
    ] {
        let err = TaskLayout::new(bad).unwrap_err();
        assert!(matches!(err, Error::Store(_)), "task-id {bad:?} 应被拒绝，实际：{err:?}");
    }
}

#[test]
fn test_layout_config与locks的key_与设计布局逐项一致() {
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert_eq!(layout.task_config_key(), format!("eversync/{TASK_ID}/config/task.json"));
    assert_eq!(layout.task_keys_key(), format!("eversync/{TASK_ID}/config/keys.bin"));
    assert_eq!(layout.head_key(), format!("eversync/{TASK_ID}/config/head"));
    assert_eq!(layout.writer_lock_key(), format!("eversync/{TASK_ID}/locks/writer.lock"));
}

#[test]
fn test_layout_block_key_对象名前两字符分桶() {
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert_eq!(
        layout.block_key(OBJ_A).unwrap(),
        format!("eversync/{TASK_ID}/blocks/AB/3DEFHJKLMNPQRSTUVWXYZ23456789AB3DEFHJKLMNPQR")
    );
    // 不同对象名落入不同分桶
    assert_ne!(
        layout.block_key(OBJ_A).unwrap(),
        layout.block_key(OBJ_B).unwrap()
    );
}

#[test]
fn test_layout_block_key_对象名非法_拒绝() {
    let layout = TaskLayout::new(TASK_ID).unwrap();
    for bad in ["AB", "A", "", "含小写abc", "含/斜杠/AB", "含-连字符-AB"] {
        let err = layout.block_key(bad).unwrap_err();
        assert!(matches!(err, Error::Store(_)), "对象名 {bad:?} 应被拒绝，实际：{err:?}");
    }
}

#[test]
fn test_layout_snapshot_key_与前缀_正确() {
    let layout = TaskLayout::new(TASK_ID).unwrap();
    assert_eq!(
        layout.snapshot_key(OBJ_A).unwrap(),
        format!("eversync/{TASK_ID}/snapshots/{OBJ_A}")
    );
    assert_eq!(layout.snapshot_prefix(), format!("eversync/{TASK_ID}/snapshots/"));
    assert_eq!(layout.block_prefix(), format!("eversync/{TASK_ID}/blocks/"));
}

#[test]
fn test_layout_head条件写提交_首轮创建_次轮条件更新() {
    let root = TempRoot::new("head-commit");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    // 首轮：expect=None，head 必须不存在，创建即提交（FR-26 崩溃前 head 未动=本轮不可见）
    commit_head(&store, &layout, OBJ_A, None).unwrap();
    assert_eq!(store.get(&layout.head_key()).unwrap(), OBJ_A.as_bytes());

    // 次轮：读旧 etag，条件更新成功（T-08 提交点）
    let old_etag = store.head(&layout.head_key()).unwrap().etag;
    commit_head(&store, &layout, OBJ_B, Some(&old_etag)).unwrap();
    assert_eq!(store.get(&layout.head_key()).unwrap(), OBJ_B.as_bytes());
}

#[test]
fn test_layout_head条件写_期望过期_冲突且head不变() {
    let root = TempRoot::new("head-conflict");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    commit_head(&store, &layout, OBJ_A, None).unwrap();
    let stale_etag = store.head(&layout.head_key()).unwrap().etag;
    // 另一写者推进了 head（模拟多写者 / 二次提交）
    let cur_etag = store.head(&layout.head_key()).unwrap().etag;
    commit_head(&store, &layout, OBJ_B, Some(&cur_etag)).unwrap();

    // 持过期 etag 再提交 = 冲突：head 已被改动，疑似多写者（FR-20），内容不得落盘
    let err = commit_head(&store, &layout, OBJ_A, Some(&stale_etag)).unwrap_err();
    assert_eq!(err.expected.as_deref(), Some(stale_etag.as_str()));
    assert!(err.actual.is_some());
    assert_eq!(store.get(&layout.head_key()).unwrap(), OBJ_B.as_bytes(), "冲突时 head 保持不变");
}

#[test]
fn test_layout_端到端_任务子树写入后list互不越界() {
    let root = TempRoot::new("e2e");
    let store = root.store();
    let layout = TaskLayout::new(TASK_ID).unwrap();

    // 完整写一遍任务子树：config、keys、块（分桶）、快照、锁
    store.put(&layout.task_config_key(), b"{\"format_version\":1}").unwrap();
    store.put(&layout.task_keys_key(), b"{\"wraps\":[]}").unwrap();
    let block_key = layout.block_key(OBJ_A).unwrap();
    store.put(&block_key, b"block-bytes").unwrap();
    store.put(&layout.snapshot_key(OBJ_A).unwrap(), b"manifest-bytes").unwrap();
    store.put(&layout.writer_lock_key(), b"writer-info").unwrap();
    commit_head(&store, &layout, OBJ_A, None).unwrap();

    // 块前缀只列出块对象；快照前缀只列出快照——两棵子树互不越界（FR-13）
    let blocks = store.list(&layout.block_prefix()).unwrap();
    assert_eq!(blocks, vec![block_key.clone()]);
    let snapshots = store.list(&layout.snapshot_prefix()).unwrap();
    assert_eq!(snapshots, vec![layout.snapshot_key(OBJ_A).unwrap()]);

    // 全前缀下 config(3：task.json / keys.bin / head) + blocks(1) + snapshots(1) + locks(1) = 6
    let all = store.list(&format!("{}/", layout.prefix())).unwrap();
    assert_eq!(all.len(), 6);
    assert!(all.contains(&layout.head_key()));
    assert!(all.contains(&block_key));
}
