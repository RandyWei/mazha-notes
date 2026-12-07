//! 同步云存储抽象与内存实现。
//!
//! `CloudStore` 全部是同步方法，服务端不引入 async；`PgStore` 为默认部署实现，
//! `InMemoryCloudStore` 仅供纯 Rust 单测（无真实网络/数据库）。防环与角色判定都在
//! 应用层完成，两个后端共享同样的语义。

use std::collections::HashMap;
use std::sync::Mutex;

use mazha_cloud_api::{Asset, Revision, ShareLink, content_etag};

use crate::error::{CloudError, Result};
use crate::model::{
    AccountStatus, AuditEntry, Credential, DeviceAuthorization, Document, Folder,
    IdempotencyRecord, KnowledgeBase, LocalAccount, SpaceRole, TrashEntry, UsageCounts,
};

pub use crate::pg::PgStore;

/// 云空间同步存储 trait：账号/凭证/设备码/空间/文件夹/文档/审计/幂等的增删改查。
pub trait CloudStore: Send + Sync {
    /// 统计账号数，用于判断首用户引导。
    fn count_users(&self) -> Result<usize>;
    /// 插入本地账号；用户名或 ID 重复返回冲突。
    fn insert_user(&self, user: &LocalAccount) -> Result<()>;
    /// 按 ID 查账号。
    fn user_by_id(&self, user_id: &str) -> Result<Option<LocalAccount>>;
    /// 按用户名查账号。
    fn user_by_username(&self, username: &str) -> Result<Option<LocalAccount>>;
    /// 修改账号状态（停用后旧凭证仍不可用于写操作）。
    fn set_user_status(&self, user_id: &str, status: AccountStatus) -> Result<()>;

    /// 入库凭证，只接受已经哈希过的 token。
    fn insert_credential(&self, credential: &Credential) -> Result<()>;
    /// 按 token 摘要查凭证。
    fn credential_by_hash(&self, token_hash: &str) -> Result<Option<Credential>>;
    /// 撤销凭证（注销/PAT 删除）。
    fn revoke_credential(&self, credential_id: &str) -> Result<()>;
    /// 列出账号的凭证（调用方负责去掉 token_hash 再返回）。
    fn list_credentials(&self, user_id: &str) -> Result<Vec<Credential>>;

    /// 入库设备授权码，只存短码摘要。
    fn insert_device_code(&self, code: &DeviceAuthorization) -> Result<()>;
    /// 按摘要查设备授权码。
    fn device_code_by_hash(&self, code_hash: &str) -> Result<Option<DeviceAuthorization>>;
    /// 浏览器端用本地账号确认设备码。
    fn confirm_device_code(&self, code_hash: &str, user_id: &str) -> Result<()>;
    /// 标记设备码已换票，防止重复使用。
    fn consume_device_code(&self, code_hash: &str) -> Result<()>;

    /// 创建知识库；slug 全局唯一。
    fn insert_space(&self, space: &KnowledgeBase) -> Result<()>;
    /// 按 ID 查知识库。
    fn space_by_id(&self, space_id: &str) -> Result<Option<KnowledgeBase>>;
    /// 按 slug 查知识库。
    fn space_by_slug(&self, slug: &str) -> Result<Option<KnowledgeBase>>;
    /// 列出当前用户可访问（owner 或成员）的知识库。
    fn list_spaces_for_user(&self, user_id: &str) -> Result<Vec<KnowledgeBase>>;
    /// 更新知识库元数据（改名/排序/可见性/归档）。
    fn update_space(&self, space: &KnowledgeBase) -> Result<()>;
    /// 删除知识库及下级文件夹/文档。
    fn delete_space(&self, space_id: &str) -> Result<()>;
    /// 设置成员角色（owner 专用操作）。
    fn set_member_role(&self, space_id: &str, user_id: &str, role: SpaceRole) -> Result<()>;
    /// 查询用户在某空间的角色；owner 优先于成员表。
    fn role_for(&self, space_id: &str, user_id: &str) -> Result<Option<SpaceRole>>;

    /// 创建文件夹。
    fn insert_folder(&self, folder: &Folder) -> Result<()>;
    /// 按 ID 查文件夹。
    fn folder_by_id(&self, folder_id: &str) -> Result<Option<Folder>>;
    /// 列出空间下所有文件夹。
    fn list_folders(&self, space_id: &str) -> Result<Vec<Folder>>;
    /// 更新文件夹名称/排序（不用于移动）。
    fn update_folder(&self, folder: &Folder) -> Result<()>;
    /// 移动文件夹；若 parent 在自身子树内返回冲突（防环）。
    fn move_folder(&self, folder_id: &str, parent_id: Option<&str>) -> Result<()>;
    /// 删除文件夹及其子文件夹，后代文档落到空间根目录避免丢数据。
    fn delete_folder(&self, folder_id: &str) -> Result<()>;

    /// 创建文档元数据；同时初始化空正文记录，供后续并发写锁定同一行。
    fn insert_document(&self, document: &Document) -> Result<()>;
    /// 按 doc_uuid 查文档。
    fn document_by_uuid(&self, doc_uuid: &str) -> Result<Option<Document>>;

    /// 读取正文的全部帧（按写入顺序）与当前 etag；文档没有正文记录时返回 `None`。
    ///
    /// 帧字节不在存储层解释，由 HTTP 层用 `mazha-crdt` 重建文档后生成增量。
    fn content_frames(&self, doc_uuid: &str) -> Result<Option<(Vec<Vec<u8>>, String)>>;
    /// 原子追加正文帧，并在同一临界区/事务内替换 etag。
    ///
    /// `expected_etag` 为 `Some` 时必须与当前 etag 完全一致，否则返回 `Conflict`；
    /// 传 `None` 表示客户端已显式确认覆盖云端。正文记录不存在返回 `NotFound`。
    fn append_content_frames(
        &self,
        doc_uuid: &str,
        frames: &[Vec<u8>],
        expected_etag: Option<&str>,
        new_etag: &str,
    ) -> Result<()>;

    /// 列出空间下未删除的文档。
    fn list_documents(&self, space_id: &str) -> Result<Vec<Document>>;
    /// 更新文档标题/别名/位置/排序/修订号。
    fn update_document(&self, document: &Document) -> Result<()>;
    /// 软删除文档（不物理删除，恢复时保留 doc_uuid）。
    fn soft_delete_document(&self, doc_uuid: &str, at: i64) -> Result<()>;
    /// 最小搜索：标题/别名 LIKE 匹配，且只返回调用者可访问的未删除文档。
    fn search_documents(&self, query: &str, user_id: &str) -> Result<Vec<Document>>;

    /// 写入附件元数据；同哈希已存在时幂等忽略，不改变已有空间与引用计数。
    fn insert_asset(&self, asset: &Asset) -> Result<()>;
    /// 按内容哈希查附件元数据；字节本身由 `AssetStore` 保存。
    fn asset_by_hash(&self, hash: &str) -> Result<Option<Asset>>;
    /// 列出空间下全部附件，供整库导出构造 manifest。
    fn list_assets(&self, space_id: &str) -> Result<Vec<Asset>>;
    /// 覆盖附件的引用计数；由导入逻辑按去重后的引用者数量计算。
    fn set_asset_ref_count(&self, hash: &str, count: u64) -> Result<()>;

