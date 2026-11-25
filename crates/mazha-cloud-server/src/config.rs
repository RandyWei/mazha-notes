//! 服务端环境变量配置（CLOUD-SPEC §7：连接串等配置走环境变量）。
//!
//! hosted 只写入实例发现的展示字段，不改变任何功能或数据格式（D128）。
//! 分享密码 cookie 的 MAC 密钥不在设置文件里，缺省由进程内随机数提供。

use std::fmt;
use std::sync::OnceLock;

/// 进程内缺省 cookie MAC 密钥；同一进程的多次 `Config::from_pairs` 共享它。
///
/// 不用 `std::env::var` 惰性初始化的原因：单测并行构造配置时不应互相污染进程环境。
/// 重启后随机值变化使旧 cookie 失效，是 D134 明确接受的安全取舍。
static DEFAULT_SHARE_SECRET: OnceLock<String> = OnceLock::new();

/// 服务端运行时配置；由 `MAZHA_CLOUD_*` 环境变量构造。
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// 存储后端：`postgres` 为生产默认，`memory` 仅供本机/dev 自测。
    pub store_backend: String,
    /// PostgreSQL 连接串。
    pub database_url: String,
    /// tiny_http 监听地址。
    pub bind: String,
    /// 是否开放注册（默认关闭，首个管理员引导除外）。
    pub registration_enabled: bool,
    /// 是否为官方托管实例（仅展示）。
    pub hosted: bool,
    /// 附件等本地数据目录。
    pub data_dir: String,
    /// 单次上传字节上限。
    pub max_upload_bytes: u64,
    /// 分享密码 cookie 的 MAC 密钥；永远不写日志或设置文件。
    pub share_secret: String,
}

// 手写 Debug：密钥不能因为一次普通的 `{config:?}` 日志就泄露到运维日志里。
// 值一律以占位符代替，数据库连接串同样可能被顺带记录，因此一并隐去。
impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("store_backend", &self.store_backend)
            .field("database_url", &"<redacted>")
            .field("bind", &self.bind)
            .field("registration_enabled", &self.registration_enabled)
            .field("hosted", &self.hosted)
            .field("data_dir", &self.data_dir)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("share_secret", &"<redacted>")
            .finish()
    }
}

impl Config {
    /// 环境变量名前缀，便于运维脚本引用。
    pub const ENV_PREFIX: &'static str = "MAZHA_CLOUD_";

    /// 从进程环境变量读取配置；缺省值适合本地自部署冷启动。
    pub fn from_env() -> Self {
        Self::from_pairs(std::env::vars())
    }

    /// 从键值对解析配置，便于单测不污染进程环境。
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut store_backend = String::from("postgres");
        let mut database_url = String::from("postgres://localhost/mazha");
        let mut bind = String::from("127.0.0.1:8788");
        let mut registration_enabled = false;
        let mut hosted = false;
        let mut data_dir = String::from("data");
        let mut max_upload_bytes = 32_u64 * 1024 * 1024;
        let mut share_secret: Option<String> = None;
        for (key, value) in pairs {
            let value = value.as_ref();
            match key.as_ref() {
                "MAZHA_CLOUD_STORE" => store_backend = value.trim().to_ascii_lowercase(),
                "MAZHA_CLOUD_DATABASE_URL" => database_url = value.to_owned(),
                "MAZHA_CLOUD_BIND" => bind = value.to_owned(),
                "MAZHA_CLOUD_REGISTRATION_ENABLED" => {
                    registration_enabled = parse_bool(value).unwrap_or(false);
                }
                "MAZHA_CLOUD_HOSTED" => hosted = parse_bool(value).unwrap_or(false),
                "MAZHA_CLOUD_DATA_DIR" => data_dir = value.to_owned(),
                "MAZHA_CLOUD_MAX_UPLOAD_BYTES" => {
                    if let Ok(parsed) = value.parse::<u64>() {
                        max_upload_bytes = parsed;
                    }
                }
                // 空白值等同未配置：弱密钥比重启失效更危险，绝不悄悄采用。
                "MAZHA_CLOUD_SHARE_SECRET" => {
                    let secret = value.trim();
                    if !secret.is_empty() {
                        share_secret = Some(secret.to_owned());
                    }
                }
                _ => {}
            }
        }
        Self {
            store_backend,
            database_url,
            bind,
            registration_enabled,
            hosted,
            data_dir,
            max_upload_bytes,
            share_secret: share_secret.unwrap_or_else(|| {
                DEFAULT_SHARE_SECRET
                    .get_or_init(crate::auth::new_share_secret)
                    .clone()
            }),
        }
    }
}

/// 解析布尔环境变量，只接受常见的 1/true/yes/on 写法。
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    /// 缺省配置应为本地自部署且关闭公开注册。
    #[test]
    fn config_defaults_are_local_self_hosted() {
        let config = Config::from_pairs(std::iter::empty::<(&str, &str)>());
        assert_eq!(config.store_backend, "postgres");
        assert_eq!(config.database_url, "postgres://localhost/mazha");
        assert_eq!(config.bind, "127.0.0.1:8788");
        assert!(!config.registration_enabled);
        assert!(!config.hosted);
        assert_eq!(config.data_dir, "data");
        // 缺省密钥进程内稳定，保证同进程多份 Config 共用同一份 cookie MAC 密钥。
        let again = Config::from_pairs(std::iter::empty::<(&str, &str)>());
        assert_eq!(config.share_secret, again.share_secret);
        assert_eq!(config.share_secret.len(), 64);
        assert!(
            config
                .share_secret
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        // Debug 输出绝不能带出密钥或数据库连接串。
        let debug = format!("{config:?}");
        assert!(!debug.contains(&config.share_secret));
        assert!(!debug.contains(&config.database_url));
    }

    /// 环境变量应覆盖缺省值，布尔值识别大小写与 1/0。
    #[test]
    fn config_reads_environment_overrides() {
        let config = Config::from_pairs([
            ("MAZHA_CLOUD_STORE", " MEMORY "),
            ("MAZHA_CLOUD_DATABASE_URL", "postgres://db/cloud"),
            ("MAZHA_CLOUD_BIND", "0.0.0.0:9000"),
            ("MAZHA_CLOUD_REGISTRATION_ENABLED", "TRUE"),
            ("MAZHA_CLOUD_HOSTED", "1"),
            ("MAZHA_CLOUD_DATA_DIR", "/var/lib/mazha"),
            ("MAZHA_CLOUD_MAX_UPLOAD_BYTES", "1024"),
            ("MAZHA_CLOUD_SHARE_SECRET", " env-share-secret "),
        ]);
        assert_eq!(config.store_backend, "memory");
        assert_eq!(config.database_url, "postgres://db/cloud");
        assert_eq!(config.bind, "0.0.0.0:9000");
        assert!(config.registration_enabled);
        assert!(config.hosted);
        assert_eq!(config.data_dir, "/var/lib/mazha");
        assert_eq!(config.max_upload_bytes, 1024);
        assert_eq!(config.share_secret, "env-share-secret");
    }
}
