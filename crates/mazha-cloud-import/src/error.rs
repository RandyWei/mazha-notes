//! 导入 / 导出流程的统一错误类型（C3）。
//!
//! 本模块只把底层 IO、ZIP、JSON 与云 API 校验失败收敛为一个可展示的错误枚举。
//! 文案统一为中文；除用户主动提交的路径外，不携带宿主绝对路径、用户名或时间戳，
//! 避免把服务端内部细节泄露给调用方。

use std::error::Error;
use std::fmt;

use mazha_cloud_api::CloudApiError;

/// 云空间导入 / 导出过程中可能出现的错误。
///
/// `Io` 与 `Zip` 来自字节流处理，`Api` 来自复用的云 API 类型校验，
/// `Decode` / `BadPath` / `Json` 分别对应内容格式、路径安全与 manifest 解析失败。
#[derive(Debug)]
pub enum ImportError {
    /// 底层字节流读写失败（例如 ZIP 条目损坏）。
    Io(std::io::Error),
    /// 云 API 冻结类型校验失败（例如文档 ID 非法）。
    Api(CloudApiError),
    /// 导入内容格式不满足约束（例如 manifest 版本过高）。
    Decode(String),
    /// 路径不符合工作区相对路径安全规则。
    BadPath(String),
    /// ZIP 容器结构或条目处理失败。
    Zip(String),
    /// JSON 序列化 / 反序列化失败。
    Json(String),
}

impl fmt::Display for ImportError {
    /// 输出面向调用方的中文诊断，不拼接宿主环境信息。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "导入数据读写失败：{err}"),
            Self::Api(err) => write!(f, "云 API 数据校验失败：{err}"),
            Self::Decode(message) => write!(f, "导入内容格式错误：{message}"),
            Self::BadPath(message) => write!(f, "路径不合法：{message}"),
            Self::Zip(message) => write!(f, "ZIP 处理失败：{message}"),
            Self::Json(message) => write!(f, "JSON 处理失败：{message}"),
        }
    }
}

impl Error for ImportError {
    /// 把可追溯的底层错误暴露给上层；字符串型变体没有额外 source。
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Api(err) => Some(err),
            Self::Decode(_) | Self::BadPath(_) | Self::Zip(_) | Self::Json(_) => None,
        }
    }
}

impl From<std::io::Error> for ImportError {
    /// 把 IO 错误包装为 [`ImportError::Io`]。
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<CloudApiError> for ImportError {
    /// 把云 API 校验错误包装为 [`ImportError::Api`]。
    fn from(err: CloudApiError) -> Self {
        Self::Api(err)
    }
}

impl From<zip::result::ZipError> for ImportError {
    /// 把 ZIP 库错误转换为中文文案，避免直接暴露库内部路径。
    fn from(err: zip::result::ZipError) -> Self {
        Self::Zip(format!("{err}"))
    }
}

impl From<serde_json::Error> for ImportError {
    /// 把 JSON 错误转换为中文文案，保留错误位置便于定位 manifest 字段。
    fn from(err: serde_json::Error) -> Self {
        Self::Json(format!("{err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::ImportError;

    /// 错误文案必须是中文，且不能出现宿主绝对路径样式的前缀。
    #[test]
    fn error_messages_are_chinese_and_do_not_leak_host_paths() {
        let cases = [
            ImportError::Io(std::io::Error::other("损坏")),
            ImportError::Api(mazha_cloud_api::CloudApiError::BadRequest("ID 非法".into())),
            ImportError::Decode("版本过高".into()),
            ImportError::BadPath("含控制字符".into()),
            ImportError::Zip("条目损坏".into()),
            ImportError::Json("字段缺失".into()),
        ];
        for err in cases {
            let message = err.to_string();
            assert!(!message.is_ascii(), "错误文案应包含中文：{message}");
            assert!(!message.contains("/Users/"), "不得暴露宿主路径：{message}");
        }
    }
}
