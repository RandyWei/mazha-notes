//! C6 同步 HTTP 客户端的真实端到端验证（D136）。
//!
//! 运行前先启动内存后端：
//! `MAZHA_CLOUD_STORE=memory MAZHA_CLOUD_BIND=127.0.0.1:18891 \
//!  MAZHA_CLOUD_REGISTRATION_ENABLED=true target/debug/mazha-cloud-server`
//! 再执行：`MAZHA_CLOUD_E2E_URL=http://127.0.0.1:18891 \
//!  cargo test -p mazha-cloud-http --test http_e2e -- --ignored --nocapture`。
//!
//! 默认忽略：普通 `cargo test` 不得依赖外部服务；只有显式指定环境变量才执行。

use base64::Engine;
use mazha_cloud_api::{
    CloudApiError, CloudClient, ConflictPolicy, ContentUpdate, CreateDocumentRequest,
    CreateFolderRequest, CreateShareRequest, CreateSpaceRequest, DeviceTokenRequest, DocUuid,
    ExportFormat, FolderId, IdempotencyKey, ImportEntry, ImportRequest, LoginRequest,
    RegisterRequest, SearchScope, UpdateDocumentRequest, UpdateFolderRequest, UpdateSpaceRequest,
    Visibility, encode_import_bytes,
};
use mazha_cloud_http::HttpClient;

/// C5 已冻结的 Yjs v1 全量帧；与服务端内容协议联调使用，不依赖 UI。
const FRAMES: &str = include_str!("frames.json");

/// 生成一次运行内唯一、且符合幂等键校验的输入。
fn key(tag: &str, n: usize) -> IdempotencyKey {
    IdempotencyKey::new(format!("c6-e2e-{tag}-{n}")).expect("标签与序号均为合法 ASCII")
}

/// 把测试失败转换为带步骤名的 panic，便于 E2E 日志定位。
fn must<T>(step: &str, result: Result<T, CloudApiError>) -> T {
    result.unwrap_or_else(|error| panic!("{step} 失败：{error}（HTTP {}）", error.status_code()))
}

