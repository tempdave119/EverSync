//! eversync-core：EverSync 核心引擎（平台无关）。
//!
//! 模块划分对应 `_pm/plan/design.md` §3：
//! - `chunker`：分块（MVP 固定块，预留 CDC 升级）
//! - `crypto`：主密钥、HKDF 域分离派生、AEAD 封装
//! - `block`：块二进制格式（EVSB）与对象名（HMAC 内容寻址）
//! - `keys`：keys.bin 凭据包裹（口令 + 密钥文件，口令变更不重加密）
//! - `task`：任务清单（目的地侧自描述元信息）
//! - `task_registry`：本地任务注册表（应用侧任务索引，无凭据）
//! - `import`：目的地任务发现（换机导入：只读 task.json，不解锁）
//! - `store`：存储后端抽象（Storage trait + 本地目录实现）
//! - `index`：SQLite 增量索引（源文件 size/mtime/hash 缓存）
//! - `engine`：同步引擎（扫描、diff、上传管线）

pub mod block;
pub mod chunker;
pub mod crypto;
pub mod engine;
pub mod error;
pub mod import;
pub mod index;
pub mod keys;
pub mod store;
pub mod task;
pub mod task_registry;

pub use error::{Error, Result};
