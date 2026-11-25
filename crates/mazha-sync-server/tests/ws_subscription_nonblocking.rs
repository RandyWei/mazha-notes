//! P0 回归：一条 WS 订阅长连接不能独占 tiny_http 的唯一请求循环（D108/D109）。
//!
//! 在本机临时端口启动真实服务端：先建立并保持订阅 Upgrade 连接，
//! 再用另一个 TCP 连接发普通同步 POST，并给读操作设短超时。
//! 旧实现会在订阅事件循环里永久阻塞，POST 读超时即失败；修复后应立即拿到 200。

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use mazha_sync::wire::{decode_message, encode_message};
use mazha_sync::{DeviceId, HelloPayload, SyncCapability, SyncEnvelope, SyncMessage, WorkspaceId};
use mazha_sync_server::{FileSyncStore, SyncService, TokenAuth, TokenRule, serve};

/// 同步端点 Content-Type（与服务端公开常量一致，便于测试独立阅读）。
const SYNC_CONTENT_TYPE: &str = "application/x-mazha-sync+wire";

/// 读写超时：本地回环足够宽裕，旧实现会在此时间内毫无响应。
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// 每个测试独立的临时存储目录，避免并发/重跑互相污染。
fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "mazha-ws-nonblocking-{name}-{}-{}",
        std::process::id(),
        thread::current().name().unwrap_or("test")
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("创建临时存储目录");
    root
}

/// 启动真实本地 HTTP 服务，返回内核分配的监听地址。
///
/// `serve` 阻塞处理请求直到进程结束；测试不 join 该线程，进程退出时一并终止。
fn start_server(root: &Path) -> SocketAddr {
    let auth = TokenAuth::new([TokenRule {
        token: "token-a".to_owned(),
        workspaces: vec![WorkspaceId::new("ws-1").unwrap()],
    }]);
    let service = SyncService::new(FileSyncStore::new(root.to_path_buf()), auth);
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地临时端口");
    let addr = listener.local_addr().expect("读取监听地址");
    thread::spawn(move || {
        let _ = serve(&service, listener);
    });
    addr
}

/// 逐字节读到 HTTP 头结束，超时即视为服务端没有及时回到请求循环。
fn read_headers(stream: &mut TcpStream, what: &str) -> String {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .unwrap_or_else(|error| panic!("读取{what}响应头超时：{error}"));
        raw.push(byte[0]);
        if raw.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(raw).expect("HTTP 头是 ASCII/UTF-8")
}

/// 从 HTTP 状态行取状态码。
fn status_code(headers: &str) -> u16 {
    headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .expect("HTTP 响应应有状态行")
}

/// 从响应头取 `Content-Length`；`tiny_http::Response::from_data` 一定会写它。
fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse().ok()
            } else {
                None
            }
        })
        .expect("同步应答应带 Content-Length")
}

/// 构造 hello 的 wire 请求体。
fn hello_body() -> Vec<u8> {
    encode_message(&SyncMessage::Hello(SyncEnvelope::new(
        WorkspaceId::new("ws-1").unwrap(),
        DeviceId::new("dev-b").unwrap(),
        HelloPayload {
            capabilities: vec![SyncCapability::ContentV1],
        },
    )))
    .expect("编码 hello 请求")
}

#[test]
fn ws_subscription_does_not_block_parallel_post_sync() {
    let root = temp_root("keep-alive");
    let addr = start_server(&root);

    // 客户端甲：拿到 101 后保持连接不关，模拟桌面端默认常驻的订阅线程。
    let mut ws = TcpStream::connect(addr).expect("连接订阅端点");
    ws.set_read_timeout(Some(IO_TIMEOUT))
        .expect("设置订阅读超时");
    ws.set_write_timeout(Some(IO_TIMEOUT))
        .expect("设置订阅写超时");
    write!(
        ws,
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
    let handshake = read_headers(&mut ws, "订阅握手");
    assert_eq!(status_code(&handshake), 101, "握手头：{handshake}");
    assert!(
        handshake
            .to_ascii_lowercase()
            .contains("sec-websocket-accept:"),
        "握手头缺少 Accept：{handshake}"
    );

    // 客户端乙：订阅连接仍开着时发普通同步 POST，必须在读超时前拿到应答。
    let body = hello_body();
    let mut post = TcpStream::connect(addr).expect("连接同步端点");
    post.set_read_timeout(Some(IO_TIMEOUT))
        .expect("设置同步读超时");
    post.set_write_timeout(Some(IO_TIMEOUT))
        .expect("设置同步写超时");
    write!(
        post,
        "POST /sync/v0/hello HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Authorization: Bearer token-a\r\n\
         Content-Type: {SYNC_CONTENT_TYPE}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    )
    .expect("发送同步请求头");
    post.write_all(&body).expect("发送同步请求体");

    let headers = read_headers(&mut post, "同步应答");
    assert_eq!(status_code(&headers), 200, "应答头：{headers}");
    let mut payload = vec![0u8; content_length(&headers)];
    post.read_exact(&mut payload).expect("读取同步应答体");
    assert!(
        matches!(decode_message(&payload), Ok(SyncMessage::HelloAck(_))),
        "应答体应是 HelloAck"
    );

    // 订阅 socket 直到此刻仍保持打开；若主循环被它独占，上面的 POST 早已超时。
    let _ = fs::remove_dir_all(&root);
}
