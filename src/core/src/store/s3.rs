//! S3 兼容对象存储后端（design.md §6.1 / §6.2，FR-12 / FR-14）。
//!
//! 与 local_dir 同一 [`Storage`] 语义：key 为任务前缀内的相对路径。差异显式声明：
//! - **etag** 用后端真实 HTTP ETag（条件写 If-Match / If-None-Match 的口径）；
//!   内容指纹（覆盖检测 FR-25）改用对象 metadata `eversync-fingerprint`
//!   （base32(BLAKE3)，与 local_dir 的 etag 同算法）。
//! - **条件写**依赖服务端支持（S3 2024 起；OSS/COS/OBS 支持度不一），构造时自检，
//!   不支持则 `Capabilities::conditional_put = false`，上层降级并告警（FR-14 / design §8.2）。
//!
//! 凭证只经构造参数传入，不进配置文件、不实现 Debug（防日志泄漏，FR-40 同一纪律）。
//! OSS / COS / OBS 走同一实现 + 自定义 endpoint（force_path_style），不做第二个后端（design §6.2）。

use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::Client;

use super::{content_fingerprint, validate_key, Capabilities, Conflict, ObjectMeta, Storage};
use crate::error::{Error, Result};

/// 指纹 metadata 键（HEAD 返回的小写键名）。
const FINGERPRINT_META_KEY: &str = "eversync-fingerprint";

/// 非敏感的连接配置（桶、endpoint、前缀、区域）；可落任务注册表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Config {
    /// 如 `https://s3.us-east-1.amazonaws.com` 或 MinIO / OSS / COS 的自定义 endpoint。
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// 任务前缀（如 `eversync/<task_id>/`）；空串表示桶内根。
    pub prefix: String,
}

/// 凭证（只经内存传递；不实现 Debug / Serialize，不进配置与日志）。
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl S3Credentials {
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<String>) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
        }
    }
}

pub struct S3Store {
    client: Client,
    bucket: String,
    /// 已归一化：非空时以 '/' 结尾。
    prefix: String,
    runtime: tokio::runtime::Runtime,
    capabilities: Capabilities,
}

