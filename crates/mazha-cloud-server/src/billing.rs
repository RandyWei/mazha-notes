//! 收费官方托管的计费纯逻辑（C8 准备）。
//!
//! 本模块只做「用量 → 套餐档位判定 + 超额诊断」的纯计算，**不连支付、不发邮件、
//! 不读环境变量、不访问网络/数据库/GUI**。自部署（`hosted=false`）永不调用本模块，
//! 因此同一套代码对免费自部署零计费行为（Q10：不做功能差异）。
//!
//! 具体金额、SLA、区域与隐私政策属于运营文档（`docs/HOSTING.md`，Q9），
//! 不进代码与 wire；这里只冻结可测试的**度量边界**与诊断口径。

use crate::model::UsageCounts;
use std::fmt;

/// 托管套餐档位。`SelfHosted` 表示免费自部署（无计费、无上限校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanTier {
    /// 免费自部署：代码内置，不做任何计费或配额判定。
    SelfHosted,
    /// 托管入门档（建议，金额见运营文档）。
    Starter,
    /// 托管专业档（建议，金额见运营文档）。
    Pro,
}

impl PlanTier {
    /// 稳定英文标识，供运维输出与诊断使用（不含金额）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfHosted => "self-hosted",
            Self::Starter => "starter",
            Self::Pro => "pro",
        }
    }

    /// 中文展示名，供控制台与诊断输出。
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::SelfHosted => "免费自部署",
            Self::Starter => "托管入门版",
            Self::Pro => "托管专业版",
        }
    }
}

/// 套餐度量上限；字段与 [`UsageCounts`] 一一对应。`u64::MAX` 表示不限制该项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanLimits {
    /// 知识库数量上限。
    pub max_spaces: u64,
    /// 活文档数量上限。
    pub max_documents: u64,
    /// 去重附件字节数上限。
    pub max_assets_bytes: u64,
    /// 分享链接数量上限。
    pub max_shares: u64,
    /// 历史快照数量上限。
    pub max_revisions: u64,
}

/// 运营建议的档位上限表；金额与购买入口只在 `docs/HOSTING.md` 公布。
///
/// 这些值是 C8 的**建议起点**，运营可按成本调整而不改代码接口；调整时只改本表常量
/// 并同步 `docs/HOSTING.md` 的档位对照，避免代码与运营文档各说各话。
pub const STARTER_LIMITS: PlanLimits = PlanLimits {
    max_spaces: 10,
    max_documents: 1_000,
    max_assets_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
    max_shares: 100,
    max_revisions: 5_000,
};

/// 专业档上限：明显放宽文档 / 附件 / 历史，仍设硬边界防止资源耗尽（风险 RC8）。
pub const PRO_LIMITS: PlanLimits = PlanLimits {
    max_spaces: 100,
    max_documents: 20_000,
    max_assets_bytes: 20 * 1024 * 1024 * 1024, // 20 GiB
    max_shares: 2_000,
    max_revisions: 100_000,
};

/// 单个超额项的中文诊断；不含任何账户、token 或连接串信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overage {
    /// 超限的度量项中文名。
    pub metric: &'static str,
    /// 当前用量。
    pub used: u64,
    /// 套餐上限。
    pub limit: u64,
}

impl fmt::Display for Overage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} 已用 {}，超出套餐上限 {}",
            self.metric, self.used, self.limit
        )
    }
}

/// 某时刻的计量快照：档位、用量与全部超额项（按固定顺序，便于确定性输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeteringSnapshot {
    /// 计量所用档位。
    pub tier: PlanTier,
    /// 当时用量，由调用方从 `usage_counts()` 取，本模块不读库。
    pub usage: UsageCounts,
    /// 超限项列表；空列表表示未超额。
    pub overages: Vec<Overage>,
}

impl MeteringSnapshot {
    /// 是否超额。
    #[must_use]
    pub const fn is_over(&self) -> bool {
        !self.overages.is_empty()
    }
}

/// 取档位对应的上限表。`SelfHosted` 返回全 `u64::MAX`（不限制、不计费）。
#[must_use]
pub const fn limits_for(tier: PlanTier) -> PlanLimits {
    match tier {
        PlanTier::SelfHosted => PlanLimits {
            max_spaces: u64::MAX,
            max_documents: u64::MAX,
            max_assets_bytes: u64::MAX,
            max_shares: u64::MAX,
            max_revisions: u64::MAX,
        },
        PlanTier::Starter => STARTER_LIMITS,
        PlanTier::Pro => PRO_LIMITS,
    }
}

/// 按档位计量用量，逐项比对上限并按固定顺序产出超额诊断。
///
/// 不修改用量、不抛错：即使超出上限也只返回诊断，由计费运营系统决定是提示升级还是限写。
/// 这样本模块对自部署完全无副作用。
#[must_use]
pub fn meter(tier: PlanTier, usage: &UsageCounts) -> MeteringSnapshot {
    let limits = limits_for(tier);
    let mut overages = Vec::new();
    // 固定顺序：知识库 → 文档 → 附件 → 分享 → 历史；诊断输出稳定可比对。
    if usage.spaces > limits.max_spaces {
        overages.push(Overage {
            metric: "知识库数",
            used: usage.spaces,
            limit: limits.max_spaces,
        });
    }
    if usage.documents > limits.max_documents {
        overages.push(Overage {
            metric: "文档数",
            used: usage.documents,
            limit: limits.max_documents,
        });
    }
    if usage.assets_bytes > limits.max_assets_bytes {
        overages.push(Overage {
            metric: "附件字节数",
            used: usage.assets_bytes,
            limit: limits.max_assets_bytes,
        });
    }
    if usage.shares > limits.max_shares {
        overages.push(Overage {
            metric: "分享链接数",
            used: usage.shares,
            limit: limits.max_shares,
        });
    }
    if usage.revisions > limits.max_revisions {
        overages.push(Overage {
            metric: "历史快照数",
            used: usage.revisions,
            limit: limits.max_revisions,
        });
    }
    MeteringSnapshot {
        tier,
        usage: usage.clone(),
        overages,
    }
}

