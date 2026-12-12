//! 任务存储布局（design.md §5.2，FR-13 任务前缀隔离）。
//!
//! 每个任务在目的地前缀下独占一棵子树：
//! ```text
//! eversync/<task-id>/
//!   config/task.json    任务元信息（明文）
//!   config/keys.bin     凭据包裹（结构明文，值均为密文/参数）
//!   config/head         最新快照对象名——唯一提交点（T-08）
//!   blocks/<n0><n1>/<n2..>   对象名前 2 字符分桶：避免单目录巨量文件
//!   snapshots/<obj_name>     加密快照清单
//!   locks/writer.lock        活跃写者标识 + 心跳（§8.2 单写者检测）
//! ```
//! 本模块只负责 key 的生成与校验；读写全部经 [`Storage`]，不绕过后端语义。

use crate::error::{Error, Result};
use crate::store::{Conflict, Storage};

/// task-id = 16 字节随机 hex（小写），创建任务时生成（design.md §5.2）。
const TASK_ID_LEN: usize = 32;
/// 对象名 = base32 编码的 32 字节摘要（52 字符）；分桶要求至少留出 1 字符作文件名。
const OBJ_NAME_MIN_LEN: usize = 3;

/// 单个任务的存储布局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLayout {
    prefix: String,
}

impl TaskLayout {
    /// task_id 必须是 32 位小写 hex；非法一律拒绝（key 最终要落进存储层路径）。
    pub fn new(task_id: &str) -> Result<Self> {
        if task_id.len() != TASK_ID_LEN
            || !task_id.bytes().all(|b| b.is_ascii_hexdigit())
            || task_id.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Err(Error::Store(format!(
                "task-id 非法：须为 {} 位小写 hex（16 字节随机数），实际 {task_id:?}",
                TASK_ID_LEN
            )));
        }
        Ok(Self {
            prefix: format!("eversync/{task_id}"),
        })
    }

    /// 任务前缀（如 `eversync/3f9c…`），用于目的地隔离与外部展示。
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn task_config_key(&self) -> String {
        format!("{}/config/task.json", self.prefix)
    }

    pub fn task_keys_key(&self) -> String {
        format!("{}/config/keys.bin", self.prefix)
    }

    /// head：最新快照对象名，唯一提交点（T-08），只经 [`commit_head`] 条件写。
    pub fn head_key(&self) -> String {
        format!("{}/config/head", self.prefix)
    }

    /// 活跃写者锁文件（design.md §8.2 单写者检测，FR-20）。
    pub fn writer_lock_key(&self) -> String {
        format!("{}/locks/writer.lock", self.prefix)
    }

    /// 块对象 key：`blocks/<n0><n1>/<n2..>`——对象名前 2 字符分桶。
    pub fn block_key(&self, obj_name: &str) -> Result<String> {
        let name = validate_obj_name(obj_name)?;
        Ok(format!(
            "{}/blocks/{}/{}",
            self.prefix,
            &name[..2],
            &name[2..]
        ))
    }

    /// 快照清单对象 key：`snapshots/<obj_name>`。
    pub fn snapshot_key(&self, obj_name: &str) -> Result<String> {
        let name = validate_obj_name(obj_name)?;
        Ok(format!("{}/snapshots/{name}", self.prefix))
    }

    /// 块前缀（list 全部块对象用，GC 扫描）。
    pub fn block_prefix(&self) -> String {
        format!("{}/blocks/", self.prefix)
    }

    /// 快照前缀（列出全部快照对象用）。
    pub fn snapshot_prefix(&self) -> String {
        format!("{}/snapshots/", self.prefix)
    }

    /// 待删快照标记前缀（两阶段回收：先标记，宽限期后再删，design.md §5.5 / T-06）。
    pub fn gc_snapshot_mark_prefix(&self) -> String {
        format!("{}/gc/snapshots/", self.prefix)
    }

    /// 待删快照标记 key；值为标记时间（Unix 秒）。
    pub fn gc_snapshot_mark_key(&self, obj_name: &str) -> Result<String> {
        let name = validate_obj_name(obj_name)?;
        Ok(format!("{}/gc/snapshots/{name}", self.prefix))
    }

    /// 孤儿块标记前缀（同上，防「删除发生在恢复过程中」）。
    pub fn gc_orphan_mark_prefix(&self) -> String {
        format!("{}/gc/orphans/", self.prefix)
    }

    /// 孤儿块标记 key；值为标记时间（Unix 秒）。
    pub fn gc_orphan_mark_key(&self, obj_name: &str) -> Result<String> {
        let name = validate_obj_name(obj_name)?;
        Ok(format!("{}/gc/orphans/{name}", self.prefix))
    }

    /// GC 上次运行时间 key（节流：每 24h 至多自动跑一次）。
    pub fn gc_last_run_key(&self) -> String {
        format!("{}/gc/last-run", self.prefix)
    }
}

/// head 条件写——唯一提交点（T-08 / FR-26 / FR-20）。
///
/// - 首次提交：`expect = None`（对象必须不存在）；
/// - 后续提交：`expect = Some(当前 head 的 etag)`；
/// - 冲突 = head 已被他人改动 = 疑似多写者，上层必须告警并暂停任务（FR-20 / D-06）。
pub fn commit_head(
    store: &dyn Storage,
    layout: &TaskLayout,
    new_head_obj_name: &str,
    expect: Option<&str>,
) -> std::result::Result<(), Conflict> {
    validate_obj_name(new_head_obj_name)
        .map_err(|_| Conflict { expected: expect.map(str::to_string), actual: None })?;
    store.put_conditional(&layout.head_key(), new_head_obj_name.as_bytes(), expect)
}

/// 对象名校验：非空 base32（A-Z2-7）、无分隔符、长度足以分桶。
fn validate_obj_name(obj_name: &str) -> Result<&str> {
    if obj_name.len() < OBJ_NAME_MIN_LEN
        || !obj_name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(Error::Store(format!(
            "对象名非法：须为 base32（A-Z2-7）且长度 ≥ {OBJ_NAME_MIN_LEN}，实际 {obj_name:?}"
        )));
    }
    Ok(obj_name)
}
