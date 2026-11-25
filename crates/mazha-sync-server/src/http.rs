//! 同步 HTTP 适配层（D100，契约见 `docs/SYNC-SPEC.md` §7.4.3）。
//!
//! `handle_request` 是纯映射函数：HTTP 头/体 → `SyncService` 调用 → wire 字节响应，
//! 便于不启监听端口也能做契约测试。`run_server` 用 `tiny_http` 把它挂到真实 socket，
//! 保持阻塞式同步风格（D24），不引入 async runtime；TLS 由反向代理终结。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc::Receiver};
use std::thread;
use std::time::Duration;

use mazha_sync::SyncErrorCode;
use mazha_sync::SyncMessage;
use mazha_sync::TransportError;
use mazha_sync::WorkspaceId;
use mazha_sync::wire::{
    MAX_FRAME_BYTES, WireError, decode_message, decode_snapshot_request, encode_message,
};
use mazha_sync_ws::{
    SUBSCRIBE_PATH, SyncEvent, UpgradeRequest, WsFrame, accept_key, encode_event_json,
    encode_ws_frame, validate_upgrade, workspace_from_subscribe_path,
};

use crate::service::{SyncService, error_payload};
use crate::store::SyncStore;

/// 同步帧的 Content-Type；`batch_id`/游标/身份只在 wire 信封内，不放 HTTP header。
pub const CONTENT_TYPE: &str = "application/x-mazha-sync+wire";

/// 单个 POST 请求体上限：与 wire 单帧上限一致（8 MiB），防止超长/半截 body 独占请求循环。
pub const MAX_HTTP_BODY_BYTES: usize = MAX_FRAME_BYTES;

/// 并发 WS 订阅上限：超限不再升级，避免反复重连累积事件线程与订阅。
pub const MAX_CONCURRENT_SUBSCRIPTIONS: usize = 64;

/// 订阅心跳间隔： recv 超时后发一个空 Ping 帧探测连接是否仍存活。
const SUBSCRIBE_HEARTBEAT: Duration = Duration::from_secs(15);

/// 纯函数：校验第 5 条订阅路由的 Upgrade 请求，返回 `(workspace, Sec-WebSocket-Accept)`。
///
/// 不启端口、不碰鉴权；鉴权与窗口注册由 `serve` 之后完成。既有四路由的
/// `handle_request` 分支保持不变（D108 additive 边界）。
///
/// # Errors
/// 握手头非法、workspace query 非法或 Accept 计算失败时返回订阅错误。
pub fn subscribe_handshake(
    request: &UpgradeRequest<'_>,
) -> Result<(String, String), mazha_sync_ws::SubscriptionError> {
    let valid = validate_upgrade(request)?;
    let workspace = workspace_from_subscribe_path(&valid.path)?;
    let accept = accept_key(&valid.key)?;
    Ok((workspace, accept))
}

/// 与传输无关的 HTTP 请求视图：由具体 HTTP 库填充，再交给 `handle_request`。
#[derive(Debug, Clone, Copy)]
pub struct HttpRequest<'a> {
    /// HTTP 方法，只接受 `POST`。
    pub method: &'a str,
    /// 请求路径，四个固定端点之一。
    pub path: &'a str,
    /// `Authorization` 头原文（`Bearer <token>`）。
    pub authorization: Option<&'a str>,
    /// `Content-Type` 头原文。
    pub content_type: Option<&'a str>,
    /// 请求体：完整的 wire 帧字节。
    pub body: &'a [u8],
}

/// 最小化 HTTP 响应：状态码 + wire 字节体（Content-Type 恒为 [`CONTENT_TYPE`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 响应体（成功为对应应答消息，失败为 `SyncMessage::Error`）。
    pub body: Vec<u8>,
}

/// WS 订阅并发计数器：握手成功后抢名额，名额析构时归还（含线程创建失败路径）。
#[derive(Debug)]
struct SubscriptionLimiter {
    /// 当前活跃订阅数。
    active: AtomicUsize,
    /// 允许的最大并发订阅数（测试可用小值）。
    limit: usize,
}

