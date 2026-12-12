//! 本地任务注册表（design.md §3「本地状态」：`Application Support/EverSync/`）。
//!
//! 记录任务身份与参数（源目录、目的地、排除规则、加密开关），
//! 供任务列表展示与同步触发；凭据不进注册表（FR-40）——
//! 加密任务的凭据包裹在目的地 keys.bin，「记住口令」进 Keychain。
//!
//! 键不加密、位置由调用方传入（app 层给 app_data_dir），core 不绑定平台路径。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const REGISTRY_FORMAT_VERSION: u32 = 2;

/// 目的地（FR-12）：本地目录或 S3 兼容对象存储（OSS / COS / OBS 走同一 S3 变体）。
/// S3 凭证不进注册表（Keychain 持有），此处只有非敏感连接参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    Local {
        path: String,
    },
    S3 {
        endpoint: String,
        region: String,
        bucket: String,
        prefix: String,
    },
}

/// 快照保留策略（FR-27 / O-01 定值）：默认保留 30 个；按天数可选；Unlimited 不清理。
/// 当前 head 指向的快照永不淘汰（GC 保护）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetentionPolicy {
    Count { keep: usize },
    Days { days: u32 },
    Unlimited,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self::Count { keep: 30 }
    }
}

/// 注册表内单个任务条目（无任何凭据字段，FR-40）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskEntry {
    pub task_id: String,
    pub name: String,
    pub source_path: String,
    pub destination: Destination,
    /// glob 排除规则（FR-09），与 scanner::ExcludeRules 同源。
    pub excludes: Vec<String>,
    pub encryption: bool,
    /// 是否把口令存进了 Keychain（UI 提示用；口令本体不在此）。
    pub password_in_keychain: bool,
    /// 后台自动同步（FR-02）：源目录变化去抖后自动触发；旧注册表缺字段按关闭处理。
    #[serde(default)]
    pub auto_sync: bool,
    /// 暂停（FR-23）：暂停期间不做自动写入（自动同步停止），重启后保持；旧注册表按未暂停。
    #[serde(default)]
    pub paused: bool,
    /// 快照保留策略（FR-27）；旧注册表按默认（保留 30 个）。
    #[serde(default)]
    pub retention: RetentionPolicy,
    /// Unix 时间戳（秒）。
    pub created_at: u64,
}

#[derive(Serialize, Deserialize)]
struct RegistryFile {
    format_version: u32,
    tasks: Vec<TaskEntry>,
}

/// 注册表文件路径的读写封装；调用方持有路径（app 层负责平台目录）。
pub struct TaskRegistry {
    path: PathBuf,
}

impl TaskRegistry {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 读取全部任务；文件不存在视为空注册表（首次启动）。
    ///
    /// v1（`destination_path` 字符串）在内存中迁移为 v2（`destination` 枚举，Local 变体），
    /// 下次 persist 即落为新格式——旧注册表不至于因升级而作废。
    pub fn load(&self) -> Result<Vec<TaskEntry>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let data = fs::read(&self.path)?;
        let mut value: serde_json::Value = serde_json::from_slice(&data).map_err(|e| {
            Error::Store(format!(
                "任务注册表损坏（{}）：{e}",
                self.path.display()
            ))
        })?;
        let version = value
            .get("format_version")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if version == 1 {
            if let Some(tasks) = value.get_mut("tasks").and_then(|t| t.as_array_mut()) {
                for task in tasks {
                    let old_path = task.get("destination_path").cloned();
                    if let (Some(path), Some(obj)) = (old_path, task.as_object_mut()) {
                        obj.insert(
                            "destination".into(),
                            serde_json::json!({ "kind": "local", "path": path }),
                        );
                        obj.remove("destination_path");
                    }
                }
            }
            value["format_version"] = serde_json::json!(REGISTRY_FORMAT_VERSION);
        } else if version != REGISTRY_FORMAT_VERSION as u64 {
            return Err(Error::Store(format!(
                "任务注册表版本不支持：{version}（当前支持 {REGISTRY_FORMAT_VERSION}）"
            )));
        }
        let file: RegistryFile = serde_json::from_value(value).map_err(|e| {
            Error::Store(format!(
                "任务注册表损坏（{}）：{e}",
                self.path.display()
            ))
        })?;
        Ok(file.tasks)
    }

    /// 追加任务；task_id 重复即拒绝（幂等防线，注册表是任务唯一索引）。
    pub fn add(&self, entry: TaskEntry) -> Result<()> {
        let mut tasks = self.load()?;
        if tasks.iter().any(|t| t.task_id == entry.task_id) {
            return Err(Error::Store(format!(
                "任务已存在：{}（{}）",
                entry.name, entry.task_id
            )));
        }
        tasks.push(entry);
        self.persist(&tasks)
    }

    /// 删除任务并落盘，返回被删除的条目（不存在报错，调用方据此提示）。
    pub fn remove(&self, task_id: &str) -> Result<TaskEntry> {
        let mut tasks = self.load()?;
        let pos = tasks
            .iter()
            .position(|t| t.task_id == task_id)
            .ok_or_else(|| Error::Store(format!("任务不存在：{task_id}")))?;
        let removed = tasks.remove(pos);
        self.persist(&tasks)?;
        Ok(removed)
    }

    /// 修改单个任务的配置字段并落盘，返回更新后的条目。
    /// 任务不存在报错（不静默丢弃变更）。
    pub fn update<F>(&self, task_id: &str, apply: F) -> Result<TaskEntry>
    where
        F: FnOnce(&mut TaskEntry),
    {
        let mut tasks = self.load()?;
        {
            let entry = tasks
                .iter_mut()
                .find(|t| t.task_id == task_id)
                .ok_or_else(|| Error::Store(format!("任务不存在：{task_id}")))?;
            apply(entry);
        }
        self.persist(&tasks)?;
        Ok(tasks
            .into_iter()
            .find(|t| t.task_id == task_id)
            .expect("已确认存在"))
    }

    fn persist(&self, tasks: &[TaskEntry]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = RegistryFile {
            format_version: REGISTRY_FORMAT_VERSION,
            tasks: tasks.to_vec(),
        };
        // 先写临时文件再原子改名，避免写中途崩溃留下半截注册表
        let tmp = self.tmp_path();
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn tmp_path(&self) -> PathBuf {
        self.path.with_extension(format!(
            "json.tmp.{}",
            std::process::id()
        ))
    }
}

/// 校验源目录可用（存在且是目录；创建向导第一步的数据面检查）。
pub fn validate_source_dir(path: &str) -> Result<()> {
    let p = Path::new(path);
    if !p.is_dir() {
        return Err(Error::Store(format!("源目录不存在或不是目录：{path}")));
    }
    Ok(())
}
