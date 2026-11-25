//! serde 编解码回归测试：验证冻结字段名、中文内容与二进制帧的完整往返。

use mazha_cloud_api::{
    AccountStatus, Asset, AuditLog, CONTENT_PROTOCOL, CloudSpace, ContentUpdate, Credential,
    CredentialKind, DeletedEntity, DocBody, DocUuid, Document, Folder, FolderId, InstanceConfig,
    KnowledgeBase, LocalAccount, Revision, RunMode, ShareLink, SharePermission, SpaceId, SpaceRole,
    Trash, UserId, Visibility,
};

fn ids() -> (UserId, SpaceId, FolderId, DocUuid) {
    (
        UserId::new("用户-甲").unwrap(),
        SpaceId::new("知识库-一").unwrap(),
        FolderId::new("文件夹-目录").unwrap(),
        DocUuid::new("文档-uuid-一").unwrap(),
    )
}

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_string(value).expect("序列化失败");
    let decoded: T = serde_json::from_str(&json).expect("反序列化失败");
    assert_eq!(&decoded, value, "中文/二进制字段 roundtrip 不一致：{json}");
}

#[test]
fn instance_config_roundtrip_uses_frozen_field_names() {
    let config = InstanceConfig {
        version: "1.2.3".to_owned(),
        content_protocol: CONTENT_PROTOCOL.to_owned(),
        capabilities: vec!["sse".to_owned(), "中文能力".to_owned()],
        registration_enabled: true,
        max_upload_bytes: 8 * 1024 * 1024,
        hosted: false,
    };
    let json = serde_json::to_string(&config).unwrap();
    assert!(json.contains("\"content_protocol\":\"mazha-cloud/1\""));
    assert!(json.contains("\"max_upload_bytes\""));
    assert!(json.contains("中文能力"));
    assert_roundtrip(&config);
}

#[test]
fn knowledge_base_and_folder_roundtrip_chinese_tree() {
    let (user, space_id, folder_id, _) = ids();
    let space = KnowledgeBase {
        space_id: space_id.clone(),
        slug: "zhishiku".to_owned(),
        name: "我的知识库".to_owned(),
        description: "包含中文、emoji 🀄 与换行\n第二行".to_owned(),
        icon: Some("📚".to_owned()),
        visibility: Visibility::Unlisted,
        sort_order: 3,
        archived: false,
        role: Some(SpaceRole::Editor),
    };
    let folder = Folder {
        folder_id,
        space_id,
        parent_id: None,
        name: "一级/二级 文件夹".to_owned(),
        sort_order: 7,
    };
    assert_roundtrip(&space);
    assert_roundtrip(&folder);
    let json = serde_json::to_string(&folder).unwrap();
    assert!(json.contains("\"parent_id\":null"));
    assert!(json.contains("\"space_id\""));
    assert!(user.as_str().contains('甲'));
}

#[test]
fn document_body_and_revision_roundtrip_binary_frames() {
    let (user, space_id, folder_id, doc_uuid) = ids();
    let document = Document {
        doc_uuid: doc_uuid.clone(),
        space_id,
        folder_id: Some(folder_id),
        title: "标题：中文与冒号".to_owned(),
        aliases: vec!["别名一".to_owned(), "alias-two".to_owned()],
        head: "head-帧引用".to_owned(),
        revision: 42,
        deleted_at: None,
        sort_order: 1,
    };
    let body = DocBody {
        doc_uuid,
        state_vector: vec![0x9a, 0xbc, 0xff],
        update_frames: vec![vec![0, 1, 2, 255], b"Yjs v1 \xE4\xB8\xAD".to_vec()],
        etag: "etag-中文".to_owned(),
    };
    let revision = Revision {
        revision_id: "rev-一".to_owned(),
        doc_uuid: body.doc_uuid.clone(),
        snapshot: vec![7, 8, 9, 0],
        author: user,
        created_at: 1_700_000_000,
        summary: "初始快照".to_owned(),
    };
    assert_roundtrip(&document);
    assert_roundtrip(&body);
    assert_roundtrip(&revision);
    let json = serde_json::to_string(&body).unwrap();
    assert!(json.contains("\"update_frames\""));
    assert!(json.contains("\"state_vector\""));
    assert!(json.contains("\"etag\""));
}