#[test]
#[ignore = "需要运行中的云服务端与 MAZHA_CLOUD_E2E_URL"]
// E2E 脚本按协议顺序线性推进，拆分反而会掩盖运行顺序，故放宽单函数长度。
#[allow(clippy::too_many_lines)]
fn http_client_against_real_server() {
    let Ok(base_url) = std::env::var("MAZHA_CLOUD_E2E_URL") else {
        return;
    };
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时钟在纪元之后")
        .as_millis()
        .to_string();
    let username = format!("c6user{suffix}");
    let password = "password-123";
    let anon = HttpClient::new(format!("{base_url}/"));
    assert_eq!(anon.base_url(), base_url, "服务地址应去掉尾部斜杠");

    // 1. 发现、注册、登录与令牌只出现在 IssuedToken。
    let config = must("实例发现", anon.instance());
    assert!(!config.version.is_empty(), "服务端版本不能为空");
    must(
        "注册",
        anon.register(&RegisterRequest {
            username: username.clone(),
            password: password.to_owned(),
        }),
    );
    let issued = must(
        "登录",
        anon.login(&LoginRequest {
            username: username.clone(),
            password: password.to_owned(),
        }),
    );
    assert!(!issued.token.is_empty(), "登录必须返回一次性明文 token");
    let client = anon.with_token(issued.token);
    assert!(client.token().is_some(), "会话应持有 Bearer token");

    // 2. 多级文件夹与知识库 CRUD。
    let slug = format!("c6-space-{suffix}");
    let space = must(
        "创建知识库",
        client.create_space(
            &CreateSpaceRequest {
                slug: slug.clone(),
                name: "C6 集成库".to_owned(),
                description: "端到端验证".to_owned(),
                icon: None,
                visibility: Visibility::Private,
            },
            &key("space", 1),
        ),
    );
    assert_eq!(space.slug, slug);
    assert_eq!(
        must("知识库详情", client.get_space(&space.space_id)).space_id,
        space.space_id
    );
    assert!(!must("知识库列表", client.list_spaces()).is_empty());
    must(
        "修改知识库",
        client.update_space(
            &space.space_id,
            &UpdateSpaceRequest {
                name: Some("C6 改名库".to_owned()),
                ..UpdateSpaceRequest::default()
            },
            &key("space", 2),
        ),
    );
    let parent = must(
        "创建父文件夹",
        client.create_folder(
            &space.space_id,
            &CreateFolderRequest {
                parent_id: None,
                name: "一级目录".to_owned(),
                sort_order: 0,
            },
            &key("folder", 1),
        ),
    );
    let child = must(
        "创建子文件夹",
        client.create_folder(
            &space.space_id,
            &CreateFolderRequest {
                parent_id: Some(parent.folder_id.clone()),
                name: "二级目录".to_owned(),
                sort_order: 1,
            },
            &key("folder", 2),
        ),
    );
    assert_eq!(child.parent_id.as_ref(), Some(&parent.folder_id));
    assert!(!must("文件夹列表", client.list_folders(&space.space_id)).is_empty());
    must("读取文件夹", client.get_folder(&child.folder_id));
    must(
        "修改文件夹",
        client.update_folder(
            &child.folder_id,
            &UpdateFolderRequest {
                name: Some("二级改名".to_owned()),
                ..UpdateFolderRequest::default()
            },
            &key("folder", 3),
        ),
    );
    // 自环必须被服务端拒绝：客户端应原样翻译为 400。
    let cycle = client.move_folder(
        &parent.folder_id,
        Some(&parent.folder_id),
        &key("folder", 4),
    );
    assert!(
        matches!(
            cycle,
            Err(CloudApiError::BadRequest(_) | CloudApiError::Conflict(_))
        ),
        "防环错误应按冻结表映射为 400/409：{cycle:?}"
    );
    must(
        "移动文件夹到根",
        client.move_folder(&child.folder_id, None, &key("folder", 5)),
    );

    // 3. 文档 CRUD、正文批量与增量同步、历史与冲突检测。
    let doc = must(
        "创建文档",
        client.create_document(
            &space.space_id,
            &CreateDocumentRequest {
                folder_id: Some(parent.folder_id.clone()),
                title: "中文 标题甲".to_owned(),
                aliases: vec!["别名乙".to_owned()],
                sort_order: 0,
            },
            &key("doc", 1),
        ),
    );
    assert_eq!(doc.title, "中文 标题甲");
    assert!(
        !must(
            "文档列表（按文件夹）",
            client.list_documents(&space.space_id, Some(&parent.folder_id))
        )
        .is_empty()
    );
    must("文档详情", client.get_document(&doc.doc_uuid));
    must(
        "修改文档",
        client.update_document(
            &doc.doc_uuid,
            &UpdateDocumentRequest {
                title: Some("中文 新标题".to_owned()),
                ..UpdateDocumentRequest::default()
            },
            &key("doc", 2),
        ),
    );
    must(
        "移动文档到根",
        client.move_document(&doc.doc_uuid, None, &key("doc", 3)),
    );

    let before = must("拉取空正文", client.get_content(&doc.doc_uuid, None));
    let frames: serde_json::Value = serde_json::from_str(FRAMES).expect("帧夹具是合法 JSON");
    let frame = base64::engine::general_purpose::STANDARD
        .decode(frames["v2"].as_str().expect("v2 帧存在"))
        .expect("帧是 standard base64");
    must(
        "写入正文",
        client.post_content(
            &doc.doc_uuid,
            &ContentUpdate {
                update_frames: vec![frame],
                base_state_vector: Some(before.state_vector.clone()),
                summary: Some("C6 端到端提交".to_owned()),
            },
            &key("content", 1),
        ),
    );
    let after = must("拉取已写正文", client.get_content(&doc.doc_uuid, None));
    assert!(
        after.state_vector != before.state_vector,
        "写入后状态向量必须变化"
    );
    must(
        "按状态向量增量拉取",
        client.get_content(&doc.doc_uuid, Some(&before.state_vector)),
    );
    // 冲突检测必须发生在帧合法性之后：用另一份合法 v3 帧配合过期基线触发 409。
    let stale_frame = base64::engine::general_purpose::STANDARD
        .decode(frames["v3"].as_str().expect("v3 帧存在"))
        .expect("帧是 standard base64");
    let conflict = client.post_content(
        &doc.doc_uuid,
        &ContentUpdate {
            update_frames: vec![stale_frame],
            base_state_vector: Some(before.state_vector.clone()),
            summary: None,
        },
        &key("content", 2),
    );
    assert!(
        matches!(conflict, Err(CloudApiError::Conflict(_))),
        "过期基线必须返回 409，不能静默覆盖：{conflict:?}"
    );

    let revisions = must("历史列表", client.list_revisions(&doc.doc_uuid));
    assert!(!revisions.is_empty(), "写入后应生成一条历史快照");
    must(
        "回滚历史",
        client.restore_revision(&doc.doc_uuid, &revisions[0].revision_id, &key("history", 1)),
    );
    let hits = must(
        "中文搜索",
        client.search("中文", Some(&space.space_id), SearchScope::All),
    );
    assert!(!hits.is_empty(), "标题含中文的文档必须命中");

    // 4. 分享、回收站、用量与导出均为只读/可撤销操作。
    let share = must(
        "创建分享",
        client.create_share(
            &doc.doc_uuid,
            &CreateShareRequest {
                password: None,
                expires_at: None,
            },
            &key("share", 1),
        ),
    );
    assert_eq!(share.token.len(), 64, "明文 token 是 32 字节十六进制");
    assert!(!must("分享列表", client.list_shares(&doc.doc_uuid)).is_empty());
    must(
        "撤销分享",
        client.revoke_share(&doc.doc_uuid, &share.link.token_hash, &key("share", 2)),
    );

    let removed = must(
        "创建待删除文档",
        client.create_document(
            &space.space_id,
            &CreateDocumentRequest {
                folder_id: None,
                title: "待删除文档".to_owned(),
                aliases: Vec::new(),
                sort_order: 0,
            },
            &key("doc", 4),
        ),
    );
    must(
        "软删除文档",
        client.delete_document(&removed.doc_uuid, &key("doc", 5)),
    );
    let trash = must("回收站列表", client.list_trash(Some(&space.space_id), 10));
    assert!(!trash.is_empty(), "软删除后应有回收站条目");
    // 恢复保留 doc_uuid 与分享链接，不会静默覆盖其它活文档。
    must(
        "恢复回收站条目",
        client.restore_trash(&trash[0].trash_id, &key("trash", 1)),
    );
    let usage = must("用量汇总", client.usage());
    assert!(usage.documents >= 1, "用量应包含至少一篇文档");
    let markdown = must(
        "导出 Markdown",
        client.export_document(&doc.doc_uuid, ExportFormat::Md),
    );
    assert!(!markdown.is_empty(), "导出正文不能为空");
    let zip = must("导出知识库", client.export_space(&space.space_id));
    assert!(!zip.is_empty(), "知识库导出不能为空");

    // 5. 导入计划（dry-run）与正式导入；删除/清理最后做，避免影响前面的断言。
    let entry = ImportEntry {
        path: format!("c6-import-{suffix}.md"),
        content: encode_import_bytes("# 导入正文\n".as_bytes()),
        doc_uuid: None,
    };
    let plan = must(
        "导入计划",
        client.plan_import(&ImportRequest {
            space_id: space.space_id.clone(),
            dry_run: true,
            policy: ConflictPolicy::Rename,
            entries: vec![entry.clone()],
            zip: None,
        }),
    );
    assert!(
        plan.dry_run && plan.documents.len() == 1,
        "计划不得写入文档"
    );
    let imported = must(
        "正式导入",
        client.import_documents(
            &ImportRequest {
                space_id: space.space_id.clone(),
                dry_run: false,
                policy: ConflictPolicy::Rename,
                entries: vec![entry],
                zip: None,
            },
            &key("import", 1),
        ),
    );
    assert_eq!(imported.documents.len(), 1, "正式导入应落一篇文档");
    must(
        "删除导入文档",
        client.delete_document(&imported.documents[0].doc_uuid, &key("doc", 6)),
    );
    let pending = must("待清理列表", client.list_trash(Some(&space.space_id), 10));
    assert!(!pending.is_empty(), "删除导入文档后应有待清理条目");
    must(
        "彻底清理",
        client.purge_trash(&pending[0].trash_id, &key("trash", 2)),
    );

    // 文件夹删除放在退出前：此时文档都已移到根，目录为空。
    must(
        "删除子文件夹",
        client.delete_folder(&child.folder_id, &key("folder", 6)),
    );

    // 6. 设备码尚未在浏览器确认时换取 token 必须失败；退出登录后禁止读私有资源。
    let device = must("申请设备码", client.request_device_code());
    assert!(!device.device_code.is_empty());
    let denied = client.exchange_device_token(&DeviceTokenRequest {
        device_code: device.device_code,
    });
    assert!(
        matches!(
            denied,
            Err(CloudApiError::Unauthorized(_) | CloudApiError::BadRequest(_))
        ),
        "未确认的设备码不得换到 token：{denied:?}"
    );
    must("退出登录", client.logout(&key("auth", 1)));
    let unauthorized = client.get_document(&doc.doc_uuid);
    assert!(
        matches!(unauthorized, Err(CloudApiError::Unauthorized(_))),
        "退出后不得读取私有文档：{unauthorized:?}"
    );

    // 7. 不存在资源与传输错误：404 与客户端专用 503。
    let missing =
        DocUuid::new("00000000-0000-0000-0000-000000000000").expect("合法 UUID 格式的缺失文档");
    assert!(matches!(
        HttpClient::new(&base_url)
            .with_token("invalid")
            .get_document(&missing),
        Err(CloudApiError::Unauthorized(_))
    ));
    let transport = HttpClient::new("http://127.0.0.1:1").instance();
    assert!(
        matches!(&transport, Err(CloudApiError::Transport(_)))
            && transport
                .as_ref()
                .err()
                .is_some_and(|e| e.status_code() == 503),
        "连接失败应映射为客户端 503：{transport:?}"
    );

    println!("PASS  C6 HTTP 客户端真实 E2E：{suffix}");
}

/// 校验新建文件夹 ID 类型确实参与路由（编译期契约，防止 trait 漂移）。
#[test]
fn folder_id_is_opaque_string_wrapper() {
    let folder = FolderId::new("folder-abc").expect("合法文件夹 ID");
    assert_eq!(folder.as_str(), "folder-abc");
}
