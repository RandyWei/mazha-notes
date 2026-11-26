//! 传输无关的云客户端接口（CLOUD-SPEC §4）。
//!
//! `CloudClient` 是同步 trait：方法签名里没有 URL、HTTP 动词、async 运行时或
//! 序列化格式。具体实现（例如未来的 HTTP 适配器）负责把方法与请求结构映射到
//! `/api/v1/*` 路径；Local-only 模式下桌面根本不应构造该 trait 的对象。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::error::CloudApiError;
use crate::id::{DocUuid, FolderId, IdempotencyKey, SpaceId};
use crate::import_export::{
    ConflictPolicy, ExportFormat, ImportEntry, ImportPlanResponse, ImportResult,
};
use crate::model::{
    DocBody, Document, Folder, InstanceConfig, IssuedToken, KnowledgeBase, LocalAccount,
    RevisionSummary, SearchHit, SearchScope, ShareLink, TrashEntryView, UsageReport, Visibility,
};
use crate::shares::CreatedShare;

/// 本地账号注册请求（`POST /api/v1/auth/register`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    /// 登录用户名。
    pub username: String,
    /// 明文密码，仅在 TLS 请求体中出现；日志与本地状态文件禁止记录。
    pub password: String,
}

/// 本地账号登录请求（`POST /api/v1/auth/login`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    /// 登录用户名。
    pub username: String,
    /// 明文密码，仅在 TLS 请求体中出现。
    pub password: String,
}

/// 设备授权码与展示信息（`POST /api/v1/auth/device/code`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCode {
    /// 换取 token 时使用的随机设备码；服务端 JSON 字段名为 `code`。
    #[serde(alias = "code")]
    pub device_code: String,
    /// 桌面展示给用户、在浏览器确认时输入的短码。
    pub user_code: String,
    /// 浏览器打开并确认授权的页面地址。
    pub verification_uri: String,
    /// 短码有效期，单位秒。
    pub expires_in: u64,
}

/// 用设备码换取 `device` 凭据的请求（`POST /api/v1/auth/device/token`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenRequest {
    /// 由 `DeviceCode` 返回的随机设备码。
    pub device_code: String,
}

/// 创建知识库请求（`POST /api/v1/spaces`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSpaceRequest {
    /// URL 短名。
    pub slug: String,
    /// 展示名称。
    pub name: String,
    /// 简介。
    pub description: String,
    /// 图标标识；`None` 表示未设置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 可见性。
    pub visibility: Visibility,
}

/// 修改知识库请求（`PATCH /api/v1/spaces/{id}`）。
///
/// `None` 字段表示不改变，`Some(String::new())` 可用于清空描述。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSpaceRequest {
    /// 修改后的展示名称。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 修改后的简介。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 修改后的图标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 修改后的可见性。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    /// 修改后的排序值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i32>,
    /// 是否归档。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

/// 创建文件夹请求（`POST /api/v1/spaces/{id}/folders`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateFolderRequest {
    /// 父文件夹；`None` 表示直接创建在知识库根。
    pub parent_id: Option<FolderId>,
    /// 文件夹名称。
    pub name: String,
    /// 同级排序值。
    pub sort_order: i32,
}

/// 修改文件夹请求（`PATCH /api/v1/spaces/{id}/folders`）。
///
/// 移动父节点请用 `CloudClient::move_folder`，以便服务端执行防环校验。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFolderRequest {
    /// 修改后的名称。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 修改后的排序值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i32>,
}

/// 创建文档元数据请求（`POST /api/v1/spaces/{id}/docs`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDocumentRequest {
    /// 所在文件夹；`None` 表示知识库根。
    pub folder_id: Option<FolderId>,
    /// 文档标题。
    pub title: String,
    /// 别名列表，缺省为空。
    #[serde(default)]
    pub aliases: Vec<String>,
    /// 同级排序值。
    pub sort_order: i32,
}

/// 修改文档元数据请求（`PATCH /api/v1/spaces/{id}/docs`）。
///
/// 移动文件夹请用 `CloudClient::move_document`，以便区分「不修改」与「移到根」。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDocumentRequest {
    /// 修改后的标题。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 修改后的别名列表。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    /// 修改后的排序值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i32>,
}

