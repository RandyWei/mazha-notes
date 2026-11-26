//! 云空间数据模型（CLOUD-SPEC §2）。
//!
//! 所有字段按冻结契约定义；时间统一用 Unix 秒（`i64`），不引入日期库；
//! 内容帧用字节序列表示，由 `mazha-crdt` 负责解释，本 crate 只做搬运与编解码。
//! 元数据、权限与分享 token 只走普通 serde 结构，绝不进入 Y.Text。

use serde::{Deserialize, Serialize};

use crate::error::CloudApiError;
use crate::id::{DocUuid, FolderId, SpaceId, UserId};

// D133 导入/导出模型集中定义在 import_export 模块；这里再导出，便于只引用模型层的调用方
// 与既有实体（Document / Asset）在同一处取用，crate 根亦直接重导出同一批类型。
pub use crate::import_export::{
    ConflictPolicy, ExportFormat, ImportConflict, ImportEntry, ImportPlanResponse, ImportResult,
    MANIFEST_VERSION, ManifestAsset, ManifestDocument, PlannedAsset, PlannedDocument,
    SpaceManifest,
};

/// 云内容协议标识，`/api/v1/instance` 必须返回该值。
pub const CONTENT_PROTOCOL: &str = "mazha-cloud/1";

/// 运行模式：无云配置为 Local-only，配置实例并登录后进入 Cloud（D118）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// 纯本地模式：零云请求、零云状态文件、零云线程。
    LocalOnly,
    /// 云端为真相的模式：知识库、文档与分享由服务端管理。
    Cloud,
}

impl RunMode {
    /// 返回稳定的小写字符串表示，供配置解析与日志使用。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only",
            Self::Cloud => "cloud",
        }
    }
}

/// 实例能力声明；由 `/api/v1/instance` 返回，客户端据此协商（CLOUD-SPEC §4.1）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceConfig {
    /// 服务端 API 版本字符串；不兼容时客户端给出可读错误。
    pub version: String,
    /// 内容协议标识，冻结值为 `CONTENT_PROTOCOL`。
    pub content_protocol: String,
    /// 实例支持的能力名列表，例如 `sse`、`sha256-assets`。
    pub capabilities: Vec<String>,
    /// 是否开放本地账号自助注册；首个账号始终由管理员初始化。
    pub registration_enabled: bool,
    /// 单个附件的字节上限，0 表示服务端未声明上限。
    pub max_upload_bytes: u64,
    /// 是否为项目方运营的官方托管实例；仅用于展示，不改变功能与数据格式。
    pub hosted: bool,
}

impl Default for InstanceConfig {
    /// 默认实例配置：本地版协议、关闭注册、无能力声明、无附件上限、非托管。
    fn default() -> Self {
        Self {
            version: "0.1.0".to_owned(),
            content_protocol: CONTENT_PROTOCOL.to_owned(),
            capabilities: Vec::new(),
            registration_enabled: false,
            max_upload_bytes: 0,
            hosted: false,
        }
    }
}

/// 知识库角色；权限必须由服务端按该角色强制（D123）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpaceRole {
    /// 知识库所有者，可改名、删除、管理成员与分享。
    Owner,
    /// 编辑者，可增删改文档与文件夹，但不能删除知识库。
    Editor,
    /// 只读者，仅能读取元数据、内容与导出。
    Reader,
}

impl SpaceRole {
    /// 返回协议中的小写角色名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Reader => "reader",
        }
    }

    /// 是否允许写操作（建/改/删文档、文件夹与分享）。
    #[must_use]
    pub const fn can_write(&self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }

    /// 是否允许管理知识库本身（改名、归档、删除、成员管理）。
    #[must_use]
    pub const fn can_manage(&self) -> bool {
        matches!(self, Self::Owner)
    }
}

/// 知识库可见性。注意可见性**不等于整库分享**，不会生成整库链接（N7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    /// 仅成员可见，不进入公开列举与搜索。
    Private,
    /// 有链接者可访问，但不进入搜索与枚举。
    Unlisted,
    /// 公开列举与搜索；仍不生成整库分享链接。
    Public,
}

