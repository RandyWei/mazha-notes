//! 云模式本地状态层的统一错误类型。
//!
//! 本模块只描述"本地文件形态不对"或"上层调用冲突"这类结果，不向外抛出绝对路径、
//! 网络地址或凭据：错误文案面向 UI，底层 `std::io::Error` 只作为 `source` 保留，
//! 不拼进 `Display`，避免把目录结构泄露到日志或提示框里。

use mazha_cloud_api::CloudApiError;
use thiserror::Error;

/// 云本地状态层错误。
///
/// 所有需要持久化的操作都以本类型作为错误出口；调用方据此决定是提示用户重试，
/// 还是走显式冲突确认流程。变体含义与 `mazha-cloud-api` 的 HTTP 状态无关。
#[derive(Debug, Error)]
pub enum CloudLocalError {
    /// 本地文件读写失败；底层错误只作为 `source`，文案不暴露路径。
    #[error("本地状态文件读写失败")]
    Io(#[from] std::io::Error),

    /// 本地状态文件解码失败，或文件版本不兼容。
    #[error("本地状态解码失败：{0}")]
    Decode(String),

    /// 云接口调用失败；原始错误来自已冻结的 API 契约。
    #[error("云接口调用失败：{0}")]
    Api(#[from] CloudApiError),

    /// CRDT 编解码或文本操作失败；只保留转换为字符串的简要原因。
    #[error("CRDT 操作失败：{0}")]
    Crdt(String),

    /// 重复绑定、版本落后等需要用户显式决策的冲突。
    #[error("本地状态冲突：{0}")]
    Conflict(String),

    /// 请求的映射、队列项或缓存文档不存在。
    #[error("本地状态不存在：{0}")]
    NotFound(String),
}

impl From<bincode::Error> for CloudLocalError {
    /// 把 bincode 解码失败统一成 [`CloudLocalError::Decode`]。
    ///
    /// bincode 的错误只描述编码格式，不含路径；转换为字符串后便于 UI 直接展示。
    fn from(error: bincode::Error) -> Self {
        Self::Decode(error.to_string())
    }
}

impl From<mazha_crdt::CrdtError> for CloudLocalError {
    /// 把 CRDT 失败统一成 [`CloudLocalError::Crdt`]。
    ///
    /// 帧字节只转成错误文本，不带文档正文与本地路径，防止坏帧内容回显。
    fn from(error: mazha_crdt::CrdtError) -> Self {
        Self::Crdt(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::CloudLocalError;
    use mazha_cloud_api::CloudApiError;

    #[test]
    fn api_error_converts_without_losing_contract_status() {
        let error = CloudLocalError::from(CloudApiError::Conflict("版本过期".into()));
        assert!(matches!(error, CloudLocalError::Api(_)));
        assert!(error.to_string().contains("版本过期"));
    }

    #[test]
    fn io_error_message_does_not_embed_paths() {
        let error = CloudLocalError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/秘密/目录/文件",
        ));
        // 即使底层错误自带路径，顶层文案也不回显，只有 source 可供排查。
        assert!(!error.to_string().contains("秘密"));
        assert!(matches!(error, CloudLocalError::Io(_)));
    }

    #[test]
    fn bincode_and_crdt_errors_have_dedicated_variants() {
        let decoded: Result<u32, _> = bincode::deserialize(&[]);
        assert!(matches!(
            CloudLocalError::from(decoded.unwrap_err()),
            CloudLocalError::Decode(_)
        ));
        let crdt = mazha_crdt::CrdtDoc::new().apply_update(&[0xff, 0xff]);
        assert!(matches!(
            CloudLocalError::from(crdt.unwrap_err()),
            CloudLocalError::Crdt(_)
        ));
    }
}
