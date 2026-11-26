//! 服务端环境变量配置（CLOUD-SPEC §7：连接串等配置走环境变量）。
//!
//! hosted 只写入实例发现的展示字段，不改变任何功能或数据格式（D128）。
//! 分享密码 cookie 的 MAC 密钥不在设置文件里，缺省由进程内随机数提供。
//! C5 起配额上限、保留天数与写请求限流也在此统一读取（D135）。

use mazha_cloud_history::TokenBucket;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};

/// 进程内缺省 cookie MAC 密钥；同一进程的多次 `Config::from_pairs` 共享它。
///
/// 不用 `std::env::var` 惰性初始化的原因：单测并行构造配置时不应互相污染进程环境。
/// 重启后随机值变化使旧 cookie 失效，是 D134 明确接受的安全取舍。
static DEFAULT_SHARE_SECRET: OnceLock<String> = OnceLock::new();

/// 写请求的进程内令牌桶：按用户（否则 IP）分桶，超限返回 429 + `Retry-After`。
///
/// 只在单进程内生效：多实例部署应由反代做统一限流，本实现不假装跨进程共享状态。
/// 桶只在首次访问时创建且允许随时间增长；长期不清理换来的好处是不会被偶发
/// 低频用户因「桶被回收」绕过限流，代价是键数量随独立访客缓慢增长。
#[derive(Clone, Default)]
pub struct RateLimiter {
    /// 分桶键 → 令牌桶；Mutex 只保护 HashMap，桶本身的操作是纯同步计算。
    buckets: Arc<Mutex<HashMap<String, TokenBucket>>>,
}

impl RateLimiter {
    /// 尝试消耗一个令牌；`true` 表示放行，`false` 表示应返回 429。
    ///
    /// `capacity` 是突发容量，`per_min` 是每分钟补充速率；首次访问按这两个参数建桶。
    /// 锁中毒时按「拒绝」处理：限流属于安全边界，不能因为一次异常就静默放行。
    pub fn check(&self, key: &str, now_ms: i64, capacity: u64, per_min: u64) -> bool {
        let Ok(mut buckets) = self.buckets.lock() else {
            return false;
        };
        let bucket = buckets
            .entry(key.to_owned())
            .or_insert_with(|| TokenBucket::new(capacity, per_min));
        bucket.try_take_at(now_ms)
    }
}

/// 服务端运行时配置；由 `MAZHA_CLOUD_*` 环境变量构造。
#[derive(Clone)]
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
    /// 每个知识库最多保留的未删除文档数（超出返回 413）。
    pub max_docs_per_space: u64,
    /// 每篇文档最多保留的分享链接数（超出返回 413）。
    pub max_shares_per_doc: u64,
    /// 每篇文档最多保留的历史快照数（超出返回 413 并清理旧条目）。
    pub max_revisions_per_doc: u64,
    /// 回收站条目保留天数，到期由列举时惰性清扫。
    pub trash_retention_days: i64,
    /// 历史快照保留天数，超期的快照回滚请求返回 410。
    pub revision_retention_days: i64,
    /// 写请求每分钟允许的平均次数；0 表示关闭限流。
    pub rate_limit_per_min: u64,
    /// 写请求令牌桶的突发容量（一次最多连续通过的请求数）。
    pub rate_limit_burst: u64,
    /// 进程内写请求限流器；Clone 时各份配置共享同一把桶锁。
    pub rate_limiter: std::sync::Arc<RateLimiter>,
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
            .field("max_docs_per_space", &self.max_docs_per_space)
            .field("max_shares_per_doc", &self.max_shares_per_doc)
            .field("max_revisions_per_doc", &self.max_revisions_per_doc)
            .field("trash_retention_days", &self.trash_retention_days)
            .field("revision_retention_days", &self.revision_retention_days)
            .field("rate_limit_per_min", &self.rate_limit_per_min)
            .field("rate_limit_burst", &self.rate_limit_burst)
            .finish_non_exhaustive()
    }
}

