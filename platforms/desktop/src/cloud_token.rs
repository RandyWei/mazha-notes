//! 云空间会话令牌存储（D136 / `CLOUD-SPEC.md` §7.2）。
//!
//! macOS 使用系统钥匙串保存 token，`MAZHA_CLOUD_TOKEN` 环境变量只作为读取回退；
//! 其它平台直接使用环境变量。token 只在本模块内部流转，绝不写入 `settings.json`，
//! 也不拼进任何错误文案或日志。调用方必须先在 `cloud_gate` 确认进入 Cloud 模式，
//! Local-only 时不得构造 `CloudTokenStore`，避免读钥匙串/环境变量。

/// 未显式提供服务名时使用的默认反向域名服务标识。
const DEFAULT_SERVICE: &str = "icu.bughub.app.mazha";
/// 钥匙串服务名后缀：与应用其它钥匙串条目隔离。
const KEYCHAIN_SERVICE_SUFFIX: &str = ".cloud-token";
/// 钥匙串/环境变量共用的账户键；不含 token 值本身。
const TOKEN_ACCOUNT: &str = "mazha-cloud-session";
/// 非 macOS 平台与 macOS 回退读取使用的环境变量名。
const TOKEN_ENV_VAR: &str = "MAZHA_CLOUD_TOKEN";
/// Security.framework 的 `errSecItemNotFound`，用于把「条目不存在」视为幂等成功。
#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// 云空间 token 存储；`service` 为私有字段，决定钥匙串服务名。
pub struct CloudTokenStore {
    service: String,
}

impl CloudTokenStore {
    /// 以应用服务标识创建存储；空服务名回退到默认标识，首尾空白会被去掉。
    pub fn new(service: &str) -> Self {
        let trimmed = service.trim();
        let service = if trimmed.is_empty() {
            DEFAULT_SERVICE
        } else {
            trimmed
        };
        Self {
            service: service.to_string(),
        }
    }

    /// 读取 token：macOS 先查钥匙串，缺失时回退环境变量；其它平台只读环境变量。
    ///
    /// 本函数不返回错误：钥匙串被锁定、格式非法或环境变量缺失都按「无 token」
    /// 处理，让上层落到 `CloudGate::NeedsLogin`，不泄露任何凭据细节。
    pub fn load(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            let from_keychain = security_framework::passwords::generic_password(
                security_framework::passwords::PasswordOptions::new_generic_password(
                    &self.keychain_service(),
                    TOKEN_ACCOUNT,
                ),
            )
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|token| !token.trim().is_empty());
            from_keychain.or_else(load_env_token)
        }
        #[cfg(not(target_os = "macos"))]
        {
            load_env_token()
        }
    }

    /// 保存 token：macOS 写入钥匙串，其它平台写入进程环境变量。
    ///
    /// 错误文案只含中文说明与系统错误码，绝不包含 token 本身。
    pub fn save(&self, token: &str) -> Result<(), String> {
        if token.trim().is_empty() {
            return Err("云空间令牌不能为空".to_string());
        }
        #[cfg(target_os = "macos")]
        {
            security_framework::passwords::set_generic_password(
                &self.keychain_service(),
                TOKEN_ACCOUNT,
                token.as_bytes(),
            )
            .map_err(|err| format!("保存云空间令牌到系统钥匙串失败（错误码 {}）", err.code()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Rust 2024 起 set_var 为 unsafe：进程内其它线程可能同时读环境变量。
            // 这里只在用户显式登录路径调用，且写入的是令牌而非日志/设置文件。
            unsafe { std::env::set_var(TOKEN_ENV_VAR, token) };
            Ok(())
        }
    }

    /// 清除 token：macOS 删除钥匙串条目并清掉环境变量回退；其它平台清环境变量。
    ///
    /// 条目不存在按成功处理，便于「退出登录」重复调用；错误文案不含 token。
    pub fn clear(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let result = security_framework::passwords::delete_generic_password(
                &self.keychain_service(),
                TOKEN_ACCOUNT,
            );
            // 无论钥匙串删除结果如何都清掉回退变量，避免退出后仍能读到旧 token。
            clear_env_token();
            match result {
                Ok(()) => Ok(()),
                Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
                Err(err) => Err(format!(
                    "清除系统钥匙串中的云空间令牌失败（错误码 {}）",
                    err.code()
                )),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            clear_env_token();
            Ok(())
        }
    }

    /// 由应用服务名派生钥匙串服务名，避免与同应用其它条目冲突。
    fn keychain_service(&self) -> String {
        format!("{}{}", self.service, KEYCHAIN_SERVICE_SUFFIX)
    }
}

/// 读取环境变量 token；空白串按「未配置」处理。
fn load_env_token() -> Option<String> {
    std::env::var(TOKEN_ENV_VAR)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// 清除环境变量回退；`remove_var` 的 unsafe 理由同 `save`。
fn clear_env_token() {
    // Rust 2024：进程内并发读写环境变量可能触发 UB，仅用于显式退出登录路径。
    unsafe { std::env::remove_var(TOKEN_ENV_VAR) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 令牌存储键名与环境变量名符合约定() {
        let store = CloudTokenStore::new("  icu.bughub.app.mazha  ");
        assert_eq!(store.keychain_service(), "icu.bughub.app.mazha.cloud-token");
        assert_eq!(TOKEN_ACCOUNT, "mazha-cloud-session");
        assert_eq!(TOKEN_ENV_VAR, "MAZHA_CLOUD_TOKEN");

        // 空服务名回退到默认标识，测试只查私有键名，不触碰真实钥匙串/环境变量。
        let fallback = CloudTokenStore::new("   ");
        assert_eq!(
            fallback.keychain_service(),
            "icu.bughub.app.mazha.cloud-token"
        );
    }
}
