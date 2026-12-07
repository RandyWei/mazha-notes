//! PostgreSQL 同步存储后端（D125 默认实现）。
//!
//! 迁移只增不删、幂等执行；正文帧字段是 bytea，为 C2 内容协议预留。
//! 角色、防环、搜索过滤在应用层完成，SQL 只负责持久化与索引查询。

use mazha_cloud_api::{
    Asset, DocUuid, Revision, ShareLink, SharePermission, SpaceId, UserId, content_etag,
};
use postgres::error::SqlState;
use postgres::types::Json;
use postgres::{Client, NoTls, Row};
use std::sync::Mutex;

use crate::error::{CloudError, Result};
use crate::model::{
    AccountStatus, AuditEntry, Credential, CredentialKind, DeviceAuthorization, Document, Folder,
    IdempotencyRecord, KnowledgeBase, LocalAccount, SpaceRole, TrashEntry, UsageCounts,
};
use crate::store::CloudStore;

/// PostgreSQL 存储：同步客户端放在 Mutex 中，所有写操作在同一连接上串行执行。
pub struct PgStore {
    /// 连接串行化可以避免 tiny_http 多线程下的 Client 竞争。
    client: Mutex<Client>,
}

impl PgStore {
    /// 连接 PostgreSQL；连接串来自 `MAZHA_CLOUD_DATABASE_URL`。
    pub fn connect(database_url: &str) -> Result<Self> {
        let client = Client::connect(database_url, NoTls)?;
        Ok(Self::from_client(client))
    }

    /// 用已有客户端构造存储，便于集成测试复用连接。
    pub fn from_client(client: Client) -> Self {
        Self {
            client: Mutex::new(client),
        }
    }

    /// 幂等执行全部迁移；迁移版本表用 ON CONFLICT 避免重复登记。
    pub fn migrate(&self) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        transaction.batch_execute(include_str!("../migrations/001_init.sql"))?;
        // 002 同样用 IF NOT EXISTS + ON CONFLICT，升级安装与全新安装都走同一路径。
        transaction.batch_execute(include_str!("../migrations/002_assets.sql"))?;
        // 003 依然只增不删：建表/建索引都带 IF NOT EXISTS，版本登记 ON CONFLICT，重复迁移幂等。
        transaction.batch_execute(include_str!("../migrations/003_shares.sql"))?;
        // 004 接 C5 历史与清理索引：同样只用 IF NOT EXISTS + ON CONFLICT，重复迁移幂等。
        transaction.batch_execute(include_str!("../migrations/004_history.sql"))?;
        transaction.commit()?;
        Ok(())
    }

    /// 只读诊断：返回已登记的迁移版本（升序），不执行任何写入。
    ///
    /// `mzctl check` 用它判断实例是否已迁移；表不存在时返回空列表，
    /// 由调用方给出「请先执行 mzctl migrate」的中文提示。
    ///
    /// # Errors
    /// 连接异常或查询失败时返回存储错误。
    pub fn applied_migrations(&self) -> Result<Vec<i32>> {
        let mut client = self.lock()?;
        let exists: Option<i32> = client
            .query_opt(
                "SELECT 1 FROM information_schema.tables WHERE table_name = 'schema_migrations'",
                &[],
            )?
            .map(|_| 1);
        if exists.is_none() {
            return Ok(Vec::new());
        }
        let rows = client.query(
            "SELECT version FROM schema_migrations ORDER BY version",
            &[],
        )?;
        Ok(rows.iter().map(|row| row.get::<_, i32>(0)).collect())
    }

    /// 只读诊断：返回核心表的行数，供备份前后比对与部署健康检查。
    ///
    /// 表名硬编码在服务端侧，不接受外部输入，避免诊断接口变成任意表读取入口。
    ///
    /// # Errors
    /// 表缺失或查询失败时返回存储错误。
    pub fn table_counts(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        const TABLES: [&str; 14] = [
            "users",
            "credentials",
            "device_codes",
            "spaces",
            "space_members",
            "folders",
            "documents",
            "doc_bodies",
            "audit_log",
            "trash",
            "idempotency",
            "assets",
            "shares",
            "revisions",
        ];
        let mut client = self.lock()?;
        let mut counts = std::collections::BTreeMap::new();
        for table in TABLES {
            // 表名来自上面的常量白名单，直接拼进 SQL 不会引入注入。
            let row = client.query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])?;
            counts.insert(table.to_owned(), row.get::<_, i64>(0));
        }
        Ok(counts)
    }

    /// 加锁并把锁中毒转换为存储错误。
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Client>> {
        self.client
            .lock()
            .map_err(|_| CloudError::Storage("Postgres 连接锁已中毒".to_owned()))
    }
}

/// 把唯一键/外键冲突映射为契约中的 409/404，而不是 500。
fn map_write_error(error: postgres::Error, conflict_message: &str) -> CloudError {
    let is_unique = error
        .as_db_error()
        .is_some_and(|db| db.code() == &SqlState::UNIQUE_VIOLATION);
    let is_missing_parent = error
        .as_db_error()
        .is_some_and(|db| db.code() == &SqlState::FOREIGN_KEY_VIOLATION);
    if is_unique {
        CloudError::Conflict(conflict_message.to_owned())
    } else if is_missing_parent {
        CloudError::NotFound
    } else {
        CloudError::from(error)
    }
}

/// 把execute 的受影响行数转成「必须存在」语义。
fn require_rows(rows: u64) -> Result<()> {
    if rows == 0 {
        Err(CloudError::NotFound)
    } else {
        Ok(())
    }
}

/// 把 serde 枚举序列化为数据库里的 lowercase 文本。
fn enum_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// 从 lowercase 文本还原枚举；未知值按参数错误处理，避免悄悄提升权限。
fn parse_enum<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(|error| CloudError::Storage(format!("枚举值 {value} 无法识别：{error}")))
}