#[test]
fn content_update_serde_keeps_base_state_vector_and_old_json_compatible() {
    let with_base = ContentUpdate {
        update_frames: vec!["Yjs 帧".as_bytes().to_vec(), vec![0xff, 0, 1]],
        base_state_vector: Some(vec![0x12, 0x34, 0xff]),
        summary: None,
    };
    assert_roundtrip(&with_base);
    let json = serde_json::to_string(&with_base).unwrap();
    assert!(json.contains("\"base_state_vector\""));
    assert!(json.contains("\"update_frames\""));

    // 旧客户端 JSON 没有 base_state_vector，必须反序列化为 None（显式确认语义）。
    let old: ContentUpdate = serde_json::from_str(r#"{"update_frames":[[1,2,255]]}"#).unwrap();
    assert_eq!(
        old,
        ContentUpdate {
            update_frames: vec![vec![1, 2, 255]],
            base_state_vector: None,
            summary: None,
        }
    );
    let plain = serde_json::to_string(&old).unwrap();
    assert!(
        !plain.contains("base_state_vector"),
        "None 字段不应写入 JSON"
    );
    assert_roundtrip(&old);
}

#[test]
fn account_credential_space_asset_audit_and_trash_roundtrip() {
    let (user, space_id, _, doc_uuid) = ids();
    let account = LocalAccount {
        user_id: user.clone(),
        username: "管理员".to_owned(),
        password_hash: "argon2:hash".to_owned(),
        created_at: 1_700_000_001,
        status: AccountStatus::Active,
    };
    let credential = Credential {
        token_hash: "hash-only".to_owned(),
        kind: CredentialKind::Pat,
        scopes: vec!["doc:write".to_owned()],
        expires_at: None,
    };
    let cloud_space = CloudSpace {
        space_owner: user.clone(),
        used_bytes: 1024,
        quota_bytes: 4096,
    };
    let asset = Asset {
        asset_hash: "sha256-中文".to_owned(),
        space_id: space_id.clone(),
        mime_type: "image/png".to_owned(),
        size_bytes: 2048,
        ref_count: 2,
    };
    let audit = AuditLog {
        created_at: 1_700_000_002,
        actor: user.clone(),
        action: "doc.delete".to_owned(),
        target_id: doc_uuid.to_string(),
        ip: Some("127.0.0.1".to_owned()),
        user_agent: Some("码札桌面端".to_owned()),
    };
    let space = KnowledgeBase {
        space_id,
        slug: "s".to_owned(),
        name: "库".to_owned(),
        description: String::new(),
        icon: None,
        visibility: Visibility::Private,
        sort_order: 0,
        archived: false,
        role: None,
    };
    let trash = Trash {
        entity: DeletedEntity::KnowledgeBase(space),
        deleted_by: user,
        purge_at: 1_700_000_999,
    };
    assert_roundtrip(&account);
    assert_roundtrip(&credential);
    assert_roundtrip(&cloud_space);
    assert_roundtrip(&asset);
    assert_roundtrip(&audit);
    assert_roundtrip(&trash);
}

#[test]
fn share_link_roundtrip_is_document_scoped_and_view_only() {
    let (user, _, _, doc_uuid) = ids();
    let link = ShareLink {
        token_hash: "hash-中文".to_owned(),
        doc_uuid,
        permission: SharePermission::View,
        password_hash: Some("pw-hash".to_owned()),
        expires_at: Some(1_800_000_000),
        revoked_at: None,
        view_count: 5,
        created_by: user,
    };
    let json = serde_json::to_string(&link).unwrap();
    assert!(json.contains("\"permission\":\"view\""));
    assert!(!json.contains("space_id"), "分享链接不得包含 space_id 目标");
    assert!(!json.contains("revision"), "分享链接不得绑定固定版本");
    assert_roundtrip(&link);
}

#[test]
fn run_mode_serde_is_snake_case() {
    assert_eq!(
        serde_json::to_string(&RunMode::LocalOnly).unwrap(),
        "\"local_only\""
    );
    assert_eq!(serde_json::to_string(&RunMode::Cloud).unwrap(), "\"cloud\"");
}

#[test]
fn typed_ids_serialize_as_plain_strings_and_reject_bad_json() {
    let user = UserId::new("用户-乙").unwrap();
    assert_eq!(serde_json::to_string(&user).unwrap(), "\"用户-乙\"");
    let decoded: UserId = serde_json::from_str("\"用户-乙\"").unwrap();
    assert_eq!(decoded, user);
    assert!(serde_json::from_str::<UserId>("\"\"").is_err());
    assert!(serde_json::from_str::<UserId>("\"a\\nb\"").is_err());
    assert!(serde_json::from_str::<UserId>("123").is_err());
}
