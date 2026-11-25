//! 类型化 ID、分享 token 与幂等键的构造与校验（CLOUD-SPEC §2、§4.4）。
//!
//! 本模块只做字符串层面的合法性检查，不生成随机值、不访问系统熵源；
//! 高熵 token 必须由服务端用安全随机数生成器产生，这里只校验其**编码长度**
//! 与字符集，避免把明显过短或不可放入 URL 的值当作 token 使用。

use std::fmt;
use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CloudApiError;

/// 普通实体 ID 的最大字符数（按 Unicode 标量计，中文同样受此限制）。
pub const MAX_ID_LEN: usize = 256;

/// 幂等键的最大字符数；过长的键没有意义且会放大请求体。
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// 分享 token 被视为达到 128 bit 熵所需的最短无填充 base64url 编码长度。
///
/// 16 字节随机数编码为 22 个 base64url 字符；更长的十六进制编码（32 字符）
/// 同样满足该下限。字符集检查保证 token 可直接放进 URL 路径。
pub const SHARE_TOKEN_MIN_LEN: usize = 22;

/// 分享 token 的最大字符数，防止恶意超长请求进入存储层。
pub const SHARE_TOKEN_MAX_LEN: usize = 256;

/// 分享 token 要求的最低熵位数，供服务端生成与单测断言共用。
pub const SHARE_TOKEN_MIN_ENTROPY_BITS: u32 = 128;

/// 校验实体 ID 与幂等键共用的基础规则：非空、非纯空白、无控制字符、长度受限。
///
/// `value` 为待校验字符串，`label` 用于错误信息定位字段。
///
/// # Errors
/// 空值、纯空白、含控制字符或超出 `MAX_ID_LEN` 时返回 `CloudApiError::BadRequest`。
fn validate_id_value(value: &str, label: &'static str) -> Result<(), CloudApiError> {
    if value.is_empty() || value.trim().is_empty() {
        return Err(CloudApiError::BadRequest(format!("{label} 不能为空")));
    }
    // 控制字符会破坏日志、URL 与 JSON 字段边界，必须在入口处拒绝。
    if value.chars().any(char::is_control) {
        return Err(CloudApiError::BadRequest(format!("{label} 含控制字符")));
    }
    if value.chars().count() > MAX_ID_LEN {
        return Err(CloudApiError::BadRequest(format!(
            "{label} 超过 {MAX_ID_LEN} 字符"
        )));
    }
    Ok(())
}