/// 行 → 本地账号。
fn account_from_row(row: &Row) -> LocalAccount {
    LocalAccount {
        user_id: row.get("user_id"),
        username: row.get("username"),
        password_hash: row.get("password_hash"),
        is_admin: row.get("is_admin"),
        status: parse_enum::<AccountStatus>(&row.get::<_, String>("status"))
            .unwrap_or(AccountStatus::Disabled),
        created_at: row.get("created_at"),
    }
}

/// 行 → 凭证；token_hash 只在服务端内部流转。
fn credential_from_row(row: &Row) -> Result<Credential> {
    Ok(Credential {
        credential_id: row.get("credential_id"),
        user_id: row.get("user_id"),
        token_hash: row.get("token_hash"),
        kind: parse_enum::<CredentialKind>(&row.get::<_, String>("kind"))?,
        scopes: serde_json::from_str(&row.get::<_, String>("scopes"))?,
        expires_at: row.get("expires_at"),
        revoked_at: row.get("revoked_at"),
        created_at: row.get("created_at"),
    })
}

/// 行 → 设备授权码。
fn device_from_row(row: &Row) -> Result<DeviceAuthorization> {
    Ok(DeviceAuthorization {
        code_hash: row.get("code_hash"),
        verification_uri: row.get("verification_uri"),
        user_id: row.get("user_id"),
        confirmed: row.get("confirmed"),
        consumed: row.get("consumed"),
        expires_at: row.get("expires_at"),
        created_at: row.get("created_at"),
    })
}

