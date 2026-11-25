//! 本地账号密码与凭证安全原语（D130 / D123）。
//!
//! 密码使用带随机盐的 Argon2id；token / 设备短码是高熵随机值，只存 SHA-256 摘要。
//! 不接 OIDC，不复用旧 Bearer 工作区 token。

use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use crate::error::{CloudError, Result};
use crate::model::{Credential, CredentialKind, new_id, new_opaque_token, now_secs};

/// 一次性签发的凭证：明文只出现在响应里，调用方负责立即落哈希。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedCredential {
    /// 返回给客户端一次的 token 明文。
    pub token: String,
    /// 待入库的凭证记录（仅含 token_hash）。
    pub credential: Credential,
}

/// 用 Argon2id + 随机盐生成密码哈希串（PHC 格式）。
pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| CloudError::Credential(error.to_string()))?;
    Ok(hash.to_string())
}

/// 校验密码；任何解析/哈希错误都等同于密码错误，不区分原因。
pub fn verify_password(password: &str, stored_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 对高熵 token 计算 SHA-256 摘要；返回小写十六进制。
///
/// token 是不可猜测的随机值，SHA-256 足够；密码则必须走 `hash_password` 的慢哈希。
pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 生成 32 字节 `OsRng` 随机值的 64 位小写十六进制编码。
///
/// 只供分享 token 与 cookie MAC 密钥使用：两者都是高熵随机值，十六进制编码后
/// URL 安全且熵为 256 bit，满足 `ShareToken::new` 的长度与熵约束。明文不得写库、
/// 不得进日志；入库前必须先做 SHA-256 摘要（cookie 密钥则只留在进程内存中）。
fn new_random_hex() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut encoded = String::with_capacity(64);
    for byte in bytes {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded
}

/// 生成分享链接明文 token：32 字节随机数 → 64 位小写十六进制（URL 安全）。
///
/// token 明文只在创建响应里出现一次；服务端只存 `hash_share_token(token)` 的结果，
/// 审计与日志一律不得记录明文。绝密性来自随机性，不依赖调用方保密 URL 以外的信息。
pub fn new_share_token() -> String {
    new_random_hex()
}

/// 生成分享密码 cookie 的 MAC 密钥（进程内随机）。
///
/// 同样只使用 32 字节 `OsRng` 随机值；密钥仅驻留进程内存，不写库、不写设置文件、
/// 不写日志。缺省进程内随机会在重启后使旧 cookie 失效，这是契约接受的安全取舍。
pub fn new_share_secret() -> String {
    new_random_hex()
}

/// 设备短码归一化：去空白并统一大写，避免输入格式差异导致换票失败。
pub fn normalize_code(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

/// 生成 6 位设备授权短码；短码本身不是凭证，摘要才入库。
pub fn new_device_code() -> String {
    let mut bytes = [0_u8; 6];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|byte| char::from_digit(u32::from(*byte) % 10, 10).unwrap_or('0'))
        .collect()
}

/// 签发 session / device / pat 凭证；明文只返回一次。
pub fn issue_credential(
    user_id: &str,
    kind: CredentialKind,
    scopes: &[&str],
    ttl_seconds: Option<i64>,
) -> IssuedCredential {
    let token = new_opaque_token();
    let now = now_secs();
    IssuedCredential {
        token: token.clone(),
        credential: Credential {
            credential_id: new_id(),
            user_id: user_id.to_owned(),
            token_hash: hash_token(&token),
            kind,
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            expires_at: ttl_seconds.map(|ttl| now.saturating_add(ttl)),
            revoked_at: None,
            created_at: now,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        hash_password, hash_token, issue_credential, new_device_code, new_share_secret,
        new_share_token, normalize_code, verify_password,
    };
    use crate::model::CredentialKind;

    /// 错误密码必须被拒绝，正确密码通过。
    #[test]
    fn password_hash_verifies_only_correct_password() {
        let hash = hash_password("码札-secret-2026").expect("密码哈希应成功");
        assert!(verify_password("码札-secret-2026", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("", &hash));
    }

    /// 密码哈希串不能包含明文，且两次哈希因随机盐不同。
    #[test]
    fn password_hash_never_contains_plaintext() {
        let first = hash_password("plain-password").expect("密码哈希应成功");
        let second = hash_password("plain-password").expect("密码哈希应成功");
        assert!(!first.contains("plain-password"));
        assert_ne!(first, second);
        assert!(first.starts_with("$argon2"));
    }

    /// token 摘要不可逆且不含明文。
    #[test]
    fn token_hash_is_not_plaintext() {
        let token = "a".repeat(64);
        let hash = hash_token(&token);
        assert_ne!(hash, token);
        assert!(!hash.contains(&token));
        assert_eq!(hash.len(), 64);
        assert_eq!(hash, hash_token(&token));
    }

    /// 签发凭证只把哈希放进记录。
    #[test]
    fn issued_credential_stores_only_hash() {
        let issued = issue_credential("user-1", CredentialKind::Pat, &["spaces:read"], Some(60));
        assert_eq!(issued.credential.kind, CredentialKind::Pat);
        assert_ne!(issued.credential.token_hash, issued.token);
        assert!(!issued.credential.token_hash.contains(&issued.token));
        assert!(issued.credential.expires_at.is_some());
    }

    /// 分享 token 与 cookie 密钥都是 64 位小写十六进制，且两次生成互不相同。
    #[test]
    fn share_token_and_secret_are_url_safe_and_high_entropy() {
        let token = new_share_token();
        let secret = new_share_secret();
        for value in [&token, &secret] {
            assert_eq!(value.len(), 64);
            assert!(
                value
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            );
        }
        assert_ne!(token, new_share_token());
        assert_ne!(secret, new_share_secret());
        assert!(!token.contains(&secret));
    }

    /// 设备短码为 6 位数字，输入空白/大小写可归一。
    #[test]
    fn device_code_is_six_digits_and_normalized() {
        let code = new_device_code();
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|ch| ch.is_ascii_digit()));
        assert_eq!(normalize_code(&format!("  {code} ")), code);
    }
}
