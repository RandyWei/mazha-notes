//! `CloudClient` 的同步 HTTP 实现：把 39 个传输无关方法映射到 `/api/v1/*`（D136）。
//!
//! 所有请求都经 `lib.rs` 的统一 helper：Bearer token 与幂等键只进请求头，
//! 错误按冻结状态码翻译，服务端 410 与 404 一样映射为 `NotFound`。

use crate::{send_json, send_raw, send_unit};
use mazha_cloud_api::{
    CloudApiError, CloudClient, ContentUpdate, CreatedShare, DeviceCode, DeviceTokenRequest,
    DocBody, DocUuid, Document, ExportFormat, Folder, FolderId, IdempotencyKey, ImportPlanResponse,
    ImportRequest, ImportResult, InstanceConfig, IssuedToken, KnowledgeBase, LocalAccount,
    LoginRequest, RegisterRequest, RevisionSummary, SearchHit, SearchScope, ShareLink, SpaceId,
    TrashEntryView, UpdateDocumentRequest, UpdateFolderRequest, UpdateSpaceRequest, UsageReport,
    encode_state_vector_param,
};
use mazha_cloud_api::{CreateDocumentRequest, CreateFolderRequest, CreateShareRequest};
use serde::de::DeserializeOwned;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use ureq::Agent;

/// 认证类写端点的自动幂等键序号：trait 签名不含 key，服务端却统一要求请求头。
static AUTH_KEY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 同步 HTTP 客户端：持有 agent、服务地址与可选 Bearer token。
///
/// 不维护连接池状态、后台线程或本地缓存；这些职责属于上层 `CloudSession`。
/// Local-only 模式下上层不得构造本类型。
pub struct HttpClient {
    /// ureq 同步请求器；构建后只读，线程安全。
    agent: Agent,
    /// 服务根地址，去掉尾部 `/`，例如 `https://cloud.example.com`。
    base_url: String,
    /// 当前会话 token；只读请求头，不参与 URL 与日志。
    token: Option<String>,
}

impl HttpClient {
    /// 创建未登录客户端；`base_url` 尾部斜杠会被去掉以保证路径拼接唯一。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let raw = base_url.into();
        let base_url = raw.trim().trim_end_matches('/').to_owned();
        Self {
            agent: Agent::new(),
            base_url,
            token: None,
        }
    }

    /// 返回携带指定 token 的客户端，供登录成功后构造会话使用。
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// 更新或清空当前 token；`None` 表示退出登录。
    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    /// 读取当前 token（仅用于上层判断是否已登录，绝不打印）。
    #[must_use]
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// 读取规范化后的服务根地址。
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 拼接完整 URL；`path` 必须以 `/` 开头。
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// JSON 请求快捷入口，附带当前 token 与可选幂等键。
    fn json<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        key: Option<&IdempotencyKey>,
        body: Option<&[u8]>,
    ) -> Result<T, CloudApiError> {
        send_json::<T>(
            &self.agent,
            method,
            &self.url(path),
            self.token.as_deref(),
            key.map(IdempotencyKey::as_str),
            body,
        )
    }

    /// 序列化请求体为 JSON 字节；序列化失败在本地即报错，不发起网络请求。
    fn encode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, CloudApiError> {
        serde_json::to_vec(value)
            .map_err(|_| CloudApiError::BadRequest("请求体序列化失败".to_owned()))
    }

    /// 无响应体的写请求快捷入口。
    fn unit(&self, method: &str, path: &str, key: &IdempotencyKey) -> Result<(), CloudApiError> {
        send_unit(
            &self.agent,
            method,
            &self.url(path),
            self.token.as_deref(),
            Some(key.as_str()),
        )
    }
}

/// 为认证写端点生成一次性幂等键：时间戳保证跨进程不撞，序号保证同纳秒内唯一。
fn auth_key(tag: &str) -> IdempotencyKey {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        });
    let seq = AUTH_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
    IdempotencyKey::new(format!("mz-auth-{tag}-{nanos}-{seq}")).expect("标签与数字均为合法 ASCII")
}

