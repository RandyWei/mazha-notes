//! 文档级实时分享的 wire 层（CLOUD-SPEC §6.1，D134 冻结）。
//!
//! 本模块只定义创建响应与两个纯函数：token 摘要、创建请求校验。明文 token
//! **只在创建响应 [`CreatedShare::token`] 中出现一次**；列举与撤销一律使用
//! [`ShareLink::token_hash`]。本模块不生成 token、不加密密码、不访问网络或存储，
//! 随机性、落库与权限判定全部由服务端负责。

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::client::CreateShareRequest;
use crate::error::CloudApiError;
use crate::model::ShareLink;

/// 小写十六进制字符表；与内容协议的 etag 编码一致，避免引入额外依赖。
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 可选密码允许的最大字符数（按 Unicode 标量计数，中文同样算一个字符）。
const MAX_PASSWORD_CHARS: usize = 128;

/// 分享允许的最长有效期：10 年（365 × 24 × 3600 × 10）Unix 秒。
const MAX_EXPIRES_AFTER_SECS: i64 = 315_360_000;

/// 创建分享的响应（`POST /api/v1/docs/{uuid}/shares`，D134）。
///
/// `link` 是已落库的分享记录（只含 token 哈希），`token` 是本次生成的明文 URL
/// 安全 token。**明文 token 仅在创建响应出现一次**：调用方必须立即妥善保存，
/// 后续列举与撤销只能使用 [`ShareLink::token_hash`]，服务端不会再次返回明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedShare {
    /// 落库后的分享记录；`token_hash` 是明文 token 的 SHA-256 摘要。
    pub link: ShareLink,
    /// 明文 token（服务端生成 32 字节随机数的 64 位小写十六进制编码）。
    ///
    /// 不得写入日志、列表响应或本地状态文件；展示给用户后即视为一次性返回。
    pub token: String,
}