    /// 入库文档分享链接；只接受已经算好的 token_hash，重复哈希返回冲突。
    fn insert_share(&self, share: &ShareLink) -> Result<()>;
    /// 按 token_hash 查分享链接；未知哈希返回 `None`，不泄露是否存在。
    fn share_by_hash(&self, token_hash: &str) -> Result<Option<ShareLink>>;
    /// 列出某文档的分享链接；按 token_hash 字典序返回，保证结果确定可比对。
    fn list_shares(&self, doc_uuid: &str) -> Result<Vec<ShareLink>>;
    /// 撤销分享：`doc_uuid` 必须与 token 所属文档一致，否则按不存在处理；
    /// 已撤销时幂等成功且不覆盖原有撤销时间。
    fn revoke_share(&self, doc_uuid: &str, token_hash: &str, now: i64) -> Result<()>;
    /// 浏览计数加一；链接不存在时静默忽略，避免撤销竞态把访问变成错误。
    fn increment_share_view(&self, token_hash: &str) -> Result<()>;

    /// 追加审计条目；实现层不接收 token。
    fn append_audit(&self, entry: &AuditEntry) -> Result<()>;
    /// 取最近若干条审计（最新在前）。
    fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>>;
    /// 写入软删除快照。
    fn insert_trash(&self, entry: &TrashEntry) -> Result<()>;

    /// 写入文档历史快照；快照 ID 重复返回 Conflict，文档不存在返回 NotFound。
    fn insert_revision(&self, revision: &Revision) -> Result<()>;
    /// 按文档 UUID 与快照 ID 查历史快照；跨文档或不存在返回 None。
    fn revision_by_id(&self, doc_uuid: &str, revision_id: &str) -> Result<Option<Revision>>;
    /// 列出文档的历史快照，按 created_at 降序、revision_id 降序，保证结果确定。
    fn list_revisions(&self, doc_uuid: &str) -> Result<Vec<Revision>>;
    /// 删除指定文档的一条历史快照；不存在时幂等成功。
    fn delete_revision(&self, doc_uuid: &str, revision_id: &str) -> Result<()>;
    /// 统计指定文档的历史快照条数，用于保留策略与配额判定。
    fn count_revisions(&self, doc_uuid: &str) -> Result<u64>;

    /// 列出回收站条目，按 deleted_at 降序；space 只能收窄（按实体所属空间过滤），
    /// limit 为 0 表示不限制条数。
    fn list_trash(&self, space: Option<&str>, limit: usize) -> Result<Vec<TrashEntry>>;
    /// 按 ID 查回收站条目。
    fn trash_by_id(&self, trash_id: &str) -> Result<Option<TrashEntry>>;
    /// 立即清理一条回收站条目；不存在时幂等成功。
    fn delete_trash(&self, trash_id: &str) -> Result<()>;

    /// 列出用户有角色的活文档，供搜索与内容枚举使用。
    ///
    /// 显式 space 只能收窄结果，且收窄后仍校验角色；结果按 doc_uuid 排序。
    fn visible_documents(&self, user_id: &str, space: Option<&str>) -> Result<Vec<Document>>;
    /// 统计空间内活文档数；软删除条目不计入配额。
    fn count_documents_in_space(&self, space: &str) -> Result<u64>;
    /// 统计文档的分享链接数，含已撤销但尚未清理的行。
    fn count_shares_for_doc(&self, doc_uuid: &str) -> Result<u64>;
    /// 统计全部附件字节数；资产按哈希去重，重复引用不重复计费。
    fn asset_bytes_total(&self) -> Result<u64>;
    /// 汇总实例用量，供 usage 接口一次性读取。
    ///
    /// 分享数只统计未撤销且未过期的活跃链接；其余口径与同名单项计数一致。
    fn usage_counts(&self) -> Result<UsageCounts>;

    /// 读取幂等键对应的历史响应。
    fn idempotency_get(&self, identity: &str, key_hash: &str) -> Result<Option<IdempotencyRecord>>;
    /// 保存写请求的响应与状态码，供同键重试原样回放。
    fn idempotency_put(
        &self,
        identity: &str,
        key_hash: &str,
        status: u16,
        response_json: &str,
    ) -> Result<()>;
}

/// 内存正文记录：帧顺序即提交顺序，etag 覆盖状态向量与全部帧。
struct MemoryDocBody {
    /// 按提交顺序排列的全部 Yjs v1 帧。
    frames: Vec<Vec<u8>>,
    /// 服务端当前正文实体标签（`W/"<sha256>"`）。
    etag: String,
}

/// 内存存储的全部状态；用单把 Mutex 保证同步并发下的原子性与顺序一致。
#[derive(Default)]
struct MemoryState {
    /// 用户 ID → 账号。
    users: HashMap<String, LocalAccount>,
    /// 用户名 → 用户 ID。
    user_names: HashMap<String, String>,
    /// 凭证 ID → 凭证。
    credentials: HashMap<String, Credential>,
    /// token 摘要 → 凭证 ID。
    credential_hashes: HashMap<String, String>,
    /// 短码摘要 → 设备授权。
    device_codes: HashMap<String, DeviceAuthorization>,
    /// 空间 ID → 知识库。
    spaces: HashMap<String, KnowledgeBase>,
    /// (空间 ID, 用户 ID) → 角色。
    members: HashMap<(String, String), SpaceRole>,
    /// 文件夹 ID → 文件夹。
    folders: HashMap<String, Folder>,
    /// 文档 UUID → 文档。
    documents: HashMap<String, Document>,
    /// 文档 UUID → 正文帧与 etag；与 documents 在同一把锁下变更。
    doc_bodies: HashMap<String, MemoryDocBody>,
    /// 内容哈希 → 附件元数据；字节另存于 `AssetStore`。
    assets: HashMap<String, Asset>,
    /// 审计日志（追加顺序）。
    audits: Vec<AuditEntry>,
    /// 历史快照：revision_id → 快照；doc_uuid 只在快照内保存，查询时再按文档过滤。
    revisions: HashMap<String, Revision>,
    /// 回收站快照。
    trash: HashMap<String, TrashEntry>,
    /// (身份, 幂等键摘要) → 历史响应。
    idempotency: HashMap<(String, String), IdempotencyRecord>,
}

/// 纯内存云存储，仅供本地单测；所有变更都同步且线程安全。
pub struct InMemoryCloudStore {
    /// 状态被 Mutex 包住，写操作（含防环检查）在同一临界区内完成。
    state: Mutex<MemoryState>,
    /// token_hash → 分享链接；单独一把锁，撤销/计数无需阻塞文档元数据操作。
    shares: Mutex<HashMap<String, ShareLink>>,
}