/// 百分号编码查询词；保留未保留字符，中文按 UTF-8 字节逐字节编码。
fn query_escape(raw: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// 列表响应信封：服务端把数组放在具名字段中，避免顶层数组被浏览器缓存污染。
#[derive(serde::Deserialize)]
struct ListEnvelope<T> {
    /// 空间列表。
    spaces: Option<Vec<T>>,
    /// 文件夹列表。
    folders: Option<Vec<T>>,
    /// 文档列表。
    documents: Option<Vec<T>>,
    /// 历史摘要列表。
    revisions: Option<Vec<T>>,
    /// 搜索结果列表。
    results: Option<Vec<T>>,
    /// 回收站条目列表。
    entries: Option<Vec<T>>,
    /// 分享链接列表。
    shares: Option<Vec<T>>,
}

/// 从列表信封中取出对应字段；缺失字段按空列表处理。
fn take_list<T, U>(envelope: ListEnvelope<T>, pick: fn(ListEnvelope<T>) -> Option<Vec<U>>) -> Vec<U>
where
    T: DeserializeOwned,
    U: DeserializeOwned,
{
    pick(envelope).unwrap_or_default()
}

impl CloudClient for HttpClient {
    fn instance(&self) -> Result<InstanceConfig, CloudApiError> {
        self.json("GET", "/api/v1/instance", None, None)
    }

    fn register(&self, req: &RegisterRequest) -> Result<LocalAccount, CloudApiError> {
        let body = Self::encode(req)?;
        let key = auth_key("register");
        self.json("POST", "/api/v1/auth/register", Some(&key), Some(&body))
    }

    fn login(&self, req: &LoginRequest) -> Result<IssuedToken, CloudApiError> {
        let body = Self::encode(req)?;
        let key = auth_key("login");
        self.json("POST", "/api/v1/auth/login", Some(&key), Some(&body))
    }

    fn logout(&self, key: &IdempotencyKey) -> Result<(), CloudApiError> {
        self.unit("POST", "/api/v1/auth/logout", key)
    }

    fn request_device_code(&self) -> Result<DeviceCode, CloudApiError> {
        let key = auth_key("device-code");
        self.json("POST", "/api/v1/auth/device/code", Some(&key), None)
    }

    fn exchange_device_token(
        &self,
        req: &DeviceTokenRequest,
    ) -> Result<IssuedToken, CloudApiError> {
        let body = Self::encode(req)?;
        let key = auth_key("device-token");
        self.json("POST", "/api/v1/auth/device/token", Some(&key), Some(&body))
    }

    fn list_spaces(&self) -> Result<Vec<KnowledgeBase>, CloudApiError> {
        let envelope: ListEnvelope<KnowledgeBase> =
            self.json("GET", "/api/v1/spaces", None, None)?;
        Ok(take_list(envelope, |value| value.spaces))
    }

    fn get_space(&self, space_id: &SpaceId) -> Result<KnowledgeBase, CloudApiError> {
        self.json("GET", &format!("/api/v1/spaces/{space_id}"), None, None)
    }

    fn create_space(
        &self,
        req: &mazha_cloud_api::CreateSpaceRequest,
        key: &IdempotencyKey,
    ) -> Result<KnowledgeBase, CloudApiError> {
        let body = Self::encode(req)?;
        self.json("POST", "/api/v1/spaces", Some(key), Some(&body))
    }

    fn update_space(
        &self,
        space_id: &SpaceId,
        req: &UpdateSpaceRequest,
        key: &IdempotencyKey,
    ) -> Result<KnowledgeBase, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "PATCH",
            &format!("/api/v1/spaces/{space_id}"),
            Some(key),
            Some(&body),
        )
    }

    fn delete_space(&self, space_id: &SpaceId, key: &IdempotencyKey) -> Result<(), CloudApiError> {
        self.unit("DELETE", &format!("/api/v1/spaces/{space_id}"), key)
    }

    fn list_folders(&self, space_id: &SpaceId) -> Result<Vec<Folder>, CloudApiError> {
        let envelope: ListEnvelope<Folder> = self.json(
            "GET",
            &format!("/api/v1/spaces/{space_id}/folders"),
            None,
            None,
        )?;
        Ok(take_list(envelope, |value| value.folders))
    }

    fn create_folder(
        &self,
        space_id: &SpaceId,
        req: &CreateFolderRequest,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "POST",
            &format!("/api/v1/spaces/{space_id}/folders"),
            Some(key),
            Some(&body),
        )
    }

    fn get_folder(&self, folder_id: &FolderId) -> Result<Folder, CloudApiError> {
        self.json("GET", &format!("/api/v1/folders/{folder_id}"), None, None)
    }

    fn update_folder(
        &self,
        folder_id: &FolderId,
        req: &UpdateFolderRequest,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "PATCH",
            &format!("/api/v1/folders/{folder_id}"),
            Some(key),
            Some(&body),
        )
    }

    fn move_folder(
        &self,
        folder_id: &FolderId,
        new_parent_id: Option<&FolderId>,
        key: &IdempotencyKey,
    ) -> Result<Folder, CloudApiError> {
        // 服务端要求 parent_id 字段必须出现（null 表示移到根），不能省略键。
        let body = serde_json::json!({ "parent_id": new_parent_id.map(ToString::to_string) });
        self.json(
            "PATCH",
            &format!("/api/v1/folders/{folder_id}/move"),
            Some(key),
            Some(&body.to_string().into_bytes()),
        )
    }

    fn delete_folder(
        &self,
        folder_id: &FolderId,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError> {
        self.unit("DELETE", &format!("/api/v1/folders/{folder_id}"), key)
    }

    fn list_documents(
        &self,
        space_id: &SpaceId,
        folder_id: Option<&FolderId>,
    ) -> Result<Vec<Document>, CloudApiError> {
        // 文件夹过滤是可选收窄；None 时不带查询参数，保持服务端默认行为。
        let suffix = folder_id
            .map(|folder| format!("?folder_id={folder}"))
            .unwrap_or_default();
        let envelope: ListEnvelope<Document> = self.json(
            "GET",
            &format!("/api/v1/spaces/{space_id}/docs{suffix}"),
            None,
            None,
        )?;
        Ok(take_list(envelope, |value| value.documents))
    }

    fn get_document(&self, doc_uuid: &DocUuid) -> Result<Document, CloudApiError> {
        self.json("GET", &format!("/api/v1/docs/{doc_uuid}"), None, None)
    }

    fn create_document(
        &self,
        space_id: &SpaceId,
        req: &CreateDocumentRequest,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            Some(key),
            Some(&body),
        )
    }

    fn update_document(
        &self,
        doc_uuid: &DocUuid,
        req: &UpdateDocumentRequest,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError> {
        // 服务端按 space_id + uuid 定位；先读元数据拿 space_id，额外一次 GET 换来
        // trait 的简洁签名，且不会修改任何状态。
        let document = self.get_document(doc_uuid)?;
        let body = Self::encode(req)?;
        self.json(
            "PATCH",
            &format!("/api/v1/spaces/{}/docs/{doc_uuid}", document.space_id),
            Some(key),
            Some(&body),
        )
    }

    fn move_document(
        &self,
        doc_uuid: &DocUuid,
        folder_id: Option<&FolderId>,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError> {
        // 移动即 PATCH folder_id；显式 null 表示移到知识库根，与 D120 一致。
        let document = self.get_document(doc_uuid)?;
        let body = serde_json::json!({ "folder_id": folder_id.map(ToString::to_string) });
        self.json(
            "PATCH",
            &format!("/api/v1/spaces/{}/docs/{doc_uuid}", document.space_id),
            Some(key),
            Some(&body.to_string().into_bytes()),
        )
    }

    fn delete_document(
        &self,
        doc_uuid: &DocUuid,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError> {
        self.unit("DELETE", &format!("/api/v1/docs/{doc_uuid}"), key)
    }

    fn get_content(
        &self,
        doc_uuid: &DocUuid,
        since: Option<&[u8]>,
    ) -> Result<DocBody, CloudApiError> {
        // since 必须是 base64url 无填充的查询参数，不能直接用原始字节。
        let suffix = since
            .filter(|value| !value.is_empty())
            .map(|value| format!("?since={}", encode_state_vector_param(value)))
            .unwrap_or_default();
        self.json(
            "GET",
            &format!("/api/v1/docs/{doc_uuid}/content{suffix}"),
            None,
            None,
        )
    }

    fn post_content(
        &self,
        doc_uuid: &DocUuid,
        req: &ContentUpdate,
        key: &IdempotencyKey,
    ) -> Result<DocBody, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "POST",
            &format!("/api/v1/docs/{doc_uuid}/content"),
            Some(key),
            Some(&body),
        )
    }

    fn list_revisions(&self, doc_uuid: &DocUuid) -> Result<Vec<RevisionSummary>, CloudApiError> {
        let envelope: ListEnvelope<RevisionSummary> = self.json(
            "GET",
            &format!("/api/v1/docs/{doc_uuid}/revisions"),
            None,
            None,
        )?;
        Ok(take_list(envelope, |value| value.revisions))
    }

    fn restore_revision(
        &self,
        doc_uuid: &DocUuid,
        revision_id: &str,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError> {
        self.json(
            "POST",
            &format!("/api/v1/docs/{doc_uuid}/revisions/{revision_id}/restore"),
            Some(key),
            None,
        )
    }

    fn search(
        &self,
        q: &str,
        space: Option<&SpaceId>,
        scope: SearchScope,
    ) -> Result<Vec<SearchHit>, CloudApiError> {
        let mut query = format!("q={}", query_escape(q));
        if let Some(space) = space {
            let _ = write!(query, "&space={space}");
        }
        let _ = write!(query, "&scope={}", scope.as_str());
        let envelope: ListEnvelope<SearchHit> =
            self.json("GET", &format!("/api/v1/search?{query}"), None, None)?;
        Ok(take_list(envelope, |value| value.results))
    }

    fn list_trash(
        &self,
        space: Option<&SpaceId>,
        limit: usize,
    ) -> Result<Vec<TrashEntryView>, CloudApiError> {
        let mut query = format!("limit={limit}");
        if let Some(space) = space {
            query.insert_str(0, &format!("space={space}&"));
        }
        let envelope: ListEnvelope<TrashEntryView> =
            self.json("GET", &format!("/api/v1/trash?{query}"), None, None)?;
        Ok(take_list(envelope, |value| value.entries))
    }

    fn restore_trash(
        &self,
        trash_id: &str,
        key: &IdempotencyKey,
    ) -> Result<Document, CloudApiError> {
        self.json(
            "POST",
            &format!("/api/v1/trash/{trash_id}/restore"),
            Some(key),
            None,
        )
    }

    fn purge_trash(&self, trash_id: &str, key: &IdempotencyKey) -> Result<(), CloudApiError> {
        self.unit("DELETE", &format!("/api/v1/trash/{trash_id}"), key)
    }

    fn usage(&self) -> Result<UsageReport, CloudApiError> {
        self.json("GET", "/api/v1/usage", None, None)
    }

    fn create_share(
        &self,
        doc_uuid: &DocUuid,
        req: &CreateShareRequest,
        key: &IdempotencyKey,
    ) -> Result<CreatedShare, CloudApiError> {
        let body = Self::encode(req)?;
        self.json(
            "POST",
            &format!("/api/v1/docs/{doc_uuid}/shares"),
            Some(key),
            Some(&body),
        )
    }

    fn list_shares(&self, doc_uuid: &DocUuid) -> Result<Vec<ShareLink>, CloudApiError> {
        let envelope: ListEnvelope<ShareLink> = self.json(
            "GET",
            &format!("/api/v1/docs/{doc_uuid}/shares"),
            None,
            None,
        )?;
        Ok(take_list(envelope, |value| value.shares))
    }

    fn revoke_share(
        &self,
        doc_uuid: &DocUuid,
        token_hash: &str,
        key: &IdempotencyKey,
    ) -> Result<(), CloudApiError> {
        self.unit(
            "DELETE",
            &format!("/api/v1/docs/{doc_uuid}/shares?token_hash={token_hash}"),
            key,
        )
    }

    fn plan_import(&self, req: &ImportRequest) -> Result<ImportPlanResponse, CloudApiError> {
        let body = Self::encode(req)?;
        // dry-run 同样是 POST 写意图：trait 无 key 参数，由传输层生成一次性键。
        let key = auth_key("plan-import");
        self.json("POST", "/api/v1/import", Some(&key), Some(&body))
    }

    fn import_documents(
        &self,
        req: &ImportRequest,
        key: &IdempotencyKey,
    ) -> Result<ImportResult, CloudApiError> {
        let body = Self::encode(req)?;
        self.json("POST", "/api/v1/import", Some(key), Some(&body))
    }

    fn export_document(
        &self,
        doc_uuid: &DocUuid,
        format: ExportFormat,
    ) -> Result<Vec<u8>, CloudApiError> {
        send_raw(
            &self.agent,
            &self.url(&format!(
                "/api/v1/docs/{doc_uuid}/export?format={}",
                format.as_str()
            )),
            self.token.as_deref(),
        )
    }

    fn export_space(&self, space_id: &SpaceId) -> Result<Vec<u8>, CloudApiError> {
        send_raw(
            &self.agent,
            &self.url(&format!("/api/v1/spaces/{space_id}/export")),
            self.token.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::query_escape;
    use crate::HttpClient;

    #[test]
    fn 地址规范化与令牌只保存在客户端() {
        let client = HttpClient::new(" https://cloud.example.com/ ").with_token("secret-token");
        assert_eq!(client.base_url(), "https://cloud.example.com");
        assert_eq!(client.token(), Some("secret-token"));
        let mut client = client;
        client.set_token(None);
        assert_eq!(client.token(), None);
    }

    #[test]
    fn 查询词百分号编码覆盖中文与保留字符() {
        assert_eq!(query_escape("中文 a+b"), "%E4%B8%AD%E6%96%87%20a%2Bb");
        assert_eq!(query_escape("a-b_c.d~e"), "a-b_c.d~e");
    }
}