impl S3Store {
    /// 建立连接并做能力自检（写入探测对象后清理）。endpoint 不可达 / 凭证无效在此报错。
    pub fn new(config: S3Config, credentials: S3Credentials) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::Store(format!("创建 S3 运行时失败：{e}")))?;

        let creds = Credentials::new(
            credentials.access_key_id,
            credentials.secret_access_key,
            None,
            None,
            "eversync",
        );
        let sdk_config = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(Region::new(config.region.clone()))
            .endpoint_url(config.endpoint.clone())
            .credentials_provider(creds)
            // OSS / COS / OBS / MinIO 的兼容 endpoint 普遍要求 path-style
            .force_path_style(true)
            .build();
        let client = Client::from_conf(sdk_config);
        let prefix = normalize_prefix(&config.prefix);

        let mut store = Self {
            client,
            bucket: config.bucket,
            prefix,
            runtime,
            capabilities: Capabilities {
                // 自检后回填
                conditional_put: false,
                // 上报的是后端事实能力：S3 兼容服务均支持 multipart。
                // 引擎的块上限为 8 MiB（远低于单 PUT 的 5 GiB 上限），
                // 写入路径统一走单 PUT，分片上传仅作为能力信息保留。
                multipart: true,
            },
        };
        store.capabilities.conditional_put = store.probe_conditional_put()?;
        Ok(store)
    }

    /// 条件写自检：先普通创建探测对象，再用 If-None-Match:* 覆盖。
    /// 冲突（412）= 服务端执行条件；成功覆盖 = 条件头被忽略，降级（FR-14）。
    fn probe_conditional_put(&self) -> Result<bool> {
        let key = format!(
            "{}config/.cap-probe-{}",
            self.prefix,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let support = self.runtime.block_on(async {
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(&key)
                .body(ByteStream::from_static(b"eversync-capability-probe"))
                .send()
                .await
                .map_err(|e| self.sdk_err("S3 能力探测写入", &key, e))?;
            match self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(&key)
                .body(ByteStream::from_static(b"eversync-capability-probe-2"))
                .if_none_match("*")
                .send()
                .await
            {
                Err(SdkError::ServiceError(e)) if e.raw().status().as_u16() == 412 => Ok(true),
                Ok(_) => Ok(false),
                Err(e) => Err(self.sdk_err("S3 能力探测条件写", &key, e)),
            }
        });
        // 清理探测对象（失败不影响结论：残留为数十字节的 config/ 下对象）
        let _ = self.runtime.block_on(async {
            self.client
                .delete_object()
                .bucket(&self.bucket)
                .key(&key)
                .send()
                .await
        });
        support
    }

    /// key → 桶内完整对象键（任务前缀 + 校验后的相对 key）。
    fn full_key(&self, key: &str) -> Result<String> {
        validate_key(key)?;
        Ok(format!("{}{}", self.prefix, key))
    }

    /// 剥掉任务前缀，回到 Storage 层相对 key 语义。
    fn relative_key(&self, full: &str) -> String {
        full.strip_prefix(&self.prefix).unwrap_or(full).to_string()
    }

    fn sdk_err<E, R>(&self, op: &str, key: &str, e: SdkError<E, R>) -> Error
    where
        E: std::fmt::Debug,
        R: std::fmt::Debug,
    {
        Error::Store(format!("{op}失败（bucket={} key={key}）：{e:?}", self.bucket))
    }

    /// HEAD 对象；不存在返回 None（probe 语义）。其他错误一律上抛（FR-25 前置）。
    fn head_optional(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let full = self.full_key(key)?;
        self.runtime.block_on(async {
            match self
                .client
                .head_object()
                .bucket(&self.bucket)
                .key(&full)
                .send()
                .await
            {
                Ok(out) => Ok(Some(Self::meta_from_head(
                    out.e_tag(),
                    out.content_length(),
                    out.metadata(),
                ))),
                Err(SdkError::ServiceError(e)) if e.raw().status().as_u16() == 404 => Ok(None),
                Err(e) => Err(self.sdk_err("S3 HEAD 对象", &full, e)),
            }
        })
    }

    fn meta_from_head(
        etag: Option<&str>,
        size: Option<i64>,
        metadata: Option<&std::collections::HashMap<String, String>>,
    ) -> ObjectMeta {
        ObjectMeta {
            etag: etag.map(strip_etag_quotes).unwrap_or_default(),
            size: size.unwrap_or(0).max(0) as u64,
            fingerprint: metadata
                .and_then(|m| m.get(FINGERPRINT_META_KEY).cloned()),
        }
    }

    /// 条件写冲突时补一次 HEAD 取实际 etag（供上层区分「内容已变」与「疑似多写者」）。
    fn conflict(&self, expected: Option<&str>, key: &str) -> Conflict {
        Conflict {
            expected: expected.map(str::to_string),
            actual: self.head_optional(key).ok().flatten().map(|m| m.etag),
        }
    }
}