/// 生成五个「非空、无控制字符」实体 ID 新类型。
///
/// 宏生成的结构体、构造器与 serde 实现行为一致；`$label` 仅用于错误信息，
/// 便于服务端把 400 诊断定位到具体字段（规划 §8）。
macro_rules! define_typed_id {
    (
        $(#[$outer:meta])*
        $name:ident => $label:literal
    ) => {
        $(#[$outer])*
        #[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
        pub struct $name(String);

        impl $name {
            /// 校验字符串并构造类型化 ID。
            ///
            /// `value` 为外部输入的 ID 字符串；返回校验后的新类型。
            ///
            /// # Errors
            /// 空值、纯空白、含控制字符或超长时返回 `CloudApiError::BadRequest`。
            pub fn new(value: impl Into<String>) -> Result<Self, CloudApiError> {
                let value = value.into();
                validate_id_value(&value, $label)?;
                Ok(Self(value))
            }

            /// 返回 ID 的字符串切片，便于传给传输层或日志。
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::str::FromStr for $name {
            type Err = CloudApiError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                Self::new(raw).map_err(<D::Error as serde::de::Error>::custom)
            }
        }
    };
}

define_typed_id!(
    /// 本地账号 ID。实例内唯一，仅在本实例的账号体系中使用。
    UserId => "user_id"
);

define_typed_id!(
    /// 知识库 ID（规划中的 `SpaceId`），云侧顶级目录的稳定标识。
    SpaceId => "space_id"
);

define_typed_id!(
    /// 多级文件夹 ID；移动时用它判定父子与祖先关系（见 `folder` 模块）。
    FolderId => "folder_id"
);

define_typed_id!(
    /// 云文档稳定 ID；标题、路径与别名可变，但该 ID 永不改变（D120）。
    DocUuid => "doc_uuid"
);

/// 文档级分享 token 的新类型。
///
/// 只保存 token 的**编码字符串**；服务端持久化时必须只存哈希（CLOUD-SPEC §6）。
/// 校验规则：非空、无控制字符、22–256 字符、仅 URL 安全 base64url 字符。
#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ShareToken(String);

impl ShareToken {
    /// 校验并构造分享 token。
    ///
    /// `value` 通常为 16 字节以上随机数的 base64url（无填充）或十六进制编码。
    /// 返回的新类型保证编码长度对应至少 `SHARE_TOKEN_MIN_ENTROPY_BITS` bit。
    ///
    /// # Errors
    /// 空值、含控制字符、长度小于 22 或大于 256、含非 URL 安全字符时返回
    /// `CloudApiError::BadRequest`。
    pub fn new(value: impl Into<String>) -> Result<Self, CloudApiError> {
        let value = value.into();
        if value.is_empty() || value.trim().is_empty() {
            return Err(CloudApiError::BadRequest("分享 token 不能为空".into()));
        }
        if value.chars().any(char::is_control) {
            return Err(CloudApiError::BadRequest("分享 token 含控制字符".into()));
        }
        let len = value.chars().count();
        if len < SHARE_TOKEN_MIN_LEN {
            return Err(CloudApiError::BadRequest(format!(
                "分享 token 至少需要 {SHARE_TOKEN_MIN_LEN} 个字符（{SHARE_TOKEN_MIN_ENTROPY_BITS} bit）"
            )));
        }
        if len > SHARE_TOKEN_MAX_LEN {
            return Err(CloudApiError::BadRequest(format!(
                "分享 token 不能超过 {SHARE_TOKEN_MAX_LEN} 字符"
            )));
        }
        // base64url 无填充字符集同时覆盖十六进制编码，且可直接放进 URL 路径。
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(CloudApiError::BadRequest(
                "分享 token 只能包含 URL 安全字符".into(),
            ));
        }
        Ok(Self(value))
    }

    /// 返回 token 字符串切片；不要写入日志或明文持久化。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for ShareToken {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for ShareToken {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ShareToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for ShareToken {
    type Err = CloudApiError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl From<ShareToken> for String {
    fn from(value: ShareToken) -> Self {
        value.0
    }
}

impl Serialize for ShareToken {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ShareToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(<D::Error as serde::de::Error>::custom)
    }
}

/// 写接口必须携带的幂等键（CLOUD-SPEC §4.4）。
///
/// 客户端为一次逻辑写操作生成并在重试时复用同一个键；服务端据此去重。
#[derive(Debug, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// 校验并构造幂等键。
    ///
    /// `value` 为客户端生成的去重键；返回校验后的新类型。
    ///
    /// # Errors
    /// 空值、纯空白、含控制字符或超过 `MAX_IDEMPOTENCY_KEY_LEN` 时返回
    /// `CloudApiError::BadRequest`。
    pub fn new(value: impl Into<String>) -> Result<Self, CloudApiError> {
        let value = value.into();
        if value.is_empty() || value.trim().is_empty() {
            return Err(CloudApiError::BadRequest("幂等键不能为空".into()));
        }
        if value.chars().any(char::is_control) {
            return Err(CloudApiError::BadRequest("幂等键含控制字符".into()));
        }
        if value.chars().count() > MAX_IDEMPOTENCY_KEY_LEN {
            return Err(CloudApiError::BadRequest(format!(
                "幂等键不能超过 {MAX_IDEMPOTENCY_KEY_LEN} 字符"
            )));
        }
        Ok(Self(value))
    }

    /// 返回幂等键字符串切片。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for IdempotencyKey {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for IdempotencyKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for IdempotencyKey {
    type Err = CloudApiError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl From<IdempotencyKey> for String {
    fn from(value: IdempotencyKey) -> Self {
        value.0
    }
}

impl Serialize for IdempotencyKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for IdempotencyKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(<D::Error as serde::de::Error>::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::{
        DocUuid, FolderId, IdempotencyKey, MAX_ID_LEN, MAX_IDEMPOTENCY_KEY_LEN,
        SHARE_TOKEN_MIN_LEN, ShareToken, SpaceId, UserId,
    };
    use crate::error::CloudApiError;

    #[test]
    fn typed_ids_accept_chinese_and_punctuation() {
        for raw in ["用户-中文", "space_一", "文档/甲", "a.b:c"] {
            assert!(UserId::new(raw).is_ok(), "{raw} 应为合法 user_id");
            assert!(SpaceId::new(raw).is_ok(), "{raw} 应为合法 space_id");
            assert!(FolderId::new(raw).is_ok(), "{raw} 应为合法 folder_id");
            assert!(DocUuid::new(raw).is_ok(), "{raw} 应为合法 doc_uuid");
        }
    }

    #[test]
    fn typed_ids_reject_empty_whitespace_control_and_overlong() {
        let long = "甲".repeat(MAX_ID_LEN + 1);
        for raw in ["", "   ", "\t", "abc\nxyz", "\u{0000}", long.as_str()] {
            assert!(
                UserId::new(raw).is_err_and(|e| e.status_code() == 400),
                "{raw:?} 必须被拒绝并映射 400"
            );
            assert!(SpaceId::new(raw).is_err());
            assert!(FolderId::new(raw).is_err());
            assert!(DocUuid::new(raw).is_err());
        }
        // 正好达到上限应当通过，避免边界被错误地当成超长。
        assert!(UserId::new("甲".repeat(MAX_ID_LEN)).is_ok());
    }

    #[test]
    fn share_token_enforces_encoded_entropy_length_and_url_alphabet() {
        let valid = "A".repeat(SHARE_TOKEN_MIN_LEN);
        assert!(ShareToken::new(valid).is_ok());
        assert!(
            ShareToken::new("a".repeat(32)).is_ok(),
            "十六进制编码也应通过"
        );
        assert!(ShareToken::new("x".repeat(SHARE_TOKEN_MIN_LEN - 1)).is_err());
        assert!(ShareToken::new("x".repeat(257)).is_err());
        for bad in ["a+b/c=d", "token\u{0007}value", "", "短"] {
            assert!(ShareToken::new(bad).is_err(), "{bad:?} 不是合法 token");
        }
    }

    #[test]
    fn idempotency_key_bounds() {
        assert!(IdempotencyKey::new("retry-1").is_ok());
        assert!(IdempotencyKey::new("键-中文").is_ok());
        assert!(IdempotencyKey::new("k".repeat(MAX_IDEMPOTENCY_KEY_LEN)).is_ok());
        assert!(IdempotencyKey::new("k".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1)).is_err());
        assert!(IdempotencyKey::new(" ").is_err());
        assert!(IdempotencyKey::new("a\nb").is_err());
    }

    #[test]
    fn invalid_input_never_panics() {
        // 覆盖控制字符、超长、非 ASCII、空串等边界，断言校验路径零 panic。
        let long_ascii = "x".repeat(1024);
        let long_cjk = "甲".repeat(300);
        let samples: Vec<&str> = vec!["", " ", "\n", "\u{0000}", "😀", &long_ascii, &long_cjk];
        let result = catch_unwind(AssertUnwindSafe(|| {
            for s in &samples {
                let _ = UserId::new(*s);
                let _ = SpaceId::new(*s);
                let _ = FolderId::new(*s);
                let _ = DocUuid::new(*s);
                let _ = ShareToken::new(*s);
                let _ = IdempotencyKey::new(*s);
            }
        }));
        assert!(result.is_ok(), "非法 ID 输入导致 panic");
    }

    #[test]
    fn validation_errors_are_bad_request() {
        let err = UserId::new("").unwrap_err();
        assert_eq!(err, CloudApiError::BadRequest("user_id 不能为空".into()));
        assert_eq!(err.status_code(), 400);
    }
}
