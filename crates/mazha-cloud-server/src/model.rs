//! 云空间实体模型（服务端扩展层）。
//!
//! `docs/CLOUD-SPEC.md` §2 冻结的实体与枚举直接复用 `mazha-cloud-api`，避免服务端
//! 与客户端出现两份定义；本模块只保留服务端 SQL 需要的扩展字段（如 `is_admin`、
//! 创建/更新时间），并通过 `crate::api_bridge` 把这层扩展转换为冻结模型。

use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

// 实例发现响应、账号状态、角色、可见性与凭证类型属于跨端冻结契约，直接重导出，
// 由 `mazha-cloud-api` 单独负责字段语义与 serde 表示。
pub use mazha_cloud_api::{
    AccountStatus, CredentialKind, InstanceConfig as InstanceInfo, SpaceRole, Visibility,
};

/// 判断调用者角色是否满足最低要求（owner > editor > reader）。
///
/// API crate 的 `SpaceRole` 不暴露偏序实现，这里用匹配表达服务端权限阶梯，
/// 避免复制枚举或靠字符串比较（新增角色时编译期即可发现漏配）。
#[must_use]
pub const fn role_satisfies(current: SpaceRole, required: SpaceRole) -> bool {
    matches!(
        (current, required),
        (SpaceRole::Owner, _)
            | (SpaceRole::Editor, SpaceRole::Editor | SpaceRole::Reader)
            | (SpaceRole::Reader, SpaceRole::Reader)
    )
}

/// 实例内本地账号；密码只保存 Argon2id 哈希串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAccount {
    /// 稳定用户 ID。
    pub user_id: String,
    /// 实例内唯一用户名。
    pub username: String,
    /// Argon2id PHC 字符串，禁止日志/接口输出。
    pub password_hash: String,
    /// 首个账号为管理员。
    pub is_admin: bool,
    /// 账号状态。
    pub status: AccountStatus,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 凭证记录；token_hash 只落哈希，明文仅创建响应返回一次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    /// 凭证 ID。
    pub credential_id: String,
    /// 所属用户。
    pub user_id: String,
    /// token 的 SHA-256 十六进制摘要。
    pub token_hash: String,
    /// 凭证类型。
    pub kind: CredentialKind,
    /// 权限范围（如 `spaces:read`）。
    pub scopes: Vec<String>,
    /// 过期时间（Unix 秒），None 表示不过期。
    pub expires_at: Option<i64>,
    /// 撤销时间；Some 表示已撤销。
    pub revoked_at: Option<i64>,
    /// 创建时间。
    pub created_at: i64,
}

/// 设备授权码记录；短码摘要落库，明文只向设备展示一次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    /// 短码的 SHA-256 摘要。
    pub code_hash: String,
    /// 设备显示的浏览器确认地址。
    pub verification_uri: String,
    /// 浏览器端确认账号，确认前为 None。
    pub user_id: Option<String>,
    /// 是否已在浏览器确认。
    pub confirmed: bool,
    /// 是否已换取 token（一次性）。
    pub consumed: bool,
    /// 过期时间（Unix 秒）。
    pub expires_at: i64,
    /// 创建时间。
    pub created_at: i64,
}

/// 知识库（顶层空间）元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeBase {
    /// 稳定空间 ID。
    pub space_id: String,
    /// 所有者用户 ID。
    pub owner_user_id: String,
    /// URL 用的短标识。
    pub slug: String,
    /// 展示名。
    pub name: String,
    /// 简介。
    pub description: String,
    /// 图标标识。
    pub icon: String,
    /// 可见性。
    pub visibility: Visibility,
    /// 同级排序值。
    pub sort_order: i32,
    /// 是否归档。
    pub archived: bool,
    /// 创建时间。
    pub created_at: i64,
    /// 更新时间。
    pub updated_at: i64,
}

/// 知识库内多级文件夹；移动前必须检查 parent 不在自身子树。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// 稳定文件夹 ID。
    pub folder_id: String,
    /// 所属空间。
    pub space_id: String,
    /// 父文件夹，None 表示根目录。
    pub parent_id: Option<String>,
    /// 名称。
    pub name: String,
    /// 同级排序值。
    pub sort_order: i32,
    /// 创建时间。
    pub created_at: i64,
    /// 更新时间。
    pub updated_at: i64,
}

/// 云端文档元数据；doc_uuid 恒定，改名/移动不重建文档。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// 稳定文档 ID。
    pub doc_uuid: String,
    /// 所属空间。
    pub space_id: String,
    /// 所属文件夹，None 表示空间根目录。
    pub folder_id: Option<String>,
    /// 标题。
    pub title: String,
    /// 别名列表（JSONB 存储）。
    pub aliases: Vec<String>,
    /// 内容帧引用；C2 接入正文协议时填入。
    pub head: Option<String>,
    /// 单调递增修订号。
    pub revision: i64,
    /// 同级排序值。
    pub sort_order: i32,
    /// 软删除时间。
    pub deleted_at: Option<i64>,
    /// 创建时间。
    pub created_at: i64,
    /// 更新时间。
    pub updated_at: i64,
}

/// 审计条目：绝不记录 token、密码或分享明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// 审计 ID。
    pub audit_id: String,
    /// 发生时间（Unix 秒）。
    pub occurred_at: i64,
    /// 操作者，未认证请求为 None。
    pub actor_user_id: Option<String>,
    /// 动作名，如 `space.create`。
    pub action: String,
    /// 目标 ID。
    pub target_id: String,
    /// 来源 IP（可由反代头提供）。
    pub ip: String,
    /// User-Agent。
    pub user_agent: String,
}

/// 软删除快照，恢复时按 entity_type/entity_id 取回。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEntry {
    /// 回收站条目 ID。
    pub trash_id: String,
    /// 实体类型（当前只有 document）。
    pub entity_type: String,
    /// 原实体 ID。
    pub entity_id: String,
    /// 原实体 JSON 快照。
    pub snapshot: serde_json::Value,
    /// 删除者。
    pub deleted_by: Option<String>,
    /// 删除时间。
    pub deleted_at: i64,
    /// 计划彻底清理时间。
    pub purge_after: i64,
}

/// 实例用量计数，供 `GET /api/v1/usage` 与配额判定使用。
///
/// 各字段只在服务端按表统计，不信任客户端上报；同一份口径同时供内存与 PostgreSQL
/// 后端实现，避免两个后端给出不同的配额判断。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsageCounts {
    /// 实例内的知识库总数（含归档空间）。
    pub spaces: u64,
    /// 未软删除的活文档数；回收站中的文档不计入。
    pub documents: u64,
    /// 全部附件字节数之和，按内容哈希去重，重复引用不重复计数。
    pub assets_bytes: u64,
    /// 分享链接总数，含已撤销但尚未清理的行。
    pub shares: u64,
    /// 历史快照总数，包含尚未到保留期清理的旧条目。
    pub revisions: u64,
    /// 回收站中尚未清理的条目数。
    pub trash_entries: u64,
}

/// 幂等键对应的已保存响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRecord {
    /// 首次执行的 HTTP 状态码，重放时原样返回。
    pub status: u16,
    /// 保存时的完整响应 JSON。
    pub response_json: String,
    /// 保存时间。
    pub created_at: i64,
}

/// 生成 128 bit 随机 ID 的十六进制字符串（32 字符）。
pub fn new_id() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

/// 生成高熵 token（256 bit，64 个十六进制字符），只返回一次明文。
pub fn new_opaque_token() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

/// 把字节编码为小写十六进制。
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 当前 Unix 秒；时间戳统一由服务端产生，避免客户端伪造。
pub fn now_secs() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}