/// 行 → 知识库。
fn space_from_row(row: &Row) -> Result<KnowledgeBase> {
    Ok(KnowledgeBase {
        space_id: row.get("space_id"),
        owner_user_id: row.get("owner_user_id"),
        slug: row.get("slug"),
        name: row.get("name"),
        description: row.get("description"),
        icon: row.get("icon"),
        visibility: parse_enum::<crate::model::Visibility>(&row.get::<_, String>("visibility"))?,
        sort_order: row.get("sort_order"),
        archived: row.get("archived"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// 行 → 文件夹。
fn folder_from_row(row: &Row) -> Folder {
    Folder {
        folder_id: row.get("folder_id"),
        space_id: row.get("space_id"),
        parent_id: row.get("parent_id"),
        name: row.get("name"),
        sort_order: row.get("sort_order"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

/// 行 → 文档元数据（revision 列是 INTEGER，取出后宽化为 i64）。
fn document_from_row(row: &Row) -> Result<Document> {
    let aliases: serde_json::Value = row.get("aliases");
    Ok(Document {
        doc_uuid: row.get("doc_uuid"),
        space_id: row.get("space_id"),
        folder_id: row.get("folder_id"),
        title: row.get("title"),
        aliases: serde_json::from_value(aliases)?,
        head: row.get("head"),
        revision: i64::from(row.get::<_, i32>("revision")),
        sort_order: row.get("sort_order"),
        deleted_at: row.get("deleted_at"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// 行 → 附件元数据；空间 ID 按冻结类型校验，避免脏数据变成跨库越权入口。
fn asset_from_row(row: &Row) -> Result<Asset> {
    let space_id = row.get::<_, String>("space_id");
    Ok(Asset {
        asset_hash: row.get("asset_hash"),
        space_id: SpaceId::new(space_id)?,
        mime_type: row.get("mime_type"),
        size_bytes: u64::try_from(row.get::<_, i64>("size_bytes")).unwrap_or(0),
        ref_count: u64::try_from(row.get::<_, i64>("ref_count")).unwrap_or(0),
    })
}

/// 把整批帧编码进 doc_bodies.frame（bytea）；列只有一根 bytea，不新增迁移列。
///
/// # Errors
/// bincode 序列化失败（理论上不会发生）映射为存储错误。
fn encode_frames(frames: &[Vec<u8>]) -> Result<Vec<u8>> {
    bincode::serialize(frames)
        .map_err(|error| CloudError::Storage(format!("正文帧编码失败：{error}")))
}

/// 从 doc_bodies.frame 还原帧顺序；历史脏数据不允许被当成空正文静默接受。
///
/// # Errors
/// bincode 解码失败映射为存储错误，避免客户端拿到无法解释的帧序列。
fn decode_frames(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    bincode::deserialize(bytes)
        .map_err(|error| CloudError::Storage(format!("正文帧解码失败：{error}")))
}

/// 行 → 文档分享链接；权限只允许冻结的 `view`，其余值当存储错误处理。
fn share_from_row(row: &Row) -> Result<ShareLink> {
    let permission = row.get::<_, String>("permission");
    if permission != SharePermission::View.as_str() {
        // 不猜测未知权限的含义：错误提升为存储错误，避免脏数据被当成可访问的 view。
        return Err(CloudError::Storage(format!(
            "分享权限 {permission} 无法识别"
        )));
    }
    Ok(ShareLink {
        token_hash: row.get("token_hash"),
        doc_uuid: DocUuid::new(row.get::<_, String>("doc_uuid"))?,
        permission: SharePermission::View,
        password_hash: row.get("password_hash"),
        expires_at: row.get("expires_at"),
        revoked_at: row.get("revoked_at"),
        // BIGINT 读出为 i64；负数是脏数据，退化为 0 而不是变成巨大无符号数。
        view_count: u64::try_from(row.get::<_, i64>("view_count")).unwrap_or(0),
        created_by: UserId::new(row.get::<_, String>("created_by"))?,
    })
}

/// 行 → 审计条目。
fn audit_from_row(row: &Row) -> AuditEntry {
    AuditEntry {
        audit_id: row.get("audit_id"),
        occurred_at: row.get("occurred_at"),
        actor_user_id: row.get("actor_user_id"),
        action: row.get("action"),
        target_id: row.get("target_id"),
        ip: row.get("ip"),
        user_agent: row.get("user_agent"),
    }
}

/// 行 → 历史快照；`size_bytes` 只用于摘要统计，快照本体按原始字节返回。
fn revision_from_row(row: &Row) -> Result<Revision> {
    Ok(Revision {
        revision_id: row.get("revision_id"),
        doc_uuid: DocUuid::new(row.get::<_, String>("doc_uuid"))?,
        snapshot: row.get("snapshot"),
        author: UserId::new(row.get::<_, String>("author"))?,
        created_at: row.get("created_at"),
        summary: row.get("summary"),
    })
}

/// 行 → 回收站条目；snapshot 是 JSONB，直接交给调用方还原实体。
fn trash_from_row(row: &Row) -> Result<TrashEntry> {
    Ok(TrashEntry {
        trash_id: row.get("trash_id"),
        entity_type: row.get("entity_type"),
        entity_id: row.get("entity_id"),
        snapshot: row.get("snapshot"),
        deleted_by: row.get("deleted_by"),
        deleted_at: row.get("deleted_at"),
        purge_after: row.get("purge_after"),
    })
}

/// 把 COUNT/SUM 的 i64 宽化为 u64；脏数据出现负数时按 0 处理，避免变成巨大配额。
fn nonnegative_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

impl CloudStore for PgStore {
    fn count_users(&self) -> Result<usize> {
        let mut client = self.lock()?;
        let count: i64 = client.query_one("SELECT COUNT(*) FROM users", &[])?.get(0);
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    fn insert_user(&self, user: &LocalAccount) -> Result<()> {
        let mut client = self.lock()?;
        client
            .execute(
                "INSERT INTO users (user_id, username, password_hash, is_admin, status, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &user.user_id,
                    &user.username,
                    &user.password_hash,
                    &user.is_admin,
                    &enum_text(&user.status),
                    &user.created_at,
                ],
            )
            .map_err(|error| map_write_error(error, "用户名或用户 ID 已存在"))?;
        Ok(())
    }

    fn user_by_id(&self, user_id: &str) -> Result<Option<LocalAccount>> {
        let mut client = self.lock()?;
        Ok(client
            .query_opt("SELECT * FROM users WHERE user_id = $1", &[&user_id])?
            .as_ref()
            .map(account_from_row))
    }

    fn user_by_username(&self, username: &str) -> Result<Option<LocalAccount>> {
        let mut client = self.lock()?;
        Ok(client
            .query_opt("SELECT * FROM users WHERE username = $1", &[&username])?
            .as_ref()
            .map(account_from_row))
    }

    fn set_user_status(&self, user_id: &str, status: AccountStatus) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE users SET status = $2 WHERE user_id = $1",
            &[&user_id, &enum_text(&status)],
        )?;
        require_rows(rows)
    }

    fn insert_credential(&self, credential: &Credential) -> Result<()> {
        let mut client = self.lock()?;
        let scopes = serde_json::to_string(&credential.scopes)?;
        client
            .execute(
                "INSERT INTO credentials (credential_id, user_id, token_hash, kind, scopes,
                    expires_at, revoked_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &credential.credential_id,
                    &credential.user_id,
                    &credential.token_hash,
                    &enum_text(&credential.kind),
                    &scopes,
                    &credential.expires_at,
                    &credential.revoked_at,
                    &credential.created_at,
                ],
            )
            .map_err(|error| map_write_error(error, "凭证已存在"))?;
        Ok(())
    }

    fn credential_by_hash(&self, token_hash: &str) -> Result<Option<Credential>> {
        let mut client = self.lock()?;
        client
            .query_opt(
                "SELECT * FROM credentials WHERE token_hash = $1",
                &[&token_hash],
            )?
            .as_ref()
            .map(credential_from_row)
            .transpose()
    }

    fn revoke_credential(&self, credential_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE credentials SET revoked_at = $2 WHERE credential_id = $1 AND revoked_at IS NULL",
            &[&credential_id, &crate::model::now_secs()],
        )?;
        require_rows(rows)
    }

    fn list_credentials(&self, user_id: &str) -> Result<Vec<Credential>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT * FROM credentials WHERE user_id = $1 ORDER BY created_at DESC",
                &[&user_id],
            )?
            .iter()
            .map(credential_from_row)
            .collect()
    }

    fn insert_device_code(&self, code: &DeviceAuthorization) -> Result<()> {
        let mut client = self.lock()?;
        client
            .execute(
                "INSERT INTO device_codes (code_hash, verification_uri, user_id, confirmed,
                    consumed, expires_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &code.code_hash,
                    &code.verification_uri,
                    &code.user_id,
                    &code.confirmed,
                    &code.consumed,
                    &code.expires_at,
                    &code.created_at,
                ],
            )
            .map_err(|error| map_write_error(error, "设备码已存在"))?;
        Ok(())
    }

    fn device_code_by_hash(&self, code_hash: &str) -> Result<Option<DeviceAuthorization>> {
        let mut client = self.lock()?;
        client
            .query_opt(
                "SELECT * FROM device_codes WHERE code_hash = $1",
                &[&code_hash],
            )?
            .as_ref()
            .map(device_from_row)
            .transpose()
    }

    fn confirm_device_code(&self, code_hash: &str, user_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE device_codes SET confirmed = TRUE, user_id = $2 WHERE code_hash = $1",
            &[&code_hash, &user_id],
        )?;
        require_rows(rows)
    }

    fn consume_device_code(&self, code_hash: &str) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE device_codes SET consumed = TRUE WHERE code_hash = $1 AND consumed = FALSE",
            &[&code_hash],
        )?;
        require_rows(rows)
    }

    fn insert_space(&self, space: &KnowledgeBase) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        transaction
            .execute(
                "INSERT INTO spaces (space_id, owner_user_id, slug, name, description, icon,
                    visibility, sort_order, archived, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[
                    &space.space_id,
                    &space.owner_user_id,
                    &space.slug,
                    &space.name,
                    &space.description,
                    &space.icon,
                    &enum_text(&space.visibility),
                    &space.sort_order,
                    &space.archived,
                    &space.created_at,
                    &space.updated_at,
                ],
            )
            .map_err(|error| map_write_error(error, "知识库 ID 或 slug 已存在"))?;
        transaction.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES ($1, $2, $3)",
            &[
                &space.space_id,
                &space.owner_user_id,
                &enum_text(&SpaceRole::Owner),
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn space_by_id(&self, space_id: &str) -> Result<Option<KnowledgeBase>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM spaces WHERE space_id = $1", &[&space_id])?
            .as_ref()
            .map(space_from_row)
            .transpose()
    }

    fn space_by_slug(&self, slug: &str) -> Result<Option<KnowledgeBase>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM spaces WHERE slug = $1", &[&slug])?
            .as_ref()
            .map(space_from_row)
            .transpose()
    }

    fn list_spaces_for_user(&self, user_id: &str) -> Result<Vec<KnowledgeBase>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT DISTINCT s.* FROM spaces s
                 LEFT JOIN space_members m ON m.space_id = s.space_id
                 WHERE s.owner_user_id = $1 OR m.user_id = $1
                 ORDER BY s.sort_order, s.created_at",
                &[&user_id],
            )?
            .iter()
            .map(space_from_row)
            .collect()
    }

    fn update_space(&self, space: &KnowledgeBase) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client
            .execute(
                "UPDATE spaces SET slug = $2, name = $3, description = $4, icon = $5,
                    visibility = $6, sort_order = $7, archived = $8, updated_at = $9
                 WHERE space_id = $1",
                &[
                    &space.space_id,
                    &space.slug,
                    &space.name,
                    &space.description,
                    &space.icon,
                    &enum_text(&space.visibility),
                    &space.sort_order,
                    &space.archived,
                    &space.updated_at,
                ],
            )
            .map_err(|error| map_write_error(error, "slug 已被其他知识库使用"))?;
        require_rows(rows)
    }

    fn delete_space(&self, space_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute("DELETE FROM spaces WHERE space_id = $1", &[&space_id])?;
        require_rows(rows)
    }

    fn set_member_role(&self, space_id: &str, user_id: &str, role: SpaceRole) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES ($1, $2, $3)
             ON CONFLICT (space_id, user_id) DO UPDATE SET role = EXCLUDED.role",
            &[&space_id, &user_id, &enum_text(&role)],
        )?;
        require_rows(rows)
    }

    fn role_for(&self, space_id: &str, user_id: &str) -> Result<Option<SpaceRole>> {
        let mut client = self.lock()?;
        let row = client.query_opt(
            "SELECT CASE WHEN s.owner_user_id = $2 THEN 'owner'
                        ELSE (SELECT m.role FROM space_members m
                              WHERE m.space_id = s.space_id AND m.user_id = $2) END AS role
                 FROM spaces s WHERE s.space_id = $1",
            &[&space_id, &user_id],
        )?;
        row.as_ref()
            .map(|row| row.get::<_, Option<String>>("role"))
            .map(|role| {
                role.map(|value| parse_enum::<SpaceRole>(&value))
                    .transpose()
            })
            .unwrap_or(Ok(None))
    }

    fn insert_folder(&self, folder: &Folder) -> Result<()> {
        let mut client = self.lock()?;
        client
            .execute(
                "INSERT INTO folders (folder_id, space_id, parent_id, name, sort_order,
                    created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &folder.folder_id,
                    &folder.space_id,
                    &folder.parent_id,
                    &folder.name,
                    &folder.sort_order,
                    &folder.created_at,
                    &folder.updated_at,
                ],
            )
            .map_err(|error| map_write_error(error, "文件夹 ID 已存在"))?;
        Ok(())
    }

    fn folder_by_id(&self, folder_id: &str) -> Result<Option<Folder>> {
        let mut client = self.lock()?;
        Ok(client
            .query_opt("SELECT * FROM folders WHERE folder_id = $1", &[&folder_id])?
            .as_ref()
            .map(folder_from_row))
    }

    fn list_folders(&self, space_id: &str) -> Result<Vec<Folder>> {
        let mut client = self.lock()?;
        Ok(client
            .query(
                "SELECT * FROM folders WHERE space_id = $1 ORDER BY sort_order, name",
                &[&space_id],
            )?
            .iter()
            .map(folder_from_row)
            .collect())
    }

    fn update_folder(&self, folder: &Folder) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE folders SET name = $2, sort_order = $3, updated_at = $4
             WHERE folder_id = $1",
            &[
                &folder.folder_id,
                &folder.name,
                &folder.sort_order,
                &folder.updated_at,
            ],
        )?;
        require_rows(rows)
    }

    fn move_folder(&self, folder_id: &str, parent_id: Option<&str>) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        let folder = transaction
            .query_opt("SELECT * FROM folders WHERE folder_id = $1", &[&folder_id])?
            .as_ref()
            .map(folder_from_row)
            .ok_or(CloudError::NotFound)?;
        if let Some(parent) = parent_id {
            let parent_row = transaction
                .query_opt(
                    "SELECT space_id FROM folders WHERE folder_id = $1",
                    &[&parent],
                )?
                .ok_or(CloudError::NotFound)?;
            let parent_space: String = parent_row.get("space_id");
            if parent_space != folder.space_id {
                return Err(CloudError::BadRequest("不能跨知识库移动文件夹".to_owned()));
            }
            // 防环必须在同一事务里查祖先链：若 parent 是自身的后代，移动后整棵树不再有根。
            let mut cursor = Some(parent.to_owned());
            let mut hops = 0;
            while let Some(current) = cursor {
                if current == folder_id {
                    return Err(CloudError::Conflict(
                        "不能把文件夹移动到自身或其后代之下".to_owned(),
                    ));
                }
                cursor = transaction
                    .query_opt(
                        "SELECT parent_id FROM folders WHERE folder_id = $1",
                        &[&current],
                    )?
                    .and_then(|row| row.get::<_, Option<String>>("parent_id"));
                hops += 1;
                if hops > 10_000 {
                    return Err(CloudError::Conflict("文件夹层级异常".to_owned()));
                }
            }
        }
        transaction.execute(
            "UPDATE folders SET parent_id = $2, updated_at = $3 WHERE folder_id = $1",
            &[&folder_id, &parent_id, &crate::model::now_secs()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn delete_folder(&self, folder_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        // CTE 的锚点会无条件返回输入 ID，先确认文件夹真实存在再递归。
        if transaction
            .query_opt("SELECT 1 FROM folders WHERE folder_id = $1", &[&folder_id])?
            .is_none()
        {
            return Err(CloudError::NotFound);
        }
        // 递归收集子树，避免只删父节点留下 parent_id 悬空的子文件夹。
        let rows = transaction.query(
            "WITH RECURSIVE sub(id) AS (
                SELECT $1::text
                UNION ALL
                SELECT f.folder_id FROM folders f JOIN sub ON f.parent_id = sub.id
             )
             SELECT id FROM sub",
            &[&folder_id],
        )?;
        if rows.is_empty() {
            return Err(CloudError::NotFound);
        }
        let ids: Vec<String> = rows.iter().map(|row| row.get::<_, String>("id")).collect();
        for id in &ids {
            // 文档身份独立于文件夹：删除目录只把文档放回空间根，不删文档。
            transaction.execute(
                "UPDATE documents SET folder_id = NULL WHERE folder_id = $1",
                &[id],
            )?;
            transaction.execute("DELETE FROM folders WHERE folder_id = $1", &[id])?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn insert_document(&self, document: &Document) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        transaction
            .execute(
                "INSERT INTO documents (doc_uuid, space_id, folder_id, title, aliases, head,
                    revision, sort_order, deleted_at, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[
                    &document.doc_uuid,
                    &document.space_id,
                    &document.folder_id,
                    &document.title,
                    &Json(&document.aliases),
                    &document.head,
                    &(i32::try_from(document.revision).unwrap_or(i32::MAX)),
                    &document.sort_order,
                    &document.deleted_at,
                    &document.created_at,
                    &document.updated_at,
                ],
            )
            .map_err(|error| map_write_error(error, "文档 UUID 已存在"))?;
        // 建元数据时同步建空正文行：首次写入也能直接 SELECT ... FOR UPDATE，
        // 不需要先插入再回滚，避免并发首写出现两行或互相等锁。
        transaction
            .execute(
                "INSERT INTO doc_bodies (doc_uuid, frame, etag, updated_at)
                 VALUES ($1, $2, $3, $4)",
                &[
                    &document.doc_uuid,
                    &encode_frames(&[])?,
                    &content_etag(&[], &[]),
                    &document.updated_at,
                ],
            )
            .map_err(|error| map_write_error(error, "文档 UUID 已存在"))?;
        transaction.commit()?;
        Ok(())
    }

    fn document_by_uuid(&self, doc_uuid: &str) -> Result<Option<Document>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM documents WHERE doc_uuid = $1", &[&doc_uuid])?
            .as_ref()
            .map(document_from_row)
            .transpose()
    }

    fn content_frames(&self, doc_uuid: &str) -> Result<Option<(Vec<Vec<u8>>, String)>> {
        let mut client = self.lock()?;
        client
            .query_opt(
                "SELECT frame, etag FROM doc_bodies WHERE doc_uuid = $1",
                &[&doc_uuid],
            )?
            .map(|row| {
                let etag: String = row.get("etag");
                Ok((decode_frames(&row.get::<_, Vec<u8>>("frame"))?, etag))
            })
            .transpose()
    }

    fn append_content_frames(
        &self,
        doc_uuid: &str,
        frames: &[Vec<u8>],
        expected_etag: Option<&str>,
        new_etag: &str,
    ) -> Result<()> {
        let mut client = self.lock()?;
        let mut transaction = client.transaction()?;
        // 兼容 C1 留下的只有元数据、没有正文行的文档：在事务内补一行空正文。
        // ON CONFLICT DO NOTHING 让多实例并发首写时只有一行可供后续锁定。
        transaction.execute(
            "INSERT INTO doc_bodies (doc_uuid, frame, etag, updated_at)
             SELECT d.doc_uuid, $2, $3, d.updated_at FROM documents d WHERE d.doc_uuid = $1
             ON CONFLICT (doc_uuid) DO NOTHING",
            &[&doc_uuid, &encode_frames(&[])?, &content_etag(&[], &[])],
        )?;
        // 行锁与 etag 比较必须在同一事务内：另一个连接若先提交，这里会看到新 etag 并拒绝。
        let row = transaction
            .query_opt(
                "SELECT frame, etag FROM doc_bodies WHERE doc_uuid = $1 FOR UPDATE",
                &[&doc_uuid],
            )?
            .ok_or(CloudError::NotFound)?;
        let current_etag: String = row.get("etag");
        if expected_etag.is_some_and(|expected| expected != current_etag) {
            return Err(CloudError::Conflict(
                "正文已被其他请求更新，请重新拉取后重试".to_owned(),
            ));
        }
        let mut all_frames = decode_frames(&row.get::<_, Vec<u8>>("frame"))?;
        all_frames.extend_from_slice(frames);
        let rows = transaction.execute(
            "UPDATE doc_bodies SET frame = $2, etag = $3, updated_at = $4 WHERE doc_uuid = $1",
            &[
                &doc_uuid,
                &encode_frames(&all_frames)?,
                &new_etag,
                &crate::model::now_secs(),
            ],
        )?;
        require_rows(rows)?;
        transaction.commit()?;
        Ok(())
    }

    fn list_documents(&self, space_id: &str) -> Result<Vec<Document>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT * FROM documents WHERE space_id = $1 AND deleted_at IS NULL
                 ORDER BY sort_order, title",
                &[&space_id],
            )?
            .iter()
            .map(document_from_row)
            .collect()
    }

    fn update_document(&self, document: &Document) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE documents SET folder_id = $2, title = $3, aliases = $4, head = $5,
                revision = $6, sort_order = $7, deleted_at = $8, updated_at = $9
             WHERE doc_uuid = $1",
            &[
                &document.doc_uuid,
                &document.folder_id,
                &document.title,
                &Json(&document.aliases),
                &document.head,
                &(i32::try_from(document.revision).unwrap_or(i32::MAX)),
                &document.sort_order,
                &document.deleted_at,
                &document.updated_at,
            ],
        )?;
        require_rows(rows)
    }

    fn soft_delete_document(&self, doc_uuid: &str, at: i64) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE documents SET deleted_at = $2, updated_at = $2
             WHERE doc_uuid = $1 AND deleted_at IS NULL",
            &[&doc_uuid, &at],
        )?;
        require_rows(rows)
    }

    fn search_documents(&self, query: &str, user_id: &str) -> Result<Vec<Document>> {
        let mut client = self.lock()?;
        let needle = format!("%{}%", query.trim());
        // 权限过滤写在 SQL 里：只读成员也只看到自己有角色的空间，返回后再无二次放宽。
        client
            .query(
                "SELECT d.* FROM documents d
                 WHERE d.deleted_at IS NULL
                   AND (d.title ILIKE $1 OR d.aliases::text ILIKE $1)
                   AND (EXISTS (SELECT 1 FROM spaces s
                                WHERE s.space_id = d.space_id AND s.owner_user_id = $2)
                        OR EXISTS (SELECT 1 FROM space_members m
                                   WHERE m.space_id = d.space_id AND m.user_id = $2))
                 ORDER BY d.space_id, d.sort_order, d.title",
                &[&needle, &user_id],
            )?
            .iter()
            .map(document_from_row)
            .collect()
    }

    fn insert_asset(&self, asset: &Asset) -> Result<()> {
        let mut client = self.lock()?;
        // 哈希是主键：重复导入同内容时保留已有记录，不能让后一个空间改写归属。
        client.execute(
            "INSERT INTO assets (asset_hash, space_id, mime_type, size_bytes, ref_count)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (asset_hash) DO NOTHING",
            &[
                &asset.asset_hash,
                &asset.space_id.as_str(),
                &asset.mime_type,
                &(i64::try_from(asset.size_bytes).unwrap_or(i64::MAX)),
                &(i64::try_from(asset.ref_count).unwrap_or(i64::MAX)),
            ],
        )?;
        Ok(())
    }

    fn asset_by_hash(&self, hash: &str) -> Result<Option<Asset>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM assets WHERE asset_hash = $1", &[&hash])?
            .as_ref()
            .map(asset_from_row)
            .transpose()
    }

    fn list_assets(&self, space_id: &str) -> Result<Vec<Asset>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT * FROM assets WHERE space_id = $1 ORDER BY asset_hash",
                &[&space_id],
            )?
            .iter()
            .map(asset_from_row)
            .collect()
    }

    fn set_asset_ref_count(&self, hash: &str, count: u64) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE assets SET ref_count = $2 WHERE asset_hash = $1",
            &[&hash, &(i64::try_from(count).unwrap_or(i64::MAX))],
        )?;
        require_rows(rows)
    }

    fn insert_share(&self, share: &ShareLink) -> Result<()> {
        let mut client = self.lock()?;
        client
            .execute(
                "INSERT INTO shares (token_hash, doc_uuid, permission, password_hash,
                    expires_at, revoked_at, view_count, created_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &share.token_hash,
                    &share.doc_uuid.as_str(),
                    &share.permission.as_str(),
                    &share.password_hash,
                    &share.expires_at,
                    &share.revoked_at,
                    &(i64::try_from(share.view_count).unwrap_or(i64::MAX)),
                    &share.created_by.as_str(),
                ],
            )
            // token_hash 是主键：重复创建返回 409，外键缺失（文档/用户）返回 404。
            .map_err(|error| map_write_error(error, "分享链接已存在"))?;
        Ok(())
    }

    fn share_by_hash(&self, token_hash: &str) -> Result<Option<ShareLink>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM shares WHERE token_hash = $1", &[&token_hash])?
            .as_ref()
            .map(share_from_row)
            .transpose()
    }

    fn list_shares(&self, doc_uuid: &str) -> Result<Vec<ShareLink>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT * FROM shares WHERE doc_uuid = $1 ORDER BY token_hash",
                &[&doc_uuid],
            )?
            .iter()
            .map(share_from_row)
            .collect()
    }

    fn revoke_share(&self, doc_uuid: &str, token_hash: &str, now: i64) -> Result<()> {
        let mut client = self.lock()?;
        let rows = client.execute(
            "UPDATE shares SET revoked_at = $1
             WHERE token_hash = $2 AND doc_uuid = $3 AND revoked_at IS NULL",
            &[&now, &token_hash, &doc_uuid],
        )?;
        if rows > 0 {
            return Ok(());
        }
        // 零行有两类原因：已撤销（幂等成功）或哈希不存在/不属于该文档（NotFound）。
        // 再查一次限定 doc_uuid，既保留重复撤销的幂等，也挡住跨文档撤销。
        let existing = client.query_opt(
            "SELECT 1 FROM shares WHERE token_hash = $1 AND doc_uuid = $2",
            &[&token_hash, &doc_uuid],
        )?;
        if existing.is_some() {
            Ok(())
        } else {
            Err(CloudError::NotFound)
        }
    }

    fn increment_share_view(&self, token_hash: &str) -> Result<()> {
        let mut client = self.lock()?;
        // 不加 RETURNING 也不检查行数：撤销与浏览计数并发时，链接消失属于正常竞态。
        client.execute(
            "UPDATE shares SET view_count = view_count + 1 WHERE token_hash = $1",
            &[&token_hash],
        )?;
        Ok(())
    }

    fn append_audit(&self, entry: &AuditEntry) -> Result<()> {
        let mut client = self.lock()?;
        client.execute(
            "INSERT INTO audit_log (audit_id, occurred_at, actor_user_id, action, target_id,
                ip, user_agent)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &entry.audit_id,
                &entry.occurred_at,
                &entry.actor_user_id,
                &entry.action,
                &entry.target_id,
                &entry.ip,
                &entry.user_agent,
            ],
        )?;
        Ok(())
    }

    fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let mut client = self.lock()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(client
            .query(
                "SELECT * FROM audit_log ORDER BY occurred_at DESC, audit_id DESC LIMIT $1",
                &[&limit],
            )?
            .iter()
            .map(audit_from_row)
            .collect())
    }

    fn insert_trash(&self, entry: &TrashEntry) -> Result<()> {
        let mut client = self.lock()?;
        client.execute(
            "INSERT INTO trash (trash_id, entity_type, entity_id, snapshot, deleted_by,
                deleted_at, purge_after)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &entry.trash_id,
                &entry.entity_type,
                &entry.entity_id,
                &Json(&entry.snapshot),
                &entry.deleted_by,
                &entry.deleted_at,
                &entry.purge_after,
            ],
        )?;
        Ok(())
    }

    fn insert_revision(&self, revision: &Revision) -> Result<()> {
        let mut client = self.lock()?;
        // size_bytes 从内存里的快照长度推导：调用方不需要也无法伪造摘要大小。
        client
            .execute(
                "INSERT INTO revisions (revision_id, doc_uuid, author, created_at, summary,
                    snapshot, size_bytes)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &revision.revision_id,
                    &revision.doc_uuid.as_str(),
                    &revision.author.as_str(),
                    &revision.created_at,
                    &revision.summary,
                    &revision.snapshot,
                    &i64::try_from(revision.snapshot.len()).unwrap_or(i64::MAX),
                ],
            )
            // revision_id 是主键（重复 409），doc_uuid 外键缺失按 404 处理。
            .map_err(|error| map_write_error(error, "历史快照 ID 已存在"))?;
        Ok(())
    }

    fn revision_by_id(&self, doc_uuid: &str, revision_id: &str) -> Result<Option<Revision>> {
        let mut client = self.lock()?;
        // doc_uuid 与 revision_id 同时进 WHERE：持有另一文档的 ID 不能读到别人的快照。
        client
            .query_opt(
                "SELECT revision_id, doc_uuid, author, created_at, summary, snapshot
                 FROM revisions WHERE doc_uuid = $1 AND revision_id = $2",
                &[&doc_uuid, &revision_id],
            )?
            .as_ref()
            .map(revision_from_row)
            .transpose()
    }

    fn list_revisions(&self, doc_uuid: &str) -> Result<Vec<Revision>> {
        let mut client = self.lock()?;
        client
            .query(
                "SELECT revision_id, doc_uuid, author, created_at, summary, snapshot
                 FROM revisions WHERE doc_uuid = $1
                 ORDER BY created_at DESC, revision_id DESC",
                &[&doc_uuid],
            )?
            .iter()
            .map(revision_from_row)
            .collect()
    }

    fn delete_revision(&self, doc_uuid: &str, revision_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        // 同时限定两个键；不存在或属于其他文档都是 0 行，按幂等成功处理。
        client.execute(
            "DELETE FROM revisions WHERE doc_uuid = $1 AND revision_id = $2",
            &[&doc_uuid, &revision_id],
        )?;
        Ok(())
    }

    fn count_revisions(&self, doc_uuid: &str) -> Result<u64> {
        let mut client = self.lock()?;
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM revisions WHERE doc_uuid = $1",
                &[&doc_uuid],
            )?
            .get(0);
        Ok(nonnegative_u64(count))
    }

    fn list_trash(&self, space: Option<&str>, limit: usize) -> Result<Vec<TrashEntry>> {
        let mut client = self.lock()?;
        // trash 表没有 space 列，用 entity_id 左连接文档：未指定 space 时孤儿条目仍可列举，
        // 指定 space 时只保留仍属于该空间的条目，避免回收站泄露其他空间的存在性。
        let base = "FROM trash t LEFT JOIN documents d
                        ON d.doc_uuid = t.entity_id AND t.entity_type = 'document'
                    WHERE ($1::text IS NULL OR d.space_id = $1)";
        let ordering = "ORDER BY t.deleted_at DESC, t.trash_id DESC";
        let rows = if limit == 0 {
            let sql = format!("SELECT t.* {base} {ordering}");
            client.query(sql.as_str(), &[&space])?
        } else {
            let sql = format!("SELECT t.* {base} {ordering} LIMIT $2");
            client.query(
                sql.as_str(),
                &[&space, &i64::try_from(limit).unwrap_or(i64::MAX)],
            )?
        };
        rows.iter().map(trash_from_row).collect()
    }

    fn trash_by_id(&self, trash_id: &str) -> Result<Option<TrashEntry>> {
        let mut client = self.lock()?;
        client
            .query_opt("SELECT * FROM trash WHERE trash_id = $1", &[&trash_id])?
            .as_ref()
            .map(trash_from_row)
            .transpose()
    }

    fn delete_trash(&self, trash_id: &str) -> Result<()> {
        let mut client = self.lock()?;
        client.execute("DELETE FROM trash WHERE trash_id = $1", &[&trash_id])?;
        Ok(())
    }

    fn visible_documents(&self, user_id: &str, space: Option<&str>) -> Result<Vec<Document>> {
        let mut client = self.lock()?;
        // 权限过滤写在 SQL 里：owner 或 space_members 成员才可见，公开可见性不放宽角色。
        // `$2::text IS NULL` 表示不收窄；指定 space 时仍走同一套角色谓词。
        client
            .query(
                "SELECT d.* FROM documents d
                 WHERE d.deleted_at IS NULL
                   AND ($2::text IS NULL OR d.space_id = $2)
                   AND (EXISTS (SELECT 1 FROM spaces s
                                WHERE s.space_id = d.space_id AND s.owner_user_id = $1)
                        OR EXISTS (SELECT 1 FROM space_members m
                                   WHERE m.space_id = d.space_id AND m.user_id = $1))
                 ORDER BY d.doc_uuid",
                &[&user_id, &space],
            )?
            .iter()
            .map(document_from_row)
            .collect()
    }

    fn count_documents_in_space(&self, space: &str) -> Result<u64> {
        let mut client = self.lock()?;
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM documents WHERE space_id = $1 AND deleted_at IS NULL",
                &[&space],
            )?
            .get(0);
        Ok(nonnegative_u64(count))
    }

    fn count_shares_for_doc(&self, doc_uuid: &str) -> Result<u64> {
        let mut client = self.lock()?;
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM shares WHERE doc_uuid = $1",
                &[&doc_uuid],
            )?
            .get(0);
        Ok(nonnegative_u64(count))
    }

    fn asset_bytes_total(&self) -> Result<u64> {
        let mut client = self.lock()?;
        // assets 主键是内容哈希，天然去重；SUM 在空表上返回 NULL，用 COALESCE 归零。
        let total: i64 = client
            .query_one(
                "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM assets",
                &[],
            )?
            .get(0);
        Ok(nonnegative_u64(total))
    }

    fn usage_counts(&self) -> Result<UsageCounts> {
        let mut client = self.lock()?;
        // 六张表分别计数：口径与单项计数方法完全一致，避免汇总接口与配额检查打架。
        let spaces: i64 = client.query_one("SELECT COUNT(*) FROM spaces", &[])?.get(0);
        let documents: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM documents WHERE deleted_at IS NULL",
                &[],
            )?
            .get(0);
        let assets_bytes: i64 = client
            .query_one(
                "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM assets",
                &[],
            )?
            .get(0);
        // 分享数只统计未撤销且未过期的活跃链接，与 UsageReport 契约一致。
        let now = crate::model::now_secs();
        let shares: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM shares WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > $1)",
                &[&now],
            )?
            .get(0);
        let revisions: i64 = client
            .query_one("SELECT COUNT(*) FROM revisions", &[])?
            .get(0);
        let trash_entries: i64 = client.query_one("SELECT COUNT(*) FROM trash", &[])?.get(0);
        Ok(UsageCounts {
            spaces: nonnegative_u64(spaces),
            documents: nonnegative_u64(documents),
            assets_bytes: nonnegative_u64(assets_bytes),
            shares: nonnegative_u64(shares),
            revisions: nonnegative_u64(revisions),
            trash_entries: nonnegative_u64(trash_entries),
        })
    }

    fn idempotency_get(&self, identity: &str, key_hash: &str) -> Result<Option<IdempotencyRecord>> {
        let mut client = self.lock()?;
        Ok(client
            .query_opt(
                "SELECT response_json, status, created_at FROM idempotency
                 WHERE identity = $1 AND key_hash = $2",
                &[&identity, &key_hash],
            )?
            .as_ref()
            .map(|row| IdempotencyRecord {
                status: u16::try_from(row.get::<_, i32>("status")).unwrap_or(200),
                response_json: row.get("response_json"),
                created_at: row.get("created_at"),
            }))
    }

    fn idempotency_put(
        &self,
        identity: &str,
        key_hash: &str,
        status: u16,
        response_json: &str,
    ) -> Result<()> {
        let mut client = self.lock()?;
        client.execute(
            "INSERT INTO idempotency (identity, key_hash, status, response_json, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (identity, key_hash) DO NOTHING",
            &[
                &identity,
                &key_hash,
                &i32::from(status),
                &response_json,
                &crate::model::now_secs(),
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::store::CloudStore;

    /// 真实 Postgres 集成测试：本机没有 psql/数据库，默认 ignore，不参与普通单测。
    #[test]
    #[ignore = "需要 TEST_DATABASE_URL 与可用 Postgres"]
    fn migrate_and_basic_crud_with_real_postgres() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let store = super::PgStore::connect(&url).expect("应能连接测试数据库");
        store.migrate().expect("迁移应幂等成功");
        store.migrate().expect("重复迁移应仍然成功");
        assert!(store.count_users().is_ok());
    }
}