impl Default for InMemoryCloudStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryCloudStore {
    /// 创建空存储。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MemoryState::default()),
            shares: Mutex::new(HashMap::new()),
        }
    }

    /// 加锁并把锁中毒转换为存储错误，避免把 panic 传播成混合状态。
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, MemoryState>> {
        self.state
            .lock()
            .map_err(|_| CloudError::Storage("内存存储锁已中毒".to_owned()))
    }

    /// 加锁分享表；锁中毒转换与主状态锁保持同一策略。
    fn lock_shares(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, ShareLink>>> {
        self.shares
            .lock()
            .map_err(|_| CloudError::Storage("内存分享存储锁已中毒".to_owned()))
    }

    /// 单测专用：直接改写过期时间，避免测试依赖真实时间流逝（sleep）。
    #[cfg(test)]
    pub(crate) fn set_share_expires_at(
        &self,
        token_hash: &str,
        expires_at: Option<i64>,
    ) -> Result<()> {
        let mut shares = self.lock_shares()?;
        let share = shares.get_mut(token_hash).ok_or(CloudError::NotFound)?;
        share.expires_at = expires_at;
        Ok(())
    }
}

impl CloudStore for InMemoryCloudStore {
    fn count_users(&self) -> Result<usize> {
        Ok(self.lock()?.users.len())
    }

    fn insert_user(&self, user: &LocalAccount) -> Result<()> {
        let mut state = self.lock()?;
        if state.user_names.contains_key(&user.username) || state.users.contains_key(&user.user_id)
        {
            return Err(CloudError::Conflict("用户名或用户 ID 已存在".to_owned()));
        }
        state
            .user_names
            .insert(user.username.clone(), user.user_id.clone());
        state.users.insert(user.user_id.clone(), user.clone());
        Ok(())
    }

    fn user_by_id(&self, user_id: &str) -> Result<Option<LocalAccount>> {
        Ok(self.lock()?.users.get(user_id).cloned())
    }

    fn user_by_username(&self, username: &str) -> Result<Option<LocalAccount>> {
        let state = self.lock()?;
        Ok(state
            .user_names
            .get(username)
            .and_then(|id| state.users.get(id))
            .cloned())
    }

    fn set_user_status(&self, user_id: &str, status: AccountStatus) -> Result<()> {
        let mut state = self.lock()?;
        let user = state.users.get_mut(user_id).ok_or(CloudError::NotFound)?;
        user.status = status;
        Ok(())
    }

    fn insert_credential(&self, credential: &Credential) -> Result<()> {
        let mut state = self.lock()?;
        if state.credential_hashes.contains_key(&credential.token_hash) {
            return Err(CloudError::Conflict("凭证已存在".to_owned()));
        }
        state.credential_hashes.insert(
            credential.token_hash.clone(),
            credential.credential_id.clone(),
        );
        state
            .credentials
            .insert(credential.credential_id.clone(), credential.clone());
        Ok(())
    }

    fn credential_by_hash(&self, token_hash: &str) -> Result<Option<Credential>> {
        let state = self.lock()?;
        Ok(state
            .credential_hashes
            .get(token_hash)
            .and_then(|id| state.credentials.get(id))
            .cloned())
    }

    fn revoke_credential(&self, credential_id: &str) -> Result<()> {
        let mut state = self.lock()?;
        let credential = state
            .credentials
            .get_mut(credential_id)
            .ok_or(CloudError::NotFound)?;
        credential.revoked_at = Some(crate::model::now_secs());
        Ok(())
    }

    fn list_credentials(&self, user_id: &str) -> Result<Vec<Credential>> {
        Ok(self
            .lock()?
            .credentials
            .values()
            .filter(|credential| credential.user_id == user_id)
            .cloned()
            .collect())
    }

    fn insert_device_code(&self, code: &DeviceAuthorization) -> Result<()> {
        let mut state = self.lock()?;
        if state.device_codes.contains_key(&code.code_hash) {
            return Err(CloudError::Conflict("设备码已存在".to_owned()));
        }
        state
            .device_codes
            .insert(code.code_hash.clone(), code.clone());
        Ok(())
    }

    fn device_code_by_hash(&self, code_hash: &str) -> Result<Option<DeviceAuthorization>> {
        Ok(self.lock()?.device_codes.get(code_hash).cloned())
    }

    fn confirm_device_code(&self, code_hash: &str, user_id: &str) -> Result<()> {
        let mut state = self.lock()?;
        let code = state
            .device_codes
            .get_mut(code_hash)
            .ok_or(CloudError::NotFound)?;
        code.user_id = Some(user_id.to_owned());
        code.confirmed = true;
        Ok(())
    }

    fn consume_device_code(&self, code_hash: &str) -> Result<()> {
        let mut state = self.lock()?;
        let code = state
            .device_codes
            .get_mut(code_hash)
            .ok_or(CloudError::NotFound)?;
        code.consumed = true;
        Ok(())
    }

    fn insert_space(&self, space: &KnowledgeBase) -> Result<()> {
        let mut state = self.lock()?;
        if state.spaces.contains_key(&space.space_id)
            || state.spaces.values().any(|item| item.slug == space.slug)
        {
            return Err(CloudError::Conflict("知识库 ID 或 slug 已存在".to_owned()));
        }
        state.members.insert(
            (space.space_id.clone(), space.owner_user_id.clone()),
            SpaceRole::Owner,
        );
        state.spaces.insert(space.space_id.clone(), space.clone());
        Ok(())
    }

    fn space_by_id(&self, space_id: &str) -> Result<Option<KnowledgeBase>> {
        Ok(self.lock()?.spaces.get(space_id).cloned())
    }

    fn space_by_slug(&self, slug: &str) -> Result<Option<KnowledgeBase>> {
        Ok(self
            .lock()?
            .spaces
            .values()
            .find(|space| space.slug == slug)
            .cloned())
    }

    fn list_spaces_for_user(&self, user_id: &str) -> Result<Vec<KnowledgeBase>> {
        let state = self.lock()?;
        Ok(state
            .spaces
            .values()
            .filter(|space| {
                state
                    .members
                    .contains_key(&(space.space_id.clone(), user_id.to_owned()))
            })
            .cloned()
            .collect())
    }

    fn update_space(&self, space: &KnowledgeBase) -> Result<()> {
        let mut state = self.lock()?;
        if !state.spaces.contains_key(&space.space_id) {
            return Err(CloudError::NotFound);
        }
        if state
            .spaces
            .values()
            .any(|item| item.space_id != space.space_id && item.slug == space.slug)
        {
            return Err(CloudError::Conflict("slug 已被其他知识库使用".to_owned()));
        }
        state.spaces.insert(space.space_id.clone(), space.clone());
        Ok(())
    }