// 手写相等：限流器是运行时状态，不应让两份「配置相同」的实例因为请求历史而比较不等。
impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        self.store_backend == other.store_backend
            && self.database_url == other.database_url
            && self.bind == other.bind
            && self.registration_enabled == other.registration_enabled
            && self.hosted == other.hosted
            && self.data_dir == other.data_dir
            && self.max_upload_bytes == other.max_upload_bytes
            && self.share_secret == other.share_secret
            && self.max_docs_per_space == other.max_docs_per_space
            && self.max_shares_per_doc == other.max_shares_per_doc
            && self.max_revisions_per_doc == other.max_revisions_per_doc
            && self.trash_retention_days == other.trash_retention_days
            && self.revision_retention_days == other.revision_retention_days
            && self.rate_limit_per_min == other.rate_limit_per_min
            && self.rate_limit_burst == other.rate_limit_burst
    }
}

impl Eq for Config {}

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
        let mut max_docs_per_space = 10_000_u64;
        let mut max_shares_per_doc = 100_u64;
        let mut max_revisions_per_doc = 50_u64;
        let mut trash_retention_days = 30_i64;
        let mut revision_retention_days = 365_i64;
        let mut rate_limit_per_min = 600_u64;
        let mut rate_limit_burst = 60_u64;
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
                    max_upload_bytes = parse_or_default(value, max_upload_bytes);
                }
                // 空白值等同未配置：弱密钥比重启失效更危险，绝不悄悄采用。
                "MAZHA_CLOUD_SHARE_SECRET" => {
                    let secret = value.trim();
                    if !secret.is_empty() {
                        share_secret = Some(secret.to_owned());
                    }
                }
                "MAZHA_CLOUD_MAX_DOCS_PER_SPACE" => {
                    max_docs_per_space = parse_or_default(value, max_docs_per_space);
                }
                "MAZHA_CLOUD_MAX_SHARES_PER_DOC" => {
                    max_shares_per_doc = parse_or_default(value, max_shares_per_doc);
                }
                "MAZHA_CLOUD_MAX_REVISIONS_PER_DOC" => {
                    max_revisions_per_doc = parse_or_default(value, max_revisions_per_doc);
                }
                "MAZHA_CLOUD_TRASH_RETENTION_DAYS" => {
                    // 负数保留期会让条目刚写入就过期，按 0 处理更安全。
                    trash_retention_days = parse_or_default(value, trash_retention_days).max(0);
                }
                "MAZHA_CLOUD_REVISION_RETENTION_DAYS" => {
                    revision_retention_days =
                        parse_or_default(value, revision_retention_days).max(0);
                }
                "MAZHA_CLOUD_RATE_LIMIT_PER_MIN" => {
                    rate_limit_per_min = parse_or_default(value, rate_limit_per_min);
                }
                "MAZHA_CLOUD_RATE_LIMIT_BURST" => {
                    rate_limit_burst = parse_or_default(value, rate_limit_burst);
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
            max_docs_per_space,
            max_shares_per_doc,
            max_revisions_per_doc,
            trash_retention_days,
            revision_retention_days,
            rate_limit_per_min,
            rate_limit_burst,
            rate_limiter: std::sync::Arc::new(RateLimiter::default()),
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

/// 数值环境变量解析失败时静默保留缺省值；运维错误不应让服务直接启动失败。
fn parse_or_default<T: FromStr>(value: &str, default: T) -> T {
    value.trim().parse().unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::{Config, RateLimiter};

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
        assert_eq!(config.max_docs_per_space, 10_000);
        assert_eq!(config.max_shares_per_doc, 100);
        assert_eq!(config.max_revisions_per_doc, 50);
        assert_eq!(config.trash_retention_days, 30);
        assert_eq!(config.revision_retention_days, 365);
        assert_eq!(config.rate_limit_per_min, 600);
        assert_eq!(config.rate_limit_burst, 60);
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
        // Debug 输出绝不能带出密钥、数据库连接串或任何敏感运行时状态。
        let debug = format!("{config:?}");
        assert!(!debug.contains(&config.share_secret));
        assert!(!debug.contains(&config.database_url));
        assert!(!debug.contains("rate_limiter"));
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
            ("MAZHA_CLOUD_MAX_DOCS_PER_SPACE", "7"),
            ("MAZHA_CLOUD_MAX_SHARES_PER_DOC", "3"),
            ("MAZHA_CLOUD_MAX_REVISIONS_PER_DOC", "9"),
            ("MAZHA_CLOUD_TRASH_RETENTION_DAYS", "14"),
            ("MAZHA_CLOUD_REVISION_RETENTION_DAYS", "90"),
            ("MAZHA_CLOUD_RATE_LIMIT_PER_MIN", "0"),
            ("MAZHA_CLOUD_RATE_LIMIT_BURST", "2"),
        ]);
        assert_eq!(config.store_backend, "memory");
        assert_eq!(config.database_url, "postgres://db/cloud");
        assert_eq!(config.bind, "0.0.0.0:9000");
        assert!(config.registration_enabled);
        assert!(config.hosted);
        assert_eq!(config.data_dir, "/var/lib/mazha");
        assert_eq!(config.max_upload_bytes, 1024);
        assert_eq!(config.share_secret, "env-share-secret");
        assert_eq!(config.max_docs_per_space, 7);
        assert_eq!(config.max_shares_per_doc, 3);
        assert_eq!(config.max_revisions_per_doc, 9);
        assert_eq!(config.trash_retention_days, 14);
        assert_eq!(config.revision_retention_days, 90);
        assert_eq!(config.rate_limit_per_min, 0);
        assert_eq!(config.rate_limit_burst, 2);
        // 非法数值保留缺省，避免运维写错一个字符就改变安全上限。
        let broken = Config::from_pairs([("MAZHA_CLOUD_MAX_SHARES_PER_DOC", "not-a-number")]);
        assert_eq!(broken.max_shares_per_doc, 100);
    }

    /// 限流器按 key 分桶：第一个桶耗尽不影响另一个 key。
    #[test]
    fn rate_limiter_buckets_are_independent() {
        let limiter = RateLimiter::default();
        assert!(limiter.check("用户-甲", 1_000, 1, 1));
        assert!(!limiter.check("用户-甲", 1_001, 1, 1));
        assert!(limiter.check("用户-乙", 1_001, 1, 1));
        // 令牌桶按整分钟补充：上次 1001ms 的失败调用也会推进锚点，
        // 因此要等到 61001ms 才凑满一分钟，同一 key 恢复放行。
        assert!(limiter.check("用户-甲", 61_001, 1, 1));
        // 两份 Clone 共享桶状态：配置复制不能成为绕过限流的手段。
        let cloned = limiter.clone();
        assert!(!cloned.check("用户-乙", 61_000, 1, 1));
    }

    /// 并发压测：同一 key 的突发额度在多线程争抢下也不得被突破。
    ///
    /// C7 部署加固要求限流在真实并发下可靠；这里用 8 线程各抢 4 次，
    /// 总放行次数必须恰好等于突发容量，验证 Mutex 保护下的令牌桶不会超发。
    #[test]
    fn rate_limiter_never_oversells_under_contention() {
        const CAPACITY: u64 = 8;
        let limiter = RateLimiter::default();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let allowed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let limiter = limiter.clone();
                let barrier = barrier.clone();
                let allowed = allowed.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..4 {
                        // 固定同一毫秒：桶内令牌不补充（per_min 必须非 0，0 表示关闭限流），
                        // 因此恰好只能放行 CAPACITY 次，其余应被拒绝。
                        if limiter.check("并发用户", 1_000, CAPACITY, 60) {
                            allowed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("压测线程不应 panic");
        }
        assert_eq!(
            allowed.load(std::sync::atomic::Ordering::Relaxed),
            CAPACITY,
            "并发不得突破突发容量"
        );
    }

    /// 配置相等性忽略限流器的运行时状态，只比较静态字段。
    #[test]
    fn config_equality_ignores_limiter_state() {
        let first = Config::from_pairs(std::iter::empty::<(&str, &str)>());
        let second = first.clone();
        assert!(first.check_same_config(&second));
        assert!(first.rate_limiter.check("same-key", 0, 1, 1));
        assert_eq!(first, second);
    }

    impl Config {
        /// 测试辅助：显式调用 `PartialEq`，确保比较逻辑不依赖限流器状态。
        fn check_same_config(&self, other: &Self) -> bool {
            self == other
        }
    }
}
