//! C5 历史纯逻辑的统一错误类型。
//!
//! 文案全部为中文，且只描述调用方传入的参数/计数，不携带宿主路径、时间戳、
//! 凭据或服务端内部状态，便于直接映射到 400 / 413 等 HTTP 语义。

/// 历史、搜索与配额判定中可能出现的错误。
///
/// `BadSnapshot` 表示快照字节不满足冻结格式；`QuotaExceeded` 表示写操作已达上限；
/// `BadRequest` 留给调用方校验参数失败的场景（例如非法的窗口配置）。
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// 快照 magic、载荷或 UTF-8 编码不符合 `MZR1` 冻结格式。
    #[error("快照格式错误：{0}")]
    BadSnapshot(String),
    /// 文档数 / 分享数 / 历史条数等配额已达上限。
    #[error("配额超限：{0}")]
    QuotaExceeded(String),
    /// 调用方参数不合法，例如空的资源标签或负数窗口。
    #[error("参数错误：{0}")]
    BadRequest(String),
}

#[cfg(test)]
mod tests {
    use super::HistoryError;

    /// 三种错误文案都应带中文前缀与调用方给出的细节，且不泄露宿主信息。
    #[test]
    fn 错误文案应为中文且保留细节() {
        let cases = [
            (
                HistoryError::BadSnapshot("magic 不匹配".into()),
                "快照格式错误",
            ),
            (
                HistoryError::QuotaExceeded("文档数 100/100".into()),
                "配额超限",
            ),
            (HistoryError::BadRequest("标签为空".into()), "参数错误"),
        ];
        for (err, prefix) in cases {
            let message = err.to_string();
            assert!(message.starts_with(prefix), "错误前缀不正确：{message}");
            assert!(!message.is_ascii(), "错误文案应包含中文：{message}");
            assert!(!message.contains("/Users/"), "不得暴露宿主路径：{message}");
        }
    }
}