/// 提交内容更新请求（`POST /api/v1/docs/{uuid}/content`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentUpdate {
    /// Yjs v1 更新帧序列；服务端用 `mazha-crdt` 两阶段校验后合并。
    pub update_frames: Vec<Vec<u8>>,
    /// 客户端编辑前看到的服务端状态向量，用于乐观并发检测。
    ///
    /// `None` 仅表示首次写入或用户已显式确认覆盖云端；缺省反序列化为 `None`
    /// 以保持旧 JSON 兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_state_vector: Option<Vec<u8>>,
    /// 本次内容提交的历史摘要，供 C5 历史列表展示；缺省为空串。
    ///
    /// `None` 或字段缺失等价于空串摘要；服务端在成功合并后把它写入对应的
    /// [`Revision::summary`]。摘要只用于展示，不参与冲突检测与分享。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// 导入请求（`POST /api/v1/import`，D133 冻结）。
///
/// `entries` 与 `zip` 可以并存：服务端解压 ZIP 后与逐条条目合并，统一按路径
/// 字典序生成计划。`dry_run` 为 `true` 时只返回计划且零写入；正式提交由
/// [`CloudClient::import_documents`] 完成，服务端会重算计划以防 TOCTOU。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRequest {
    /// 导入目标知识库。
    pub space_id: SpaceId,
    /// 是否只做预览：为 `true` 时服务端不得写入任何文档或附件。
    pub dry_run: bool,
    /// 冲突策略；缺省为最安全的 `rename`，覆盖必须显式指定。
    #[serde(default)]
    pub policy: ConflictPolicy,
    /// 逐条导入的文档条目；旧请求缺省为空列表。
    #[serde(default)]
    pub entries: Vec<ImportEntry>,
    /// 整库 ZIP 字节的 standard base64 编码；旧请求可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zip: Option<String>,
}

