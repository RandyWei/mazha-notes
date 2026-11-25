//! E1/E2/E6 协议级端到端回归：真实本地 HTTP 服务端 + `HttpTransport` + `SyncSession`。
//!
//! 现有 `http_roundtrip.rs` 证明四个 HTTP 端点可用，`session.rs` 单测用内存假服务端
//! 证明会话状态机行为；本文件补上两者之间的盲区：在真实 socket 上驱动完整会话，
//! 覆盖 CJK/emoji/CRLF 双向同步、重复批次幂等、换 store 后 `SnapshotRequired`
//! 自动回退与游标对齐，以及停服后 outbox 重放。全部只绑 `127.0.0.1:0`，
//! 不访问真实网络、Keychain 或用户配置。

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mazha_crdt::CrdtRoster;
use mazha_sync::{
    DeviceId, PullPayload, PullRequest, SyncCursor, SyncEnvelope, SyncErrorCode, SyncSession,
    SyncSessionError, SyncTransport, TransportError, WorkspaceId,
};
use mazha_sync_http::HttpTransport;
use mazha_sync_server::{
    CONTENT_TYPE, FileSyncStore, HttpRequest, SyncService, SyncStore, TokenAuth, TokenRule,
    handle_request, serve,
};

/// 每个测试独立的临时存储目录（进程 ID + 线程名避免并发冲突）。
fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "mazha-session-e2e-{name}-{}-{}",
        std::process::id(),
        thread::current().name().unwrap_or("test")
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("创建临时存储目录");
    root
}

/// 用生产 `serve()` 启动真实本地 HTTP 服务，返回 base URL。
///
/// 端口由内核分配；`serve` 阻塞处理请求直到进程结束，测试不 join 该线程。
fn start_server(root: &Path) -> String {
    let auth = TokenAuth::new([TokenRule {
        token: "token-a".to_owned(),
        workspaces: vec![WorkspaceId::new("工作区甲").unwrap()],
    }]);
    let service = SyncService::new(FileSyncStore::new(root.to_path_buf()), auth);
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地临时端口");
    let addr = listener.local_addr().expect("读取监听地址");
    thread::spawn(move || {
        let _ = serve(&service, listener);
    });
    format!("http://{addr}")
}

/// 可停止的真实本地 HTTP 服务端：直接把生产 `handle_request` 挂到 tiny_http socket。
///
/// `serve()` 不在公开 API 暴露关闭句柄，停服/重启周期需测试自己掌控线程；
/// 这里仍走同一套 HTTP 头解析与 wire 应答逻辑，只是没有 WS 订阅路由（本文件不用）。
struct StoppableServer {
    /// 客户端使用的根地址（不带 `/sync/v0`）。
    base_url: String,
    /// 通知服务线程退出；配合短轮询超时，无需跨线程共享 `Server`。
    stop: Arc<AtomicBool>,
    /// 服务线程句柄；`join` 后监听 socket 随 `Server` 一起释放。
    worker: Option<JoinHandle<()>>,
}

impl StoppableServer {
    /// 在内核分配的回环端口启动服务，返回可停止的句柄。
    fn start(root: &Path) -> Self {
        let auth = TokenAuth::new([TokenRule {
            token: "token-a".to_owned(),
            workspaces: vec![WorkspaceId::new("工作区甲").unwrap()],
        }]);
        let service = SyncService::new(FileSyncStore::new(root.to_path_buf()), auth);
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地临时端口");
        let addr = listener.local_addr().expect("读取监听地址");
        let server = tiny_http::Server::from_listener(listener, None).expect("挂载 HTTP 服务");
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            loop {
                if worker_stop.load(Ordering::Relaxed) {
                    break;
                }
                // 短超时轮询：stop 置位后最多 50ms 退出，端口随即释放，便于同 store 重启。
                let mut incoming = match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(request)) => request,
                    Ok(None) => continue,
                    Err(_) => break,
                };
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
                let mut body = Vec::new();
                if incoming.as_reader().read_to_end(&mut body).is_err() {
                    continue;
                }
                let response = handle_request(
                    &service,
                    &HttpRequest {
                        method: &method,
                        path: &path,
                        authorization: authorization.as_deref(),
                        content_type: content_type.as_deref(),
                        body: &body,
                    },
                );
                let header =
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], CONTENT_TYPE.as_bytes())
                        .expect("固定 Content-Type 是合法 ASCII");
                let outgoing = tiny_http::Response::from_data(response.body)
                    .with_status_code(tiny_http::StatusCode(response.status))
                    .with_header(header);
                if let Err(error) = incoming.respond(outgoing) {
                    eprintln!("测试服务端写回应答失败：{error}");
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            stop,
            worker: Some(worker),
        }
    }

    /// 停服并回收线程；调用后 base_url 对应的端口不可达，可用同一 store 再起实例。
    fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.stop.store(true, Ordering::Relaxed);
            assert!(worker.join().is_ok(), "测试服务端线程应正常退出");
        }
    }
}