impl Visibility {
    /// 返回协议中的小写可见性名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Unlisted => "unlisted",
            Self::Public => "public",
        }
    }
}

/// 本地账号状态。首个注册的账号自动成为管理员。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountStatus {
    /// 正常可登录。
    Active,
    /// 被管理员停用，不能登录。
    Disabled,
}

impl AccountStatus {
    /// 返回协议中的小写状态名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }
}

/// 实例内本地账号（D130）。密码哈希只由服务端写入，客户端不应收到明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAccount {
    /// 账号 ID，实例内唯一。
    pub user_id: UserId,
    /// 登录用户名。
    pub username: String,
    /// 服务端保存的密码哈希；注册/登录响应不返回该字段，反序列化为空串。
    ///
    /// 服务端刻意不回传哈希，客户端必须容忍字段缺失；`default` 只影响入站解码，
    /// 不改变序列化输出，也不会让客户端拿到任何秘密。
    #[serde(default)]
    pub password_hash: String,
    /// 创建时间，Unix 秒。
    pub created_at: i64,
    /// 账号当前状态。
    pub status: AccountStatus,
}

/// 凭据类型：`pat` 供脚本/CLI，`session` 供浏览器，`device` 供设备授权码流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialKind {
    /// 个人访问令牌。
    Pat,
    /// 本地账号登录会话。
    Session,
    /// 设备授权码换取的令牌。
    Device,
}

impl CredentialKind {
    /// 返回协议中的小写类型名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pat => "pat",
            Self::Session => "session",
            Self::Device => "device",
        }
    }
}

/// 登录 / 设备授权成功响应：明文 token 唯一出现处（D123 / D136）。
///
/// 服务端只保留 token 的 SHA-256 哈希，明文仅在本响应里返回一次；客户端
/// 必须立刻把它交给安全存储（macOS 键链 / 环境变量回退），不得写进
/// settings.json、日志或任何本地云状态文件。两个端点的响应字段略有差异：
/// `POST /auth/login` 带 `user` 且无 `kind`，`POST /auth/device/token` 反之。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedToken {
    /// Bearer token 明文，仅本次响应出现。
    pub token: String,
    /// token 类型，服务端固定返回小写 `bearer`。
    #[serde(default = "default_token_type")]
    pub token_type: String,
    /// 登录响应携带的当前账号；设备授权响应没有该字段。
    #[serde(default)]
    pub user: Option<LocalAccount>,
    /// 凭据类型；设备授权响应为 `device`，登录响应没有该字段。
    #[serde(default)]
    pub kind: Option<CredentialKind>,
    /// 过期时间（Unix 秒），`None` 表示不过期。
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// `IssuedToken.token_type` 的服务端默认值，兼容旧响应缺字段的情况。
fn default_token_type() -> String {
    "bearer".to_owned()
}

/// 凭据元信息。token 本身不明文落库，这里只放哈希与授权范围（D123）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// token 的哈希值，服务端只存该值。
    pub token_hash: String,
    /// 凭据类型。
    pub kind: CredentialKind,
    /// 授权范围列表，例如 `space:read`、`doc:write`。
    pub scopes: Vec<String>,
    /// 过期时间，Unix 秒；`None` 表示不过期。
    pub expires_at: Option<i64>,
}

/// 账号级存储根：一个账号对应一个 `CloudSpace`，其下可建多个知识库。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSpace {
    /// 该存储根所属账号。
    pub space_owner: UserId,
    /// 已用字节数。
    pub used_bytes: u64,
    /// 默认配额字节数，0 表示不限制。
    pub quota_bytes: u64,
}

/// 知识库：云侧顶级目录，拥有稳定 `space_id` 与成员角色（D121）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeBase {
    /// 知识库稳定 ID；改名不影响该值。
    pub space_id: SpaceId,
    /// URL 中使用的短名，实例内唯一。
    pub slug: String,
    /// 展示名称，可修改。
    pub name: String,
    /// 简介。
    pub description: String,
    /// 图标标识（例如 emoji 或内置图标名）；`None` 表示未设置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 可见性，仅影响成员与公开列举，不构成整库分享。
    pub visibility: Visibility,
    /// 同级排序值，越小越靠前。
    pub sort_order: i32,
    /// 是否已归档；归档库默认不出现在日常列表中。
    pub archived: bool,
    /// 调用者在该库的角色：仅列表接口填充，创建/详情接口可为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SpaceRole>,
}

