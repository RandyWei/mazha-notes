//! 传输无关的云客户端接口（CLOUD-SPEC §4）。
//!
//! `CloudClient` 是同步 trait：方法签名里没有 URL、HTTP 动词、async 运行时或
//! 序列化格式。具体实现（例如未来的 HTTP 适配器）负责把方法与请求结构映射到
//! `/api/v1/*` 路径；Local-only 模式下桌面根本不应构造该 trait 的对象。

use serde::{Deserialize, Serialize};

use crate::error::CloudApiError;
use crate::id::{DocUuid, FolderId, IdempotencyKey, SpaceId};
use crate::model::{
    Credential, DocBody, Document, Folder, InstanceConfig, KnowledgeBase, LocalAccount, Revision,
    ShareLink, Visibility,
};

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
    /// 换取 token 时使用的随机设备码。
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
    /// # Errors
    /// 用户名或密码错误返回 `Unauthorized`。
    fn login(&self, req: &LoginRequest) -> Result<Credential, CloudApiError>;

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
    /// # Errors
    /// 短码未确认、过期或错误时返回 `Unauthorized` 或 `BadRequest`。
    fn exchange_device_token(&self, req: &DeviceTokenRequest) -> Result<Credential, CloudApiError>;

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

    /// 列举历史快照（`GET /api/v1/docs/{uuid}/revisions`）；不用于分享。
    ///
    /// # Errors
    /// 无权限返回 `Forbidden`。
    fn list_revisions(&self, doc_uuid: &DocUuid) -> Result<Vec<Revision>, CloudApiError>;

    /// 回滚到指定快照（`POST /api/v1/docs/{uuid}/revisions/{id}/restore`）。
    ///
    /// # Errors
    /// 快照不存在或已过期返回 `NotFound` / `Conflict`。
    fn restore_revision(
        &self,
        doc_uuid: &DocUuid,
        revision_id: &str,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError>;

    /// 创建文档级实时只读分享（`POST /api/v1/docs/{uuid}/shares`）。
    ///
    /// # Errors
    /// 角色不足返回 `Forbidden`，目标不是文档时返回 `BadRequest`。
    fn create_share(
        &self,
        doc_uuid: &DocUuid,
        req: &CreateShareRequest,
        key: &IdempotencyKey,
    ) -> Result<ShareLink, CloudApiError>;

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
}

#[cfg(test)]
mod tests {
    use super::CloudClient;

    // 编译期断言：trait 不含泛型方法，可作为dyn对象由传输层实现。
    fn assert_object_safe<T: CloudClient + ?Sized>() {}

    #[test]
    fn client_trait_is_object_safe() {
        assert_object_safe::<dyn CloudClient>();
    }
}