impl Drop for StoppableServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 端到端测试用的工作区与两台设备标识。
fn ids() -> (WorkspaceId, DeviceId, DeviceId) {
    (
        WorkspaceId::new("工作区甲").unwrap(),
        DeviceId::new("设备甲").unwrap(),
        DeviceId::new("设备乙").unwrap(),
    )
}

/// E1：两会话经真实 HTTP 推送/拉取 CJK、emoji、CRLF，验证字节与游标；重复批次幂等。
#[test]
fn session_e2e_cjk_push_pull_and_idempotent_batch() {
    let root = temp_root("e1-cjk");
    let base_url = start_server(&root);
    let (workspace, device_a, device_b) = ids();

    // 设备甲：握手后暂存含中文/emoji/CRLF 的文档并推送。
    let mut transport_a =
        HttpTransport::new(&base_url, workspace.clone(), device_a.clone(), "token-a");
    let mut session_a = SyncSession::new(workspace.clone(), device_a.clone(), CrdtRoster::new());
    session_a
        .handshake(&mut transport_a)
        .expect("设备甲握手成功");

    let doc_id = "笔记/中文 🌙.md";
    let text = "标题：码札 —— 🌙\r\n第二行：emoji 🚀 + CRLF\r\n末行：结束\r\n";
    let batch = session_a.stage_text(doc_id, text).expect("暂存成功");
    // 推送前留检查点：用它恢复一个会话重放同一批次，模拟断线重投导致的重复 ack。
    let before_push = session_a.checkpoint();
    let pushed = session_a.push(&mut transport_a).expect("设备甲推送成功");
    assert_eq!(pushed.confirmed, vec![batch.clone()]);
    assert_eq!(pushed.cursor, SyncCursor::new(1));
    assert_eq!(session_a.last_ack_cursor(), SyncCursor::new(1));
    assert!(session_a.pending_batches().is_empty());
    assert_eq!(
        session_a.roster().get(doc_id).unwrap().text().as_bytes(),
        text.as_bytes()
    );

    // 设备乙：握手 + 拉取，验证字节级一致与游标推进。
    let mut transport_b =
        HttpTransport::new(&base_url, workspace.clone(), device_b.clone(), "token-a");
    let mut session_b = SyncSession::new(workspace.clone(), device_b, CrdtRoster::new());
    let once_b = session_b
        .sync_once(&mut transport_b)
        .expect("设备乙同步成功");
    let pull = once_b.pull.expect("新设备应走增量拉取");
    assert!(!pull.via_snapshot);
    assert_eq!(pull.cursor, SyncCursor::new(1));
    assert_eq!(pull.applied, vec![doc_id.to_owned()]);
    assert_eq!(session_b.last_ack_cursor(), SyncCursor::new(1));
    let received = session_b.roster().get(doc_id).expect("设备乙应看到该文档");
    assert_eq!(received.text().as_bytes(), text.as_bytes());

    // 重复投递同一批次：服务端按 (device, batch) 去重，ack 游标仍是第一次的值。
    let mut replay = SyncSession::new(workspace.clone(), device_a, CrdtRoster::new());
    replay
        .restore_checkpoint(&before_push)
        .expect("检查点可恢复");
    let repeated = replay.push(&mut transport_a).expect("重复批次应被接受");
    assert_eq!(repeated.confirmed, vec![batch]);
    assert_eq!(repeated.duplicates, 1);
    assert_eq!(repeated.cursor, SyncCursor::new(1));
    assert_eq!(replay.last_ack_cursor(), SyncCursor::new(1));
    assert!(replay.pending_batches().is_empty());
    // 幂等还要求服务端日志/去重表不膨胀，原会话游标也不被带偏。
    assert_eq!(session_a.last_ack_cursor(), SyncCursor::new(1));
    let state = FileSyncStore::new(root.clone())
        .load(&workspace)
        .expect("读取服务端状态");
    assert_eq!(state.cursor, SyncCursor::new(1));
    assert_eq!(state.log.len(), 1);
    assert_eq!(state.dedup.len(), 1);
    let _ = fs::remove_dir_all(&root);
}