/// 多级文件夹节点；`parent_id` 为 `None` 表示知识库根目录（D121）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// 文件夹稳定 ID。
    pub folder_id: FolderId,
    /// 所属知识库；跨空间移动不是合法操作。
    pub space_id: SpaceId,
    /// 父文件夹 ID；`None` 表示直接位于知识库根。
    pub parent_id: Option<FolderId>,
    /// 展示名称。
    pub name: String,
    /// 同级排序值。
    pub sort_order: i32,
}

/// 兼容服务端对「尚无正文」文档返回的 `head: null`：客户端按空串处理。
///
/// 只影响入站解码；序列化仍输出普通字符串，字段类型与冻结契约保持不变。
fn deserialize_nullable_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

/// 云文档稳定元数据。`doc_uuid` 永不变化，改名只更新元数据（D120）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// 云文档稳定 ID。
    pub doc_uuid: DocUuid,
    /// 所属知识库。
    pub space_id: SpaceId,
    /// 所在文件夹；`None` 表示知识库根目录。
    pub folder_id: Option<FolderId>,
    /// 文档标题，可变。
    pub title: String,
    /// 别名列表，用于搜索与 wiki-link 显示名。
    pub aliases: Vec<String>,
    /// 当前内容帧引用（服务端返回的 head 标识），不用于分享固定版本。
    #[serde(default, deserialize_with = "deserialize_nullable_string")]
    pub head: String,
    /// 单调递增的元数据/内容版本号，用于冲突检测。
    pub revision: u64,
    /// 软删除时间，Unix 秒；`None` 表示未删除。
    pub deleted_at: Option<i64>,
    /// 同级排序值。
    pub sort_order: i32,
}

/// 文档正文容器：Yjs v1 更新帧与校验标签（CLOUD-SPEC §5）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocBody {
    /// 所属文档。
    pub doc_uuid: DocUuid,
    /// 服务端当前 Yjs v1 状态向量；客户端据此计算下次增量。
    pub state_vector: Vec<u8>,
    /// Yjs v1 全量/增量帧序列；由 `mazha-crdt` 解释，坏帧由服务端整批拒绝。
    pub update_frames: Vec<Vec<u8>>,
    /// 服务端合并后返回的实体标签，供下次增量拉取与幂等比对。
    pub etag: String,
}

/// 历史快照，**只用于历史与回滚**，不提供固定版本分享（D129）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    /// 快照 ID。
    pub revision_id: String,
    /// 所属文档。
    pub doc_uuid: DocUuid,
    /// 快照帧字节序列。
    pub snapshot: Vec<u8>,
    /// 创建该快照的作者。
    pub author: UserId,
    /// 创建时间，Unix 秒。
    pub created_at: i64,
    /// 摘要说明，可为空串。
    pub summary: String,
}

/// 附件元信息；按内容哈希去重并维护引用计数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    /// 内容哈希（例如 sha256 的十六进制表示）。
    pub asset_hash: String,
    /// 所属知识库。
    pub space_id: SpaceId,
    /// MIME 类型。
    pub mime_type: String,
    /// 字节数。
    pub size_bytes: u64,
    /// 被文档引用的次数；为 0 时可在到期清理中删除。
    pub ref_count: u64,
}

/// 分享链接权限。首版固定为只读 `view`，没有编辑或整库变体（D124）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SharePermission {
    /// 只读访问当前合并后的正文。
    View,
}

impl SharePermission {
    /// 返回协议中的小写权限名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::View => "view",
        }
    }
}

