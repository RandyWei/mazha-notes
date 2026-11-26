//! 服务端统一错误类型与 HTTP 状态/错误码映射（CLOUD-SPEC §4.4）。
//!
//! 权限不足统一返回同一个文案，避免通过错误差异探测资源是否存在。

use argon2::password_hash::Error as PasswordHashError;
use mazha_cloud_api::CloudApiError;

/// 云服务端错误；Display 文案用于可诊断的 4xx，不输出凭据。
#[derive(Debug, thiserror::Error)]
pub enum CloudError {
    /// 数据库或存储访问失败。
    #[error("存储错误：{0}")]
    Storage(String),
    /// 参数错误，消息应指出具体字段。
    #[error("参数错误：{0}")]
    BadRequest(String),
    /// 未认证或凭证失效。
    #[error("未认证")]
    Unauthorized,
    /// 权限不足；所有同类错误共用固定文案，不泄露资源存在性。
    #[error("权限不足")]
    Forbidden,
    /// 资源不存在。
    #[error("资源不存在")]
    NotFound,
    /// 资源曾经存在但已失效（分享撤销/过期）；与未知资源区分，按契约返回 410。
    #[error("分享已失效：{0}")]
    Gone(String),
    /// 冲突，如重复 slug、把文件夹移动到自身子树。
    #[error("冲突：{0}")]
    Conflict(String),
    /// 超出配额或上传上限。
    #[error("超出限制：{0}")]
    TooLarge(String),
    /// 限流。
    #[error("请求过于频繁：{0}")]
    TooManyRequests(String),
    /// JSON 序列化/反序列化失败。
    #[error("数据格式错误：{0}")]
    Serialization(String),
    /// 密码哈希/校验失败。
    #[error("凭据处理失败：{0}")]
    Credential(String),
}

impl CloudError {
    /// 映射为契约固定的 HTTP 状态码。
    pub fn status(&self) -> u16 {
        match self {
            Self::Storage(_) => 500,
            Self::BadRequest(_) => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Gone(_) => 410,
            Self::Conflict(_) => 409,
            Self::TooLarge(_) => 413,
            Self::TooManyRequests(_) => 429,
            Self::Serialization(_) => 400,
            Self::Credential(_) => 400,
        }
    }

    /// 返回稳定的机器可读错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage(_) => "storage_error",
            Self::BadRequest(_) => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Gone(_) => "gone",
            Self::Conflict(_) => "conflict",
            Self::TooLarge(_) => "too_large",
            Self::TooManyRequests(_) => "too_many_requests",
            Self::Serialization(_) => "bad_request",
            Self::Credential(_) => "bad_request",
        }
    }
}

/// 把冻结 API 错误转成服务端错误，状态码由两边各自的冻结映射保证一致。
///
/// `Unauthorized` 主动丢弃 API 侧细节：服务端统一返回「未认证」，不给攻击者探测提示。
impl From<CloudApiError> for CloudError {
    fn from(error: CloudApiError) -> Self {
        match error {
            CloudApiError::BadRequest(message) => Self::BadRequest(message),
            CloudApiError::Unauthorized(_) => Self::Unauthorized,
            CloudApiError::Forbidden => Self::Forbidden,
            CloudApiError::NotFound => Self::NotFound,
            CloudApiError::Conflict(message) => Self::Conflict(message),
            CloudApiError::PayloadTooLarge(message) => Self::TooLarge(message),
            CloudApiError::RateLimited(message) => Self::TooManyRequests(message),
            // 客户端专用的传输错误服务端不会收到；仅为穷尽匹配，按存储/内部错误记录。
            CloudApiError::Transport(message) => Self::Storage(message),
        }
    }
}

impl From<postgres::Error> for CloudError {
    fn from(error: postgres::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<serde_json::Error> for CloudError {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(error.to_string())
    }
}

impl From<PasswordHashError> for CloudError {
    fn from(error: PasswordHashError) -> Self {
        Self::Credential(error.to_string())
    }
}

/// 简写别名，供 store/auth/http 统一使用。
pub type Result<T> = std::result::Result<T, CloudError>;