/// E6/D112：换 store 后客户端游标超前，服务端自然返回 `SnapshotRequired`；
/// 客户端自动回退一次并对齐游标，下一轮拉取不再走快照。
#[test]
fn session_e2e_snapshot_required_after_store_reset_realigns_cursor() {
    let root_a = temp_root("e6-store-a");
    let base_a = start_server(&root_a);
    let (workspace, device_a, device_b) = ids();

    // 服务端 A：把同一客户端的游标推进到 >=2。
    let mut transport_a =
        HttpTransport::new(&base_a, workspace.clone(), device_a.clone(), "token-a");
    let mut session = SyncSession::new(workspace.clone(), device_a.clone(), CrdtRoster::new());
    session.handshake(&mut transport_a).expect("握手服务端 A");
    session
        .stage_text("旧/一.md", "第一版")
        .expect("暂存旧文档一");
    session
        .stage_text("旧/二.md", "第二版")
        .expect("暂存旧文档二");
    let pushed = session.push(&mut transport_a).expect("推送到服务端 A");
    assert_eq!(pushed.confirmed.len(), 2);
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(2));
    let pulled = session.pull(&mut transport_a).expect("从服务端 A 拉取");
    assert!(!pulled.via_snapshot);
    assert_eq!(pulled.cursor, SyncCursor::new(2));
    assert!(session.pending_batches().is_empty());

    // 服务端 B：全新 store + 新端口，只有一份内容，快照游标 = 1 < 客户端的 2。
    let root_b = temp_root("e6-store-b");
    let base_b = start_server(&root_b);
    let mut seed_transport =
        HttpTransport::new(&base_b, workspace.clone(), device_b.clone(), "token-a");
    let mut seed = SyncSession::new(workspace.clone(), device_b, CrdtRoster::new());
    seed.stage_text("新服务端.md", "新快照")
        .expect("暂存 B 的内容");
    seed.sync_once(&mut seed_transport).expect("初始化服务端 B");
    assert_eq!(
        FileSyncStore::new(root_b.clone())
            .load(&workspace)
            .expect("读取 B 状态")
            .cursor,
        SyncCursor::new(1)
    );

    // 客户端换传输指向 B 并重新握手；握手不改确认游标，仍处于超前状态。
    let mut transport_b =
        HttpTransport::new(&base_b, workspace.clone(), device_a.clone(), "token-a");
    let hello_b = session.handshake(&mut transport_b).expect("握手服务端 B");
    assert!(!hello_b.requires_snapshot);
    assert_eq!(hello_b.server_cursor, SyncCursor::new(1));
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(2));

    // 先用原始 transport 探测：错误确实来自真实服务端而非测试注入。
    let probe: PullRequest = SyncEnvelope::new(
        workspace.clone(),
        device_a.clone(),
        PullPayload {
            session_id: session.session_id().unwrap().to_owned(),
            cursor: SyncCursor::new(2),
            state_vectors: session.roster().state_vectors(),
            known_metadata: session.roster().meta_snapshot(),
        },
    );
    let error = transport_b.pull(probe).expect_err("超前游标应被服务端拒绝");
    assert!(
        matches!(
            error,
            TransportError::Server {
                code: SyncErrorCode::SnapshotRequired,
                ..
            }
        ),
        "实际错误：{error:?}"
    );

    // 会话层自动回退：一次快照替换名册，并把游标对齐到 B 的快照游标。
    let outcome = session.pull(&mut transport_b).expect("快照回退成功");
    assert!(outcome.via_snapshot);
    assert_eq!(outcome.cursor, SyncCursor::new(1));
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(1));
    assert_eq!(session.server_cursor(), SyncCursor::new(1));
    assert_eq!(outcome.applied, vec!["新服务端.md".to_owned()]);
    assert_eq!(
        session.roster().get("新服务端.md").unwrap().text(),
        "新快照"
    );
    for old in ["旧/一.md", "旧/二.md"] {
        assert!(
            session.roster().get(old).is_err(),
            "{old} 不应残留在快照名册中"
        );
    }

    // 紧接着再拉一次不应再次触发快照（无重复拉快照死循环）。
    let next = session.pull(&mut transport_b).expect("对齐后增量拉取成功");
    assert!(!next.via_snapshot);
    assert_eq!(next.cursor, SyncCursor::new(1));
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(1));
    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_b);
}