    fn delete_space(&self, space_id: &str) -> Result<()> {
        let mut state = self.lock()?;
        if state.spaces.remove(space_id).is_none() {
            return Err(CloudError::NotFound);
        }
        state.members.retain(|(space, _), _| space != space_id);
        state
            .folders
            .retain(|_, folder| folder.space_id != space_id);
        state
            .documents
            .retain(|_, document| document.space_id != space_id);
        // 正文记录跟随文档元数据一起清理，避免删除空间后留下无主帧。
        // 先取键集合再 retain，避免同一状态在闭包里被同时借为可变与不可变。
        let remaining: Vec<String> = state.documents.keys().cloned().collect();
        state.doc_bodies.retain(|uuid, _| remaining.contains(uuid));
        // PG 的 revisions.doc_uuid 带 ON DELETE CASCADE；内存库没有外键，显式删除孤儿快照，
        // 否则删库后 usage_counts 仍把这些快照算进历史配额。
        state.revisions.retain(|_, revision| {
            remaining
                .iter()
                .any(|uuid| uuid == revision.doc_uuid.as_str())
        });
        // 附件索引也要随空间清理，否则删库后同哈希再导入会被错误的旧归属挡住。
        state
            .assets
            .retain(|_, asset| asset.space_id.as_str() != space_id);
        Ok(())
    }

    fn set_member_role(&self, space_id: &str, user_id: &str, role: SpaceRole) -> Result<()> {
        let mut state = self.lock()?;
        if !state.spaces.contains_key(space_id) {
            return Err(CloudError::NotFound);
        }
        state
            .members
            .insert((space_id.to_owned(), user_id.to_owned()), role);
        Ok(())
    }

    fn role_for(&self, space_id: &str, user_id: &str) -> Result<Option<SpaceRole>> {
        let state = self.lock()?;
        if let Some(space) = state.spaces.get(space_id)
            && space.owner_user_id == user_id
        {
            return Ok(Some(SpaceRole::Owner));
        }
        Ok(state
            .members
            .get(&(space_id.to_owned(), user_id.to_owned()))
            .copied())
    }

    fn insert_folder(&self, folder: &Folder) -> Result<()> {
        let mut state = self.lock()?;
        if state.folders.contains_key(&folder.folder_id) {
            return Err(CloudError::Conflict("文件夹 ID 已存在".to_owned()));
        }
        if let Some(parent) = folder.parent_id.as_deref()
            && !state.folders.contains_key(parent)
        {
            return Err(CloudError::NotFound);
        }
        state
            .folders
            .insert(folder.folder_id.clone(), folder.clone());
        Ok(())
    }

    fn folder_by_id(&self, folder_id: &str) -> Result<Option<Folder>> {
        Ok(self.lock()?.folders.get(folder_id).cloned())
    }

    fn list_folders(&self, space_id: &str) -> Result<Vec<Folder>> {
        Ok(self
            .lock()?
            .folders
            .values()
            .filter(|folder| folder.space_id == space_id)
            .cloned()
            .collect())
    }

    fn update_folder(&self, folder: &Folder) -> Result<()> {
        let mut state = self.lock()?;
        if !state.folders.contains_key(&folder.folder_id) {
            return Err(CloudError::NotFound);
        }
        state
            .folders
            .insert(folder.folder_id.clone(), folder.clone());
        Ok(())
    }

    fn move_folder(&self, folder_id: &str, parent_id: Option<&str>) -> Result<()> {
        let mut state = self.lock()?;
        let folder = state
            .folders
            .get(folder_id)
            .cloned()
            .ok_or(CloudError::NotFound)?;
        if let Some(parent) = parent_id {
            let parent_folder = state.folders.get(parent).ok_or(CloudError::NotFound)?;
            if parent_folder.space_id != folder.space_id {
                return Err(CloudError::BadRequest("不能跨知识库移动文件夹".to_owned()));
            }
            // 移动前必须沿 parent 链向上查祖先：若目标父节点在自身子树中会形成环，
            // 之后所有遍历（导出/删除/列表）都会死循环，因此在应用层直接拒绝（409）。
            let mut cursor = Some(parent.to_owned());
            let mut hops = 0;
            while let Some(current) = cursor {
                if current == folder_id {
                    return Err(CloudError::Conflict(
                        "不能把文件夹移动到自身或其后代之下".to_owned(),
                    ));
                }
                cursor = state
                    .folders
                    .get(&current)
                    .and_then(|item| item.parent_id.clone());
                hops += 1;
                if hops > 10_000 {
                    return Err(CloudError::Conflict("文件夹层级异常".to_owned()));
                }
            }
        }
        let mut updated = folder;
        updated.parent_id = parent_id.map(str::to_owned);
        updated.updated_at = crate::model::now_secs();
        state.folders.insert(folder_id.to_owned(), updated);
        Ok(())
    }

    fn delete_folder(&self, folder_id: &str) -> Result<()> {
        let mut state = self.lock()?;
        if !state.folders.contains_key(folder_id) {
            return Err(CloudError::NotFound);
        }
        // 先收集整棵子树再删：直接删父节点会让后代 parent_id 悬空（内存库无外键）。
        let mut to_delete = vec![folder_id.to_owned()];
        let mut index = 0;
        while index < to_delete.len() {
            let current = to_delete[index].clone();
            for folder in state.folders.values() {
                if folder.parent_id.as_deref() == Some(current.as_str()) {
                    to_delete.push(folder.folder_id.clone());
                }
            }
            index += 1;
        }
        state.folders.retain(|id, _| !to_delete.contains(id));
        // 文档不属于文件夹身份的一部分：文件夹删除后文档回到空间根目录，避免静默丢数据。
        for document in state.documents.values_mut() {
            if document
                .folder_id
                .as_deref()
                .is_some_and(|id| to_delete.iter().any(|item| item == id))
            {
                document.folder_id = None;
            }
        }
        Ok(())
    }

    fn insert_document(&self, document: &Document) -> Result<()> {
        let mut state = self.lock()?;
        if state.documents.contains_key(&document.doc_uuid) {
            return Err(CloudError::Conflict("文档 UUID 已存在".to_owned()));
        }
        state
            .documents
            .insert(document.doc_uuid.clone(), document.clone());
        // 正文与元数据在同一临界区创建：并发首次写入时一定能找到可锁定的记录。
        state.doc_bodies.insert(
            document.doc_uuid.clone(),
            MemoryDocBody {
                frames: Vec::new(),
                etag: content_etag(&[], &[]),
            },
        );
        Ok(())
    }

    fn document_by_uuid(&self, doc_uuid: &str) -> Result<Option<Document>> {
        Ok(self.lock()?.documents.get(doc_uuid).cloned())
    }

    fn content_frames(&self, doc_uuid: &str) -> Result<Option<(Vec<Vec<u8>>, String)>> {
        Ok(self
            .lock()?
            .doc_bodies
            .get(doc_uuid)
            .map(|body| (body.frames.clone(), body.etag.clone())))
    }

    fn append_content_frames(
        &self,
        doc_uuid: &str,
        frames: &[Vec<u8>],
        expected_etag: Option<&str>,
        new_etag: &str,
    ) -> Result<()> {
        let mut state = self.lock()?;
        // 先按 UUID 找到正文记录，再比对乐观锁：两步都在同一把锁内完成，
        // 因此并发提交不会同时通过检查后再各自覆盖对方。
        let body = state
            .doc_bodies
            .get_mut(doc_uuid)
            .ok_or(CloudError::NotFound)?;
        if expected_etag.is_some_and(|expected| expected != body.etag) {
            return Err(CloudError::Conflict(
                "正文已被其他请求更新，请重新拉取后重试".to_owned(),
            ));
        }
        body.frames.extend_from_slice(frames);
        body.etag = new_etag.to_owned();
        Ok(())
    }