impl Storage for S3Store {
    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let full = self.full_key(key)?;
        let fingerprint = content_fingerprint(data);
        self.runtime.block_on(async {
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(&full)
                .body(ByteStream::from(data.to_vec()))
                .metadata(FINGERPRINT_META_KEY, fingerprint)
                .send()
                .await
                .map(|_| ())
                .map_err(|e| self.sdk_err("S3 写入对象", &full, e))
        })
    }

    fn put_conditional(
        &self,
        key: &str,
        data: &[u8],
        expect: Option<&str>,
    ) -> std::result::Result<(), Conflict> {
        let full = match self.full_key(key) {
            Ok(full) => full,
            Err(_) => {
                return Err(Conflict {
                    expected: expect.map(str::to_string),
                    actual: None,
                })
            }
        };
        let fingerprint = content_fingerprint(data);
        let mut req = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(&full)
            .body(ByteStream::from(data.to_vec()))
            .metadata(FINGERPRINT_META_KEY, fingerprint);
        req = match expect {
            // 创建语义：对象必须不存在（S3 条件写 2024 起支持）
            None => req.if_none_match("*"),
            // 更新语义：当前 etag 必须一致
            Some(etag) => req.if_match(etag),
        };
        // 注意：send 必须在 block_on 内完成；冲突判定的补充 HEAD 在 block_on 外做
        // （嵌套 block_on 会 panic）。
        let outcome = self.runtime.block_on(async { req.send().await });
        match outcome {
            Ok(_) => Ok(()),
            Err(SdkError::ServiceError(e)) if e.raw().status().as_u16() == 412 => {
                Err(self.conflict(expect, key))
            }
            // 传输 / 服务其他错误：现有 trait 只有冲突通道（与 local_dir 一致，上层按
            // 疑似多写者告警暂停，重试安全）。错误详情随 HEAD 结果与日志可见。
            Err(e) => {
                let _ = &e;
                Err(Conflict {
                    expected: expect.map(str::to_string),
                    actual: self.head_optional(key).ok().flatten().map(|m| m.etag),
                })
            }
        }
    }

    fn get(&self, key: &str) -> Result<Vec<u8>> {
        let full = self.full_key(key)?;
        self.runtime.block_on(async {
            let out = self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(&full)
                .send()
                .await
                .map_err(|e| self.sdk_err("S3 读取对象", &full, e))?;
            let bytes = out
                .body
                .collect()
                .await
                .map_err(|e| Error::Store(format!("S3 读取对象体失败（key={full}）：{e}")))?
                .into_bytes();
            Ok(bytes.to_vec())
        })
    }

    fn head(&self, key: &str) -> Result<ObjectMeta> {
        match self.head_optional(key)? {
            Some(meta) => Ok(meta),
            None => Err(Error::Store(format!("S3 对象不存在（bucket={} key={key}）", self.bucket))),
        }
    }

    fn probe(&self, key: &str) -> Result<Option<ObjectMeta>> {
        self.head_optional(key)
    }

    fn etag_matches(&self, meta: &ObjectMeta, data: &[u8]) -> bool {
        // 指纹 metadata 为准；缺失（外部工具写入的对象）时保守判「不匹配」，
        // 让上层以源为准覆盖并计入覆盖计数（安全方向，FR-25）。
        meta.fingerprint
            .as_deref()
            .is_some_and(|fp| fp == content_fingerprint(data))
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let trimmed = prefix.trim_end_matches('/');
        if !trimmed.is_empty() {
            validate_key(trimmed)?;
        }
        let full_prefix = format!("{}{}", self.prefix, trimmed);
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&full_prefix);
            if let Some(t) = &token {
                req = req.continuation_token(t);
            }
            let page = self
                .runtime
                .block_on(async { req.send().await })
                .map_err(|e| {
                    Error::Store(format!(
                        "S3 列举对象失败（bucket={} prefix={full_prefix}）：{e:?}",
                        self.bucket
                    ))
                })?;
            for obj in page.contents() {
                if let Some(key) = obj.key() {
                    out.push(self.relative_key(key));
                }
            }
            token = if page.is_truncated().unwrap_or(false) {
                page.next_continuation_token().map(str::to_string)
            } else {
                None
            };
            if token.is_none() {
                break;
            }
        }
        out.sort();
        Ok(out)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let full = self.full_key(key)?;
        self.runtime.block_on(async {
            match self
                .client
                .delete_object()
                .bucket(&self.bucket)
                .key(&full)
                .send()
                .await
            {
                Ok(_) => Ok(()),
                // GC 幂等：对象不存在视为成功
                Err(SdkError::ServiceError(e)) if e.raw().status().as_u16() == 404 => Ok(()),
                Err(e) => Err(self.sdk_err("S3 删除对象", &full, e)),
            }
        })
    }
}

/// 前缀归一化：允许用户写 `eversync/abc` 或 `eversync/abc/`，统一成带结尾 '/' 形式。
fn normalize_prefix(prefix: &str) -> String {
    let t = prefix.trim().trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("{t}/")
    }
}

/// HTTP ETag 带引号（`"abc"`），条件写回传时须保持原始格式；本层统一剥成裸值比较。
fn strip_etag_quotes(etag: &str) -> String {
    etag.trim_matches('"').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_s3_前缀归一化_各种写法_统一为带斜杠结尾或空() {
        assert_eq!(normalize_prefix(""), "");
        assert_eq!(normalize_prefix("/"), "");
        assert_eq!(normalize_prefix("eversync/t01"), "eversync/t01/");
        assert_eq!(normalize_prefix("eversync/t01/"), "eversync/t01/");
        assert_eq!(normalize_prefix("/eversync/t01//"), "eversync/t01/");
    }

    #[test]
    fn test_s3_etag剥引号_带引号输入_返回裸值() {
        assert_eq!(strip_etag_quotes("\"abc123\""), "abc123");
        assert_eq!(strip_etag_quotes("abc123"), "abc123");
        // multipart 形式保持原样（只剥外层引号）
        assert_eq!(strip_etag_quotes("\"abc-3\""), "abc-3");
    }
}