/// 按用量推荐能满足全部上限的最小托管档位；用量超过专业档也返回专业档（由运营人工介入）。
///
/// `SelfHosted` 不作为推荐结果（它是部署形态而非付费档位）。
#[must_use]
pub fn recommend_tier(usage: &UsageCounts) -> PlanTier {
    if !meter(PlanTier::Starter, usage).is_over() {
        return PlanTier::Starter;
    }
    // 入门档超额时统一推荐专业档；即便也超专业档仍返回专业档（由运营人工介入），
    // 不为「超出最高档」再引入新的付费档位或改变 wire。
    PlanTier::Pro
}

#[cfg(test)]
mod tests {
    use super::{
        Overage, PlanTier, STARTER_LIMITS, UsageCounts, limits_for, meter, recommend_tier,
    };

    /// 构造一份全部字段可控的用量，避免测试依赖 `Default` 之外的隐含值。
    fn usage(
        spaces: u64,
        documents: u64,
        assets_bytes: u64,
        shares: u64,
        revisions: u64,
    ) -> UsageCounts {
        UsageCounts {
            spaces,
            documents,
            assets_bytes,
            shares,
            revisions,
            trash_entries: 0,
        }
    }

    #[test]
    fn self_hosted_never_meters_or_bills() {
        let huge = usage(u64::MAX, u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        let snapshot = meter(PlanTier::SelfHosted, &huge);
        assert!(!snapshot.is_over(), "免费自部署永不计费、永不判超额");
        assert!(snapshot.overages.is_empty());
        assert_eq!(limits_for(PlanTier::SelfHosted).max_documents, u64::MAX);
    }

    #[test]
    fn starter_within_limits_has_no_overages() {
        let snapshot = meter(
            PlanTier::Starter,
            &usage(STARTER_LIMITS.max_spaces, 500, 1024, 20, 1_000),
        );
        assert!(!snapshot.is_over());
        assert_eq!(snapshot.tier, PlanTier::Starter);
        assert_eq!(snapshot.usage.documents, 500);
    }

    #[test]
    fn overages_are_in_fixed_order_and_carry_counts() {
        let snapshot = meter(
            PlanTier::Starter,
            &usage(
                STARTER_LIMITS.max_spaces + 1,
                STARTER_LIMITS.max_documents + 2,
                STARTER_LIMITS.max_assets_bytes + 3,
                STARTER_LIMITS.max_shares + 4,
                STARTER_LIMITS.max_revisions + 5,
            ),
        );
        assert_eq!(
            snapshot.overages,
            vec![
                Overage {
                    metric: "知识库数",
                    used: STARTER_LIMITS.max_spaces + 1,
                    limit: STARTER_LIMITS.max_spaces,
                },
                Overage {
                    metric: "文档数",
                    used: STARTER_LIMITS.max_documents + 2,
                    limit: STARTER_LIMITS.max_documents,
                },
                Overage {
                    metric: "附件字节数",
                    used: STARTER_LIMITS.max_assets_bytes + 3,
                    limit: STARTER_LIMITS.max_assets_bytes,
                },
                Overage {
                    metric: "分享链接数",
                    used: STARTER_LIMITS.max_shares + 4,
                    limit: STARTER_LIMITS.max_shares,
                },
                Overage {
                    metric: "历史快照数",
                    used: STARTER_LIMITS.max_revisions + 5,
                    limit: STARTER_LIMITS.max_revisions,
                },
            ]
        );
    }

    #[test]
    fn single_overage_diagnostic_is_chinese_and_has_no_secrets() {
        let overage = Overage {
            metric: "附件字节数",
            used: 3 * 1024 * 1024 * 1024,
            limit: STARTER_LIMITS.max_assets_bytes,
        };
        let text = overage.to_string();
        assert!(text.contains("附件字节数") && text.contains("超出套餐上限"));
        assert!(!text.contains("password") && !text.contains("postgresql://"));
    }

    #[test]
    fn recommend_smallest_sufficient_tier() {
        assert_eq!(
            recommend_tier(&usage(2, 100, 1024, 5, 20)),
            PlanTier::Starter
        );
        assert_eq!(
            recommend_tier(&usage(20, 2_000, 1024, 10, 100)),
            PlanTier::Pro
        );
        // 即便超过专业档也只推荐专业档，不引入第三个付费档位。
        assert_eq!(
            recommend_tier(&usage(u64::MAX, u64::MAX, u64::MAX, u64::MAX, u64::MAX)),
            PlanTier::Pro
        );
    }

    #[test]
    fn tier_identifiers_are_stable_and_chinese_names_present() {
        assert_eq!(PlanTier::SelfHosted.as_str(), "self-hosted");
        assert_eq!(PlanTier::Starter.as_str(), "starter");
        assert_eq!(PlanTier::Pro.as_str(), "pro");
        assert_eq!(PlanTier::Starter.display_name(), "托管入门版");
        assert_eq!(PlanTier::Pro.display_name(), "托管专业版");
    }
}