/// 把导入正文或 ZIP 字节编码为 **standard base64** 字符串。
///
/// 与内容协议的 `encode_state_vector_param`（base64url 无填充）不同，这里保留
/// `+` / `/` 与 `=` 填充，以匹配导入 wire 冻结格式；空切片编码为空串。
#[must_use]
pub fn encode_import_bytes(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// 解码导入正文或 ZIP 的 **standard base64** 字符串。
///
/// 空串解码为空字节序列；不使用 URL 安全字母表，因此 `-` / `_` 会被拒绝。
///
/// # Errors
/// 输入不是合法的 standard base64 时返回 [`CloudApiError::BadRequest`]（400），
/// 文案点明 `import content/zip`，便于 HTTP 层定位是导入字段而非内容帧出错。
pub fn decode_import_bytes(raw: &str) -> Result<Vec<u8>, CloudApiError> {
    STANDARD.decode(raw).map_err(|_| {
        CloudApiError::BadRequest("import content/zip 不是合法的 standard base64 字符串".to_owned())
    })
}

/// 创建文档分享请求（`POST /api/v1/docs/{uuid}/shares`）。
///
/// 权限固定为 `view`，目标固定为该文档的 `doc_uuid`，因此两者都不出现在请求体中。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateShareRequest {
    /// 可选访问密码明文，仅用于本次请求；服务端只保存哈希。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// 过期时间，Unix 秒；`None` 表示不过期。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// 传输无关的同步云客户端接口。
///
/// 每个方法对应 CLOUD-SPEC §4 的一个端点；所有写操作都显式要求
/// `IdempotencyKey`，保证重试安全。实现者负责鉴权、HTTP 映射与错误翻译，
/// 但不得在本 trait 之外引入 async 或 GUI 依赖。
pub trait CloudClient {
    /// 读取实例发现信息（`GET /api/v1/instance`）。
    ///
    /// # Errors
    /// 版本/协议不兼容返回 `Conflict`；网络或鉴权失败由实现映射为对应错误。
    fn instance(&self) -> Result<InstanceConfig, CloudApiError>;

    /// 注册本地账号（`POST /api/v1/auth/register`）。
    ///
    /// # Errors
    /// 注册关闭、用户名冲突或参数错误时返回对应错误。
    fn register(&self, req: &RegisterRequest) -> Result<LocalAccount, CloudApiError>;

    /// 本地账号登录（`POST /api/v1/auth/login`）。
    ///
    /// 返回的 [`IssuedToken`] 携带明文 token，调用方必须立刻存入安全存储；
    /// `Credential` 只描述服务端保存的哈希元数据，不能代替本响应。
    ///
    /// # Errors
    /// 用户名或密码错误返回 `Unauthorized`。
    fn login(&self, req: &LoginRequest) -> Result<IssuedToken, CloudApiError>;

    /// 注销当前凭据（`POST /api/v1/auth/logout`）。
    ///
    /// # Errors
    /// 凭据无效返回 `Unauthorized`。
    fn logout(&self, key: &IdempotencyKey) -> Result<(), CloudApiError>;

    /// 申请设备授权码（`POST /api/v1/auth/device/code`）。
    ///
    /// # Errors
    /// 服务不可用时由实现返回对应错误。
    fn request_device_code(&self) -> Result<DeviceCode, CloudApiError>;

    /// 用设备码换取 `device` 凭据（`POST /api/v1/auth/device/token`）。
    ///
    /// 与 `login` 相同，明文 token 只在 [`IssuedToken`] 中出现一次。
    ///
    /// # Errors
    /// 短码未确认、过期或错误时返回 `Unauthorized` 或 `BadRequest`。
    fn exchange_device_token(&self, req: &DeviceTokenRequest)
    -> Result<IssuedToken, CloudApiError>;

    /// 列举调用者可见的知识库，列表项带 `role`（`GET /api/v1/spaces`）。
    ///
    /// # Errors
    /// 未认证返回 `Unauthorized`。
    fn list_spaces(&self) -> Result<Vec<KnowledgeBase>, CloudApiError>;

    /// 读取单个知识库详情（`GET /api/v1/spaces/{id}`）。
    ///
    /// # Errors
    /// 无权限返回 `Forbidden`（不泄露是否存在），不存在返回 `NotFound`。
    fn get_space(&self, space_id: &SpaceId) -> Result<KnowledgeBase, CloudApiError>;

    /// 创建知识库（`POST /api/v1/spaces`）。
    ///
    /// # Errors
    /// slug 冲突返回 `Conflict`，参数错误返回 `BadRequest`。
    fn create_space(
        &self,
        req: &CreateSpaceRequest,
        key: &IdempotencyKey,
    ) -> Result<KnowledgeBase, CloudApiError>;

    /// 修改知识库元数据（`PATCH /api/v1/spaces/{id}`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，slug 冲突返回 `Conflict`。
    fn update_space(
        &self,
        space_id: &SpaceId,
        req: &UpdateSpaceRequest,
        key: &IdempotencyKey,
    ) -> Result<KnowledgeBase, CloudApiError>;

    /// 删除知识库（`DELETE /api/v1/spaces/{id}`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`。
    fn delete_space(&self, space_id: &SpaceId, key: &IdempotencyKey) -> Result<(), CloudApiError>;

    /// 列举知识库内的多级文件夹（`GET /api/v1/spaces/{id}/folders`）。
    ///
    /// # Errors
    /// 知识库不可见时返回 `Forbidden` 或 `NotFound`。
    fn list_folders(&self, space_id: &SpaceId) -> Result<Vec<Folder>, CloudApiError>;

    /// 创建文件夹（`POST /api/v1/spaces/{id}/folders`）。
    ///
    /// # Errors
    /// 父节点越界或防环失败时返回 `BadRequest` / `Conflict`。
    fn create_folder(
        &self,
        space_id: &SpaceId,
        req: &CreateFolderRequest,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError>;

    /// 读取文件夹详情（`GET /api/v1/spaces/{id}/folders/{folder_id}`）。
    ///
    /// # Errors
    /// 无权限返回 `Forbidden`，不存在返回 `NotFound`。
    fn get_folder(&self, folder_id: &FolderId) -> Result<Folder, CloudApiError>;

    /// 修改文件夹名称或排序（`PATCH /api/v1/spaces/{id}/folders`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`。
    fn update_folder(
        &self,
        folder_id: &FolderId,
        req: &UpdateFolderRequest,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError>;

    /// 移动文件夹（`PATCH /api/v1/spaces/{id}/folders`）。
    ///
    /// 服务端必须使用 `folder::would_create_cycle` 拒绝把父节点设为自身或后代。
    ///
    /// # Errors
    /// 形成环或跨空间移动时返回 `BadRequest` / `Conflict`。
    fn move_folder(
        &self,
        folder_id: &FolderId,
        new_parent_id: Option<&FolderId>,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError>;

    /// 删除文件夹（`DELETE /api/v1/spaces/{id}/folders`）。
    ///
    /// # Errors
    /// 文件夹非空且服务端禁止级联删除时返回 `Conflict`。
    fn delete_folder(
        &self,
        folder_id: &FolderId,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError>;

    /// 列举文档元数据，可按文件夹过滤（`GET /api/v1/spaces/{id}/docs`）。
    ///
    /// # Errors
    /// 知识库不可见时返回 `Forbidden` 或 `NotFound`。
    fn list_documents(
        &self,
        space_id: &SpaceId,
        folder_id: Option<&FolderId>,
    ) -> Result<Vec<Document>, CloudApiError>;

    /// 读取文档元数据（`GET /api/v1/docs/{uuid}`）。
    ///
    /// # Errors
    /// 无权限返回 `Forbidden`，不存在或已彻底清理返回 `NotFound`。
    fn get_document(&self, doc_uuid: &DocUuid) -> Result<Document, CloudApiError>;

    /// 创建文档元数据（`POST /api/v1/spaces/{id}/docs`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，参数错误返回 `BadRequest`。
    fn create_document(
        &self,
        space_id: &SpaceId,
        req: &CreateDocumentRequest,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 修改文档标题、别名或排序（`PATCH /api/v1/spaces/{id}/docs`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，revision 过期返回 `Conflict`。
    fn update_document(
        &self,
        doc_uuid: &DocUuid,
        req: &UpdateDocumentRequest,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 移动文档到另一个文件夹或根目录。
    ///
    /// `folder_id` 为 `None` 表示显式移到知识库根；改名不是删旧建新（D120）。
    ///
    /// # Errors
    /// 目标文件夹不存在或跨空间时返回 `NotFound` / `BadRequest`。
    fn move_document(
        &self,
        doc_uuid: &DocUuid,
        folder_id: Option<&FolderId>,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 软删除文档并移入回收站（`DELETE /api/v1/docs/{uuid}`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`。
    fn delete_document(
        &self,
        doc_uuid: &DocUuid,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError>;

    /// 拉取内容状态向量与缺失帧（`GET /api/v1/docs/{uuid}/content`）。
    ///
    /// `since` 为上次保存的状态向量字节，HTTP 适配层必须用
    /// `encode_state_vector_param` 编码为 base64url **无填充**查询参数；
    /// `None`/空串表示请求全量。返回的 `DocBody.state_vector` 是服务端当前
    /// 状态向量，可原样传给下次调用。
    ///
    /// # Errors
    /// 非法或超长的 since 状态向量返回 `BadRequest`（400），无权限返回 `Forbidden`。
    fn get_content(
        &self,
        doc_uuid: &DocUuid,
        since: Option<&[u8]>,
    ) -> Result<DocBody, CloudApiError>;

    /// 提交 Yjs v1 更新帧（`POST /api/v1/docs/{uuid}/content`）。
    ///
    /// `req.base_state_vector` 为客户端编辑前看到的服务端状态向量：若服务端
    /// 在该基线之后已有新帧（或 etag 不匹配），说明客户端漏拉远端更新，必须先
    /// 拉取并让用户显式确认，不得静默覆盖。
    ///
    /// # Errors
    /// 空批次/坏帧整批拒绝返回 `BadRequest`（400），单帧超限返回
    /// `PayloadTooLarge`（413），基线过期或 etag 不匹配返回 `Conflict`（409）。
    fn post_content(
        &self,
        doc_uuid: &DocUuid,
        req: &ContentUpdate,
        key: &IdempotencyKey,
    ) -> Result<DocBody, CloudApiError>;

    /// 列举历史快照（`GET /api/v1/docs/{uuid}/revisions`）；摘要新→旧，不用于分享。
    ///
    /// 列表只有元数据，不含快照字节；历史条目不会被绑定为固定版本分享链接。
    ///
    /// # Errors
    /// 无权限返回 `Forbidden`，文档不存在返回 `NotFound`。
    fn list_revisions(&self, doc_uuid: &DocUuid) -> Result<Vec<RevisionSummary>, CloudApiError>;

    /// 回滚到指定快照（`POST /api/v1/docs/{uuid}/revisions/{id}/restore`）。
    ///
    /// 服务端先写一条「回滚前」快照，再替换正文、递增 `document.revision`；
    /// **保留 `doc_uuid` 与全部分享链接**，绝不生成固定版本分享。
    ///
    /// # Errors
    /// 未知 id 或跨文档的 id 返回 `NotFound`（404）；快照已清理/过期对应 HTTP 410
    /// （由传输层按服务端语义翻译）；角色不足返回 `Forbidden`。
    fn restore_revision(
        &self,
        doc_uuid: &DocUuid,
        revision_id: &str,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 中文搜索（`GET /api/v1/search?q=&space=&scope=`，D135）。
    ///
    /// 调用方应先用 [`crate::validate_search_query`] 规范化 `q`：空串合法，服务端
    /// 返回空结果且不枚举知识库。`space` 为 `Some` 时只能收窄范围，无权限返回空
    /// 结果 200，不泄露存在性。结果的 `SearchHit.snippet` ≤96 字，绝不含 token/cookie。
    ///
    /// # Errors
    /// 非法查询词或 scope 返回 `BadRequest`（400）；鉴权与网络错误由实现翻译。
    fn search(
        &self,
        q: &str,
        space: Option<&SpaceId>,
        scope: SearchScope,
    ) -> Result<Vec<SearchHit>, CloudApiError>;

    /// 列举当前用户可见的回收站条目（`GET /api/v1/trash?space=&limit=`，D135）。
    ///
    /// 返回的是摘要视图而非实体快照；到期条目由服务端惰性清扫后才从列表消失。
    ///
    /// # Errors
    /// 非法 `limit` 返回 `BadRequest`（400），未认证返回 `Unauthorized`。
    fn list_trash(
        &self,
        space: Option<&SpaceId>,
        limit: usize,
    ) -> Result<Vec<TrashEntryView>, CloudApiError>;

    /// 从回收站恢复实体（`POST /api/v1/trash/{id}/restore`，D135）。
    ///
    /// 文档恢复时**保留 `doc_uuid`、原层级与分享链接**；若 UUID 已被活文档占用
    /// 或归一化路径撞到活文档，服务端返回 409，绝不覆盖。
    ///
    /// # Errors
    /// 条目不存在返回 `NotFound`（404），冲突返回 `Conflict`（409），角色不足返回
    /// `Forbidden`。
    fn restore_trash(
        &self,
        trash_id: &str,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 立即彻底清理回收站条目（`DELETE /api/v1/trash/{id}`，D135）。
    ///
    /// 服务端递减附件引用计数，只有计数归零才删除字节；写操作必须带幂等键。
    ///
    /// # Errors
    /// 条目不存在返回 `NotFound`（404），角色不足返回 `Forbidden`。
    fn purge_trash(&self, trash_id: &str, key: &IdempotencyKey) -> Result<(), CloudApiError>;

    /// 读取当前实例的用量汇总（`GET /api/v1/usage`，D135）。
    ///
    /// 返回知识库、文档、附件字节、分享、历史与回收站的聚合计数，供配额提示使用。
    ///
    /// # Errors
    /// 未认证返回 `Unauthorized`。
    fn usage(&self) -> Result<UsageReport, CloudApiError>;

    /// 创建文档级实时只读分享（`POST /api/v1/docs/{uuid}/shares`）。
    ///
    /// 返回的 [`CreatedShare::token`] 是明文 token **唯一**出现处：调用方必须
    /// 立即保存，[`CloudClient::list_shares`] 与 [`CloudClient::revoke_share`]
    /// 只使用 `token_hash`，服务端不会再次返回明文。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，目标不是文档或可选字段不合法返回 `BadRequest`。
    fn create_share(
        &self,
        doc_uuid: &DocUuid,
        req: &CreateShareRequest,
        key: &IdempotencyKey,
    ) -> Result<CreatedShare, CloudApiError>;

    /// 列举文档的分享链接（`GET /api/v1/docs/{uuid}/shares`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`。
    fn list_shares(&self, doc_uuid: &DocUuid) -> Result<Vec<ShareLink>, CloudApiError>;

    /// 撤销分享（`DELETE /api/v1/docs/{uuid}/shares`）；撤销后即时失效。
    ///
    /// `token_hash` 为创建时返回的哈希，不是明文 token。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，链接不存在返回 `NotFound`。
    fn revoke_share(
        &self,
        doc_uuid: &DocUuid,
        token_hash: &str,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError>;

    /// 预览导入计划（`POST /api/v1/import`，`dry_run: true`）。
    ///
    /// 调用方应把 `req.dry_run` 置为 `true`：服务端只计算计划，对文档、附件与
    /// 引用计数**零写入**。返回的冲突列表包含每条路径的最终动作；正式提交必须
    /// 另调 [`CloudClient::import_documents`]，不得复用预览结果，服务端会在提交时
    /// 重新计算计划（防 TOCTOU）。
    ///
    /// # Errors
    /// 非法路径或非法 `import content/zip` base64 返回 `BadRequest`（400），
    /// 解压后字节数或附件超限返回 `PayloadTooLarge`（413），与服务端当前状态
    /// 不兼容返回 `Conflict`（409）。
    fn plan_import(&self, req: &ImportRequest) -> Result<ImportPlanResponse, CloudApiError>;

    /// 正式提交导入（`POST /api/v1/import`，`dry_run: false`）。
    ///
    /// 写操作必须用 `key` 保证重试安全。服务端忽略客户端缓存的计划，按提交瞬间的
    /// 服务端状态重算；冲突严格按 `req.policy` 处理，默认 `rename`，`overwrite`
    /// 必须显式指定，绝不静默覆盖。返回值中的 `plan` 是重算后的权威计划。
    ///
    /// # Errors
    /// 非法输入返回 `BadRequest`（400），同一幂等键复用不同请求体或状态基线
    /// 冲突返回 `Conflict`（409），正文/附件或 ZIP 超限返回 `PayloadTooLarge`（413）。
    fn import_documents(
        &self,
        req: &ImportRequest,
        key: &IdempotencyKey,
    ) -> Result<ImportResult, CloudApiError>;

    /// 导出单文档为指定格式（`GET /api/v1/docs/{uuid}/export?format=`）。
    ///
    /// 服务端从当前 CRDT 合并文本导出，不修改文档；字节直接作为下载响应体，
    /// `Content-Type` 由 [`ExportFormat::content_type`] 给出。
    ///
    /// # Errors
    /// 文档不存在或无权限返回 `NotFound`（404）/ `Forbidden`（403），渲染结果
    /// 超限返回 `PayloadTooLarge`（413）。
    fn export_document(
        &self,
        doc_uuid: &DocUuid,
        format: ExportFormat,
    ) -> Result<Vec<u8>, CloudApiError>;

    /// 导出整库为确定性 ZIP（`GET /api/v1/spaces/{id}/export`）。
    ///
    /// 返回字节含 `manifest.json`、目录结构与去重附件；条目按路径字典序、固定
    /// DOS 时间戳与固定压缩级别，可再次导入并保持 `doc_uuid`/路径不变。
    ///
    /// # Errors
    /// 知识库不存在或无权限返回 `NotFound`（404）/ `Forbidden`（403），导出
    /// 结果超限返回 `PayloadTooLarge`（413）。
    fn export_space(&self, space_id: &SpaceId) -> Result<Vec<u8>, CloudApiError>;
}

#[cfg(test)]
mod tests {
    use super::{
        CloudClient, ContentUpdate, ImportRequest, decode_import_bytes, encode_import_bytes,
    };
    use crate::error::CloudApiError;
    use crate::id::SpaceId;

    // 编译期断言：trait 不含泛型方法，可作为dyn对象由传输层实现。
    fn assert_object_safe<T: CloudClient + ?Sized>() {}

    #[test]
    fn client_trait_is_object_safe() {
        assert_object_safe::<dyn CloudClient>();
    }

    #[test]
    fn import_bytes_base64_roundtrip_covers_cjk_binary_and_empty() {
        assert_eq!(encode_import_bytes(&[]), "");
        assert_eq!(decode_import_bytes("").unwrap(), Vec::<u8>::new());

        let mut text = "# 中文标题\r\n正文：甲\n".as_bytes().to_vec();
        text.extend_from_slice(&[0x00, 0xff, 0x80, 0x0a]);
        let encoded = encode_import_bytes(&text);
        assert_eq!(decode_import_bytes(&encoded).unwrap(), text);

        // standard 字母表应出现 + / 与填充 =；这把它与内容协议的 base64url 区分开。
        let alphabet = encode_import_bytes(&[0xfb, 0xff]);
        assert!(alphabet.contains('+') && alphabet.contains('/') && alphabet.contains('='));
        assert_eq!(decode_import_bytes(&alphabet).unwrap(), vec![0xfb, 0xff]);
    }

    #[test]
    fn decode_import_bytes_rejects_invalid_base64_as_bad_request() {
        for raw in ["@@@", "AA=", "a b", "====", "a-b_", "中文"] {
            let err = decode_import_bytes(raw).unwrap_err();
            assert!(
                matches!(err, CloudApiError::BadRequest(_)),
                "非法 base64 必须为 BadRequest：{err}"
            );
            assert_eq!(err.status_code(), 400, "非法 base64 必须映射 400：{err}");
            assert!(
                err.to_string().contains("import content/zip"),
                "错误文案须定位导入字段：{err}"
            );
        }
    }

    #[test]
    fn 内容提交摘要字段兼容新旧json() {
        // 旧客户端只带帧与可选基准：summary 缺省为 None，等价于空串摘要。
        let old: ContentUpdate = serde_json::from_str(r#"{"update_frames":[[1,2,255]]}"#).unwrap();
        assert_eq!(old.update_frames, vec![vec![1, 2, 255]]);
        assert_eq!(old.base_state_vector, None);
        assert_eq!(old.summary, None);
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("summary"), "None 摘要不写入 JSON：{json}");

        // 新客户端带中文摘要时必须原样往返，供服务端写入 Revision.summary。
        let new: ContentUpdate = serde_json::from_str(
            r#"{"update_frames":[[3]],"base_state_vector":[1],"summary":"回滚前：中文 🀄"}"#,
        )
        .unwrap();
        assert_eq!(new.summary.as_deref(), Some("回滚前：中文 🀄"));
        assert_eq!(new.base_state_vector, Some(vec![1]));
        let json = serde_json::to_string(&new).unwrap();
        let roundtrip: ContentUpdate = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, new);
    }

    #[test]
    fn import_request_json_keeps_old_clients_compatible() {
        // 旧客户端只带 space_id / dry_run：策略默认 rename，列表与 zip 为空。
        let old: ImportRequest =
            serde_json::from_str(r#"{"space_id":"知识库-甲","dry_run":true}"#).unwrap();
        assert_eq!(old.space_id, SpaceId::new("知识库-甲").unwrap());
        assert!(old.dry_run);
        assert_eq!(old.policy, crate::ConflictPolicy::Rename);
        assert!(old.entries.is_empty());
        assert!(old.zip.is_none());
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("\"zip\""), "None 的 zip 不应写入 JSON");

        let new = ImportRequest {
            space_id: SpaceId::new("知识库-甲").unwrap(),
            dry_run: false,
            policy: crate::ConflictPolicy::Overwrite,
            entries: vec![crate::ImportEntry {
                path: "目录/一.md".to_owned(),
                content: encode_import_bytes("中文 🀄".as_bytes()),
                doc_uuid: Some(crate::DocUuid::new("uuid-一").unwrap()),
            }],
            zip: Some(encode_import_bytes(&[0x50, 0x4b, 0x03, 0x04, 0xff])),
        };
        let json = serde_json::to_string(&new).unwrap();
        assert!(json.contains("\"policy\":\"overwrite\""));
        assert!(json.contains("\"entries\""));
        assert!(json.contains("\"zip\""));
        let decoded: ImportRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, new);
    }
}