/// E2：真实停服期间暂存改动，重启同一 store 后 `sync_once` 重放、outbox 清空且对端可见。
#[test]
fn session_e2e_outbox_replay_after_server_restart() {
    let root = temp_root("e2-restart");
    let mut server = StoppableServer::start(&root);
    let (workspace, device_a, device_b) = ids();

    // 在线基线：设备甲先推送一份内容，游标推进到 1。
    let mut transport = HttpTransport::new(
        &server.base_url,
        workspace.clone(),
        device_a.clone(),
        "token-a",
    );
    let mut session = SyncSession::new(workspace.clone(), device_a.clone(), CrdtRoster::new());
    session
        .stage_text("基线/旧.md", "旧内容")
        .expect("暂存基线文档");
    let first = session.sync_once(&mut transport).expect("基线同步成功");
    assert_eq!(first.push.expect("已推送").confirmed.len(), 1);
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(1));

    // 真实停服：关闭 listener 并回收线程，transport 指向的端口随即可达失败。
    server.stop();

    // 离线编辑：两个批次留在 outbox，重试失败不得清空或推进游标。
    session
        .stage_text("离线/甲.md", "离线中文甲")
        .expect("暂存离线文档甲");
    session
        .stage_text("离线/乙.md", "离线中文乙")
        .expect("暂存离线文档乙");
    assert_eq!(session.pending_batches().len(), 2);
    let offline = session
        .sync_once(&mut transport)
        .expect_err("停服期间同步应失败");
    assert!(
        matches!(
            offline,
            SyncSessionError::Transport(TransportError::Disconnected { .. })
        ),
        "实际错误：{offline:?}"
    );
    assert_eq!(session.pending_batches().len(), 2);
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(1));

    // 重启：同一 store 目录的新服务端实例（端口可复用，状态从磁盘重新加载）。
    let restarted = StoppableServer::start(&root);
    let mut online = HttpTransport::new(
        &restarted.base_url,
        workspace.clone(),
        device_a.clone(),
        "token-a",
    );
    session.handshake(&mut online).expect("重启后重新握手");
    let once = session.sync_once(&mut online).expect("重连后同步成功");
    let push = once.push.expect("重连应重放 outbox");
    assert_eq!(push.confirmed.len(), 2);
    assert_eq!(push.duplicates, 0);
    assert!(session.pending_batches().is_empty());
    assert_eq!(push.cursor, SyncCursor::new(3));
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(3));

    // 再次同步不产生新批次，游标不异常跳变；服务端日志总量等于真实提交次数。
    let again = session.sync_once(&mut online).expect("空 outbox 同步成功");
    assert!(again.push.expect("仍有 push 步骤").confirmed.is_empty());
    assert_eq!(session.last_ack_cursor(), SyncCursor::new(3));
    let state = FileSyncStore::new(root.clone())
        .load(&workspace)
        .expect("读取重启后的服务端状态");
    assert_eq!(state.cursor, SyncCursor::new(3));
    assert_eq!(state.log.len(), 3);

    // 另一端从重启后的服务端拉取，能看到基线 + 离线期间的全部改动。
    let mut peer_transport = HttpTransport::new(
        &restarted.base_url,
        workspace.clone(),
        device_b.clone(),
        "token-a",
    );
    let mut peer = SyncSession::new(workspace.clone(), device_b, CrdtRoster::new());
    peer.sync_once(&mut peer_transport).expect("对端拉取成功");
    for (doc_id, expected) in [
        ("基线/旧.md", "旧内容"),
        ("离线/甲.md", "离线中文甲"),
        ("离线/乙.md", "离线中文乙"),
    ] {
        assert_eq!(
            peer.roster().get(doc_id).unwrap().text(),
            expected,
            "对端文档 {doc_id} 内容不符"
        );
    }
    drop(restarted);
    let _ = fs::remove_dir_all(&root);
}
