//! 码札云空间的同步 HTTP 传输层（C6 / D136）。
//!
//! 本 crate 把传输无关的 [`mazha_cloud_api::CloudClient`] 映射到
//! `/api/v1/*` 路由：只依赖同步 `ureq`，不引入 async runtime、GUI、全局状态或
//! 文件 IO。Bearer token 与幂等键只写进请求头，绝不拼进 URL 或错误文案/日志。
//! Local-only 模式下上层不得构造本类型（见 `CLOUD-SPEC.md` §7.2）。

mod client;

pub use client::HttpClient;

use mazha_cloud_api::CloudApiError;
use serde::de::DeserializeOwned;
use std::io::Read;

/// 统一错误响应体：`{"error":{"code","message"}}`（CLOUD-SPEC §4.4）。
#[derive(Debug, serde::Deserialize)]
struct ErrorEnvelope {
    /// 服务端错误对象。
    error: ErrorDetail,
}

/// 错误对象；状态码才是冻结映射的依据，`code` 只用于服务端诊断不在此保存。
#[derive(Debug, serde::Deserialize)]
struct ErrorDetail {
    /// 面向用户的中文诊断文案。
    #[serde(default)]
    message: String,
}

/// 把 HTTP 状态码与错误响应体翻译为冻结的客户端错误（纯函数）。
///
/// 410 一律按 404 处理：客户端不泄露资源曾经存在过；5xx 与无法识别的状态
/// 归为客户端专用 `Transport`（503），避免把服务端内部错误暴露给 UI。
fn map_error(status: u16, body: &str) -> CloudApiError {
    let parsed: Option<ErrorEnvelope> = serde_json::from_str(body).ok();
    let message = parsed
        .map(|envelope| envelope.error.message)
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "服务端未返回诊断信息".to_owned());
    match status {
        401 => CloudApiError::Unauthorized(message),
        403 => CloudApiError::Forbidden,
        404 | 410 => CloudApiError::NotFound,
        409 => CloudApiError::Conflict(message),
        413 => CloudApiError::PayloadTooLarge(message),
        429 => CloudApiError::RateLimited(message),
        500..=599 => CloudApiError::Transport(format!("服务端错误（HTTP {status}）：{message}")),
        _ => CloudApiError::BadRequest(message),
    }
}

/// 解析 ureq 错误：状态响应按冻结表映射，传输错误统一为 503 客户端诊断。
///
/// `error` 只用于拼写诊断，绝不携带请求 URL、token 或请求体内容，避免凭据
/// 被拼进错误字符串。
fn map_ureq_error(error: ureq::Error) -> CloudApiError {
    match error {
        ureq::Error::Status(status, response) => {
            let body = response.into_string().unwrap_or_default();
            map_error(status, &body)
        }
        ureq::Error::Transport(_) => {
            CloudApiError::Transport("网络请求失败，请检查服务地址与网络连通性".to_owned())
        }
    }
}

/// 发送 JSON 请求并把响应体反序列化为目标类型；空响应体视为成功。
fn send_json<T: DeserializeOwned>(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    token: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<&[u8]>,
) -> Result<T, CloudApiError> {
    let text = send_text(agent, method, url, token, idempotency_key, body)?;
    if text.is_empty() {
        // 无响应体的写端点（delete/logout 等）由调用方使用 Unit 目标。
        return serde_json::from_str("null").map_err(|_| decode_error());
    }
    serde_json::from_str(&text).map_err(|_| decode_error())
}

/// 发送 HTTP 请求并返回原始响应文本，统一处理头、状态码与传输错误。
fn send_text(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    token: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<&[u8]>,
) -> Result<String, CloudApiError> {
    let mut request = agent.request(method, url);
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    if let Some(key) = idempotency_key {
        request = request.set("Idempotency-Key", key);
    }
    let response = match body {
        Some(bytes) => request
            .set("Content-Type", "application/json")
            .send_bytes(bytes)
            .map_err(map_ureq_error)?,
        None => request.call().map_err(map_ureq_error)?,
    };
    response
        .into_string()
        .map_err(|_| CloudApiError::Transport("响应体解码失败".to_owned()))
}

/// 发送不关心响应体的写请求（删除/注销/幂等写）；只检查状态码与传输错误。
fn send_unit(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    token: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<(), CloudApiError> {
    let mut request = agent.request(method, url);
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    if let Some(key) = idempotency_key {
        request = request.set("Idempotency-Key", key);
    }
    let _ = request.call().map_err(map_ureq_error)?;
    Ok(())
}

/// 发送返回二进制字节的请求（导出端点）；状态码映射与 JSON 端点完全一致。
fn send_raw(agent: &ureq::Agent, url: &str, token: Option<&str>) -> Result<Vec<u8>, CloudApiError> {
    let mut request = agent.request("GET", url);
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let response = request.call().map_err(map_ureq_error)?;
    let mut reader = response.into_reader();
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| CloudApiError::Transport("响应字节流读取失败".to_owned()))?;
    Ok(bytes)
}

/// JSON 解码失败的统一诊断，不回显响应内容（可能含用户数据）。
fn decode_error() -> CloudApiError {
    CloudApiError::Transport("响应不是合法的 JSON".to_owned())
}

#[cfg(test)]
mod tests {
    use super::map_error;
    use mazha_cloud_api::CloudApiError;

    #[test]
    fn 状态码映射到冻结错误且410按不存在处理() {
        let body = r#"{"error":{"code":"gone","message":"链接已撤销"}}"#;
        assert_eq!(map_error(410, body), CloudApiError::NotFound);
        assert_eq!(map_error(404, body), CloudApiError::NotFound);
        assert_eq!(
            map_error(400, body),
            CloudApiError::BadRequest("链接已撤销".to_owned())
        );
        assert_eq!(map_error(403, body), CloudApiError::Forbidden);
        assert_eq!(
            map_error(413, body),
            CloudApiError::PayloadTooLarge("链接已撤销".to_owned())
        );
        assert_eq!(
            map_error(429, body),
            CloudApiError::RateLimited("链接已撤销".to_owned())
        );
        assert_eq!(CloudApiError::Transport("x".into()).status_code(), 503);
    }

    #[test]
    fn 非法错误体使用安全默认文案() {
        assert_eq!(
            map_error(500, "not json"),
            CloudApiError::Transport("服务端错误（HTTP 500）：服务端未返回诊断信息".to_owned())
        );
    }

    #[test]
    fn 客户端传输错误为503且文案不含凭据() {
        let error = CloudApiError::Transport("网络请求失败，请检查服务地址与网络连通性".to_owned());
        assert_eq!(error.status_code(), 503);
        assert!(!error.to_string().contains("Bearer"));
    }
}
