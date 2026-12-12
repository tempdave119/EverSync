//! 应用文件日志与诊断导出（FR-34）。
//!
//! 设计约束：
//! - **日志中不出现口令与密钥材料**：调用点从不传凭据；写前再过一道 [`sanitize`]
//!   （键值对与已知 token 前缀掩码），双保险。
//! - 零新依赖：追加写 + 1 MiB 滚动（保留 3 份）+ 手写 UTC 时间戳，够用即可。
//! - 导出诊断包只含「日志 + 任务注册表副本 + 环境摘要」；keys.bin 与 Keychain 内容
//!   绝不进入导出包（那是凭据材料，不是诊断材料）。
//!
//! 日志失败不影响主链路：所有 IO 错误静默吞掉（日志是旁路，不能因为它让同步失败）。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const LOG_FILE: &str = "eversync.log";
const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;
const DEFAULT_KEEP: usize = 3;
const MASK: &str = "****（已隐藏）";

#[derive(Clone)]
pub struct Logger {
    dir: PathBuf,
    max_bytes: u64,
    keep: usize,
}

impl Logger {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_bytes: DEFAULT_MAX_BYTES,
            keep: DEFAULT_KEEP,
        }
    }

    /// 测试用：构造小上限 logger 验证滚动。
    #[cfg(test)]
    fn with_limits(dir: impl Into<PathBuf>, max_bytes: u64, keep: usize) -> Self {
        Self {
            dir: dir.into(),
            max_bytes,
            keep,
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join(LOG_FILE)
    }

    pub fn info(&self, msg: &str) {
        self.write("INFO", msg);
    }

    pub fn warn(&self, msg: &str) {
        self.write("WARN", msg);
    }

    pub fn error(&self, msg: &str) {
        self.write("ERROR", msg);
    }

    fn write(&self, level: &str, msg: &str) {
        let line = format!("{} [{level}] {}\n", utc_timestamp(), sanitize(msg));
        let _ = fs::create_dir_all(&self.dir);
        self.rotate_if_needed();
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// 超过上限即滚动：eversync.log → .1 → .2 → .3（最旧丢弃）。
    fn rotate_if_needed(&self) {
        let path = self.log_path();
        let too_big = fs::metadata(&path).map(|m| m.len() >= self.max_bytes).unwrap_or(false);
        if !too_big {
            return;
        }
        // 最旧一份先删（rename 到已存在文件在部分平台失败）
        let _ = fs::remove_file(self.backup_path(self.keep));
        for i in (1..self.keep).rev() {
            let _ = fs::rename(self.backup_path(i), self.backup_path(i + 1));
        }
        let _ = fs::rename(&path, self.backup_path(1));
    }

    fn backup_path(&self, i: usize) -> PathBuf {
        self.dir.join(format!("{LOG_FILE}.{i}"))
    }

    /// 导出诊断包到 `target_root/eversync-diagnostics-<UTC>`：
    /// system.txt + 全部日志（脱敏后）+ 任务注册表副本（脱敏后）。
    pub fn export_diagnostics(
        &self,
        target_root: &Path,
        registry: Option<&Path>,
        app_version: &str,
    ) -> std::io::Result<PathBuf> {
        let stamp = utc_timestamp().replace(['-', ':', 'T', 'Z'], "");
        let out_dir = target_root.join(format!("eversync-diagnostics-{stamp}"));
        fs::create_dir_all(&out_dir)?;

        let system = format!(
            "EverSync 诊断导出\n导出时间(UTC): {}\n应用版本: {app_version}\n系统: {} {}\n数据目录: {}\n",
            utc_timestamp(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.dir.display()
        );
        fs::write(out_dir.join("system.txt"), system)?;

        let mut log_files = vec![self.log_path()];
        for i in 1..=self.keep {
            log_files.push(self.backup_path(i));
        }
        for path in log_files {
            if let Ok(raw) = fs::read(&path) {
                let text = String::from_utf8_lossy(&raw);
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                fs::write(out_dir.join(name), sanitize(&text))?;
            }
        }

        if let Some(reg) = registry {
            if let Ok(raw) = fs::read_to_string(reg) {
                fs::write(out_dir.join("tasks.json"), sanitize(&raw))?;
            }
        }

        Ok(out_dir)
    }
}

/// 脱敏：键值对（password/secret/token/口令…）与已知 token 前缀的值一律掩码。
pub fn sanitize(text: &str) -> String {
    text.lines().map(sanitize_line).collect::<Vec<_>>().join("\n")
}

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "口令",
    "secret_access_key",
    "secret_key",
    "secret",
    "access_key",
    "appkey",
    "app_key",
    "token",
    "credential",
];

const TOKEN_PREFIXES: &[&str] = &["sk-", "ghp_", "xoxb-", "xoxp-", "AKIA", "Bearer "];

fn sanitize_line(line: &str) -> String {
    // 记录键名匹配位置（用小写副本定位，索引与原串字节一致：只做 ASCII 小写化）
    let lower = line.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();

    for key in SENSITIVE_KEYS {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(key) {
            let key_end = from + rel + key.len();
            // 键后 3 字节内必须出现 = / : / ：，否则视为普通词（如 "password 字段"）
            let tail = &line[key_end..];
            if let Some((sep_rel, sep_char)) = tail
                .char_indices()
                .take(4)
                .find(|(_, c)| matches!(c, '=' | ':' | '：'))
            {
                let mut value_start = key_end + sep_rel + sep_char.len_utf8();
                // 分隔符后的空格不属于值（`token: xyz` 也要掩码）
                while value_start < line.len() && line[value_start..].starts_with(' ') {
                    value_start += 1;
                }
                let value_end = line[value_start..]
                    .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
                    .map(|p| value_start + p)
                    .unwrap_or(line.len());
                if value_end > value_start {
                    ranges.push((value_start, value_end));
                }
            }
            from = key_end;
        }
    }

    for prefix in TOKEN_PREFIXES {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(&prefix.to_ascii_lowercase()) {
            let value_start = from + rel + prefix.len();
            let value_end = line[value_start..]
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '.' | '='))
                })
                .map(|p| value_start + p)
                .unwrap_or(line.len());
            if value_end.saturating_sub(value_start) >= 8 {
                ranges.push((value_start, value_end));
            }
            from = value_start.max(from + rel + 1);
        }
    }

    // PEM 私钥头：头之后到行尾都是密钥材料，整段掩码
    if let Some(rel) = lower.find("private key") {
        let after = rel + "private key".len();
        let start = line[after..]
            .find(|c: char| c != '-' && c != ' ')
            .map(|p| after + p)
            .unwrap_or(line.len());
        if start < line.len() {
            ranges.push((start, line.len()));
        }
    }

    if ranges.is_empty() {
        return line.to_string();
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    let mut out = line.to_string();
    for (s, e) in merged.iter().rev() {
        out.replace_range(*s..*e, MASK);
    }
    out
}