/// 文档级实时分享链接（D124 / D129）。
///
/// 目标**只有** `doc_uuid`，不含 `space_id`，也不绑定任何 revision。
/// 服务端只存 `token_hash`；每次访问 `/s/{token}` 都读取文档当前内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareLink {
    /// token 哈希；明文 token 只在创建响应里短暂出现。
    pub token_hash: String,
    /// 唯一目标类型：一篇文档的稳定 ID。
    pub doc_uuid: DocUuid,
    /// 权限固定为 `view`。
    pub permission: SharePermission,
    /// 可选密码哈希；`None` 表示无密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    /// 过期时间，Unix 秒；`None` 表示不过期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// 撤销时间，Unix 秒；`None` 表示未撤销。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    /// 浏览计数，供管理员排查泄露。
    pub view_count: u64,
    /// 创建者账号 ID。
    pub created_by: UserId,
}

impl ShareLink {
    /// 判断分享链接在给定时刻是否仍然有效。
    ///
    /// `now` 为 Unix 秒；撤销与过期都即时失效（缓存页应返回 404/410）。
    #[must_use]
    pub fn is_active_at(&self, now: i64) -> bool {
        if self.revoked_at.is_some() {
            return false;
        }
        self.expires_at.is_none_or(|expires| now < expires)
    }
}

/// 审计日志条目，供自部署管理员排查误删/泄露（CLOUD-SPEC §2.1）。
///
/// 契约硬约束：只能记录操作与对象标识，**绝不记录 token 或凭据**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLog {
    /// 事件发生时间，Unix 秒。
    pub created_at: i64,
    /// 操作者账号。
    pub actor: UserId,
    /// 动作名，例如 `doc.delete`、`share.revoke`。
    pub action: String,
    /// 目标标识（空间、文件夹或文档的 ID 字符串），不含 token。
    pub target_id: String,
    /// 来源 IP；`None` 表示未采集。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    /// 用户代理；`None` 表示未采集。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

/// 回收站中被软删除的实体快照；恢复时保留 `doc_uuid` 与原分享链接（C10）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeletedEntity {
    /// 文档快照。
    Document(Document),
    /// 文件夹快照；恢复时需按原层级放回。
    Folder(Folder),
    /// 知识库快照。
    KnowledgeBase(KnowledgeBase),
}

/// 回收站条目：原实体快照 + 删除者 + 计划彻底清理时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trash {
    /// 被删除实体的完整快照。
    pub entity: DeletedEntity,
    /// 执行删除的账号。
    pub deleted_by: UserId,
    /// 计划彻底清理时间，Unix 秒；到期后实体与引用计数一并处理。
    pub purge_at: i64,
}

// 以下为 C5（D135 / CLOUD-SPEC §7.1）冻结的历史、回收站、搜索与用量 wire 形状。
// 这些结构只描述跨端可见的摘要/视图，不承载快照字节、分享 token 或任何凭据。

/// 搜索查询词去空白后的最大字符数（按 Unicode 标量计，中文每字算一个）。
pub const MAX_SEARCH_QUERY_CHARS: usize = 128;

/// 历史列表项（`GET /api/v1/docs/{uuid}/revisions`，D135）。
///
/// 只暴露摘要元数据：**绝不带 `MZR1` 快照载荷字节**，**绝不绑定分享链接**，
/// 调用方无法据此生成固定版本分享。`size_bytes` 描述快照大小，不是当前正文大小。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionSummary {
    /// 历史快照 ID，供 `restore_revision` 定位；跨文档使用返回 404。
    pub revision_id: String,
    /// 快照所属文档；回滚后该 ID 保持不变。
    pub doc_uuid: DocUuid,
    /// 写入该快照的作者账号。
    pub author: UserId,
    /// 快照创建时间，Unix 秒。
    pub created_at: i64,
    /// 服务端写入的摘要说明，可为空串。
    pub summary: String,
    /// 快照载荷字节数（含 `MZR1` 前缀），供容量统计；载荷本身不返回。
    pub size_bytes: u64,
}

/// 搜索结果项（`GET /api/v1/search`，D135）。
///
/// 服务端必须先做权限过滤再返回本结构；结果**不含分享 token、cookie 或凭据**，
/// `snippet` 是命中点前后共不超过 96 个 Unicode 标量的安全文本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// 命中文档稳定 ID；回滚与回收站恢复都不会改变它。
    pub doc_uuid: DocUuid,
    /// 命中文档所属知识库。
    pub space_id: SpaceId,
    /// 所在文件夹；`None` 表示位于知识库根目录。
    pub folder_id: Option<FolderId>,
    /// 命中时的文档标题原文。
    pub title: String,
    /// 命中附近的安全文本片段，≤96 个 Unicode 标量，不含标记或脚本。
    pub snippet: String,
}

