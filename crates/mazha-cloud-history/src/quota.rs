//! 配额判定与进程内令牌桶（D135）。
//!
//! 这里只做纯计算：配额上限由配置注入，令牌桶的时间戳由调用方每次传入。
//! 不读取系统时钟、不启线程、不持有任何锁，便于在单测中精确覆盖边界。

use crate::HistoryError;

/// 检查当前用量是否仍低于配额上限。
///
/// `limit == 0` 表示关闭限制，直接通过；否则当 `current >= limit` 时返回
/// [`HistoryError::QuotaExceeded`]，文案包含资源标签、当前值与上限，可直接用于 413 诊断。
///
/// # Errors
///
/// 当 `limit != 0` 且 `current >= limit` 时返回配额超限错误；`limit == 0` 不返回错误。
pub fn check_quota(current: u64, limit: u64, label: &str) -> Result<(), HistoryError> {
    if limit == 0 {
        return Ok(());
    }
    if current >= limit {
        return Err(HistoryError::QuotaExceeded(format!(
            "{label} 已达上限 {limit}（当前 {current}）"
        )));
    }
    Ok(())
}

/// 按认证用户（否则客户端 IP）计数的进程内令牌桶。
///
/// 容量即突发上限，每分钟按整数「毫 token」补充，避免浮点误差。时间全部由
/// [`TokenBucket::try_take_at`] 的 `now_ms` 注入；首次调用只初始化锚点，桶在
/// [`TokenBucket::new`] 时已是满桶。
pub struct TokenBucket {
    /// 容量与当前余量都用毫 token（1000 毫 = 1 个 token）表示。
    capacity_milli: u128,
    /// 每分钟补充的 token 个数；0 表示关闭限流。
    refill_per_min: u64,
    tokens_milli: u128,
    /// 上次结算的时间戳；用 Option 区分「尚无任何调用」与「时间戳为 0」。
    last_ms: Option<i64>,
}

impl TokenBucket {
    /// 创建满桶；`capacity` 是突发上限，`refill_per_min == 0` 表示不限流。
    pub fn new(capacity: u64, refill_per_min: u64) -> Self {
        let capacity_milli = u128::from(capacity) * 1000;
        Self {
            capacity_milli,
            refill_per_min,
            tokens_milli: capacity_milli,
            last_ms: None,
        }
    }

    /// 尝试在注入的时间点消耗 1 个 token，成功返回 true，余量不足返回 false。
    ///
    /// 补充量按 `elapsed_ms * refill_per_min * 1000 / 60_000` 取整，且不会超过容量。
    /// 时间戳回退或停在这一刻都不补 token；锚点保持单调，防止时间回拨后重复补充
    /// 同一段时间。不限流时永远成功且不消耗 token。
    pub fn try_take_at(&mut self, now_ms: i64) -> bool {
        if self.refill_per_min == 0 {
            return true;
        }

        match self.last_ms {
            None => {
                // 首次调用只记住锚点；桶在 new 时已满，不能再按「从 0 到 now」补一次。
                self.last_ms = Some(now_ms);
            }
            Some(last_ms) if now_ms > last_ms => {
                // 先升到 i128 再相乘，避免极值时间戳与补给速率相乘时溢出 i64。
                let elapsed_ms = i128::from(now_ms) - i128::from(last_ms);
                let refill_milli = elapsed_ms
                    .saturating_mul(i128::from(self.refill_per_min))
                    .saturating_mul(1000)
                    / 60_000;
                if refill_milli > 0 {
                    let refill = u128::try_from(refill_milli).unwrap_or(u128::MAX);
                    self.tokens_milli = self
                        .tokens_milli
                        .saturating_add(refill)
                        .min(self.capacity_milli);
                }
                self.last_ms = Some(now_ms);
            }
            Some(_) => {
                // now_ms <= last_ms：时钟回退或与上次同一毫秒，不补 token 也不改锚点。
            }
        }

        if self.tokens_milli >= 1000 {
            self.tokens_milli -= 1000;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{TokenBucket, check_quota};

    /// limit 为 0 表示关闭配额，任意当前值都直接通过。
    #[test]
    fn 零上限表示不限额() {
        assert!(check_quota(u64::MAX, 0, "文档数").is_ok());
    }

    /// 当前值比上限小 1 时仍可通过，是超限判定的临界点。
    #[test]
    fn 临界值未超限() {
        assert!(check_quota(99, 100, "分享数").is_ok());
    }

    /// 当前值等于或超过上限时报错，文案包含标签与数字以便展示 413 诊断。
    #[test]
    fn 达到或超过上限应报错() {
        for current in [100, 101] {
            let err = check_quota(current, 100, "历史条数").unwrap_err();
            let message = err.to_string();
            assert!(message.contains("历史条数"), "文案缺少标签：{message}");
            assert!(message.contains("100"), "文案缺少上限：{message}");
            assert!(
                message.contains(&current.to_string()),
                "文案缺少当前值：{message}"
            );
        }
    }

    /// 新桶应为满桶，耗尽后同一时刻的请求被拒绝。
    #[test]
    fn 桶初始满且耗尽后拒绝() {
        let mut bucket = TokenBucket::new(3, 60);
        assert!(bucket.try_take_at(1_000));
        assert!(bucket.try_take_at(1_000));
        assert!(bucket.try_take_at(1_000));
        assert!(!bucket.try_take_at(1_000));
    }

    /// 按注入时间整数补充：不足 1 个 token 不补充，满 1 秒补 1 个。
    #[test]
    fn 按注入时间补充token() {
        let mut bucket = TokenBucket::new(2, 60);
        assert!(bucket.try_take_at(0));
        assert!(bucket.try_take_at(0));
        assert!(!bucket.try_take_at(999));
        assert!(bucket.try_take_at(1_000));
        assert!(!bucket.try_take_at(1_000));
        assert!(bucket.try_take_at(2_000));
    }

    /// refill_per_min 为 0 时关闭限流，容量 0 也应永远放行。
    #[test]
    fn 补给速率为零时不限流() {
        let mut bucket = TokenBucket::new(0, 0);
        for now in [0, -1, 1, i64::MAX] {
            assert!(bucket.try_take_at(now));
        }
        let mut bucket = TokenBucket::new(1, 0);
        for _ in 0..10 {
            assert!(bucket.try_take_at(42));
        }
    }

    /// 时间戳回退不补 token、不 panic，也不会因锚点回拨而重复补充同一段时间。
    #[test]
    fn 时间戳回退不补充也不重复计费() {
        let mut bucket = TokenBucket::new(2, 600);
        assert!(bucket.try_take_at(1_000));
        assert!(bucket.try_take_at(1_000));
        assert!(!bucket.try_take_at(500));
        assert!(!bucket.try_take_at(1_099));
        assert!(bucket.try_take_at(1_100));
        assert!(!bucket.try_take_at(1_100));
    }
}