/// 计算分享 token 的 SHA-256 摘要，返回定长 64 位小写十六进制字符串。
///
/// 服务端只持久化该摘要（写入 [`ShareLink::token_hash`]），撤销时也用它定位链接；
/// 相同 `token` 恒定得到相同摘要，不同输入得到不同摘要。本函数只做哈希，不校验
/// token 的长度与字符集——入站合法性由 [`crate::ShareToken::new`] 负责。
///
/// 参数 `token` 为明文 URL 安全 token（按 UTF-8 字节参与哈希）；返回值为 32 字节
/// 摘要的小写十六进制编码，恒为 64 个 ASCII 字符。
#[must_use]
pub fn hash_share_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();

    // 高/低 4 位分别查表，不依赖 hex crate，并保证输出恒为小写（与 etag 同口径）。
    let mut hex = String::with_capacity(64);
    for byte in &digest {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

/// 校验创建分享请求的可选字段，通过时返回 `Ok(())`。
///
/// 约束（D134 / CLOUD-SPEC §6.1）：
/// - `password` 为 `Some` 时：不能是空串，字符数不超过 128，且不含控制字符
///   （Unicode `Cc` 类别，含 C0、DEL 与 C1）；
/// - `expires_at` 为 `Some` 时：必须严格大于 `now`，且不晚于
///   `now + 315360000` 秒（10 年）。
///
/// 参数 `req` 为客户端提交的请求，`now` 为服务端当前 Unix 秒。本函数是纯校验：
/// 不生成 token、不哈希密码、不访问存储；`None` 字段一律放行（无密码、永不过期）。
/// 当 `now` 接近 `i64::MAX` 导致上界溢出时，按数学上界大于任何可表示 i64 处理，
/// 即不再额外拒绝上界方向的值。
///
/// # Errors
/// 任一约束被违反时返回 [`CloudApiError::BadRequest`]（400），中文文案点明出错字段
/// （`password` 或 `expires_at`），便于 HTTP 层与用户定位问题。
pub fn validate_share_request(req: &CreateShareRequest, now: i64) -> Result<(), CloudApiError> {
    if let Some(password) = req.password.as_deref() {
        if password.is_empty() {
            return Err(CloudApiError::BadRequest(
                "password 不能为空字符串".to_owned(),
            ));
        }
        let char_count = password.chars().count();
        if char_count > MAX_PASSWORD_CHARS {
            return Err(CloudApiError::BadRequest(format!(
                "password 不能超过 {MAX_PASSWORD_CHARS} 个字符（当前 {char_count} 个）"
            )));
        }
        // 控制字符会干扰表单与日志渲染，整个 Cc 类别一律拒绝（包括 DEL 与 C1）。
        if password.chars().any(char::is_control) {
            return Err(CloudApiError::BadRequest(
                "password 不能包含控制字符".to_owned(),
            ));
        }
    }

    if let Some(expires_at) = req.expires_at {
        // 先排除等于或早于当前时间，再做减法，避免负数方向下溢。
        if expires_at <= now {
            return Err(CloudApiError::BadRequest(
                "expires_at 必须严格大于当前时间".to_owned(),
            ));
        }
        // checked_sub 为 None 表示差值超过 i64 上限，必然大于 10 年，同样拒绝。
        let within_limit = expires_at
            .checked_sub(now)
            .is_some_and(|delta| delta <= MAX_EXPIRES_AFTER_SECS);
        if !within_limit {
            return Err(CloudApiError::BadRequest(format!(
                "expires_at 不能晚于当前时间之后 {MAX_EXPIRES_AFTER_SECS} 秒（10 年）"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CreatedShare, MAX_EXPIRES_AFTER_SECS, MAX_PASSWORD_CHARS, hash_share_token,
        validate_share_request,
    };
    use crate::client::CreateShareRequest;
    use crate::error::CloudApiError;
    use crate::id::{DocUuid, UserId};
    use crate::model::{ShareLink, SharePermission};

    /// 辅助断言：必须是 400 且中文文案点明具体字段。
    fn assert_bad_request(err: &CloudApiError, field: &str) {
        assert!(
            matches!(err, CloudApiError::BadRequest(_)),
            "违规字段必须返回 BadRequest：{err}"
        );
        assert_eq!(err.status_code(), 400, "校验失败必须映射 400：{err}");
        assert!(
            err.to_string().contains(field),
            "错误文案必须指出违规字段 {field}：{err}"
        );
    }

    /// 构造一条最小分享记录，仅用于验证创建响应的 wire 形状。
    fn sample_link() -> ShareLink {
        ShareLink {
            token_hash: hash_share_token(&"a".repeat(64)),
            doc_uuid: DocUuid::new("doc-一").unwrap(),
            permission: SharePermission::View,
            password_hash: None,
            expires_at: None,
            revoked_at: None,
            view_count: 0,
            created_by: UserId::new("user-一").unwrap(),
        }
    }

    #[test]
    fn 哈希摘要确定且恒为小写十六进制() {
        // SHA-256("abc") 的标准测试向量，锁定算法与编码口径（不是自实现哈希）。
        let digest = hash_share_token("abc");
        assert_eq!(
            digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "token 摘要必须是 SHA-256 的小写十六进制：{digest}"
        );
        assert_eq!(
            digest,
            hash_share_token("abc"),
            "同一 token 必须得到相同摘要"
        );
        assert_eq!(digest.len(), 64, "摘要必须恒为 64 个字符：{digest}");
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "摘要必须只包含 0-9 与 a-f：{digest}"
        );
    }

    #[test]
    fn 不同token产生不同摘要且中文按字节参与哈希() {
        let left = hash_share_token(&"a".repeat(64));
        let right = hash_share_token(&"b".repeat(64));
        assert_ne!(left, right, "不同明文 token 必须得到不同摘要");
        assert_eq!(left.len(), 64, "摘要长度不随输入变化");
        assert_eq!(right.len(), 64, "摘要长度不随输入变化");
        assert_eq!(
            hash_share_token("中文 token"),
            hash_share_token("中文 token"),
            "含中文的 token 也必须确定性哈希"
        );
    }

    #[test]
    fn 创建响应仅序列化link与token两个字段() {
        let created = CreatedShare {
            link: sample_link(),
            token: "a".repeat(64),
        };
        let json = serde_json::to_string(&created).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object.len(), 2, "创建响应只能有 link/token：{json}");
        assert!(object.contains_key("link"), "创建响应必须含 link：{json}");
        assert!(
            object.contains_key("token"),
            "创建响应必须含明文 token：{json}"
        );
        assert_eq!(object["token"], created.token, "token 必须原样返回");
        assert!(object["link"].is_object(), "link 必须是 ShareLink 对象");
        let roundtrip: CreatedShare = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, created, "创建响应必须能 serde 往返");
    }

    #[test]
    fn 空密码与超长密码被拒绝且错误定位password() {
        let empty = CreateShareRequest {
            password: Some(String::new()),
            expires_at: None,
        };
        assert_bad_request(
            &validate_share_request(&empty, 1_700_000_000).unwrap_err(),
            "password",
        );

        // 按字符数而非字节数计数：129 个中文字符也应被拒绝。
        let too_long = CreateShareRequest {
            password: Some("密".repeat(MAX_PASSWORD_CHARS + 1)),
            expires_at: None,
        };
        let err = validate_share_request(&too_long, 1_700_000_000).unwrap_err();
        assert_bad_request(&err, "password");
        assert!(
            err.to_string().contains("129"),
            "文案应给出实际字符数：{err}"
        );

        let too_long_ascii = CreateShareRequest {
            password: Some("p".repeat(MAX_PASSWORD_CHARS + 1)),
            expires_at: None,
        };
        assert_bad_request(
            &validate_share_request(&too_long_ascii, 1_700_000_000).unwrap_err(),
            "password",
        );
    }

    #[test]
    fn 含控制字符的密码被拒绝() {
        for password in ["密\n码", "密\u{0000}码", "密\u{007f}码", "密\u{0085}码"] {
            let req = CreateShareRequest {
                password: Some(password.to_owned()),
                expires_at: None,
            };
            let err = validate_share_request(&req, 1_700_000_000).unwrap_err();
            assert_bad_request(&err, "password");
            assert!(
                err.to_string().contains("控制字符"),
                "文案必须指出控制字符：{err}"
            );
        }
    }

    #[test]
    fn 过去及等于当前时间的过期时间被拒绝() {
        let now = 1_700_000_000;
        for expires_at in [now - 1, now, now - 100_000] {
            let req = CreateShareRequest {
                password: None,
                expires_at: Some(expires_at),
            };
            assert_bad_request(
                &validate_share_request(&req, now).unwrap_err(),
                "expires_at",
            );
        }
    }

    #[test]
    fn 超过十年的过期时间被拒绝() {
        let now = 1_700_000_000;
        for expires_at in [now + MAX_EXPIRES_AFTER_SECS + 1, i64::MAX] {
            let req = CreateShareRequest {
                password: None,
                expires_at: Some(expires_at),
            };
            let err = validate_share_request(&req, now).unwrap_err();
            assert_bad_request(&err, "expires_at");
            assert!(
                err.to_string().contains("10 年"),
                "文案必须给出 10 年上界：{err}"
            );
        }
    }

    #[test]
    fn 合法请求通过校验且上界包含整十年() {
        let now = 1_700_000_000;
        let empty = CreateShareRequest::default();
        assert!(
            validate_share_request(&empty, now).is_ok(),
            "无密码且永不过期的请求必须放行"
        );

        let boundary = CreateShareRequest {
            password: Some("密".repeat(MAX_PASSWORD_CHARS)),
            expires_at: Some(now + MAX_EXPIRES_AFTER_SECS),
        };
        assert!(
            validate_share_request(&boundary, now).is_ok(),
            "128 字符密码与恰好 10 年后的过期时间都必须放行"
        );

        let shortest = CreateShareRequest {
            password: Some("密".to_owned()),
            expires_at: Some(now + 1),
        };
        assert!(
            validate_share_request(&shortest, now).is_ok(),
            "严格晚于当前时间一秒也必须放行"
        );
    }
}
