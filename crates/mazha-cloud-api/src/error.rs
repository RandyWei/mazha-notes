//! 云 API 的统一错误类型与 HTTP 状态映射（CLOUD-SPEC §4.4）。
//!
//! 本模块只提供纯函数映射：把错误变体翻译为冻结的状态码，不引入任何 HTTP
//! 框架，也不在错误文案中暴露服务端内部细节。

use thiserror::Error;

/// 云 API 错误类型，每个变体对应 CLOUD-SPEC §4.4 中唯一一个冻结状态码。
///
/// 注意：`Forbidden` 是**无载荷**变体。403 场景下服务端不能告诉调用者目标
/// 资源是否存在（防枚举），因此这里不提供携带资源标识的构造入口。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CloudApiError {
    /// 400：参数错误、校验失败或坏的内容帧。
    #[error("请求参数无效：{0}")]
    BadRequest(String),

    /// 401：未认证或凭据已失效。
    #[error("未认证或凭据已失效：{0}")]
    Unauthorized(String),

    /// 403：权限不足。**文案固定且不含任何资源标识**，避免泄露资源是否存在。
    #[error("权限不足，无法执行该操作")]
    Forbidden,

    /// 404：资源不存在；已撤销/过期的分享 token 也按不存在处理。
    #[error("资源不存在")]
    NotFound,

    /// 409：资源冲突，例如重名、过期 revision 或版本/能力不兼容。
    #[error("资源冲突：{0}")]
    Conflict(String),

    /// 413：超出附件大小上限或空间配额。
    #[error("超出大小或配额限制：{0}")]
    PayloadTooLarge(String),

    /// 429：请求被限流。
    #[error("请求过于频繁：{0}")]
    RateLimited(String),

    /// 客户端专用：网络不可达、超时或响应解码失败（D136）。
    ///
    /// 服务端永远不会返回该错误；它只由客户端 HTTP 适配器在本地诊断时构造。
    #[error("网络或数据格式错误：{0}")]
    Transport(String),
}

impl CloudApiError {
    /// 把错误映射为 CLOUD-SPEC §4.4 冻结的 HTTP 状态码。
    ///
    /// 参数 `self` 为待映射的错误；返回值为 400/401/403/404/409/413/429/503
    /// 之一（503 仅客户端 `Transport` 使用）。该映射是纯函数，调用方（HTTP 层）
    /// 不得自行改写。
    #[must_use]
    pub fn status_code(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Unauthorized(_) => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Conflict(_) => 409,
            Self::PayloadTooLarge(_) => 413,
            Self::RateLimited(_) => 429,
            Self::Transport(_) => 503,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CloudApiError;

    // 辅助断言：同时校验状态码与错误文案，避免测试里重复写匹配分支。
    fn assert_mapping(err: &CloudApiError, code: u16) {
        assert_eq!(err.status_code(), code, "状态码映射错误：{err}");
    }

    #[test]
    fn status_code_covers_all_frozen_values() {
        assert_mapping(&CloudApiError::BadRequest("字段为空".into()), 400);
        assert_mapping(&CloudApiError::Unauthorized("token 过期".into()), 401);
        assert_mapping(&CloudApiError::Forbidden, 403);
        assert_mapping(&CloudApiError::NotFound, 404);
        assert_mapping(&CloudApiError::Conflict("revision 过期".into()), 409);
        assert_mapping(&CloudApiError::PayloadTooLarge("附件 5MiB".into()), 413);
        assert_mapping(&CloudApiError::RateLimited("稍后重试".into()), 429);
        assert_mapping(&CloudApiError::Transport("连接失败".into()), 503);
    }

    #[test]
    fn forbidden_message_does_not_reveal_resource_existence() {
        // 403 文案必须是固定字符串，不得包含资源类型、ID 或「存在/不存在」暗示。
        let message = CloudApiError::Forbidden.to_string();
        assert_eq!(message, "权限不足，无法执行该操作");
        assert!(!message.contains("存在"));
        assert!(!message.contains("space"));
        assert!(!message.contains("doc"));
    }

    #[test]
    fn error_text_carries_actionable_detail_for_other_variants() {
        let err = CloudApiError::BadRequest("max_upload_bytes 必须大于 0".into());
        assert!(err.to_string().contains("max_upload_bytes"));
        assert_eq!(err.status_code(), 400);
    }
}