    fn list_documents(&self, space_id: &str) -> Result<Vec<Document>> {
        Ok(self
            .lock()?
            .documents
            .values()
            .filter(|document| document.space_id == space_id && document.deleted_at.is_none())
            .cloned()
            .collect())
    }

    fn update_document(&self, document: &Document) -> Result<()> {
        let mut state = self.lock()?;
        if !state.documents.contains_key(&document.doc_uuid) {
            return Err(CloudError::NotFound);
        }
        state
            .documents
            .insert(document.doc_uuid.clone(), document.clone());
        Ok(())
    }

    fn soft_delete_document(&self, doc_uuid: &str, at: i64) -> Result<()> {
        let mut state = self.lock()?;
        let document = state
            .documents
            .get_mut(doc_uuid)
            .ok_or(CloudError::NotFound)?;
        document.deleted_at = Some(at);
        Ok(())
    }

    fn search_documents(&self, query: &str, user_id: &str) -> Result<Vec<Document>> {
        let state = self.lock()?;
        let needle = query.trim().to_lowercase();
        Ok(state
            .documents
            .values()
            .filter(|document| document.deleted_at.is_none())
            .filter(|document| {
                // 搜索结果必须按权限过滤：私有库对非成员不可见（C9 / D123）。
                state
                    .role_for_space(document.space_id.as_str(), user_id)
                    .is_some()
            })
            .filter(|document| {
                needle.is_empty()
                    || document.title.to_lowercase().contains(&needle)
                    || document
                        .aliases
                        .iter()
                        .any(|alias| alias.to_lowercase().contains(&needle))
            })
            .cloned()
            .collect())
    }

    fn insert_asset(&self, asset: &Asset) -> Result<()> {
        let mut state = self.lock()?;
        // 内容地址是全局键：同哈希重复导入只保留首次的空间与计数，
        // 否则后导入的空间会偷偷改写别人附件的归属。
        state
            .assets
            .entry(asset.asset_hash.clone())
            .or_insert_with(|| asset.clone());
        Ok(())
    }

    fn asset_by_hash(&self, hash: &str) -> Result<Option<Asset>> {
        Ok(self.lock()?.assets.get(hash).cloned())
    }

    fn list_assets(&self, space_id: &str) -> Result<Vec<Asset>> {
        let state = self.lock()?;
        let mut assets: Vec<Asset> = state
            .assets
            .values()
            .filter(|asset| asset.space_id.as_str() == space_id)
            .cloned()
            .collect();
        assets.sort_by(|left, right| left.asset_hash.cmp(&right.asset_hash));
        Ok(assets)
    }

    fn set_asset_ref_count(&self, hash: &str, count: u64) -> Result<()> {
        let mut state = self.lock()?;
        let asset = state.assets.get_mut(hash).ok_or(CloudError::NotFound)?;
        asset.ref_count = count;
        Ok(())
    }

    fn insert_share(&self, share: &ShareLink) -> Result<()> {
        let mut shares = self.lock_shares()?;
        // 判重与插入必须在同一临界区，否则并发请求会各自通过检查再互相覆盖。
        if shares.contains_key(&share.token_hash) {
            return Err(CloudError::Conflict("分享链接已存在".to_owned()));
        }
        shares.insert(share.token_hash.clone(), share.clone());
        Ok(())
    }

    fn share_by_hash(&self, token_hash: &str) -> Result<Option<ShareLink>> {
        Ok(self.lock_shares()?.get(token_hash).cloned())
    }

    fn list_shares(&self, doc_uuid: &str) -> Result<Vec<ShareLink>> {
        let shares = self.lock_shares()?;
        let mut found: Vec<ShareLink> = shares
            .values()
            .filter(|share| share.doc_uuid.as_str() == doc_uuid)
            .cloned()
            .collect();
        // HashMap 迭代顺序不稳定，列表按 token_hash 排序后再交给调用方。
        found.sort_by(|left, right| left.token_hash.cmp(&right.token_hash));
        Ok(found)
    }

    fn revoke_share(&self, doc_uuid: &str, token_hash: &str, now: i64) -> Result<()> {
        let mut shares = self.lock_shares()?;
        let saved = shares.get(token_hash).ok_or(CloudError::NotFound)?;
        // token_hash 是全局键，撤销入口却带 doc_uuid：不匹配时按不存在处理，
        // 否则持有另一文档哈希的调用方能撤销别人的链接。
        if saved.doc_uuid.as_str() != doc_uuid {
            return Err(CloudError::NotFound);
        }
        if saved.revoked_at.is_some() {
            // 重复撤销保留首次时间：审计与幂等回放都依赖这个时间点不变。
            return Ok(());
        }
        let mut updated = saved.clone();
        updated.revoked_at = Some(now);
        shares.insert(token_hash.to_owned(), updated);
        Ok(())
    }

    fn increment_share_view(&self, token_hash: &str) -> Result<()> {
        let mut shares = self.lock_shares()?;
        // 访客打开页面与管理员撤销可能并发，链接消失时这是正常竞态而非错误。
        if let Some(share) = shares.get_mut(token_hash) {
            share.view_count = share.view_count.saturating_add(1);
        }
        Ok(())
    }

    fn append_audit(&self, entry: &AuditEntry) -> Result<()> {
        self.lock()?.audits.push(entry.clone());
        Ok(())
    }