/// 搜索范围（`GET /api/v1/search?scope=`，D135）。
///
/// wire 取值严格为 `all` / `title` / `content`，大小写敏感；缺省为 [`Self::All`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SearchScope {
    /// 同时搜标题/别名与当前合并正文（默认）。
    #[default]
    All,
    /// 只搜标题与别名，不读正文。
    Title,
    /// 只搜服务端当前合并正文。
    Content,
}

impl SearchScope {
    /// 返回协议中的小写取值，供查询参数、日志与测试共用。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Title => "title",
            Self::Content => "content",
        }
    }

    /// 解析 `scope` 查询参数，合法值见 [`Self::as_str`]。
    ///
    /// 两端空白会被忽略；空串不是合法取值，缺失参数应由 HTTP 层使用默认值。
    ///
    /// # Errors
    /// 取值不是 `all` / `title` / `content` 时返回 [`CloudApiError::BadRequest`]
    /// （400），中文文案列出全部合法取值，便于调用方自行修正。
    pub fn parse(raw: &str) -> Result<Self, CloudApiError> {
        match raw.trim() {
            "all" => Ok(Self::All),
            "title" => Ok(Self::Title),
            "content" => Ok(Self::Content),
            _ => Err(CloudApiError::BadRequest(
                "scope 非法：合法取值为 all、title、content（默认 all）".to_owned(),
            )),
        }
    }
}

/// 回收站列表项（`GET /api/v1/trash`，D135）。
///
/// 只是展示视图，不含实体快照字节；恢复动作由服务端读取快照，保留 `doc_uuid`、
/// 原层级与分享链接，冲突时返回 409 而不是覆盖活文档。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEntryView {
    /// 回收站条目 ID，供恢复与立即清理定位。
    pub trash_id: String,
    /// 被删除实体类型的小写名，例如 `document` / `folder` / `space`。
    pub entity_type: String,
    /// 被删除实体的 ID 字符串，不含快照内容。
    pub entity_id: String,
    /// 执行删除的账号；旧数据或系统清理缺失时为 `None`。
    pub deleted_by: Option<UserId>,
    /// 删除时间，Unix 秒。
    pub deleted_at: i64,
    /// 计划彻底清理时间，Unix 秒；到期由列举/启动时的惰性清扫处理。
    pub purge_after: i64,
    /// 删除时保存的实体标题快照，可能与该文档当前标题不同。
    pub title: String,
}

/// 用量报告（`GET /api/v1/usage`，D135）。
///
/// 全部字段都是当前实例内的聚合计数；附件按内容哈希去重，只统计实际占用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    /// 知识库数量。
    pub spaces: u64,
    /// 未彻底清理的文档数量。
    pub documents: u64,
    /// 去重后附件占用的字节数。
    pub assets_bytes: u64,
    /// 未撤销、未过期的分享链接数量。
    pub shares: u64,
    /// 保留中的历史快照数量。
    pub revisions: u64,
    /// 尚待清理的回收站条目数量。
    pub trash_entries: u64,
}

