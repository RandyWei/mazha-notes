//! 历史保留与回收站清理的确定性计划（D135）。
//!
//! 本模块只返回「应删除的 ID」，不执行删除、不读写时间或存储。排序规则固定，
//! 因此同一批元信息无论调用方以什么顺序传入，得到的计划都一致，便于测试与审计。

/// 一条历史快照的元信息，足够做保留判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionMeta {
    /// 历史快照 ID，删除计划中原样返回。
    pub revision_id: String,
    /// 快照创建时间，Unix 秒。
    pub created_at: i64,
}

/// 一条回收站条目的清理元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashMeta {
    /// 回收站条目 ID，清理计划中原样返回。
    pub trash_id: String,
    /// 到期时间戳（Unix 秒）；`now >= purge_after` 时条目可清理。
    pub purge_after: i64,
}

/// 计算历史快照中应删除的 `revision_id`。
///
/// 排序规则：按 `created_at` 降序、`revision_id` 降序保留最新的 `max_count` 条，
/// 这些条目即使已经超过时间窗口也保留。其余条目按时间窗口判定；`retention_days <= 0`
/// 表示关闭时间条件，此时仅由条数上限决定（超出最新 `max_count` 的都删除）。
/// `max_count == 0` 表示没有条数上限，所有条目都只按时间窗口判定。
/// 返回结果按 `created_at` 升序、同时间按 `revision_id` 升序排列，与输入顺序无关。
pub fn plan_revision_retention(
    items: &[RevisionMeta],
    now: i64,
    max_count: usize,
    retention_days: i64,
) -> Vec<String> {
    // 先固定「最新」的定义：时间新者在前，同时间 ID 字典序大者在前。
    // 用引用排序而非修改入参，调用方持有的顺序不受影响。
    let mut by_newest: Vec<&RevisionMeta> = items.iter().collect();
    by_newest.sort_unstable_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.revision_id.cmp(&a.revision_id))
    });

    // max_count == 0 是「不设条数上限」，因此受保护的条目数为 0，而不是全部。
    let protected = if max_count == 0 {
        0
    } else {
        max_count.min(items.len())
    };
    let has_count_cap = max_count > 0;

    // 时间差与窗口都提升到 i128：now/created_at/retention_days 取 i64 极值时不会溢出。
    let window_secs = i128::from(retention_days) * 86_400;
    let now_i128 = i128::from(now);
    let mut expired: Vec<&RevisionMeta> = by_newest
        .iter()
        .enumerate()
        .filter(|(index, item)| {
            if *index < protected {
                // 最新 max_count 条无条件保留，即使已经过期。
                return false;
            }
            if retention_days > 0 {
                // 严格大于窗口才算过期；恰好等于边界时保留。
                now_i128 - i128::from(item.created_at) > window_secs
            } else {
                // 时间条件关闭时只执行条数上限，删除超出保留集合的条目。
                has_count_cap
            }
        })
        .map(|(_, item)| *item)
        .collect();

    // 输出顺序与输入无关：先按旧到新，再按 ID 升序打破同秒并列。
    expired.sort_unstable_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.revision_id.cmp(&b.revision_id))
    });
    expired
        .into_iter()
        .map(|item| item.revision_id.clone())
        .collect()
}

/// 计算回收站中应清理的条目 ID。
///
/// 条件为 `now >= purge_after`，包含恰好到期的边界；结果严格保持输入顺序，
/// 因为调用方可能按列表展示顺序逐个写审计，必须可预测。
pub fn plan_trash_purge(items: &[TrashMeta], now: i64) -> Vec<String> {
    items
        .iter()
        .filter(|item| now >= item.purge_after)
        .map(|item| item.trash_id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{RevisionMeta, TrashMeta, plan_revision_retention, plan_trash_purge};

    /// 辅助构造历史元信息，减少测试里的样板代码。
    fn rev(id: &str, created_at: i64) -> RevisionMeta {
        RevisionMeta {
            revision_id: id.to_owned(),
            created_at,
        }
    }

    /// 最新的 max_count 条即使全部过期也要保留，只清理更旧的条目。
    #[test]
    fn 条数保留优先于过期时间() {
        let items = [rev("a", 100), rev("b", 200), rev("c", 300)];
        let deleted = plan_revision_retention(&items, 100_000, 2, 1);
        assert_eq!(deleted, vec!["a"]);
    }

    /// 时间窗口使用严格大于，恰好等于窗口的条目保留，多一秒则删除。
    #[test]
    fn 过期边界按严格大于判定() {
        let items = [
            rev("new", 199_999),
            rev("boundary", 113_600),
            rev("expired", 113_599),
        ];
        let deleted = plan_revision_retention(&items, 200_000, 0, 1);
        assert_eq!(deleted, vec!["expired"]);
    }

    /// retention_days<=0 关闭时间条件后，仅按条数上限清理最旧条目。
    #[test]
    fn 关闭时间条件后只按条数清理() {
        let items = [rev("a", 100), rev("b", 200), rev("c", 300)];
        assert_eq!(plan_revision_retention(&items, 400, 2, 0), vec!["a"]);
        assert_eq!(plan_revision_retention(&items, 400, 2, -7), vec!["a"]);
    }

    /// 条数与时间上限都关闭时不应删除任何条目。
    #[test]
    fn 两个上限都关闭时不删除() {
        let items = [rev("a", 100), rev("b", 200)];
        assert!(plan_revision_retention(&items, 400, 0, 0).is_empty());
        assert!(plan_revision_retention(&items, 400, 0, -1).is_empty());
    }

    /// 不同输入顺序得到同一删除计划，且结果按创建时间升序返回。
    #[test]
    fn 删除计划与输入顺序无关() {
        let a = [
            rev("old", 10),
            rev("mid", 20),
            rev("old2", 15),
            rev("new", 30),
        ];
        let b = [
            rev("new", 30),
            rev("old2", 15),
            rev("old", 10),
            rev("mid", 20),
        ];
        let expected = vec!["old".to_owned(), "old2".to_owned()];
        assert_eq!(plan_revision_retention(&a, 90_000, 2, 1), expected);
        assert_eq!(plan_revision_retention(&b, 90_000, 2, 1), expected);
    }

    /// 极值时间戳下用 i128 计算，不应因 i64 溢出而 panic 或误删。
    #[test]
    fn 极值时间戳不溢出() {
        let items = [rev("ancient", i64::MIN), rev("now", i64::MAX)];
        let deleted = plan_revision_retention(&items, i64::MAX, 0, i64::MAX);
        assert!(deleted.is_empty());
    }

    /// now 等于 purge_after 即到期，未来条目保留，且结果保持输入顺序。
    #[test]
    fn 回收站按到期时间清理且保持输入顺序() {
        let items = [
            TrashMeta {
                trash_id: "t_future".to_owned(),
                purge_after: 201,
            },
            TrashMeta {
                trash_id: "t_due".to_owned(),
                purge_after: 200,
            },
            TrashMeta {
                trash_id: "t_old".to_owned(),
                purge_after: 100,
            },
        ];
        assert_eq!(plan_trash_purge(&items, 200), vec!["t_due", "t_old"]);
        assert_eq!(plan_trash_purge(&items, 199), vec!["t_old"]);
    }
}
