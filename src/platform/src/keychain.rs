//! Keychain 口令保管（design.md §3 platform 层 / FR-40）。
//!
//! service 固定为应用标识，account = task_id——一个任务一个条目。
//! 只封装自建 item 的存取删；口令不落配置文件、不进日志（FR-40 / FR-34）。

/// 统一错误：把平台细节收敛成一个可展示的类型，app 层不做平台分支。
#[derive(Debug)]
pub enum KeychainError {
    /// 平台不支持（非 macOS；FR-49 Windows 边界后续接入对应方案）。
    Unsupported,
    /// 条目不存在（读取 / 删除时）。
    NotFound,
    /// 平台层拒绝（权限、参数等），携带原始描述。
    Platform(String),
}

impl std::fmt::Display for KeychainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "当前平台不支持 Keychain"),
            Self::NotFound => write!(f, "Keychain 条目不存在"),
            Self::Platform(e) => write!(f, "Keychain 操作失败：{e}"),
        }
    }
}

impl std::error::Error for KeychainError {}

/// Keychain 条目命名：service 固定，account = task_id。
fn names(task_id: &str) -> (&'static str, &str) {
    ("com.eversync.app.task-password", task_id)
}

/// 保存口令（已存在则覆盖，set 语义为创建或更新）。
pub fn save_password(task_id: &str, password: &str) -> Result<(), KeychainError> {
    let (service, account) = names(task_id);
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::set_generic_password(service, account, password.as_bytes())
            .map_err(|e| KeychainError::Platform(e.to_string()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account, password);
        Err(KeychainError::Unsupported)
    }
}

/// 读取口令；条目不存在返回 [`KeychainError::NotFound`]（调用方据此提示重新输入）。
pub fn load_password(task_id: &str) -> Result<String, KeychainError> {
    let (service, account) = names(task_id);
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::get_generic_password(service, account)
            .map_err(to_error)
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| KeychainError::Platform("口令条目不是合法 UTF-8".into()))
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(KeychainError::Unsupported)
    }
}

/// 删除口令；条目本就不存在时按成功处理（幂等，删除任务时的清理路径）。
pub fn delete_password(task_id: &str) -> Result<(), KeychainError> {
    let (service, account) = names(task_id);
    #[cfg(target_os = "macos")]
    {
        match security_framework::passwords::delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == security_framework_sys::base::errSecItemNotFound => Ok(()),
            Err(e) => Err(KeychainError::Platform(e.to_string())),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(KeychainError::Unsupported)
    }
}

// ---------- S3 凭证（F-09 后端 / F-10 任务向导接入） ----------

/// S3 凭证 service：与口令条目分开，account 仍 = task_id。
const S3_SERVICE: &str = "com.eversync.app.s3-credentials";

fn s3_names(task_id: &str) -> (&'static str, &str) {
    (S3_SERVICE, task_id)
}

/// 保存 S3 凭证（创建或更新）。序列化为 `access_key_id\nsecret_access_key`
/// ——两者字符集都不含换行，无需引入 JSON 依赖；凭证不进配置文件与日志。
pub fn save_s3_credentials(
    task_id: &str,
    access_key_id: &str,
    secret_access_key: &str,
) -> Result<(), KeychainError> {
    if access_key_id.contains('\n') || secret_access_key.contains('\n') {
        return Err(KeychainError::Platform("凭证不能包含换行字符".into()));
    }
    let payload = format!("{access_key_id}\n{secret_access_key}");
    let (service, account) = s3_names(task_id);
    #[cfg(target_os = "macos")]
    {
        security_framework::passwords::set_generic_password(service, account, payload.as_bytes())
            .map_err(|e| KeychainError::Platform(e.to_string()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account, payload);
        Err(KeychainError::Unsupported)
    }
}

/// 读取 S3 凭证；条目不存在 / 格式损坏分别报错（损坏不静默）。
pub fn load_s3_credentials(task_id: &str) -> Result<(String, String), KeychainError> {
    let (service, account) = s3_names(task_id);
    #[cfg(target_os = "macos")]
    {
        let bytes = security_framework::passwords::get_generic_password(service, account)
            .map_err(to_error)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| KeychainError::Platform("S3 凭证条目不是合法 UTF-8".into()))?;
        text.split_once('\n')
            .map(|(ak, sk)| (ak.to_string(), sk.to_string()))
            .ok_or_else(|| KeychainError::Platform("S3 凭证条目格式损坏（缺少分隔）".into()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(KeychainError::Unsupported)
    }
}

/// 删除 S3 凭证；条目不存在按成功处理（幂等）。
pub fn delete_s3_credentials(task_id: &str) -> Result<(), KeychainError> {
    let (service, account) = s3_names(task_id);
    #[cfg(target_os = "macos")]
    {
        match security_framework::passwords::delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == security_framework_sys::base::errSecItemNotFound => Ok(()),
            Err(e) => Err(KeychainError::Platform(e.to_string())),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Err(KeychainError::Unsupported)
    }
}

#[cfg(target_os = "macos")]
fn to_error(e: security_framework::base::Error) -> KeychainError {
    if e.code() == security_framework_sys::base::errSecItemNotFound {
        KeychainError::NotFound
    } else {
        KeychainError::Platform(e.to_string())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    // 每个测试用唯一 account：并行测试共享条目会互相删除，违反测试独立性
    fn unique_test_id() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        format!(
            "eversync-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        )
    }

    #[test]
    fn test_keychain_不存在时读取_报未找到() {
        let id = unique_test_id();
        let err = load_password(&id).unwrap_err();
        assert!(matches!(err, KeychainError::NotFound));
    }

    #[test]
    fn test_keychain_s3凭证_保存读取删除_全链路一致() {
        let id = unique_test_id();
        assert!(matches!(
            load_s3_credentials(&id).unwrap_err(),
            KeychainError::NotFound
        ));
        save_s3_credentials(&id, "AKIA-TEST-1", "secret/1+2=").unwrap();
        assert_eq!(
            load_s3_credentials(&id).unwrap(),
            ("AKIA-TEST-1".to_string(), "secret/1+2=".to_string())
        );
        save_s3_credentials(&id, "AKIA-TEST-2", "secret-2").unwrap();
        assert_eq!(load_s3_credentials(&id).unwrap().0, "AKIA-TEST-2");
        delete_s3_credentials(&id).unwrap();
        assert!(matches!(
            load_s3_credentials(&id).unwrap_err(),
            KeychainError::NotFound
        ));
        // 幂等
        delete_s3_credentials(&id).unwrap();
    }

    #[test]
    fn test_keychain_保存读取更新删除_全链路一致() {
        let id = unique_test_id();
        save_password(&id, "pw-1").unwrap();
        assert_eq!(load_password(&id).unwrap(), "pw-1");

        // set 语义 = 创建或更新
        save_password(&id, "pw-2").unwrap();
        assert_eq!(load_password(&id).unwrap(), "pw-2");

        delete_password(&id).unwrap();
        assert!(matches!(load_password(&id).unwrap_err(), KeychainError::NotFound));
    }

    #[test]
    fn test_keychain_删除不存在的条目_幂等成功() {
        let id = unique_test_id();
        delete_password(&id).unwrap();
        delete_password(&id).unwrap();
    }
}
