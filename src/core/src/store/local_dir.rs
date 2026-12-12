//! 本地目录存储后端（design.md §6.1，FR-11 / FR-15）。
//!
//! key 直接映射 root 下的相对路径；写入 = 临时文件 + fsync + rename，
//! 读者只会看到完整对象；云盘占位文件（dataless）给出可读错误（R-01 / FR-15）。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{content_fingerprint, validate_key, Capabilities, Conflict, ObjectMeta, Storage};
use crate::error::{Error, Result};

/// 临时文件前缀：写入过程中同目录可见，list 与崩溃清理都按此识别。
const TEMP_PREFIX: &str = ".eversync-tmp-";

/// EIO 的原始错误码（macOS / Linux 一致）；iCloud「优化储存」的占位文件
/// 读取时常见此错误（R-01），映射为可读的 dataless 错误而非裸 IO 错误。
const OS_EIO: i32 = 5;

pub struct LocalDirStore {
    root: PathBuf,
}

impl LocalDirStore {
    /// root 不存在则创建（目的地目录由任务创建时就绪，FR-11）。
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// key → root 下的绝对路径；非法 key 一律拒绝（防路径穿越，目的地数据不可被 key 逃逸写出）。
    fn path_for(&self, key: &str) -> Result<PathBuf> {
        validate_key(key)?;
        Ok(self.root.join(key))
    }

    /// 临时文件 + fsync + rename 原子写入（FR-15）：崩溃只会留下待清理的临时文件，
    /// 目标路径要么是旧内容要么是完整新内容，绝不出现半成品（FR-26）。
    fn write_atomic(&self, path: &Path, data: &[u8]) -> Result<()> {
        let parent = path.parent().ok_or_else(|| {
            Error::Store(format!("对象路径缺少父目录：{}", path.display()))
        })?;
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(
            "{}{}-{}",
            TEMP_PREFIX,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));

        let write_res = (|| -> Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(data)?;
            // fsync 文件本体：rename 前数据已落盘
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, path)?;
            // fsync 父目录：让 rename 这个目录项变更也落盘（崩溃后不回退到旧名）
            let dir = fs::File::open(parent)?;
            dir.sync_all()?;
            Ok(())
        })();

        // 写入失败时清理由本次调用造成的临时文件；成功时临时名已被 rename 消费
        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }

    /// 对象不存在时的统一处理：先查 iCloud 占位命名，占位文件在则报 dataless。
    fn not_found(&self, key: &str, path: &Path) -> Error {
        let placeholder = path.with_file_name(format!(
            ".{}.icloud",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
        ));
        if placeholder.exists() {
            return Error::Dataless(format!(
                "key {key} 在目的地只有云盘占位文件 {}，需先由云客户端下载完整文件（可让用户关闭 iCloud「优化储存」或排除该目录）",
                placeholder.display()
            ));
        }
        Error::Store(format!("对象不存在：{key}"))
    }

    /// 读取对象内容（get / head 共用），统一映射 NotFound 与 dataless。
    fn read_object(&self, key: &str) -> Result<Vec<u8>> {
        let path = self.path_for(key)?;
        match fs::read(&path) {
            Ok(data) => Ok(data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(self.not_found(key, &path)),
            Err(e) if e.raw_os_error() == Some(OS_EIO) => Err(Error::Dataless(format!(
                "读取 key {key} 触发 EIO，常见于云盘占位文件未下载完整：{}",
                path.display()
            ))),
            Err(e) => Err(e.into()),
        }
    }
}

/// key 校验：拒绝空 key、绝对路径、路径穿越与空路径段（FR-15 安全边界）。

impl Storage for LocalDirStore {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // local_dir 以 head 比对实现条件写。检查与写入之间存在窗口、非内核级原子，
            // 但 v1 单机单写者（D-06）下该窗口实际不可达；S3 后端（v1）用原生 If-Match。
            conditional_put: true,
            multipart: false,
        }
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let path = self.path_for(key)?;
        self.write_atomic(&path, data)
    }

    fn put_conditional(&self, key: &str, data: &[u8], expect: Option<&str>) -> std::result::Result<(), Conflict> {
        let actual = self.head(key).ok().map(|m| m.etag);
        match (expect, actual) {
            (Some(expected), Some(ref actual)) if expected == actual => {
                self.put(key, data).map_err(|_| Conflict {
                    expected: Some(expected.to_string()),
                    actual: Some(actual.clone()),
                })
            }
            (Some(expected), actual) => Err(Conflict {
                expected: Some(expected.to_string()),
                actual,
            }),
            (None, Some(actual)) => Err(Conflict {
                expected: None,
                actual: Some(actual),
            }),
            (None, None) => self.put(key, data).map_err(|_| Conflict {
                expected: None,
                actual: None,
            }),
        }
    }

    fn get(&self, key: &str) -> Result<Vec<u8>> {
        self.read_object(key)
    }

    fn head(&self, key: &str) -> Result<ObjectMeta> {
        match self.probe(key)? {
            Some(meta) => Ok(meta),
            None => {
                let path = self.path_for(key)?;
                Err(self.not_found(key, &path))
            }
        }
    }

    fn probe(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let path = self.path_for(key)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let data = self.read_object(key)?;
        Ok(Some(ObjectMeta {
            etag: content_fingerprint(&data),
            size: data.len() as u64,
            fingerprint: None,
        }))
    }

    fn etag_matches(&self, meta: &ObjectMeta, data: &[u8]) -> bool {
        meta.etag == content_fingerprint(data)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        // 前缀允许为空（列全量）；末尾 '/' 只是前缀书写习惯，校验时剥掉
        let trimmed = prefix.trim_end_matches('/');
        if !trimmed.is_empty() {
            validate_key(trimmed)?;
        }
        let start = if trimmed.is_empty() {
            self.root.clone()
        } else {
            self.root.join(trimmed)
        };
        if !start.exists() {
            return Ok(Vec::new()); // 空前缀无对象不是错误（首个同步轮次）
        }

        let mut keys = Vec::new();
        collect_keys(&self.root, &start, &mut keys)?;
        keys.sort();
        Ok(keys)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.path_for(key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // 不存在视为成功：GC 幂等（T-06），崩溃重放删除不报错
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// 递归收集 start 子树内全部对象 key（相对 root，`/` 分隔）。
/// 跳过临时文件（写入中或崩溃残留）与 iCloud 占位文件——两者都不是可用对象。
fn collect_keys(root: &Path, dir: &Path, keys: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();

        if path.is_dir() {
            collect_keys(root, &path, keys)?;
            continue;
        }
        if name.starts_with(TEMP_PREFIX) {
            continue; // 写入中或崩溃残留的临时文件不是对象
        }
        if name.starts_with('.') && name.ends_with(".icloud") {
            continue; // 云盘占位文件：内容未在本地，不能当对象返回
        }

        let rel = path
            .strip_prefix(root)
            .map_err(|_| Error::Store(format!("路径 {} 越出存储根 {}", path.display(), root.display())))?;
        keys.push(rel.to_string_lossy().replace('\\', "/"));
    }
    Ok(())
}
