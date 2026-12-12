//! 任务清单（design.md §5.2 `config/task.json`）。
//!
//! 目的地侧自描述的最小元信息：拿到任意目的地前缀即可识别任务身份，
//! 不含源路径与凭据（源路径在应用本地注册表，凭据在 keys.bin / Keychain，FR-40）。
//! 读写经 [`Storage`]，与块、快照同一后端语义。

use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::store::layout::TaskLayout;
use crate::store::Storage;

pub const TASK_FORMAT_VERSION: u32 = 1;

/// 生成新任务 id：16 字节 CSPRNG 的小写 hex（design.md §5.2）。
pub fn generate_task_id() -> String {
    let mut buf = [0u8; 16];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// `config/task.json` 的结构化表示（design.md §5.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskManifest {
    pub format_version: u32,
    pub task_id: String,
    /// Unix 时间戳（秒）。
    pub created_at: u64,
    pub app_version: String,
}

impl TaskManifest {
    pub fn new(task_id: &str, app_version: &str) -> Result<Self> {
        // task_id 合法性复用布局校验：非法 id 不允许流入任何 key。
        TaskLayout::new(task_id)?;
        Ok(Self {
            format_version: TASK_FORMAT_VERSION,
            task_id: task_id.to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| Error::Store(format!("系统时间早于 Unix 纪元：{e}")))?
                .as_secs(),
            app_version: app_version.to_string(),
        })
    }

    /// 写入目的地 `config/task.json`（覆盖写：清单由创建方独占生成）。
    pub fn save(&self, store: &dyn Storage, layout: &TaskLayout) -> Result<()> {
        let json = serde_json::to_vec_pretty(self)?;
        store.put(&layout.task_config_key(), &json)
    }

    /// 从目的地读取；版本不支持即报错（不静默兼容）。
    pub fn load(store: &dyn Storage, layout: &TaskLayout) -> Result<Self> {
        let data = store.get(&layout.task_config_key())?;
        let manifest: Self = serde_json::from_slice(&data)?;
        if manifest.format_version != TASK_FORMAT_VERSION {
            return Err(Error::Store(format!(
                "task.json 版本不支持：{}（当前支持 {}）",
                manifest.format_version, TASK_FORMAT_VERSION
            )));
        }
        // 读回同样过布局校验：防止目的地被篡改成非法 id。
        TaskLayout::new(&manifest.task_id)?;
        Ok(manifest)
    }
}
