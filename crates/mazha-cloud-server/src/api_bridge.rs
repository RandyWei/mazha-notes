//! 服务端扩展实体与 `mazha-cloud-api` 冻结模型的转换桥（C1 集成）。
//!
//! SQL 层为运维保留 `is_admin`、创建/更新时间等扩展字段；跨端交换的字段语义
//! 统一由 `mazha-cloud-api` 定义。本模块只做**纯转换**：不访问存储、不读环境变量、
//! 不产生网络请求，方便在单测里验证两份模型没有字段漂移。

use mazha_cloud_api as api;

use crate::error::{CloudError, Result};
use crate::model::{
    AuditEntry, Credential, Document, Folder, KnowledgeBase, LocalAccount, TrashEntry,
};

/// 空串按「未设置」处理，避免 SQL 的 `NOT NULL ''` 在 JSON 里伪装成一个图标。
fn optional_text(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

/// 把服务端裸 ID 校验为类型化用户 ID；非法 ID 属于服务端数据错误，映射为 400。
fn user_id(value: &str) -> Result<api::UserId> {
    api::UserId::new(value.to_owned()).map_err(CloudError::from)
}

/// 把服务端裸 ID 校验为类型化空间 ID。
fn space_id(value: &str) -> Result<api::SpaceId> {
    api::SpaceId::new(value.to_owned()).map_err(CloudError::from)
}

/// 把服务端裸 ID 校验为类型化文件夹 ID。
fn folder_id(value: &str) -> Result<api::FolderId> {
    api::FolderId::new(value.to_owned()).map_err(CloudError::from)
}

/// 把服务端裸 ID 校验为类型化文档 UUID。
fn doc_uuid(value: &str) -> Result<api::DocUuid> {
    api::DocUuid::new(value.to_owned()).map_err(CloudError::from)
}

/// 本地账号 → 冻结模型；`is_admin` 是服务端内部字段，不进入跨端模型。
pub fn account_to_api(account: &LocalAccount) -> Result<api::LocalAccount> {
    Ok(api::LocalAccount {
        user_id: user_id(&account.user_id)?,
        username: account.username.clone(),
        password_hash: account.password_hash.clone(),
        created_at: account.created_at,
        status: account.status,
    })
}

/// 凭证元信息 → 冻结模型；只搬运哈希与范围，明文 token 从不进入这里。
pub fn credential_to_api(credential: &Credential) -> Result<api::Credential> {
    Ok(api::Credential {
        token_hash: credential.token_hash.clone(),
        kind: credential.kind,
        scopes: credential.scopes.clone(),
        expires_at: credential.expires_at,
    })
}

/// 知识库 → 冻结模型；`space_view` 注入的 `role` 由 API 模型的可选字段承载。
pub fn knowledge_base_to_api(space: &KnowledgeBase) -> Result<api::KnowledgeBase> {
    Ok(api::KnowledgeBase {
        space_id: space_id(&space.space_id)?,
        slug: space.slug.clone(),
        name: space.name.clone(),
        description: space.description.clone(),
        icon: optional_text(&space.icon),
        visibility: space.visibility,
        sort_order: space.sort_order,
        archived: space.archived,
        role: None,
    })
}

/// 文件夹 → 冻结模型，供防环纯函数与跨端列表复用。
pub fn folder_to_api(folder: &Folder) -> Result<api::Folder> {
    Ok(api::Folder {
        folder_id: folder_id(&folder.folder_id)?,
        space_id: space_id(&folder.space_id)?,
        parent_id: folder.parent_id.as_deref().map(folder_id).transpose()?,
        name: folder.name.clone(),
        sort_order: folder.sort_order,
    })
}

/// 批量转换文件夹快照；任一非法 ID 都让整批失败，不 silently 漏掉节点再判断防环。
pub fn folders_to_api(folders: &[Folder]) -> Result<Vec<api::Folder>> {
    folders.iter().map(folder_to_api).collect()
}

/// 文档元数据 → 冻结模型；C1 尚未接入正文，`head` 暂用空串占位（C2 填真实帧引用）。
pub fn document_to_api(document: &Document) -> Result<api::Document> {
    Ok(api::Document {
        doc_uuid: doc_uuid(&document.doc_uuid)?,
        space_id: space_id(&document.space_id)?,
        folder_id: document.folder_id.as_deref().map(folder_id).transpose()?,
        title: document.title.clone(),
        aliases: document.aliases.clone(),
        head: document.head.clone().unwrap_or_default(),
        // 服务端 SQL 用 i32 列存储 revision；负数视为未初始化，避免类型化时回绕。
        revision: u64::try_from(document.revision).unwrap_or_default(),
        deleted_at: document.deleted_at,
        sort_order: document.sort_order,
    })
}

/// 审计条目 → 冻结模型；未认证请求的 actor 用固定系统账号，IP/UA 空串省略。
pub fn audit_to_api(entry: &AuditEntry) -> Result<api::AuditLog> {
    let actor = entry.actor_user_id.as_deref().unwrap_or("system");
    Ok(api::AuditLog {
        created_at: entry.occurred_at,
        actor: user_id(actor)?,
        action: entry.action.clone(),
        target_id: entry.target_id.clone(),
        ip: optional_text(&entry.ip),
        user_agent: optional_text(&entry.user_agent),
    })
}

/// 回收站条目 → 冻结模型；C1 只有文档软删除，其它实体返回 `None` 留给后续阶段。
pub fn trash_to_api(entry: &TrashEntry) -> Result<Option<api::Trash>> {
    if entry.entity_type != "document" {
        return Ok(None);
    }
    let snapshot: Document = serde_json::from_value(entry.snapshot.clone())
        .map_err(|error| CloudError::Serialization(error.to_string()))?;
    let deleted_by = entry.deleted_by.as_deref().unwrap_or("system");
    Ok(Some(api::Trash {
        entity: api::DeletedEntity::Document(document_to_api(&snapshot)?),
        deleted_by: user_id(deleted_by)?,
        purge_at: entry.purge_after,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SpaceRole;
    use serde_json::json;

    fn sample_folder(id: &str, parent: Option<&str>, space: &str) -> Folder {
        Folder {
            folder_id: id.to_owned(),
            space_id: space.to_owned(),
            parent_id: parent.map(str::to_owned),
            name: "文件夹".to_owned(),
            sort_order: 0,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn knowledge_base_conversion_uses_frozen_wire_fields() {
        let server = KnowledgeBase {
            space_id: "space-甲".to_owned(),
            owner_user_id: "user-1".to_owned(),
            slug: "notes".to_owned(),
            name: "我的知识库".to_owned(),
            description: "中文简介".to_owned(),
            icon: String::new(),
            visibility: crate::model::Visibility::Private,
            sort_order: 3,
            archived: false,
            created_at: 1,
            updated_at: 2,
        };
        let api_space = knowledge_base_to_api(&server).expect("样例 ID 必须合法");
        let value = serde_json::to_value(&api_space).expect("冻结模型必须可序列化");
        assert_eq!(value["space_id"], json!("space-甲"));
        assert_eq!(value["slug"], json!("notes"));
        assert_eq!(value["visibility"], json!("private"));
        assert_eq!(value["sort_order"], json!(3));
        assert!(value.get("icon").is_none(), "空图标不应出现在 JSON 里");
        assert!(value.get("role").is_none(), "role 由空间视图单独注入");
    }

    #[test]
    fn folder_cycle_rule_agrees_with_business_expectation() {
        let root = sample_folder("f-root", None, "s1");
        let child = sample_folder("f-child", Some("f-root"), "s1");
        let grandchild = sample_folder("f-grand", Some("f-child"), "s1");
        let other = sample_folder("f-other", None, "s2");
        let folders = folders_to_api(&[root, child, grandchild, other]).expect("样例 ID 必须合法");
        let root_id = api::FolderId::new("f-root").expect("样例 ID 必须合法");
        let child_id = api::FolderId::new("f-child").expect("样例 ID 必须合法");
        let grand_id = api::FolderId::new("f-grand").expect("样例 ID 必须合法");
        let other_id = api::FolderId::new("f-other").expect("样例 ID 必须合法");

        // 把父节点设为自身或后代都会成环；移到根目录合法；跨空间由服务端另行拒绝。
        assert!(api::would_create_cycle(
            &child_id,
            Some(&child_id),
            &folders
        ));
        assert!(api::would_create_cycle(
            &child_id,
            Some(&grand_id),
            &folders
        ));
        assert!(!api::would_create_cycle(
            &grand_id,
            Some(&root_id),
            &folders
        ));
        assert!(!api::would_create_cycle(&grand_id, None, &folders));
        assert!(!api::would_create_cycle(
            &grand_id,
            Some(&other_id),
            &folders
        ));
    }

    #[test]
    fn role_staircase_matches_api_helpers() {
        assert!(crate::model::role_satisfies(
            SpaceRole::Owner,
            SpaceRole::Editor
        ));
        assert!(crate::model::role_satisfies(
            SpaceRole::Editor,
            SpaceRole::Reader
        ));
        assert!(!crate::model::role_satisfies(
            SpaceRole::Reader,
            SpaceRole::Editor
        ));
        assert!(api::SpaceRole::Editor.can_write());
        assert!(!api::SpaceRole::Editor.can_manage());
    }

    #[test]
    fn error_status_mapping_stays_aligned() {
        let cases = [
            api::CloudApiError::BadRequest("字段".to_owned()),
            api::CloudApiError::Unauthorized("过期".to_owned()),
            api::CloudApiError::Forbidden,
            api::CloudApiError::NotFound,
            api::CloudApiError::Conflict("重名".to_owned()),
            api::CloudApiError::PayloadTooLarge("过大".to_owned()),
            api::CloudApiError::RateLimited("频繁".to_owned()),
        ];
        for case in cases {
            let expected = case.status_code();
            let converted = CloudError::from(case);
            assert_eq!(converted.status(), expected, "错误映射必须与冻结契约一致");
        }
    }
}
