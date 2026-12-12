//! S3 兼容后端集成测试（需真实 S3 / MinIO / OSS / COS / OBS 环境）。
//!
//! 门控：仅当以下环境变量齐备时执行，否则跳过（不算失败）——
//!   EVERSYNC_S3_ENDPOINT / EVERSYNC_S3_BUCKET / EVERSYNC_S3_ACCESS_KEY /
//!   EVERSYNC_S3_SECRET_KEY；区域可选 EVERSYNC_S3_REGION（默认 us-east-1）。
//!
//! 认证信息只经环境变量传入，禁止写进源码与提交（凭证安全红线）。

use std::time::{SystemTime, UNIX_EPOCH};

use eversync_core::store::s3::{S3Config, S3Credentials, S3Store};
use eversync_core::store::Storage;

fn env_config() -> Option<(S3Config, S3Credentials)> {
    let endpoint = std::env::var("EVERSYNC_S3_ENDPOINT").ok()?;
    let bucket = std::env::var("EVERSYNC_S3_BUCKET").ok()?;
    let ak = std::env::var("EVERSYNC_S3_ACCESS_KEY").ok()?;
    let sk = std::env::var("EVERSYNC_S3_SECRET_KEY").ok()?;
    let region = std::env::var("EVERSYNC_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let prefix = format!("eversync-test/{}-{}", std::process::id(), nanos);
    Some((
        S3Config {
            endpoint,
            region,
            bucket,
            prefix,
        },
        S3Credentials::new(ak, sk),
    ))
}

fn skip(reason: &str) {
    eprintln!("SKIP store_s3 集成测试：{reason}（设置 EVERSYNC_S3_* 环境变量后可运行）");
}

#[test]
fn test_store_s3_端到端_读写条件写列举删除与指纹() {
    let Some((config, creds)) = env_config() else {
        skip("缺少 EVERSYNC_S3_ENDPOINT / BUCKET / ACCESS_KEY / SECRET_KEY");
        return;
    };

    let store = S3Store::new(config, creds).expect("S3 连接与能力自检应成功");
    let caps = store.capabilities();
    assert!(caps.multipart, "S3 兼容服务应声明支持 multipart");
    eprintln!("conditional_put = {}", caps.conditional_put);

    // 读写 + 指纹
    store.put("blocks/aa/a.txt", b"hello s3").unwrap();
    assert_eq!(store.get("blocks/aa/a.txt").unwrap(), b"hello s3");
    let meta = store.head("blocks/aa/a.txt").unwrap();
    assert_eq!(meta.size, 8);
    assert!(meta.fingerprint.is_some(), "写入对象应带内容指纹 metadata");
    assert!(store.etag_matches(&meta, b"hello s3"), "指纹应匹配原文");
    assert!(!store.etag_matches(&meta, b"hello s4"), "内容变化指纹应不匹配");

    // probe 不存在 = None
    assert!(store.probe("blocks/bb/missing").unwrap().is_none());

    // 条件写（仅当服务端支持条件头时验证冲突语义）
    if caps.conditional_put {
        store
            .put_conditional("head", b"SNAP-1", None)
            .expect("首次条件创建应成功");
        let conflict = store
            .put_conditional("head", b"SNAP-2", None)
            .expect_err("已存在时条件创建应冲突");
        assert!(conflict.actual.is_some(), "冲突应带实际 etag：{conflict:?}");

        let current = store.head("head").unwrap();
        store
            .put_conditional("head", b"SNAP-2", Some(&current.etag))
            .expect("etag 一致时条件更新应成功");
        let stale = store
            .put_conditional("head", b"SNAP-3", Some("deadbeef"))
            .expect_err("etag 不符应冲突");
        assert_eq!(stale.actual.as_deref(), Some(store.head("head").unwrap().etag.as_str()));
        assert_eq!(store.get("head").unwrap(), b"SNAP-2");
    }

    // 列举只返回任务前缀内相对 key
    store.put("snapshots/s1", b"x").unwrap();
    let mut keys = store.list("").unwrap();
    keys.sort();
    assert!(keys.contains(&"blocks/aa/a.txt".to_string()), "keys={keys:?}");
    assert!(keys.contains(&"snapshots/s1".to_string()), "keys={keys:?}");

    // 删除幂等
    store.delete("blocks/aa/a.txt").unwrap();
    assert!(store.probe("blocks/aa/a.txt").unwrap().is_none());
    store.delete("blocks/aa/a.txt").unwrap();

    // 清理本测试前缀下全部对象
    for key in store.list("").unwrap() {
        store.delete(&key).unwrap();
    }
}