/// 校验并规范化搜索查询词（`GET /api/v1/search?q=`，D135）。
///
/// 先按 `char::is_control` 检查原始串，再用 Unicode 空白规则 `trim`，最后按
/// Unicode 标量计数；去空白后的长度不得超过 [`MAX_SEARCH_QUERY_CHARS`]。
/// 空串合法，返回 trimmed 后的空串，由 HTTP 层直接给出空结果而不枚举知识库。
///
/// 控制字符在 trim **前**检查：`\r`、`\n`、`\t` 会被 `trim` 当作空白吞掉，
/// 若先 trim 就会让它们借「空白」身份绕过校验；普通空格不受影响。
///
/// # Errors
/// 含控制字符或去空白后超过 [`MAX_SEARCH_QUERY_CHARS`] 字符时返回
/// [`CloudApiError::BadRequest`]（400），中文文案给出字段与限制。
pub fn validate_search_query(q: &str) -> Result<String, CloudApiError> {
    if q.chars().any(char::is_control) {
        return Err(CloudApiError::BadRequest("q 不能包含控制字符".to_owned()));
    }
    let trimmed = q.trim();
    let count = trimmed.chars().count();
    if count > MAX_SEARCH_QUERY_CHARS {
        return Err(CloudApiError::BadRequest(format!(
            "q 去空白后不能超过 {MAX_SEARCH_QUERY_CHARS} 个字符（当前 {count} 个）"
        )));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        AccountStatus, CONTENT_PROTOCOL, CredentialKind, InstanceConfig, MAX_SEARCH_QUERY_CHARS,
        RevisionSummary, RunMode, SearchHit, SearchScope, ShareLink, SharePermission, SpaceRole,
        TrashEntryView, UsageReport, Visibility, validate_search_query,
    };
    use crate::id::{DocUuid, FolderId, SpaceId, UserId};

    /// 辅助断言：冻结的 wire 结构必须能 serde 往返。
    fn assert_roundtrip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("序列化失败");
        let decoded: T = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(&decoded, value, "冻结字段 roundtrip 不一致：{json}");
    }

    fn ids() -> (UserId, SpaceId, FolderId, DocUuid) {
        (
            UserId::new("用户-1").unwrap(),
            SpaceId::new("space-甲").unwrap(),
            FolderId::new("folder-一").unwrap(),
            DocUuid::new("doc-文档").unwrap(),
        )
    }

    #[test]
    fn protocol_and_enum_representations_are_frozen() {
        assert_eq!(CONTENT_PROTOCOL, "mazha-cloud/1");
        assert_eq!(InstanceConfig::default().content_protocol, CONTENT_PROTOCOL);
        assert_eq!(RunMode::LocalOnly.as_str(), "local_only");
        assert_eq!(RunMode::Cloud.as_str(), "cloud");
        assert_eq!(SpaceRole::Owner.as_str(), "owner");
        assert_eq!(Visibility::Unlisted.as_str(), "unlisted");
        assert_eq!(CredentialKind::Device.as_str(), "device");
        assert_eq!(AccountStatus::Active.as_str(), "active");
        assert_eq!(SharePermission::View.as_str(), "view");
    }

    #[test]
    fn role_helpers_follow_server_enforcement_rules() {
        assert!(SpaceRole::Owner.can_write());
        assert!(SpaceRole::Editor.can_write());
        assert!(!SpaceRole::Reader.can_write());
        assert!(SpaceRole::Owner.can_manage());
        assert!(!SpaceRole::Editor.can_manage());
    }

    #[test]
    fn share_link_active_window() {
        let (user, _, _, doc) = ids();
        let link = ShareLink {
            token_hash: "hash".to_owned(),
            doc_uuid: doc,
            permission: SharePermission::View,
            password_hash: None,
            expires_at: Some(100),
            revoked_at: None,
            view_count: 0,
            created_by: user,
        };
        assert!(link.is_active_at(99));
        assert!(!link.is_active_at(100));
        let revoked = ShareLink {
            revoked_at: Some(50),
            ..link.clone()
        };
        assert!(!revoked.is_active_at(51));
    }

    #[test]
    fn c5_wire结构体serde往返且不带快照字节() {
        let (user, space, folder, doc) = ids();
        let revision = RevisionSummary {
            revision_id: "rev-一".to_owned(),
            doc_uuid: doc.clone(),
            author: user.clone(),
            created_at: 1_700_000_000,
            summary: "提交：中文 🀄".to_owned(),
            size_bytes: 4096,
        };
        let json = serde_json::to_string(&revision).unwrap();
        assert!(json.contains("\"size_bytes\":4096"));
        assert!(
            !json.contains("snapshot"),
            "历史列表不得携带快照字节：{json}"
        );
        assert_roundtrip(&revision);

        let hit = SearchHit {
            doc_uuid: doc,
            space_id: space.clone(),
            folder_id: Some(folder),
            title: "标题：中文".to_owned(),
            snippet: "命中片段 🀄".to_owned(),
        };
        let json = serde_json::to_string(&hit).unwrap();
        assert!(json.contains("\"folder_id\""));
        assert!(
            !json.contains("token") && !json.contains("cookie"),
            "搜索结果不得含凭据：{json}"
        );
        assert_roundtrip(&hit);

        let trash = TrashEntryView {
            trash_id: "trash-一".to_owned(),
            entity_type: "document".to_owned(),
            entity_id: "doc-文档".to_owned(),
            deleted_by: Some(user.clone()),
            deleted_at: 1_700_000_001,
            purge_after: 1_700_000_002,
            title: "已删标题".to_owned(),
        };
        assert_roundtrip(&trash);
        let anonymous = TrashEntryView {
            deleted_by: None,
            ..trash
        };
        let json = serde_json::to_string(&anonymous).unwrap();
        assert!(json.contains("\"deleted_by\":null"));
        assert_roundtrip(&anonymous);

        let usage = UsageReport {
            spaces: 1,
            documents: 2,
            assets_bytes: 3,
            shares: 4,
            revisions: 5,
            trash_entries: 6,
        };
        let json = serde_json::to_string(&usage).unwrap();
        assert!(json.contains("\"assets_bytes\":3"));
        assert_roundtrip(&usage);
    }

    #[test]
    fn 搜索范围取值默认解析与非法值400() {
        assert_eq!(SearchScope::default(), SearchScope::All);
        for (scope, name) in [
            (SearchScope::All, "all"),
            (SearchScope::Title, "title"),
            (SearchScope::Content, "content"),
        ] {
            assert_eq!(scope.as_str(), name);
            assert_eq!(
                serde_json::to_string(&scope).unwrap(),
                format!("\"{name}\"")
            );
            let decoded: SearchScope = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(decoded, scope);
            assert_eq!(SearchScope::parse(name).unwrap(), scope);
            assert_eq!(SearchScope::parse(&format!("  {name} ")).unwrap(), scope);
            assert_roundtrip(&scope);
        }
        for raw in ["", "ALL", "unknown", "标题"] {
            let err = SearchScope::parse(raw).unwrap_err();
            assert!(
                matches!(err, crate::CloudApiError::BadRequest(_)),
                "非法 scope 必须返回 BadRequest：{err}"
            );
            assert_eq!(err.status_code(), 400, "非法 scope 必须映射 400：{err}");
            let message = err.to_string();
            assert!(
                message.contains("all") && message.contains("title") && message.contains("content"),
                "错误文案须列出全部合法取值：{message}"
            );
        }
        assert!(serde_json::from_str::<SearchScope>("\"ALL\"").is_err());
    }

    #[test]
    fn 超长与含控制字符的查询词被拒绝为400() {
        let long = "搜".repeat(MAX_SEARCH_QUERY_CHARS + 1);
        let err = validate_search_query(&long).unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert!(
            err.to_string().contains("129"),
            "超长文案应给出实际字符数：{err}"
        );
        for raw in [
            "中\n文",
            "a\u{0000}bc",
            "密\u{007f}码",
            "\u{0085}中文",
            " \t ",
        ] {
            let err = validate_search_query(raw).unwrap_err();
            assert!(
                matches!(err, crate::CloudApiError::BadRequest(_)),
                "控制字符必须返回 BadRequest：{raw:?} / {err}"
            );
            assert_eq!(err.status_code(), 400);
            assert!(
                err.to_string().contains("控制字符"),
                "文案须指出控制字符：{err}"
            );
        }
    }

    #[test]
    fn 空查询词放行且按unicode标量计数() {
        assert_eq!(validate_search_query("").unwrap(), "");
        assert_eq!(validate_search_query("   ").unwrap(), "");
        assert_eq!(validate_search_query(" \u{3000} ").unwrap(), "");
        assert_eq!(
            validate_search_query("  中文 🀄 \u{3000}").unwrap(),
            "中文 🀄"
        );
        let boundary = "词".repeat(MAX_SEARCH_QUERY_CHARS);
        assert_eq!(validate_search_query(&boundary).unwrap(), boundary);
        let ascii = "x".repeat(MAX_SEARCH_QUERY_CHARS);
        assert_eq!(validate_search_query(&ascii).unwrap(), ascii);
    }
}