    fn list_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let state = self.lock()?;
        Ok(state.audits.iter().rev().take(limit).cloned().collect())
    }

    fn insert_trash(&self, entry: &TrashEntry) -> Result<()> {
        self.lock()?
            .trash
            .insert(entry.trash_id.clone(), entry.clone());
        Ok(())
    }

    fn insert_revision(&self, revision: &Revision) -> Result<()> {
        let mut state = self.lock()?;
        // 与 PG 主键/外键语义保持一致：重复 ID 报冲突，文档不存在时不留孤儿快照。
        if state.revisions.contains_key(&revision.revision_id) {
            return Err(CloudError::Conflict("历史快照 ID 已存在".to_owned()));
        }
        if !state.documents.contains_key(revision.doc_uuid.as_str()) {
            return Err(CloudError::NotFound);
        }
        state
            .revisions
            .insert(revision.revision_id.clone(), revision.clone());
        Ok(())
    }

    fn revision_by_id(&self, doc_uuid: &str, revision_id: &str) -> Result<Option<Revision>> {
        Ok(self
            .lock()?
            .revisions
            .get(revision_id)
            .filter(|revision| revision.doc_uuid.as_str() == doc_uuid)
            .cloned())
    }

    fn list_revisions(&self, doc_uuid: &str) -> Result<Vec<Revision>> {
        let state = self.lock()?;
        let mut revisions: Vec<Revision> = state
            .revisions
            .values()
            .filter(|revision| revision.doc_uuid.as_str() == doc_uuid)
            .cloned()
            .collect();
        // HashMap 迭代无序；先按时间、再按 ID 反向排序，让同一批快照的列表稳定可比对。
        revisions.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.revision_id.cmp(&left.revision_id))
        });
        Ok(revisions)
    }

    fn delete_revision(&self, doc_uuid: &str, revision_id: &str) -> Result<()> {
        let mut state = self.lock()?;
        // 只删属于自己的快照：传错 doc_uuid 时不能误删其他文档的历史。
        let belongs = state
            .revisions
            .get(revision_id)
            .is_some_and(|revision| revision.doc_uuid.as_str() == doc_uuid);
        if belongs {
            state.revisions.remove(revision_id);
        }
        Ok(())
    }

    fn count_revisions(&self, doc_uuid: &str) -> Result<u64> {
        let count = self
            .lock()?
            .revisions
            .values()
            .filter(|revision| revision.doc_uuid.as_str() == doc_uuid)
            .count();
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }

    fn list_trash(&self, space: Option<&str>, limit: usize) -> Result<Vec<TrashEntry>> {
        let state = self.lock()?;
        // trash 表本身没有 space 列：通过 entity_id 找回原文档所属空间，
        // 实体已不存在时只在未指定 space 的全量列举中出现。
        let mut entries: Vec<TrashEntry> = state
            .trash
            .values()
            .filter(|entry| {
                space.is_none_or(|expected| {
                    state
                        .documents
                        .get(&entry.entity_id)
                        .is_some_and(|document| document.space_id == expected)
                })
            })
            .cloned()
            .collect();
        entries.sort_by(|left, right| {
            right
                .deleted_at
                .cmp(&left.deleted_at)
                .then_with(|| right.trash_id.cmp(&left.trash_id))
        });
        if limit > 0 {
            entries.truncate(limit);
        }
        Ok(entries)
    }

    fn trash_by_id(&self, trash_id: &str) -> Result<Option<TrashEntry>> {
        Ok(self.lock()?.trash.get(trash_id).cloned())
    }

    fn delete_trash(&self, trash_id: &str) -> Result<()> {
        self.lock()?.trash.remove(trash_id);
        Ok(())
    }

    fn visible_documents(&self, user_id: &str, space: Option<&str>) -> Result<Vec<Document>> {
        let state = self.lock()?;
        let mut documents: Vec<Document> = state
            .documents
            .values()
            .filter(|document| document.deleted_at.is_none())
            .filter(|document| space.is_none_or(|expected| document.space_id == expected))
            // 先按空间收窄再查角色：非成员即使知道 doc_uuid 也拿不到任何条目。
            .filter(|document| state.role_for_space(&document.space_id, user_id).is_some())
            .cloned()
            .collect();
        // HashMap 迭代无序；按 doc_uuid 排序供搜索结果稳定比对。
        documents.sort_by(|left, right| left.doc_uuid.cmp(&right.doc_uuid));
        Ok(documents)
    }

    fn count_documents_in_space(&self, space: &str) -> Result<u64> {
        let count = self
            .lock()?
            .documents
            .values()
            .filter(|document| document.space_id == space && document.deleted_at.is_none())
            .count();
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }

    fn count_shares_for_doc(&self, doc_uuid: &str) -> Result<u64> {
        let count = self
            .lock_shares()?
            .values()
            .filter(|share| share.doc_uuid.as_str() == doc_uuid)
            .count();
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }

    fn asset_bytes_total(&self) -> Result<u64> {
        // 资产按哈希唯一；重复引用不该把同一份字节重复计入用量。
        Ok(self
            .lock()?
            .assets
            .values()
            .fold(0_u64, |total, asset| total.saturating_add(asset.size_bytes)))
    }

    fn usage_counts(&self) -> Result<UsageCounts> {
        // 先取分享计数并释放分享锁，再取主状态锁，避免两把锁嵌套导致死锁。
        // 分享数只统计未撤销且未过期的活跃链接，与 UsageReport 契约一致。
        let now = crate::model::now_secs();
        let shares = u64::try_from(
            self.lock_shares()?
                .values()
                .filter(|share| share.is_active_at(now))
                .count(),
        )
        .unwrap_or(u64::MAX);
        let state = self.lock()?;
        Ok(UsageCounts {
            spaces: u64::try_from(state.spaces.len()).unwrap_or(u64::MAX),
            documents: u64::try_from(
                state
                    .documents
                    .values()
                    .filter(|document| document.deleted_at.is_none())
                    .count(),
            )
            .unwrap_or(u64::MAX),
            assets_bytes: state
                .assets
                .values()
                .fold(0_u64, |total, asset| total.saturating_add(asset.size_bytes)),
            shares,
            revisions: u64::try_from(state.revisions.len()).unwrap_or(u64::MAX),
            trash_entries: u64::try_from(state.trash.len()).unwrap_or(u64::MAX),
        })
    }

    fn idempotency_get(&self, identity: &str, key_hash: &str) -> Result<Option<IdempotencyRecord>> {
        Ok(self
            .lock()?
            .idempotency
            .get(&(identity.to_owned(), key_hash.to_owned()))
            .cloned())
    }

    fn idempotency_put(
        &self,
        identity: &str,
        key_hash: &str,
        status: u16,
        response_json: &str,
    ) -> Result<()> {
        self.lock()?.idempotency.insert(
            (identity.to_owned(), key_hash.to_owned()),
            IdempotencyRecord {
                status,
                response_json: response_json.to_owned(),
                created_at: crate::model::now_secs(),
            },
        );
        Ok(())
    }
}

