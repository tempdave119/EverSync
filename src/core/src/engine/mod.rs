//! 同步引擎（design.md §7）：扫描、diff、上传管线、快照提交、GC、恢复。

pub mod diff;
pub mod events;
pub mod gc;
pub mod manifest;
pub mod restore;
pub mod round;
pub mod scanner;
pub mod upload;
