//! eversync-platform：平台能力封装（design.md §3 platform/ 层）。
//!
//! 已封装：Keychain 口令与 S3 凭证（FR-40）、源目录变化监听（FR-02，notify/FSEvents）；
//! 自启等其余能力后续迭代接入。

pub mod keychain;
pub mod watcher;