/// 手写 UTC 时间戳（RFC3339 近似），避免为一行时间引 chrono。
fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Howard Hinnant civil_from_days：Unix 天数 → (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "eversync-log-test-{tag}-{}-{nanos}",
                std::process::id()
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

    #[test]
    fn test_sanitize_键值对与token前缀_掩码且保留其余文本() {
        let line = "创建任务 name=我的备份 password=hunter2 bucket=my-bucket secret_key=abcd1234 token: xyz789";
        let out = sanitize(line);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains("abcd1234"), "{out}");
        assert!(!out.contains("xyz789"), "{out}");
        assert!(out.contains("我的备份"), "非敏感值应保留：{out}");
        assert!(out.contains("my-bucket"), "非敏感值应保留：{out}");
        assert!(out.contains("password="), "键名保留便于排查：{out}");

        let token = "Authorization: Bearer abcdefgh12345678";
        let out = sanitize(token);
        assert!(!out.contains("abcdefgh12345678"), "{out}");
        assert!(out.contains("Bearer "), "{out}");

        let pem = "-----BEGIN RSA PRIVATE KEY----- MIIEowIBAAKCAQEA";
        assert!(!sanitize(pem).contains("MIIEowIBAAKCAQEA"));
    }

    #[test]
    fn test_sanitize_普通文本_原样返回() {
        let text = "扫描完成：变更 3 个文件，上传 12 块\n失败 0 个";
        assert_eq!(sanitize(text), text);
    }

    #[test]
    fn test_sanitize_全角冒号分隔_同样掩码() {
        let out = sanitize("口令：中文口令值");
        assert!(!out.contains("中文口令值"), "{out}");
    }

    #[test]
    fn test_logger_超过上限_滚动生成备份且内容不丢() {
        let root = TempRoot::new("rotate");
        let logger = Logger::with_limits(&root.0, 64, 3);
        for i in 0..40 {
            logger.info(&format!("第 {i} 条日志，填充内容以便触发滚动"));
        }
        assert!(root.0.join(LOG_FILE).exists());
        assert!(root.0.join("eversync.log.1").exists(), "应生成滚动备份");
        // 最新日志保留在活动文件
        let latest = fs::read_to_string(root.0.join(LOG_FILE)).unwrap();
        assert!(latest.contains("第 39 条"), "{latest}");
    }

    #[test]
    fn test_export_诊断包_日志与注册表脱敏且不含敏感原文() {
        let root = TempRoot::new("export");
        let logs = root.0.join("logs");
        let logger = Logger::new(&logs);
        logger.info("创建任务 token=SECRET-TOKEN-VALUE-1234");
        logger.error("同步失败：password=hunter2");

        let registry = root.0.join("tasks.json");
        fs::write(&registry, r#"{"tasks":[{"name":"备份","token":"SHOULD-NOT-LEAK"}]}"#).unwrap();

        let out_root = root.0.join("out");
        fs::create_dir_all(&out_root).unwrap();
        let out = logger
            .export_diagnostics(&out_root, Some(&registry), "0.1.0")
            .unwrap();

        assert!(out.join("system.txt").exists());
        let log_text = fs::read_to_string(out.join(LOG_FILE)).unwrap();
        assert!(!log_text.contains("SECRET-TOKEN-VALUE-1234"), "{log_text}");
        assert!(!log_text.contains("hunter2"), "{log_text}");
        assert!(log_text.contains("同步失败"), "{log_text}");

        let reg_text = fs::read_to_string(out.join("tasks.json")).unwrap();
        assert!(!reg_text.contains("SHOULD-NOT-LEAK"), "{reg_text}");
        assert!(reg_text.contains("备份"), "{reg_text}");

        // 导出包不含 keys.bin 等凭据材料
        let names: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.contains("keys.bin")), "{names:?}");
    }

    #[test]
    fn test_utc时间戳_格式符合预期() {
        let ts = utc_timestamp();
        // 2026-10-25T02:30:00Z 形状：20 字符、T 与 Z 位置固定
        assert_eq!(ts.len(), 20, "{ts}");
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[10..11], "T");
        assert!(ts.ends_with('Z'));
    }
}