impl MemoryState {
    /// 复用内存成员表与 owner 字段计算角色，供搜索等批量过滤调用。
    fn role_for_space(&self, space_id: &str, user_id: &str) -> Option<SpaceRole> {
        self.spaces
            .get(space_id)
            .and_then(|space| (space.owner_user_id == user_id).then_some(SpaceRole::Owner))
            .or_else(|| {
                self.members
                    .get(&(space_id.to_owned(), user_id.to_owned()))
                    .copied()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{CloudStore, InMemoryCloudStore};
    use crate::error::CloudError;
    use crate::model::{Document, KnowledgeBase, SpaceRole, TrashEntry, UsageCounts, Visibility};
    use mazha_cloud_api::{Asset, DocUuid, Revision, ShareLink, SharePermission, UserId};

    /// 构造测试文档；时间戳固定，排序断言不依赖当前时间。
    fn document(uuid: &str, space: &str, title: &str) -> Document {
        Document {
            doc_uuid: uuid.to_owned(),
            space_id: space.to_owned(),
            folder_id: None,
            title: title.to_owned(),
            aliases: Vec::new(),
            head: None,
            revision: 0,
            sort_order: 0,
            deleted_at: None,
            created_at: 10,
            updated_at: 10,
        }
    }

    /// 构造测试知识库；可见性取私有，避免公开性影响角色过滤断言。
    fn space(id: &str, owner: &str) -> KnowledgeBase {
        KnowledgeBase {
            space_id: id.to_owned(),
            owner_user_id: owner.to_owned(),
            slug: format!("slug-{id}"),
            name: format!("名称-{id}"),
            description: String::new(),
            icon: String::new(),
            visibility: Visibility::Private,
            sort_order: 0,
            archived: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    /// 构造测试历史快照；快照内容用 MZR1 文本前缀，长度即外存 size_bytes。
    fn revision(id: &str, doc: &str, created_at: i64, text: &str) -> Revision {
        Revision {
            revision_id: id.to_owned(),
            doc_uuid: DocUuid::new(doc).expect("测试文档 UUID 应合法"),
            snapshot: format!("MZR1{text}").into_bytes(),
            author: UserId::new("用户-1").expect("测试用户 ID 应合法"),
            created_at,
            summary: text.to_owned(),
        }
    }

    /// 构造回收站条目；snapshot 只用于确认按 ID 取回时原样保留。
    fn trash(id: &str, entity_id: &str, deleted_at: i64) -> TrashEntry {
        TrashEntry {
            trash_id: id.to_owned(),
            entity_type: "document".to_owned(),
            entity_id: entity_id.to_owned(),
            snapshot: serde_json::json!({ "doc_uuid": entity_id }),
            deleted_by: Some("用户-1".to_owned()),
            deleted_at,
            purge_after: deleted_at + 100,
        }
    }

    /// 构造测试附件元数据；size_bytes 直接决定用量统计结果。
    fn asset(hash: &str, space: &str, size_bytes: u64) -> Asset {
        Asset {
            asset_hash: hash.to_owned(),
            space_id: mazha_cloud_api::SpaceId::new(space).expect("测试空间 ID 应合法"),
            mime_type: "image/png".to_owned(),
            size_bytes,
            ref_count: 1,
        }
    }

    /// 构造测试用分享链接；哈希取可读短串，只用于验证查找与排序。
    fn share(hash: &str, doc: &str, view_count: u64) -> ShareLink {
        ShareLink {
            token_hash: hash.to_owned(),
            doc_uuid: DocUuid::new(doc).expect("测试文档 UUID 应合法"),
            permission: SharePermission::View,
            password_hash: None,
            expires_at: None,
            revoked_at: None,
            view_count,
            created_by: UserId::new("用户-1").expect("测试用户 ID 应合法"),
        }
    }

    /// 插入后按哈希可读回，列表只含目标文档且按哈希字典序。
    #[test]
    fn share_insert_lookup_and_list() {
        let store = InMemoryCloudStore::new();
        let first = share("hash-b", "文档-甲", 0);
        let second = share("hash-a", "文档-甲", 0);
        let other = share("hash-c", "文档-乙", 0);
        for link in [&first, &second, &other] {
            store.insert_share(link).expect("插入应成功");
        }

        assert_eq!(store.share_by_hash("hash-b").unwrap(), Some(first));
        assert_eq!(store.share_by_hash("hash-a").unwrap(), Some(second.clone()));
        let listed = store.list_shares("文档-甲").unwrap();
        assert_eq!(listed, vec![second, share("hash-b", "文档-甲", 0)]);
        assert_eq!(store.list_shares("文档-不存在").unwrap(), Vec::new());
    }

    /// 重复 token_hash 返回冲突，且原记录不被覆盖。
    #[test]
    fn share_duplicate_hash_conflicts() {
        let store = InMemoryCloudStore::new();
        store
            .insert_share(&share("hash-a", "文档-甲", 0))
            .expect("首次插入应成功");
        let duplicate = share("hash-a", "文档-乙", 7);
        assert!(matches!(
            store.insert_share(&duplicate),
            Err(CloudError::Conflict(_))
        ));
        let saved = store
            .share_by_hash("hash-a")
            .unwrap()
            .expect("原记录应存在");
        assert_eq!(saved.doc_uuid.as_str(), "文档-甲");
        assert_eq!(saved.view_count, 0);
    }

    /// 撤销幂等且不覆盖时间；跨文档撤销按不存在处理。
    #[test]
    fn share_revoke_is_idempotent_and_scoped_to_doc() {
        let store = InMemoryCloudStore::new();
        store
            .insert_share(&share("hash-a", "文档-甲", 0))
            .expect("插入应成功");

        assert!(matches!(
            store.revoke_share("文档-乙", "hash-a", 100),
            Err(CloudError::NotFound)
        ));
        assert!(
            store
                .share_by_hash("hash-a")
                .unwrap()
                .expect("跨文档撤销不得改动链接")
                .revoked_at
                .is_none()
        );

        store
            .revoke_share("文档-甲", "hash-a", 200)
            .expect("首次撤销应成功");
        store
            .revoke_share("文档-甲", "hash-a", 999)
            .expect("重复撤销应幂等成功");
        assert_eq!(
            store
                .share_by_hash("hash-a")
                .unwrap()
                .expect("撤销后仍可查到记录")
                .revoked_at,
            Some(200)
        );
    }

    /// 浏览计数逐次加一，饱和而不溢出。
    #[test]
    fn share_increment_view_count() {
        let store = InMemoryCloudStore::new();
        store
            .insert_share(&share("hash-a", "文档-甲", 1))
            .expect("插入应成功");
        store.increment_share_view("hash-a").unwrap();
        store.increment_share_view("hash-a").unwrap();
        assert_eq!(
            store
                .share_by_hash("hash-a")
                .unwrap()
                .expect("链接应存在")
                .view_count,
            3
        );

        let saturated = share("hash-max", "文档-甲", u64::MAX);
        store.insert_share(&saturated).unwrap();
        store.increment_share_view("hash-max").unwrap();
        assert_eq!(store.share_by_hash("hash-max").unwrap(), Some(saturated));
    }

    /// 未知哈希的查询返回 `None`，撤销返回 `NotFound`，计数静默忽略。
    #[test]
    fn share_missing_hash_is_noop() {
        let store = InMemoryCloudStore::new();
        assert_eq!(store.share_by_hash("不存在").unwrap(), None);
        assert!(matches!(
            store.revoke_share("文档-甲", "不存在", 1),
            Err(CloudError::NotFound)
        ));
        store
            .increment_share_view("不存在")
            .expect("计数缺失应静默成功");
        assert_eq!(store.list_shares("文档-甲").unwrap(), Vec::new());
    }

    /// 历史：插入→按 ID 查→确定性排序→计数→删除幂等→跨文档查询与删除都返回 None/空操作。
    #[test]
    fn revision_lifecycle_is_scoped_and_deterministic() {
        let store = InMemoryCloudStore::new();
        store
            .insert_document(&document("doc-a", "space-a", "甲"))
            .expect("文档 A 应创建成功");
        store
            .insert_document(&document("doc-b", "space-b", "乙"))
            .expect("文档 B 应创建成功");
        for item in [
            revision("rev-b", "doc-a", 200, "新快照"),
            revision("rev-a", "doc-a", 200, "同秒快照"),
            revision("rev-old", "doc-a", 100, "旧快照"),
            revision("rev-other", "doc-b", 300, "别的文档"),
        ] {
            store.insert_revision(&item).expect("历史快照应写入成功");
        }

        assert_eq!(
            store.revision_by_id("doc-a", "rev-b").unwrap(),
            Some(revision("rev-b", "doc-a", 200, "新快照"))
        );
        assert_eq!(store.revision_by_id("doc-b", "rev-b").unwrap(), None);
        let ids: Vec<String> = store
            .list_revisions("doc-a")
            .unwrap()
            .into_iter()
            .map(|item| item.revision_id)
            .collect();
        assert_eq!(ids, vec!["rev-b", "rev-a", "rev-old"]);
        assert_eq!(store.count_revisions("doc-a").unwrap(), 3);

        assert!(matches!(
            store.insert_revision(&revision("rev-b", "doc-b", 400, "重复 ID")),
            Err(CloudError::Conflict(_))
        ));
        assert!(matches!(
            store.insert_revision(&revision("rev-x", "doc-不存在", 400, "孤儿")),
            Err(CloudError::NotFound)
        ));

        store
            .delete_revision("doc-a", "rev-a")
            .expect("首次删除应成功");
        store
            .delete_revision("doc-a", "rev-a")
            .expect("重复删除应幂等成功");
        store
            .delete_revision("doc-b", "rev-b")
            .expect("跨文档删除应幂等成功");
        assert_eq!(store.revision_by_id("doc-a", "rev-a").unwrap(), None);
        assert_eq!(
            store.revision_by_id("doc-a", "rev-b").unwrap(),
            Some(revision("rev-b", "doc-a", 200, "新快照"))
        );
        assert_eq!(store.count_revisions("doc-a").unwrap(), 2);
    }

    /// 回收站：插入→按 ID 查→按时间与 ID 排序→space 收窄与 limit→删除幂等。
    #[test]
    fn trash_lookup_space_filter_and_delete() {
        let store = InMemoryCloudStore::new();
        for doc in [
            document("doc-a", "space-a", "甲"),
            document("doc-b", "space-b", "乙"),
        ] {
            store.insert_document(&doc).expect("文档应创建成功");
        }
        for item in [
            trash("t-2", "doc-b", 200),
            trash("t-1", "doc-a", 100),
            trash("t-3", "doc-a", 100),
        ] {
            store.insert_trash(&item).expect("回收站条目应写入成功");
        }

        let ids: Vec<String> = store
            .list_trash(None, 0)
            .unwrap()
            .into_iter()
            .map(|entry| entry.trash_id)
            .collect();
        assert_eq!(ids, vec!["t-2", "t-3", "t-1"]);
        let ids: Vec<String> = store
            .list_trash(Some("space-a"), 0)
            .unwrap()
            .into_iter()
            .map(|entry| entry.trash_id)
            .collect();
        assert_eq!(ids, vec!["t-3", "t-1"]);
        assert_eq!(
            store.list_trash(Some("space-不存在"), 0).unwrap(),
            Vec::new()
        );
        assert_eq!(store.list_trash(None, 1).unwrap().len(), 1);
        assert_eq!(
            store.trash_by_id("t-1").unwrap(),
            Some(trash("t-1", "doc-a", 100))
        );

        store.delete_trash("t-1").expect("首次清理应成功");
        store.delete_trash("t-1").expect("重复清理应幂等成功");
        store.delete_trash("t-不存在").expect("未知条目应幂等成功");
        assert_eq!(store.trash_by_id("t-1").unwrap(), None);
    }

    /// 搜索可见文档：活文档 + 角色过滤 + space 只能收窄，非成员拿不到任何条目。
    #[test]
    fn visible_documents_respect_role_and_space() {
        let store = InMemoryCloudStore::new();
        store
            .insert_space(&space("space-a", "user-a"))
            .expect("空间 A 应创建成功");
        store
            .insert_space(&space("space-b", "user-b"))
            .expect("空间 B 应创建成功");
        store
            .set_member_role("space-a", "user-c", SpaceRole::Reader)
            .expect("成员角色应设置成功");
        store
            .insert_document(&document("doc-b", "space-b", "乙"))
            .expect("文档应创建成功");
        store
            .insert_document(&document("doc-a1", "space-a", "甲一"))
            .expect("文档应创建成功");
        store
            .insert_document(&document("doc-a2", "space-a", "甲二"))
            .expect("文档应创建成功");
        store
            .soft_delete_document("doc-a2", 100)
            .expect("软删除应成功");

        assert_eq!(
            store.visible_documents("user-a", None).unwrap(),
            vec![document("doc-a1", "space-a", "甲一")]
        );
        assert_eq!(
            store.visible_documents("user-c", Some("space-a")).unwrap(),
            vec![document("doc-a1", "space-a", "甲一")]
        );
        assert!(
            store
                .visible_documents("user-b", Some("space-a"))
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .visible_documents("user-a", Some("space-b"))
                .unwrap()
                .is_empty()
        );
    }

    /// 配额计数：空间/分享/资产字节单项口径与 usage_counts 汇总口径一致。
    #[test]
    fn quota_counts_match_usage_summary() {
        let store = InMemoryCloudStore::new();
        for item in [space("space-a", "user-a"), space("space-b", "user-a")] {
            store.insert_space(&item).expect("空间应创建成功");
        }
        for doc in [
            document("doc-a", "space-a", "甲"),
            document("doc-b", "space-a", "乙"),
            document("doc-c", "space-b", "丙"),
        ] {
            store.insert_document(&doc).expect("文档应创建成功");
        }
        store
            .soft_delete_document("doc-c", 100)
            .expect("软删除应成功");
        for link in [share("hash-a", "doc-a", 0), share("hash-b", "doc-a", 0)] {
            store.insert_share(&link).expect("分享应创建成功");
        }
        store
            .revoke_share("doc-a", "hash-b", 200)
            .expect("撤销应成功");
        for item in [
            asset("hash-1", "space-a", 100),
            asset("hash-2", "space-a", 200),
            asset("hash-1", "space-b", 999),
        ] {
            store.insert_asset(&item).expect("附件应写入成功");
        }
        for item in [
            revision("rev-1", "doc-a", 10, "一"),
            revision("rev-2", "doc-a", 20, "二"),
        ] {
            store.insert_revision(&item).expect("历史应写入成功");
        }
        store
            .insert_trash(&trash("t-1", "doc-a", 300))
            .expect("回收站条目应写入成功");

        assert_eq!(store.count_documents_in_space("space-a").unwrap(), 2);
        assert_eq!(store.count_documents_in_space("space-b").unwrap(), 0);
        // count_shares_for_doc 含已撤销但未清理的行；usage_counts.shares 只计活跃分享。
        assert_eq!(store.count_shares_for_doc("doc-a").unwrap(), 2);
        assert_eq!(store.asset_bytes_total().unwrap(), 300);
        assert_eq!(store.count_revisions("doc-a").unwrap(), 2);
        assert_eq!(
            store.usage_counts().unwrap(),
            UsageCounts {
                spaces: 2,
                documents: 2,
                assets_bytes: 300,
                shares: 1,
                revisions: 2,
                trash_entries: 1,
            }
        );
    }
}