impl SubscriptionLimiter {
    /// 构造带指定上限的计数器。
    fn new(limit: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            limit,
        }
    }

    /// 尝试占一个名额；CAS 保证并发握手不会同时越过上限。
    fn try_acquire(self: &Arc<Self>) -> Option<SubscriptionPermit> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= self.limit {
                return None;
            }
            match self.active.compare_exchange_weak(
                current,
                current.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(SubscriptionPermit {
                        limiter: Arc::clone(self),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// 只读当前活跃数（仅单测断言计数归还是否准确）。
    #[cfg(test)]
    fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

/// 一个 WS 订阅名额；`Drop` 即归还，覆盖正常退出与 `spawn` 失败。
#[derive(Debug)]
struct SubscriptionPermit {
    /// 归还名额的目标计数器。
    limiter: Arc<SubscriptionLimiter>,
}

impl Drop for SubscriptionPermit {
    fn drop(&mut self) {
        // 计数只减不增到负数：每个 permit 只用 CAS 成功创建一次，Drop 也只调用一次。
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 请求体读取失败原因：超限可回显中文原因，IO 错误只记日志避免泄漏内部信息。
#[derive(Debug)]
enum BodyReadError {
    /// 实际读取字节数超过上限。
    TooLarge,
    /// 底层读失败（连接中断等）。
    Io(String),
}

/// 有界读取 POST 请求体：最多读 `limit + 1` 字节，多出的 1 字节只用于判定超限。
fn read_body_with_limit(reader: &mut dyn Read, limit: usize) -> Result<Vec<u8>, BodyReadError> {
    let allowed = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    let mut body = Vec::new();
    let read = reader
        .take(allowed)
        .read_to_end(&mut body)
        .map_err(|error| BodyReadError::Io(error.to_string()))?;
    if read > limit {
        return Err(BodyReadError::TooLarge);
    }
    Ok(body)
}

/// 预检 `Content-Length`：声明超限直接回 400，连超限 body 都不读。
///
/// `Transfer-Encoding: chunked` 时 tiny_http 忽略 Content-Length，这里同样跳过预检，
/// 由 [`read_body_with_limit`] 在读取阶段兜底。
fn declared_body_length(incoming: &tiny_http::Request) -> Option<usize> {
    if incoming
        .headers()
        .iter()
        .any(|header| header.field.equiv("Transfer-Encoding"))
    {
        return None;
    }
    incoming
        .headers()
        .iter()
        .find(|header| header.field.equiv("Content-Length"))
        .and_then(|header| header.value.as_str().parse::<usize>().ok())
}

/// 把协议错误码映射为 HTTP 状态码（§7.4.3）。
#[must_use]
pub const fn status_for(code: SyncErrorCode) -> u16 {
    match code {
        SyncErrorCode::InvalidRequest | SyncErrorCode::BadFrame | SyncErrorCode::BadMetadata => 400,
        SyncErrorCode::Unauthorized => 401,
        SyncErrorCode::CursorTooOld | SyncErrorCode::SnapshotRequired => 409,
        SyncErrorCode::Internal => 500,
    }
}

/// 构造错误响应：错误码决定状态码，响应体统一是 wire `Error` 消息。
fn error_response(error: &TransportError) -> HttpResponse {
    let payload = error_payload(error);
    let status = status_for(payload.code);
    // 错误载荷只含小字段，编码不会超过帧上限；保留兜底避免 panic。
    let body = encode_message(&SyncMessage::Error(payload)).unwrap_or_default();
    HttpResponse { status, body }
}

/// wire 解码失败统一映射为 400 / BadFrame，避免把字节错误泄漏成 500。
fn wire_error_response(error: &WireError) -> HttpResponse {
    error_response(&TransportError::server(
        SyncErrorCode::BadFrame,
        format!("wire 解码失败：{error}"),
    ))
}

/// 固定错误响应：路径/方法/Content-Type 不符时返回 400 InvalidRequest。
fn invalid_request(message: &str) -> HttpResponse {
    error_response(&TransportError::server(
        SyncErrorCode::InvalidRequest,
        message,
    ))
}

/// 编码成功应答；编码失败属于服务端内部问题（帧超大等）。
fn ok_response(message: &SyncMessage) -> HttpResponse {
    match encode_message(message) {
        Ok(body) => HttpResponse { status: 200, body },
        Err(error) => error_response(&TransportError::server(
            SyncErrorCode::Internal,
            format!("应答编码失败：{error}"),
        )),
    }
}

/// 纯函数式 HTTP 分发：不依赖监听 socket，便于契约测试。
///
/// 四个端点全部为 `POST /sync/v0/{hello,pull,push,snapshot}`；请求体是 wire 帧，
/// 只有 `Authorization: Bearer` 一个额外 header（见 §7.4.3）。
pub fn handle_request<S: SyncStore>(
    service: &SyncService<S>,
    request: &HttpRequest<'_>,
) -> HttpResponse {
    if request.method != "POST" {
        return invalid_request("同步端点只接受 POST");
    }
    if request.content_type != Some(CONTENT_TYPE) {
        return invalid_request("Content-Type 必须是 application/x-mazha-sync+wire");
    }
    let token = request.authorization.and_then(crate::auth::bearer_token);
    match request.path {
        "/sync/v0/hello" => match decode_message(request.body) {
            Ok(SyncMessage::Hello(req)) => match service.hello(&req, token) {
                Ok(ack) => ok_response(&SyncMessage::HelloAck(ack)),
                Err(error) => error_response(&error),
            },
            Ok(_) => invalid_request("hello 端点收到其它消息种类"),
            Err(error) => wire_error_response(&error),
        },
        "/sync/v0/pull" => match decode_message(request.body) {
            Ok(SyncMessage::Pull(req)) => match service.pull(&req, token) {
                Ok(response) => ok_response(&SyncMessage::PullResponse(response)),
                Err(error) => error_response(&error),
            },
            Ok(_) => invalid_request("pull 端点收到其它消息种类"),
            Err(error) => wire_error_response(&error),
        },
        "/sync/v0/push" => match decode_message(request.body) {
            Ok(SyncMessage::Push(req)) => match service.push(&req, token) {
                Ok(ack) => ok_response(&SyncMessage::PushAck(ack)),
                Err(error) => error_response(&error),
            },
            Ok(_) => invalid_request("push 端点收到其它消息种类"),
            Err(error) => wire_error_response(&error),
        },
        "/sync/v0/snapshot" => match decode_snapshot_request(request.body) {
            Ok(req) => match service.snapshot_request(&req, token) {
                Ok(payload) => ok_response(&SyncMessage::Snapshot(payload)),
                Err(error) => error_response(&error),
            },
            Err(error) => wire_error_response(&error),
        },
        _ => invalid_request("未知的同步端点"),
    }
}

/// 在给定 listener 上阻塞服务（测试可用 `127.0.0.1:0` 的临时端口）。
///
/// WS 并发上限取 [`MAX_CONCURRENT_SUBSCRIPTIONS`]，心跳间隔取 `SUBSCRIBE_HEARTBEAT`。
///
/// # Errors
/// 创建 `tiny_http::Server`、读取请求体或写回响应失败时返回错误字符串。
///
/// # Panics
/// 固定的 `Content-Type` 头是合法 ASCII，构造失败属于实现 bug，直接 panic 以便尽早暴露。
pub fn serve<S: SyncStore>(service: &SyncService<S>, listener: TcpListener) -> Result<(), String> {
    serve_with_config(
        service,
        listener,
        MAX_CONCURRENT_SUBSCRIPTIONS,
        SUBSCRIBE_HEARTBEAT,
    )
}

/// 带可配置订阅上限/心跳的 `serve` 主体：仅 crate 内使用，便于本地端口测试小上限。
fn serve_with_config<S: SyncStore>(
    service: &SyncService<S>,
    listener: TcpListener,
    max_subscriptions: usize,
    heartbeat: Duration,
) -> Result<(), String> {
    // 复用调用方已绑定的 listener：测试可先取 local_addr() 再起线程，端口不竞争。
    let server = tiny_http::Server::from_listener(listener, None)
        .map_err(|error| format!("启动 HTTP 服务失败：{error}"))?;
    // 计数器随服务生命周期存在；每个 WS 名额由 RAII 守卫在线程退出时归还。
    let subscriptions = Arc::new(SubscriptionLimiter::new(max_subscriptions));
    for mut incoming in server.incoming_requests() {
        let method = incoming.method().to_string();
        let path = incoming.url().to_owned();
        let authorization = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Authorization"))
            .map(|header| header.value.as_str().to_owned());
        let content_type = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Content-Type"))
            .map(|header| header.value.as_str().to_owned());
        let upgrade = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Upgrade"))
            .map(|header| header.value.as_str().to_owned());
        let connection = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Connection"))
            .map(|header| header.value.as_str().to_owned());
        let ws_key = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Sec-WebSocket-Key"))
            .map(|header| header.value.as_str().to_owned());
        let ws_version = incoming
            .headers()
            .iter()
            .find(|header| header.field.equiv("Sec-WebSocket-Version"))
            .map(|header| header.value.as_str().to_owned());

        // D108 第 5 条路由：GET Upgrade 在读取 body 之前接管，避免影响既有 POST 四路由。
        if method == "GET" && path.split('?').next() == Some(SUBSCRIBE_PATH) {
            serve_subscription(
                service,
                incoming,
                &path,
                authorization.as_deref(),
                upgrade.as_deref(),
                connection.as_deref(),
                ws_key.as_deref(),
                ws_version.as_deref(),
                &subscriptions,
                heartbeat,
            );
            continue;
        }

        // 先按 Content-Length 预检：声明超限就直接回 400，不碰可能很慢/半截的 body。
        if declared_body_length(&incoming).is_some_and(|len| len > MAX_HTTP_BODY_BYTES) {
            respond_bad_request(
                incoming,
                format!("请求体超过 {MAX_HTTP_BODY_BYTES} 字节上限"),
            );
            continue;
        }
        let body = match read_body_with_limit(incoming.as_reader(), MAX_HTTP_BODY_BYTES) {
            Ok(body) => body,
            Err(BodyReadError::TooLarge) => {
                // 超限只回中文原因，不把半截 body 交给 wire 解码或业务层。
                respond_bad_request(
                    incoming,
                    format!("请求体超过 {MAX_HTTP_BODY_BYTES} 字节上限"),
                );
                continue;
            }
            Err(BodyReadError::Io(error)) => {
                // 读失败无法给出可信 wire 应答；仅记日志，回一个不含内部细节的文本响应。
                eprintln!("读取同步请求体失败：{error}");
                respond_bad_request(incoming, "请求体读取失败或连接中断".to_owned());
                continue;
            }
        };
        let response = handle_request(
            service,
            &HttpRequest {
                method: &method,
                path: &path,
                authorization: authorization.as_deref(),
                content_type: content_type.as_deref(),
                body: &body,
            },
        );
        let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], CONTENT_TYPE.as_bytes())
            .expect("固定 Content-Type 是合法 ASCII");
        let outgoing = tiny_http::Response::from_data(response.body)
            .with_status_code(tiny_http::StatusCode(response.status))
            .with_header(header);
        if let Err(error) = incoming.respond(outgoing) {
            // 客户端可能已断开；服务端状态未因此改变，继续处理下一请求。
            eprintln!("写回同步响应失败：{error}");
        }
    }
    Ok(())
}

/// 接管第 5 条 GET Upgrade 路由：握手校验 → 鉴权登记 → 抢并发名额 → 独立线程推送事件帧。
///
/// 既有四路由仍走 `handle_request`；这里不读 body、不改 `HttpResponse`，失败只回文本错误。
/// 升级完成后立刻把长连接交给独立线程，主请求循环不会被订阅连接独占。
// 参数分别来自 tiny_http 的不同 header 和本次服务的配置；聚成结构体会把借用关系拆散。
#[allow(clippy::too_many_arguments)]
fn serve_subscription<S: SyncStore>(
    service: &SyncService<S>,
    incoming: tiny_http::Request,
    path: &str,
    authorization: Option<&str>,
    upgrade: Option<&str>,
    connection: Option<&str>,
    ws_key: Option<&str>,
    ws_version: Option<&str>,
    subscriptions: &Arc<SubscriptionLimiter>,
    heartbeat: Duration,
) {
    let request = UpgradeRequest {
        method: "GET",
        path,
        upgrade,
        connection,
        key: ws_key,
        version: ws_version,
    };
    let (workspace_raw, accept) = match subscribe_handshake(&request) {
        Ok(result) => result,
        Err(error) => {
            respond_bad_request(incoming, error.to_string());
            return;
        }
    };
    let workspace = match WorkspaceId::new(workspace_raw.clone()) {
        Ok(workspace) => workspace,
        Err(error) => {
            respond_bad_request(
                incoming,
                format!("订阅工作区 ID 非法：{workspace_raw}（{error}）"),
            );
            return;
        }
    };
    let token = authorization.and_then(crate::auth::bearer_token);
    let session = match service.subscribe(&workspace, token) {
        Ok(session) => session,
        Err(error) => {
            // 401 不泄漏 token，只回中文原因；既有 HTTP 错误映射保持不动。
            respond_bad_request(incoming, error.to_string());
            return;
        }
    };
    // 名额在鉴权通过后抢：超限直接回 503，session 随即 Drop 注销刚刚登记的订阅。
    // 固定文案不含 token，也不回显客户端输入。
    let Some(permit) = subscriptions.try_acquire() else {
        respond_text(incoming, 503, "订阅并发数已达上限，请稍后重试".to_owned());
        return;
    };
    let accept_header =
        match tiny_http::Header::from_bytes(&b"Sec-WebSocket-Accept"[..], accept.as_bytes()) {
            Ok(header) => header,
            Err(error) => {
                respond_bad_request(incoming, format!("握手响应头构造失败：{error:?}"));
                return;
            }
        };
    let response =
        tiny_http::Response::empty(tiny_http::StatusCode(101)).with_header(accept_header);
    let mut stream = incoming.upgrade("websocket", response);
    // 101 已写回，订阅登记与名额都已就位；把整个会话和名额 move 进独立线程，
    // 主循环马上继续接其它请求。线程退出时 session 的 Drop 注销订阅、permit 的 Drop
    // 归还计数；spawn 失败时闭包被丢弃，两者同样立即清理。
    if let Err(error) = thread::Builder::new()
        .name("mazha-ws-subscription".to_owned())
        .spawn(move || {
            // 必须把整个 session 捕获进闭包：只借用 `session.receiver` 时，Rust 2024 的
            // 精确字段捕获会把 `_handle` 留在当前函数里并立刻 Drop，导致订阅被注销。
            let session = session;
            let _permit = permit;
            serve_ws_events(&session.receiver, &mut stream, heartbeat);
        })
    {
        // 线程创建失败发生在 101 之后，无法再回错误响应；关闭连接并让 Drop 清理即可。
        eprintln!("启动订阅事件线程失败：{error}");
    }
}

/// 订阅事件循环：从总线取事件编码成文本帧；空闲时发 Ping 探测断线。
///
/// 服务端帧不 mask（RFC6455）；写失败即视为客户端断开，句柄 Drop 会自动注销。
fn serve_ws_events(receiver: &Receiver<SyncEvent>, stream: &mut dyn Write, heartbeat: Duration) {
    loop {
        match receiver.recv_timeout(heartbeat) {
            Ok(event) => {
                let text = match encode_event_json(&event) {
                    Ok(text) => text,
                    Err(error) => {
                        eprintln!("订阅事件编码失败：{error}");
                        continue;
                    }
                };
                let frame = match encode_ws_frame(&WsFrame::Text { text, fin: true }, None) {
                    Ok(frame) => frame,
                    Err(error) => {
                        eprintln!("订阅帧编码失败：{error}");
                        continue;
                    }
                };
                if stream.write_all(&frame).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let Ok(ping) = encode_ws_frame(&WsFrame::Ping(Vec::new()), None) else {
                    break;
                };
                // 必须 flush：tiny_http 的 upgrade 流带缓冲，不刷盘就永远发现不了对端断开，
                // 订阅名额也会因此一直被占用。
                if stream.write_all(&ping).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 订阅握手失败时回一个最小 400（不影响既有四路由的 wire 错误体）。
fn respond_bad_request(incoming: tiny_http::Request, reason: String) {
    respond_text(incoming, 400, reason);
}

/// 订阅握手/过载时回最小文本响应；状态由调用方指定，响应体保持固定中文原因。
fn respond_text(incoming: tiny_http::Request, status: u16, reason: String) {
    let response =
        tiny_http::Response::from_string(reason).with_status_code(tiny_http::StatusCode(status));
    if let Err(error) = incoming.respond(response) {
        eprintln!("写回订阅握手失败响应失败：{error}");
    }
}

/// 绑定地址并阻塞服务；生产部署请在前面放反向代理终结 TLS。
///
/// # Errors
/// 地址绑定失败或 `serve` 出错时返回错误字符串。
pub fn run_server<S: SyncStore>(service: &SyncService<S>, addr: &str) -> Result<(), String> {
    let listener = TcpListener::bind(addr).map_err(|error| format!("绑定 {addr} 失败：{error}"))?;
    serve(service, listener)
}

#[cfg(test)]
mod tests {
    use std::net::{SocketAddr, TcpStream};
    use std::path::PathBuf;

    use mazha_sync::{HelloPayload, SyncCapability};

    use super::*;
    use crate::auth::{TokenAuth, TokenRule};
    use crate::store::FileSyncStore;

    fn test_service(root: &PathBuf) -> SyncService<FileSyncStore> {
        SyncService::new(
            FileSyncStore::new(root),
            TokenAuth::new([TokenRule {
                token: "token-a".to_owned(),
                workspaces: vec![mazha_sync::WorkspaceId::new("ws-1").unwrap()],
            }]),
        )
    }

    fn hello_bytes() -> Vec<u8> {
        encode_message(&SyncMessage::Hello(mazha_sync::SyncEnvelope::new(
            mazha_sync::WorkspaceId::new("ws-1").unwrap(),
            mazha_sync::DeviceId::new("dev-a").unwrap(),
            HelloPayload {
                capabilities: vec![SyncCapability::ContentV1],
            },
        )))
        .unwrap()
    }

    /// 每个本地端口测试独立的临时目录，避免并发重跑互相污染。
    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mazha-http-resilience-{name}-{}-{}",
            std::process::id(),
            thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时存储目录");
        root
    }

    /// 用内核分配的回环端口启动可配置服务，返回客户端可连接地址。
    fn start_test_server(
        root: &PathBuf,
        max_subscriptions: usize,
        heartbeat: Duration,
    ) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地临时端口");
        let addr = listener.local_addr().expect("读取监听地址");
        let service = test_service(root);
        thread::spawn(move || {
            let _ = serve_with_config(&service, listener, max_subscriptions, heartbeat);
        });
        addr
    }

    /// 以短超时连接本地服务，避免服务端卡住时整个测试挂死。
    fn connect(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(addr).expect("连接本地测试服务");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("设置读超时");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("设置写超时");
        stream
    }

    /// 逐字节读到 HTTP 头结束；服务端不回到请求循环时会在读超时处失败。
    fn read_headers(stream: &mut TcpStream, what: &str) -> String {
        let mut raw = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream
                .read_exact(&mut byte)
                .unwrap_or_else(|error| panic!("读取{what}响应头失败：{error}"));
            raw.push(byte[0]);
            if raw.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8(raw).expect("HTTP 头是 ASCII/UTF-8")
    }

    /// 从状态行取状态码（101 握手响应没有 body，不能读 Content-Length）。
    fn status_code(headers: &str) -> u16 {
        headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse().ok())
            .expect("HTTP 响应应有状态行")
    }

    /// 读取带 `Content-Length` 的响应体，并返回状态码与 UTF-8 原因文本。
    fn status_and_body(stream: &mut TcpStream, headers: &str) -> (u16, String) {
        let status = status_code(headers);
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse().ok()
                } else {
                    None
                }
            })
            .expect("文本响应应带 Content-Length");
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).expect("读取响应体");
        (
            status,
            String::from_utf8(body).expect("响应体是 UTF-8 中文原因"),
        )
    }

    /// 读取同步应答的 wire 字节体，并返回状态码。
    fn status_and_wire_body(stream: &mut TcpStream, headers: &str) -> (u16, Vec<u8>) {
        let status = status_code(headers);
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse().ok()
                } else {
                    None
                }
            })
            .expect("同步应答应带 Content-Length");
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).expect("读取同步应答体");
        (status, body)
    }

    /// 发起一路 WS 订阅握手并返回已读完握手头的连接。
    fn open_subscription(addr: SocketAddr) -> (TcpStream, String) {
        let mut stream = connect(addr);
        write!(
            stream,
            "GET /sync/v0/subscribe?workspace=ws-1 HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: Bearer token-a\r\n\
             \r\n"
        )
        .expect("发送订阅握手");
        let headers = read_headers(&mut stream, "订阅握手");
        (stream, headers)
    }

    #[test]
    fn bounded_body_reader_stops_at_limit_without_draining() {
        let limit = 4usize;
        let mut source = std::io::Cursor::new(vec![b'x'; limit + 8]);
        assert!(matches!(
            read_body_with_limit(&mut source, limit),
            Err(BodyReadError::TooLarge)
        ));
        // 只多读 1 字节用于判定超限，剩余慢 body 不应继续消费。
        assert_eq!(source.position(), u64::try_from(limit + 1).unwrap());
    }

    #[test]
    fn oversized_post_is_rejected_and_server_keeps_serving() {
        let root = temp_root("oversize");
        let addr = start_test_server(&root, MAX_CONCURRENT_SUBSCRIPTIONS, SUBSCRIBE_HEARTBEAT);

        // 声明超限即回 400；不发送 body，旧实现会一直等 body 阻塞唯一请求循环。
        let mut too_large = connect(addr);
        write!(
            too_large,
            "POST /sync/v0/hello HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer token-a\r\n\
             Content-Type: {CONTENT_TYPE}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n",
            MAX_HTTP_BODY_BYTES + 1
        )
        .expect("发送超长 POST 头");
        let headers = read_headers(&mut too_large, "超长 POST 应答");
        let (status, reason) = status_and_body(&mut too_large, &headers);
        assert_eq!(status, 400, "应答头：{headers}");
        assert!(
            reason.contains("请求体超过") && reason.contains("上限"),
            "应回明确中文原因：{reason}"
        );
        drop(too_large);

        // 同一服务的下一条正常 POST 仍须成功，证明服务循环未被超长请求独占。
        let body = hello_bytes();
        let mut normal = connect(addr);
        write!(
            normal,
            "POST /sync/v0/hello HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer token-a\r\n\
             Content-Type: {CONTENT_TYPE}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n",
            body.len()
        )
        .expect("发送正常 POST 头");
        normal.write_all(&body).expect("发送正常 POST 体");
        let headers = read_headers(&mut normal, "正常 POST 应答");
        let (status, body) = status_and_wire_body(&mut normal, &headers);
        assert_eq!(status, 200, "应答头：{headers}");
        assert!(
            matches!(decode_message(&body), Ok(SyncMessage::HelloAck(_))),
            "正常应答应是 HelloAck"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subscription_permit_is_released_on_drop() {
        let limiter = Arc::new(SubscriptionLimiter::new(1));
        let first = limiter.try_acquire().expect("首个名额可获取");
        assert_eq!(limiter.active(), 1);
        assert!(limiter.try_acquire().is_none(), "已达上限应拒绝");
        drop(first);
        assert_eq!(limiter.active(), 0, "Drop 应准确归还名额");
        let second = limiter.try_acquire().expect("释放后可再次订阅");
        drop(second);
        assert!(limiter.try_acquire().is_some());
    }

    #[test]
    fn subscription_limit_rejects_new_ws_and_accepts_after_release() {
        let root = temp_root("subscription-limit");
        // 50ms 心跳让断开的订阅能被很快发现，短上限便于本地端口验证。
        let addr = start_test_server(&root, 1, Duration::from_millis(50));

        let (first, headers) = open_subscription(addr);
        assert_eq!(status_code(&headers), 101, "握手头：{headers}");

        // 达到上限后不升级：回 503 固定中文原因，且不回显 Bearer token。
        let (mut rejected, headers) = open_subscription(addr);
        let (status, reason) = status_and_body(&mut rejected, &headers);
        assert_eq!(status, 503, "应答头：{headers}");
        assert!(reason.contains("订阅并发数"), "实际原因：{reason}");
        assert!(!reason.contains("token-a"), "响应不得泄漏 token");
        drop(rejected);

        // 关掉第一路连接，等事件线程通过 Ping 检测到断开并归还名额。
        drop(first);
        let mut accepted = None;
        for _ in 0..60 {
            let (stream, headers) = open_subscription(addr);
            let status = status_code(&headers);
            if status == 101 {
                accepted = Some((stream, headers));
                break;
            }
            assert_eq!(status, 503, "释放前仍应被限流：{headers}");
            drop(stream);
            thread::sleep(Duration::from_millis(50));
        }
        assert!(accepted.is_some(), "释放名额后应可再次订阅");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subscribe_handshake_is_pure_and_validates_inputs() {
        let request = UpgradeRequest {
            method: "GET",
            path: "/sync/v0/subscribe?workspace=ws-1",
            upgrade: Some("websocket"),
            connection: Some("Upgrade"),
            key: Some("dGhlIHNhbXBsZSBub25jZQ=="),
            version: Some("13"),
        };
        let (workspace, accept) = subscribe_handshake(&request).unwrap();
        assert_eq!(workspace, "ws-1");
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let mut bad = request;
        bad.path = "/sync/v0/hello";
        assert!(subscribe_handshake(&bad).is_err());
        let mut bad = request;
        bad.key = Some("bad");
        assert!(subscribe_handshake(&bad).is_err());
    }

    #[test]
    fn subscribe_event_frame_roundtrip_without_socket() {
        let event = SyncEvent::WorkspaceChanged {
            workspaces: vec!["ws-1".into()],
            doc_ids: vec!["a.md".into()],
            cursor_hint: Some(7),
        };
        let text = encode_event_json(&event).unwrap();
        let frame = encode_ws_frame(&WsFrame::Text { text, fin: true }, None).unwrap();
        let (decoded, consumed) = mazha_sync_ws::decode_ws_frame(&frame, false)
            .unwrap()
            .unwrap();
        assert_eq!(consumed, frame.len());
        let WsFrame::Text { text, fin: true } = decoded else {
            panic!("期望完整文本帧");
        };
        assert_eq!(mazha_sync_ws::decode_event_json(&text).unwrap(), event);
    }

    #[test]
    fn http_mapping_rejects_wrong_method_and_content_type() {
        let service = test_service(&PathBuf::from("unused"));
        let body = hello_bytes();
        let wrong_method = handle_request(
            &service,
            &HttpRequest {
                method: "GET",
                path: "/sync/v0/hello",
                authorization: Some("Bearer token-a"),
                content_type: Some(CONTENT_TYPE),
                body: &body,
            },
        );
        assert_eq!(wrong_method.status, 400);
        let wrong_type = handle_request(
            &service,
            &HttpRequest {
                method: "POST",
                path: "/sync/v0/hello",
                authorization: Some("Bearer token-a"),
                content_type: Some("application/json"),
                body: &body,
            },
        );
        assert_eq!(wrong_type.status, 400);
    }

    #[test]
    fn http_mapping_hello_returns_ack_and_unauthorized_returns_401() {
        let root = std::env::temp_dir().join(format!(
            "mazha-http-mapping-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        let service = test_service(&root);
        let body = hello_bytes();
        let ok = handle_request(
            &service,
            &HttpRequest {
                method: "POST",
                path: "/sync/v0/hello",
                authorization: Some("Bearer token-a"),
                content_type: Some(CONTENT_TYPE),
                body: &body,
            },
        );
        assert_eq!(ok.status, 200);
        assert!(matches!(
            decode_message(&ok.body),
            Ok(SyncMessage::HelloAck(_))
        ));
        let denied = handle_request(
            &service,
            &HttpRequest {
                method: "POST",
                path: "/sync/v0/hello",
                authorization: Some("Bearer wrong"),
                content_type: Some(CONTENT_TYPE),
                body: &body,
            },
        );
        assert_eq!(denied.status, 401);
        let _ = std::fs::remove_dir_all(&root);
    }
}
