//! 云空间运行时门控（D136 / `CLOUD-SPEC.md` §7.2）。
//!
//! 本模块只做纯判定与中文文案，不持有任何云对象、不访问文件系统。
//! **硬约束**：`CloudGate::LocalOnly` 时上层不得构造 `HttpClient`、
//! `CloudSession`、`CloudLocal` 或 `CloudTokenStore`，也不得读取系统钥匙串、
//! 环境变量或产生任何云状态文件/云 UI。换句话说，空地址分支必须在一开始
//! 就短路，不能把 `has_token` 当成「可以探测凭据」的信号；`has_token` 只应由
//! 已经确认进入 Cloud 模式的上层路径传入。

/// 云空间三态：仅本地 / 已配置但未登录 / 已连接。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudGate {
    /// 未配置服务地址：完全本地模式，零云活动（默认态）。
    #[default]
    LocalOnly,
    /// 已配置服务地址但尚无令牌：只显示登录入口，不进入半云态。
    NeedsLogin,
    /// 已配置服务地址且已有令牌：允许云侧栏与云命令。
    Connected,
}

/// 由服务地址与是否已有令牌判定三态；空/纯空白 URL 恒为 `LocalOnly`。
///
/// 这是 `const fn`，调用方无需任何运行时上下文。注意：本函数**不读取**令牌，
/// `has_token` 必须由上层在非 Local-only 分支中自行取得；Local-only 分支不得
/// 构造 `HttpClient`/`CloudSession`/`CloudLocal`/`CloudTokenStore`，也不得读
/// 钥匙串或环境变量（见模块级硬约束）。
pub const fn cloud_gate(server_url: &str, has_token: bool) -> CloudGate {
    if is_blank(server_url) {
        return CloudGate::LocalOnly;
    }
    if has_token {
        CloudGate::Connected
    } else {
        CloudGate::NeedsLogin
    }
}

/// 中文状态栏文案：本地模式 / 未登录 / 已连接（可附离线队列条数）。
///
/// Local-only 文案刻意不出现「云」字，避免本地模式暴露云入口或配置提示；
/// `outbox_count` 仅在已连接时展示，表示等待推送的离线编辑条数。
pub fn cloud_status_text(gate: CloudGate, outbox_count: usize) -> String {
    match gate {
        CloudGate::LocalOnly => "仅本地模式".to_string(),
        CloudGate::NeedsLogin => "云空间未登录：请登录云空间".to_string(),
        CloudGate::Connected if outbox_count == 0 => "云空间已连接".to_string(),
        CloudGate::Connected => format!("云空间已连接（离线队列 {outbox_count} 条）"),
    }
}

/// `const` 版本的空白串判定：URL 配置只需识别 ASCII 空白（含换行/制表符）。
const fn is_blank(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_whitespace() {
            return false;
        }
        index += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 空地址与纯空白地址恒为仅本地模式() {
        assert_eq!(cloud_gate("", false), CloudGate::LocalOnly);
        assert_eq!(cloud_gate("", true), CloudGate::LocalOnly);
        assert_eq!(cloud_gate("   ", false), CloudGate::LocalOnly);
        assert_eq!(cloud_gate("\t\n\r ", true), CloudGate::LocalOnly);
    }

    #[test]
    fn 已配置地址按令牌有无区分待登录与已连接() {
        let url = "https://cloud.example.com";
        assert_eq!(cloud_gate(url, false), CloudGate::NeedsLogin);
        assert_eq!(cloud_gate(url, true), CloudGate::Connected);
    }

    #[test]
    fn 中文状态栏文案随三态与离线队列变化() {
        assert_eq!(cloud_status_text(CloudGate::LocalOnly, 9), "仅本地模式");
        assert_eq!(
            cloud_status_text(CloudGate::NeedsLogin, 3),
            "云空间未登录：请登录云空间"
        );
        assert_eq!(cloud_status_text(CloudGate::Connected, 0), "云空间已连接");
        assert_eq!(
            cloud_status_text(CloudGate::Connected, 3),
            "云空间已连接（离线队列 3 条）"
        );
    }
}
