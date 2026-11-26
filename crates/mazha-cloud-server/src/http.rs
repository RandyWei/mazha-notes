//! tiny_http 同步 HTTP 路由（不依赖 socket 的纯分发函数 + 启动器）。
//!
//! `handle_request` 只接收普通结构体、通过 `CloudStore` 读写状态，便于单测直接构造
//! 请求；`serve` 负责 tiny_http 适配、请求体上限与响应写回。所有权限在服务端强制，
//! 客户端 UI 禁用不是安全边界（D123）。

use mazha_cloud_api::{
    Asset as ApiAsset, CONTENT_PROTOCOL, ContentUpdate, CreateShareRequest, CreatedShare, DocBody,
    DocUuid, ExportFormat, FolderId, IdempotencyKey, ImportConflict, ImportPlanResponse,
    ImportRequest, ImportResult, MANIFEST_VERSION, ManifestAsset, ManifestDocument, PlannedAsset,
    PlannedDocument, Revision, RevisionSummary, SearchHit, SearchScope, ShareLink, SharePermission,
    ShareToken, SpaceId, SpaceManifest, TrashEntryView, UsageReport, UserId, content_etag,
    decode_import_bytes, decode_state_vector_param, hash_share_token, validate_content_frames,
    validate_search_query, validate_share_request, validate_state_vector,
};
use mazha_cloud_history::{
    RevisionMeta, TrashMeta, check_quota, decode_snapshot, encode_snapshot, make_snippet,
    plan_revision_retention, plan_trash_purge, search_text_matches,
};
use mazha_cloud_import::{
    ImportAction, ImportError, ImportFile, ImportPlanData, MANIFEST_FILE_NAME, PlannedAction,
    build_space_zip, decode_zip, guess_mime, normalize_path, plan_import, sha256_hex,
};
use mazha_crdt::CrdtDoc;
use mazha_export::{to_docx, to_epub, to_html_document, to_pdf};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Response, Server};

use crate::assets::{AssetStore, FsAssets, MemoryAssets};
use crate::auth::{
    hash_password, hash_token, issue_credential, new_device_code, new_share_token, normalize_code,
    verify_password,
};
use crate::config::Config;
use crate::error::{CloudError, Result};
use crate::model::{
    AccountStatus, AuditEntry, CredentialKind, Document, Folder, InstanceInfo, KnowledgeBase,
    SpaceRole, TrashEntry, Visibility, new_id, now_secs,
};
use crate::share_page::{
    SHARE_CSP, password_cookie_matches, password_cookie_value, render_gone_page,
    render_password_form, render_share_page,
};
use crate::store::CloudStore;

// 内容协议标识由 mazha-cloud-api 单点冻结，服务端不再保留第二份字面量。
const CAPABILITIES: &[&str] = &[
    "spaces",
    "folders",
    "documents",
    "search",
    "device-code",
    "pat",
    "audit",
    "content",
    "import",
    "export",
    "assets",
];
const DEVICE_CODE_TTL_SECONDS: i64 = 600;
const SESSION_TTL_SECONDS: i64 = 30 * 24 * 3600;
/// 搜索结果的硬上限，防止一次请求把整个私有库枚举出去。
const SEARCH_RESULT_LIMIT: usize = 200;
/// snippet 的 Unicode 标量上限，冻结契约见 D135。
const SEARCH_SNIPPET_CHARS: usize = 96;
/// 浏览器保存密码 cookie 的最大秒数（30 天）。服务端每次请求都会重算 MAC，
/// 撤销、过期或改密即时失效，这个值只是让浏览器不必无限期保留 cookie。
const SHARE_COOKIE_MAX_AGE: i64 = 30 * 24 * 3600;

/// 与传输层解耦的 HTTP 请求；路径、查询串、头、正文都是普通数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// 大写作法由调用方保留，匹配时不区分大小写。
    pub method: String,
    /// 原始 request target（路径 + 查询串）。
    pub target: String,
    /// (名称, 值) 头列表。
    pub headers: Vec<(String, String)>,
    /// 原始请求体。
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// 构造请求，便于单测与 tiny_http 适配共用。
    pub fn new(
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            method: method.to_owned(),
            target: target.to_owned(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.into(),
        }
    }

    /// 去掉查询串的路径部分。
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("/")
    }

    /// 路径按 `/` 分段，忽略空段。
    pub fn segments(&self) -> Vec<&str> {
        self.path()
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    }

    /// 解析后的查询参数（支持 `%XX` 与 `+`，中文查询可用）。
    pub fn query(&self) -> Vec<(String, String)> {
        let Some((_, raw)) = self.target.split_once('?') else {
            return Vec::new();
        };
        raw.split('&')
            .filter(|part| !part.is_empty())
            .map(|part| {
                let (key, value) = part.split_once('=').unwrap_or((part, ""));
                (percent_decode(key), percent_decode(value))
            })
            .collect()
    }

    /// 取单个查询参数。
    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// 大小写不敏感地读取请求头。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// 与传输层解耦的 HTTP 响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 响应正文（JSON 或纯文本）；二进制下载时为空串，内容见 `bytes`。
    pub body: String,
    /// 真正写回 socket 的字节；文本响应与 `body` 一一对应。
    pub bytes: Vec<u8>,
    /// Content-Type 值。
    pub content_type: String,
    /// 额外响应头。
    pub headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// 构造 JSON 响应。
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        let body = value.to_string();
        Self {
            status,
            bytes: body.as_bytes().to_vec(),
            body,
            content_type: "application/json; charset=utf-8".to_owned(),
            headers: Vec::new(),
        }
    }

    /// 从缓存的 JSON 字符串还原响应（幂等回放保留原始状态码）。
    pub fn cached_json(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            bytes: body.as_bytes().to_vec(),
            content_type: "application/json; charset=utf-8".to_owned(),
            headers: Vec::new(),
        }
    }

    /// 构造纯文本响应。
    pub fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            bytes: body.as_bytes().to_vec(),
            content_type: "text/plain; charset=utf-8".to_owned(),
            headers: Vec::new(),
        }
    }

    /// 构造二进制下载响应（导出文件与附件），正文不经过 UTF-8 字符串中转。
    pub fn bytes(status: u16, content_type: &str, bytes: Vec<u8>) -> Self {
        Self {
            status,
            body: String::new(),
            bytes,
            content_type: content_type.to_owned(),
            headers: Vec::new(),
        }
    }

    /// 构造 UTF-8 下载响应（Markdown/HTML），让 `body` 与 `bytes` 保持同一文本。
    pub fn utf8_bytes(status: u16, content_type: &str, body: impl Into<String>) -> Self {
        let body = body.into();
        Self {
            status,
            bytes: body.as_bytes().to_vec(),
            body,
            content_type: content_type.to_owned(),
            headers: Vec::new(),
        }
    }

    /// 把错误转换成契约固定的 JSON 错误体。
    pub fn error(error: &CloudError) -> Self {
        Self::json(
            error.status(),
            &serde_json::json!({
                "error": { "code": error.code(), "message": error.to_string() }
            }),
        )
    }

    /// 解析响应体为 JSON，供单测断言。
    pub fn body_json(&self) -> Result<serde_json::Value> {
        serde_json::from_str(&self.body).map_err(CloudError::from)
    }
}

/// 路由分发所需上下文：配置、元数据存储与附件字节存储；生命周期由调用方持有。
pub struct RequestContext<'a> {
    /// 服务端配置。
    pub config: &'a Config,
    /// 同步存储实现。
    pub store: &'a dyn CloudStore,
    /// 附件字节存储，与元数据按哈希关联。
    pub assets: &'a dyn AssetStore,
}

/// 已认证请求的用户与凭证，注销时需要凭证 ID。
struct Authenticated {
    /// 当前用户。
    user: crate::model::LocalAccount,
    /// 当前使用的凭证。
    credential: crate::model::Credential,
}

/// 解析百分号编码；非法字节用替换符处理，避免坏查询串导致panic。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &input[index + 1..index + 3];
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    output.push(byte);
                    index += 3;
                } else {
                    output.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 解析 JSON 请求体；空体视为空对象（如 logout）。
fn json_body(request: &HttpRequest) -> Result<serde_json::Value> {
    if request.body.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_slice(&request.body).map_err(CloudError::from)
}

/// 读取必填非空字符串字段，错误信息直指字段名，便于 4xx 诊断。
fn required_string(body: &serde_json::Value, field: &str) -> Result<String> {
    body.get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| CloudError::BadRequest(format!("字段 {field} 缺失或为空")))
}

/// 读取可选字符串字段；显式 null 与缺失都返回 None。
fn optional_string(body: &serde_json::Value, field: &str) -> Option<String> {
    match body.get(field) {
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
            Some(value.trim().to_owned())
        }
        _ => None,
    }
}

/// 读取排序值，缺省为 0；非整数按参数错误拒绝。
fn sort_order(body: &serde_json::Value) -> Result<i32> {
    match body.get("sort_order") {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(value) => value
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .ok_or_else(|| CloudError::BadRequest("字段 sort_order 必须是整数".to_owned())),
    }
}

/// 从 Bearer 头解析凭证；只认本实例的 session/device/pat，旧工作区 token 无效。
fn authenticate(request: &HttpRequest, context: &RequestContext<'_>) -> Result<Authenticated> {
    let header = request
        .header("authorization")
        .ok_or(CloudError::Unauthorized)?;
    let token = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .filter(|token| !token.trim().is_empty())
        .ok_or(CloudError::Unauthorized)?;
    let credential = context
        .store
        .credential_by_hash(&hash_token(token.trim()))?
        .ok_or(CloudError::Unauthorized)?;
    let now = now_secs();
    if credential.revoked_at.is_some()
        || credential.expires_at.is_some_and(|expires| expires <= now)
    {
        return Err(CloudError::Unauthorized);
    }
    let user = context
        .store
        .user_by_id(&credential.user_id)?
        .ok_or(CloudError::Unauthorized)?;
    if user.status != AccountStatus::Active {
        return Err(CloudError::Unauthorized);
    }
    // PAT 的 scopes 必须真正约束请求：只读 PAT 不能写，反之亦然。
    // UI 侧的按钮禁用不是安全边界，服务端按凭证范围二次拒绝（D123）。
    if credential.kind == CredentialKind::Pat {
        let needed: &[&str] = if is_write(&request.method) {
            &["spaces:write", "docs:write"]
        } else {
            &["spaces:read", "docs:read", "search:read"]
        };
        if !credential
            .scopes
            .iter()
            .any(|scope| needed.contains(&scope.as_str()))
        {
            return Err(CloudError::Forbidden);
        }
    }
    Ok(Authenticated { user, credential })
}

/// 校验知识库角色；先查角色再查资源，保证 403 对存在与不存在一视同仁。
fn require_role(
    context: &RequestContext<'_>,
    user_id: &str,
    space_id: &str,
    required: SpaceRole,
) -> Result<SpaceRole> {
    let role = context
        .store
        .role_for(space_id, user_id)?
        .ok_or(CloudError::Forbidden)?;
    if crate::model::role_satisfies(role, required) {
        Ok(role)
    } else {
        // 统一返回固定文案，不告诉调用者是「无权限」还是「资源不存在」。
        Err(CloudError::Forbidden)
    }
}

/// 校验文件夹确实属于给定空间；路径里的空间 ID 不能只是装饰。
fn folder_in_space(
    context: &RequestContext<'_>,
    space_id: &str,
    folder_id: &str,
) -> Result<Folder> {
    let folder = context
        .store
        .folder_by_id(folder_id)?
        .ok_or(CloudError::NotFound)?;
    if folder.space_id == space_id {
        Ok(folder)
    } else {
        // 跨空间路径一律按不存在处理，避免通过路径差异探测其它库。
        Err(CloudError::NotFound)
    }
}

/// 写审计：只记录动作与对象 ID，绝不写入 token/密码/请求体。
fn write_audit(
    context: &RequestContext<'_>,
    actor: Option<&str>,
    action: &str,
    target: &str,
    request: &HttpRequest,
) {
    let entry = AuditEntry {
        audit_id: new_id(),
        occurred_at: now_secs(),
        actor_user_id: actor.map(str::to_owned),
        action: action.to_owned(),
        target_id: target.to_owned(),
        ip: request
            .header("x-forwarded-for")
            .or_else(|| request.header("x-real-ip"))
            .unwrap_or("")
            .to_owned(),
        user_agent: request.header("user-agent").unwrap_or("").to_owned(),
    };
    // 审计失败不能覆盖主写操作的结果；生产部署由运维监控审计表写入量。
    let _ = context.store.append_audit(&entry);
}

/// 把知识库序列化为带调用者角色的视图。
fn space_view(space: &KnowledgeBase, role: SpaceRole) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(space)?;
    value["role"] = serde_json::json!(role);
    Ok(value)
}

/// 把账号序列化为安全视图（不含密码哈希）。
fn account_view(user: &crate::model::LocalAccount) -> serde_json::Value {
    serde_json::json!({
        "user_id": user.user_id,
        "username": user.username,
        "is_admin": user.is_admin,
        "status": user.status,
        "created_at": user.created_at,
    })
}

/// 判断当前请求是否需要幂等键。
fn is_write(method: &str) -> bool {
    matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
}

/// 公开分享页的密码提交（`POST /s/{token}`）豁免幂等键。
///
/// 访客没有云账号也拿不到 Authorization，浏览器原生表单提交不会携带
/// `Idempotency-Key`；该路由只读文档正文并返回一个无状态签名 cookie，重复提交天然
/// 幂等。若强行套用统一幂等缓存，还会把 HTML 页面按 JSON 响应回放（Content-Type 与
/// Set-Cookie 都丢失），因此这里按路径豁免，其余写操作口径不变。
fn is_public_share_submit(request: &HttpRequest) -> bool {
    request.method.eq_ignore_ascii_case("POST") && matches!(request.segments().as_slice(), ["s", _])
}

/// 幂等身份：优先认证用户，注册/登录用 body.username，其余为匿名。
fn idempotency_identity(request: &HttpRequest, context: &RequestContext<'_>) -> String {
    if let Ok(auth) = authenticate(request, context) {
        return auth.user.user_id;
    }
    if let Ok(body) = json_body(request)
        && let Some(username) = body.get("username").and_then(serde_json::Value::as_str)
    {
        return format!("user:{username}");
    }
    "anonymous".to_owned()
}

/// 限流身份：已认证请求按用户，否则按反代 IP / socket IP。
///
/// 不能直接用幂等身份：注册/登录用 `body.username` 作幂等身份，若拿它限流，
/// 攻击者可以随便换用户名绕过；未认证时只信由反代或 tiny_http 适配层写入的可信头。
fn rate_limit_identity(request: &HttpRequest, context: &RequestContext<'_>) -> String {
    if let Ok(auth) = authenticate(request, context) {
        return auth.user.user_id;
    }
    request
        .header("x-forwarded-for")
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            request
                .header("x-real-ip")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("anonymous")
        .to_owned()
}

/// 当前时间的毫秒整数；令牌桶按毫秒计算补充量，转换失败时取 0（只影响一次补充量）。
fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

/// 统一入口：限流 → 校验幂等键 → 回放或分发 → 保存成功响应。
pub fn handle_request(request: &HttpRequest, context: &RequestContext<'_>) -> HttpResponse {
    // 分享密码提交是匿名浏览器表单：访客没有账号，且 cookie 校验本身无副作用，
    // 若对它限流，同一 Wi-Fi 出口下的多位访客会因共享 IP 互相 429。沿用幂等豁免。
    let write = is_write(&request.method) && !is_public_share_submit(request);
    if write && context.config.rate_limit_per_min > 0 {
        let identity = rate_limit_identity(request, context);
        if !context.config.rate_limiter.check(
            &identity,
            now_ms(),
            context.config.rate_limit_burst,
            context.config.rate_limit_per_min,
        ) {
            let mut response = HttpResponse::error(&CloudError::TooManyRequests(
                "写请求过于频繁，请稍后重试".to_owned(),
            ));
            response
                .headers
                .push(("Retry-After".to_owned(), "60".to_owned()));
            return response;
        }
    }
    let key: Option<IdempotencyKey> = if write {
        let Some(raw) = request.header("idempotency-key") else {
            return HttpResponse::error(&CloudError::BadRequest(
                "缺少或非法的 Idempotency-Key 请求头".to_owned(),
            ));
        };
        // 与客户端共用冻结校验：空值/控制字符/超长键一律 400，避免服务端另立口径。
        match IdempotencyKey::new(raw.trim()) {
            Ok(key) => Some(key),
            Err(error) => {
                return HttpResponse::error(&CloudError::BadRequest(format!(
                    "Idempotency-Key 非法：{error}"
                )));
            }
        }
    } else {
        None
    };

    if let Some(key) = &key {
        let identity = idempotency_identity(request, context);
        let key_hash = hash_token(key.as_str());
        match context.store.idempotency_get(&identity, &key_hash) {
            Ok(Some(record)) => {
                return HttpResponse::cached_json(record.status, &record.response_json);
            }
            Err(error) => return HttpResponse::error(&error),
            Ok(None) => {}
        }
    }

    let response = dispatch(request, context);
    if write
        && (200..300).contains(&response.status)
        && let Some(key) = &key
    {
        let identity = idempotency_identity(request, context);
        let _ = context.store.idempotency_put(
            &identity,
            &hash_token(key.as_str()),
            response.status,
            &response.body,
        );
    }
    response
}

/// 真正的路由表；纯数据分发，不接触 socket。
fn dispatch(request: &HttpRequest, context: &RequestContext<'_>) -> HttpResponse {
    let method = request.method.to_ascii_uppercase();
    let segments = request.segments();
    let result = match (method.as_str(), segments.as_slice()) {
        ("GET", ["healthz"]) => Ok(HttpResponse::json(
            200,
            &serde_json::json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")}),
        )),
        ("GET", ["api", "v1", "instance"]) => Ok(instance_response(context)),
        ("POST", ["api", "v1", "auth", "register"]) => register(request, context),
        ("POST", ["api", "v1", "auth", "login"]) => login(request, context),
        ("POST", ["api", "v1", "auth", "logout"]) => logout(request, context),
        ("POST", ["api", "v1", "auth", "device", "code"]) => device_code(request, context),
        ("POST", ["api", "v1", "auth", "device", "confirm"]) => device_confirm(request, context),
        ("POST", ["api", "v1", "auth", "device", "token"]) => device_token(request, context),
        ("POST", ["api", "v1", "pats"]) => create_pat(request, context),
        ("GET", ["api", "v1", "spaces"]) => list_spaces(request, context),
        ("POST", ["api", "v1", "spaces"]) => create_space(request, context),
        ("GET", ["api", "v1", "spaces", id]) => get_space(request, context, id),
        ("PATCH", ["api", "v1", "spaces", id]) => patch_space(request, context, id),
        ("DELETE", ["api", "v1", "spaces", id]) => delete_space(request, context, id),
        ("POST", ["api", "v1", "spaces", id, "members"]) => set_member(request, context, id),
        ("GET", ["api", "v1", "spaces", id, "folders"]) => list_folders(request, context, id),
        ("POST", ["api", "v1", "spaces", id, "folders"]) => create_folder(request, context, id),
        ("GET", ["api", "v1", "spaces", id, "folders", folder_id]) => {
            folder_in_space(context, id, folder_id)
                .and_then(|_| get_folder(request, context, folder_id))
        }
        ("PATCH", ["api", "v1", "spaces", id, "folders", folder_id]) => {
            folder_in_space(context, id, folder_id)
                .and_then(|_| patch_folder(request, context, folder_id))
        }
        ("DELETE", ["api", "v1", "spaces", id, "folders", folder_id]) => {
            folder_in_space(context, id, folder_id)
                .and_then(|_| delete_folder(request, context, folder_id))
        }
        ("PATCH", ["api", "v1", "spaces", id, "folders", folder_id, "move"]) => {
            folder_in_space(context, id, folder_id)
                .and_then(|_| move_folder(request, context, folder_id))
        }
        ("GET", ["api", "v1", "folders", id]) => get_folder(request, context, id),
        ("PATCH", ["api", "v1", "folders", id]) => patch_folder(request, context, id),
        ("DELETE", ["api", "v1", "folders", id]) => delete_folder(request, context, id),
        ("PATCH", ["api", "v1", "folders", id, "move"]) => move_folder(request, context, id),
        ("GET", ["api", "v1", "spaces", id, "docs"]) => list_docs(request, context, id),
        ("POST", ["api", "v1", "spaces", id, "docs"]) => create_doc(request, context, id),
        ("PATCH", ["api", "v1", "spaces", id, "docs", uuid]) => {
            patch_doc(request, context, id, uuid)
        }
        ("GET", ["api", "v1", "docs", uuid]) => get_doc(request, context, uuid),
        ("GET", ["api", "v1", "docs", uuid, "content"]) => get_content(request, context, uuid),
        ("POST", ["api", "v1", "docs", uuid, "content"]) => post_content(request, context, uuid),
        ("GET", ["api", "v1", "docs", uuid, "revisions"]) => list_revisions(request, context, uuid),
        ("POST", ["api", "v1", "docs", uuid, "revisions", id, "restore"]) => {
            restore_revision(request, context, uuid, id)
        }
        ("DELETE", ["api", "v1", "docs", uuid]) => delete_doc(request, context, uuid),
        ("GET", ["api", "v1", "trash"]) => list_trash(request, context),
        ("POST", ["api", "v1", "trash", id, "restore"]) => restore_trash(request, context, id),
        ("DELETE", ["api", "v1", "trash", id]) => purge_trash(request, context, id),
        ("GET", ["api", "v1", "usage"]) => usage(request, context),
        ("POST", ["api", "v1", "import"]) => import_space(request, context),
        ("GET", ["api", "v1", "docs", uuid, "export"]) => export_document(request, context, uuid),
        ("GET", ["api", "v1", "spaces", id, "export"]) => export_space(request, context, id),
        ("POST", ["api", "v1", "docs", uuid, "shares"]) => create_share(request, context, uuid),
        ("GET", ["api", "v1", "docs", uuid, "shares"]) => list_shares(request, context, uuid),
        ("DELETE", ["api", "v1", "docs", uuid, "shares"]) => revoke_share(request, context, uuid),
        ("GET", ["s", token]) => serve_share(request, context, token),
        ("POST", ["s", token]) => serve_share(request, context, token),
        ("GET", ["assets", hash]) => get_asset(request, context, hash),
        ("GET", ["api", "v1", "search"]) => search(request, context),
        ("GET", ["metrics"]) => Ok(HttpResponse::text(200, "mazha_cloud_up 1\n")),
        _ => Err(CloudError::NotFound),
    };
    result.unwrap_or_else(|error| HttpResponse::error(&error))
}

/// 实例发现：hosted 只做展示，所有部署形态功能一致（D128）。
fn instance_response(context: &RequestContext<'_>) -> HttpResponse {
    let info = InstanceInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        content_protocol: CONTENT_PROTOCOL.to_owned(),
        capabilities: CAPABILITIES.iter().map(|item| (*item).to_owned()).collect(),
        registration_enabled: context.config.registration_enabled,
        max_upload_bytes: context.config.max_upload_bytes,
        hosted: context.config.hosted,
    };
    match serde_json::to_value(info) {
        Ok(value) => HttpResponse::json(200, &value),
        Err(error) => HttpResponse::error(&CloudError::from(error)),
    }
}

/// 本地账号注册：首个账号自动管理员；后续账号受注册开关控制。
fn register(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let body = json_body(request)?;
    let username = required_string(&body, "username")?;
    let password = required_string(&body, "password")?;
    if username.chars().count() > 64
        || !username
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(CloudError::BadRequest(
            "字段 username 只能包含字母、数字、_、-、.，且不超过 64 字符".to_owned(),
        ));
    }
    if password.chars().count() < 8 {
        return Err(CloudError::BadRequest(
            "字段 password 至少需要 8 个字符".to_owned(),
        ));
    }
    let user_count = context.store.count_users()?;
    if user_count > 0 && !context.config.registration_enabled {
        return Err(CloudError::Forbidden);
    }
    let user = crate::model::LocalAccount {
        user_id: new_id(),
        username,
        password_hash: hash_password(&password)?,
        is_admin: user_count == 0,
        status: AccountStatus::Active,
        created_at: now_secs(),
    };
    context.store.insert_user(&user)?;
    write_audit(
        context,
        Some(&user.user_id),
        "account.register",
        &user.user_id,
        request,
    );
    Ok(HttpResponse::json(201, &account_view(&user)))
}

/// 本地账号登录：换取 session token，token 明文只在此响应返回一次。
fn login(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let body = json_body(request)?;
    let username = required_string(&body, "username")?;
    let password = required_string(&body, "password")?;
    let user = context
        .store
        .user_by_username(&username)?
        .ok_or(CloudError::Unauthorized)?;
    if user.status != AccountStatus::Active || !verify_password(&password, &user.password_hash) {
        // 用户名不存在与密码错误使用同一响应，避免账号枚举。
        return Err(CloudError::Unauthorized);
    }
    let issued = issue_credential(
        &user.user_id,
        CredentialKind::Session,
        &["spaces:read", "spaces:write"],
        Some(SESSION_TTL_SECONDS),
    );
    context.store.insert_credential(&issued.credential)?;
    write_audit(
        context,
        Some(&user.user_id),
        "account.login",
        &user.user_id,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({
            "token": issued.token,
            "token_type": "bearer",
            "expires_at": issued.credential.expires_at,
            "user": account_view(&user),
        }),
    ))
}

/// 注销：只撤销当前凭证；不接触其他设备的 token。
fn logout(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    context
        .store
        .revoke_credential(&auth.credential.credential_id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "auth.logout",
        &auth.credential.credential_id,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"revoked": true}),
    ))
}

/// 设备授权码：短码只返回一次，库里只存摘要。
fn device_code(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let body = json_body(request)?;
    let client_name =
        optional_string(&body, "client_name").unwrap_or_else(|| " Mazha Desktop".to_owned());
    if client_name.chars().count() > 64 {
        return Err(CloudError::BadRequest("字段 client_name 过长".to_owned()));
    }
    let code = new_device_code();
    let now = now_secs();
    let record = crate::model::DeviceAuthorization {
        code_hash: hash_token(&normalize_code(&code)),
        verification_uri: format!("/device?code={code}"),
        user_id: None,
        confirmed: false,
        consumed: false,
        expires_at: now + DEVICE_CODE_TTL_SECONDS,
        created_at: now,
    };
    context.store.insert_device_code(&record)?;
    write_audit(context, None, "device.code", &record.code_hash, request);
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({
            "code": code,
            "user_code": code,
            "verification_uri": record.verification_uri,
            "expires_in": DEVICE_CODE_TTL_SECONDS,
            "interval": 5,
        }),
    ))
}

/// 浏览器端（已用本地账号登录）确认设备码。
fn device_confirm(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let body = json_body(request)?;
    let code = required_string(&body, "code")?;
    let code_hash = hash_token(&normalize_code(&code));
    let record = context
        .store
        .device_code_by_hash(&code_hash)?
        .ok_or(CloudError::Unauthorized)?;
    if record.expires_at <= now_secs() {
        return Err(CloudError::Conflict("设备码已过期".to_owned()));
    }
    if record.consumed {
        return Err(CloudError::Conflict("设备码已被使用".to_owned()));
    }
    context
        .store
        .confirm_device_code(&code_hash, &auth.user.user_id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "device.confirm",
        &code_hash,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"confirmed": true}),
    ))
}

/// 设备用短码换取 device token；未确认返回 409，换票后短码一次性失效。
fn device_token(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let body = json_body(request)?;
    let code = required_string(&body, "code")?;
    let code_hash = hash_token(&normalize_code(&code));
    let record = context
        .store
        .device_code_by_hash(&code_hash)?
        .ok_or(CloudError::Unauthorized)?;
    if record.expires_at <= now_secs() || record.consumed {
        return Err(CloudError::Unauthorized);
    }
    let user_id = record
        .user_id
        .ok_or_else(|| CloudError::Conflict("设备码尚未确认".to_owned()))?;
    let issued = issue_credential(
        &user_id,
        CredentialKind::Device,
        &["spaces:read", "spaces:write"],
        None,
    );
    context.store.insert_credential(&issued.credential)?;
    context.store.consume_device_code(&code_hash)?;
    write_audit(
        context,
        Some(&user_id),
        "device.token",
        &issued.credential.credential_id,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({
            "token": issued.token,
            "token_type": "bearer",
            "kind": "device",
            "expires_at": issued.credential.expires_at,
        }),
    ))
}

/// 创建 PAT：高熵 token 返回一次，数据库只保留哈希。
fn create_pat(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let body = json_body(request)?;
    let name = required_string(&body, "name")?;
    if name.chars().count() > 64 {
        return Err(CloudError::BadRequest(
            "字段 name 不能超过 64 字符".to_owned(),
        ));
    }
    let allowed = [
        "spaces:read",
        "spaces:write",
        "docs:read",
        "docs:write",
        "search:read",
    ];
    let scopes: Vec<String> = match body.get("scopes") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|scope| allowed.contains(scope))
                    .map(str::to_owned)
                    .ok_or_else(|| CloudError::BadRequest(format!("不支持的 scope：{item}")))
            })
            .collect::<Result<Vec<_>>>()?,
        None | Some(serde_json::Value::Null) => vec!["spaces:read".to_owned()],
        _ => return Err(CloudError::BadRequest("字段 scopes 必须是数组".to_owned())),
    };
    let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let ttl =
        match body.get("expires_in") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_i64().filter(|seconds| *seconds > 0).ok_or_else(
                || CloudError::BadRequest("字段 expires_in 必须是正整数".to_owned()),
            )?),
        };
    let issued = issue_credential(&auth.user.user_id, CredentialKind::Pat, &scope_refs, ttl);
    context.store.insert_credential(&issued.credential)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "pat.create",
        &issued.credential.credential_id,
        request,
    );
    Ok(HttpResponse::json(
        201,
        &serde_json::json!({
            "id": issued.credential.credential_id,
            "name": name,
            "token": issued.token,
            "scopes": scopes,
            "expires_at": issued.credential.expires_at,
        }),
    ))
}

/// 列出调用者可见知识库，每库附带服务端计算的角色。
fn list_spaces(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let mut spaces = context.store.list_spaces_for_user(&auth.user.user_id)?;
    spaces.sort_by_key(|space| (space.sort_order, space.created_at));
    let mut views = Vec::with_capacity(spaces.len());
    for space in &spaces {
        let role = require_role(
            context,
            &auth.user.user_id,
            &space.space_id,
            SpaceRole::Reader,
        )?;
        views.push(space_view(space, role)?);
    }
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"spaces": views}),
    ))
}

/// 创建知识库；owner 取自凭证而不是请求体，防止越权指定他人。
fn create_space(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let body = json_body(request)?;
    let name = required_string(&body, "name")?;
    let slug = required_string(&body, "slug")?;
    if slug.len() > 64
        || !slug
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err(CloudError::BadRequest(
            "字段 slug 只能是小写字母、数字和 -，且不超过 64 字符".to_owned(),
        ));
    }
    let visibility = match body.get("visibility") {
        None | Some(serde_json::Value::Null) => Visibility::Private,
        Some(value) => serde_json::from_value::<Visibility>(value.clone()).map_err(|_| {
            CloudError::BadRequest("字段 visibility 必须是 private/unlisted/public".to_owned())
        })?,
    };
    let now = now_secs();
    let space = KnowledgeBase {
        space_id: new_id(),
        owner_user_id: auth.user.user_id.clone(),
        slug,
        name,
        description: optional_string(&body, "description").unwrap_or_default(),
        icon: optional_string(&body, "icon").unwrap_or_default(),
        visibility,
        sort_order: sort_order(&body)?,
        archived: false,
        created_at: now,
        updated_at: now,
    };
    context.store.insert_space(&space)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "space.create",
        &space.space_id,
        request,
    );
    Ok(HttpResponse::json(
        201,
        &space_view(&space, SpaceRole::Owner)?,
    ))
}

/// 读取单个知识库：无成员关系与不存在都返回同一个 403。
fn get_space(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let role = require_role(context, &auth.user.user_id, id, SpaceRole::Reader)?;
    let space = context
        .store
        .space_by_id(id)?
        .ok_or(CloudError::Forbidden)?;
    Ok(HttpResponse::json(200, &space_view(&space, role)?))
}

/// 改名/排序/可见性/归档：editor 及以上可改，不改动 owner。
fn patch_space(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let role = require_role(context, &auth.user.user_id, id, SpaceRole::Editor)?;
    let mut space = context
        .store
        .space_by_id(id)?
        .ok_or(CloudError::Forbidden)?;
    let body = json_body(request)?;
    if let Some(name) = optional_string(&body, "name") {
        space.name = name;
    }
    if let Some(slug) = optional_string(&body, "slug") {
        space.slug = slug;
    }
    if let Some(description) = body.get("description").and_then(serde_json::Value::as_str) {
        space.description = description.to_owned();
    }
    if let Some(icon) = body.get("icon").and_then(serde_json::Value::as_str) {
        space.icon = icon.to_owned();
    }
    if let Some(value) = body.get("visibility") {
        space.visibility = serde_json::from_value::<Visibility>(value.clone())
            .map_err(|_| CloudError::BadRequest("字段 visibility 非法".to_owned()))?;
    }
    if body.get("sort_order").is_some() {
        space.sort_order = sort_order(&body)?;
    }
    if let Some(archived) = body.get("archived").and_then(serde_json::Value::as_bool) {
        space.archived = archived;
    }
    space.updated_at = now_secs();
    context.store.update_space(&space)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "space.update",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &space_view(&space, role)?))
}

/// 删除知识库：仅 owner 可执行，级联数据由存储层处理。
fn delete_space(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Owner)?;
    context.store.delete_space(id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "space.delete",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::json!({"deleted": id})))
}

/// 设置成员角色：仅 owner 可调，禁止通过 API 授予 owner 防止提权。
fn set_member(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Owner)?;
    let body = json_body(request)?;
    let user_id = required_string(&body, "user_id")?;
    let role = serde_json::from_value::<SpaceRole>(
        body.get("role")
            .cloned()
            .ok_or_else(|| CloudError::BadRequest("字段 role 缺失".to_owned()))?,
    )
    .map_err(|_| CloudError::BadRequest("字段 role 非法".to_owned()))?;
    if role == SpaceRole::Owner {
        return Err(CloudError::BadRequest(
            "不能通过成员接口授予 owner".to_owned(),
        ));
    }
    context.store.set_member_role(id, &user_id, role)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "space.member.set",
        &user_id,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"user_id": user_id, "role": role}),
    ))
}

/// 按空间列出文件夹；只读角色可见。
fn list_folders(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Reader)?;
    let folders = context.store.list_folders(id)?;
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"folders": folders}),
    ))
}

/// 创建文件夹；parent 必须属于同一空间，否则拒绝跨库挂载。
fn create_folder(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Editor)?;
    let body = json_body(request)?;
    let name = required_string(&body, "name")?;
    let parent_id = optional_string(&body, "parent_id");
    if let Some(parent) = parent_id.as_deref() {
        let parent_folder = context
            .store
            .folder_by_id(parent)?
            .ok_or(CloudError::NotFound)?;
        if parent_folder.space_id != id {
            return Err(CloudError::BadRequest("父文件夹不属于该知识库".to_owned()));
        }
    }
    let now = now_secs();
    let folder = Folder {
        folder_id: new_id(),
        space_id: id.to_owned(),
        parent_id,
        name,
        sort_order: sort_order(&body)?,
        created_at: now,
        updated_at: now,
    };
    context.store.insert_folder(&folder)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "folder.create",
        &folder.folder_id,
        request,
    );
    Ok(HttpResponse::json(201, &serde_json::to_value(folder)?))
}

/// 读取文件夹元数据。
fn get_folder(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let folder = context
        .store
        .folder_by_id(id)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &folder.space_id,
        SpaceRole::Reader,
    )?;
    Ok(HttpResponse::json(200, &serde_json::to_value(folder)?))
}

/// 文件夹改名/排序；移动走独立的 move 端点以明确防环语义。
fn patch_folder(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let mut folder = context
        .store
        .folder_by_id(id)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &folder.space_id,
        SpaceRole::Editor,
    )?;
    let body = json_body(request)?;
    if let Some(name) = optional_string(&body, "name") {
        folder.name = name;
    }
    if body.get("sort_order").is_some() {
        folder.sort_order = sort_order(&body)?;
    }
    folder.updated_at = now_secs();
    context.store.update_folder(&folder)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "folder.update",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::to_value(folder)?))
}

/// 删除文件夹及其子树；文档回到空间根目录，不随目录消失。
fn delete_folder(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let folder = context
        .store
        .folder_by_id(id)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &folder.space_id,
        SpaceRole::Editor,
    )?;
    context.store.delete_folder(id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "folder.delete",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::json!({"deleted": id})))
}

/// 移动文件夹；存储层沿 parent 链查祖先，成环返回 409。
fn move_folder(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let folder = context
        .store
        .folder_by_id(id)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &folder.space_id,
        SpaceRole::Editor,
    )?;
    let body = json_body(request)?;
    let parent_id = match body.get("parent_id") {
        None => return Err(CloudError::BadRequest("字段 parent_id 缺失".to_owned())),
        Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
            Some(value.trim().to_owned())
        }
        _ => {
            return Err(CloudError::BadRequest(
                "字段 parent_id 必须是字符串或 null".to_owned(),
            ));
        }
    };
    context.store.move_folder(id, parent_id.as_deref())?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "folder.move",
        id,
        request,
    );
    let moved = context
        .store
        .folder_by_id(id)?
        .ok_or(CloudError::NotFound)?;
    Ok(HttpResponse::json(200, &serde_json::to_value(moved)?))
}

/// 列出空间文档（不含软删除）。
fn list_docs(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Reader)?;
    let documents = context.store.list_documents(id)?;
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"documents": documents}),
    ))
}

/// 创建文档元数据；正文帧协议留到 C2，此处只生成稳定 doc_uuid。
fn create_doc(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Editor)?;
    let body = json_body(request)?;
    let title = required_string(&body, "title")?;
    let folder_id = optional_string(&body, "folder_id");
    if let Some(folder) = folder_id.as_deref() {
        let record = context
            .store
            .folder_by_id(folder)?
            .ok_or(CloudError::NotFound)?;
        if record.space_id != id {
            return Err(CloudError::BadRequest(
                "folder_id 不属于该知识库".to_owned(),
            ));
        }
    }
    let aliases = parse_aliases(&body)?;
    // 配额是服务端硬约束：UI 禁用只是提示，绕过前端直调 API 也必须 413。
    enforce_quota(
        context.store.count_documents_in_space(id)?,
        context.config.max_docs_per_space,
        "文档数",
    )?;
    let now = now_secs();
    let document = Document {
        doc_uuid: new_id(),
        space_id: id.to_owned(),
        folder_id,
        title,
        aliases,
        head: None,
        revision: 0,
        sort_order: sort_order(&body)?,
        deleted_at: None,
        created_at: now,
        updated_at: now,
    };
    context.store.insert_document(&document)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.create",
        &document.doc_uuid,
        request,
    );
    Ok(HttpResponse::json(201, &serde_json::to_value(document)?))
}

/// 解析别名数组；元素必须是非空字符串。
fn parse_aliases(body: &serde_json::Value) -> Result<Vec<String>> {
    match body.get("aliases") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| CloudError::BadRequest("字段 aliases 含非法元素".to_owned()))
            })
            .collect(),
        _ => Err(CloudError::BadRequest("字段 aliases 必须是数组".to_owned())),
    }
}

/// 文档改名/移动/排序：只更新元数据，doc_uuid 不变（D120）。
fn patch_doc(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    space_id: &str,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, space_id, SpaceRole::Editor)?;
    let mut document = context
        .store
        .document_by_uuid(uuid)?
        .filter(|doc| doc.space_id == space_id)
        .ok_or(CloudError::NotFound)?;
    let body = json_body(request)?;
    if let Some(title) = optional_string(&body, "title") {
        document.title = title;
    }
    if body.get("aliases").is_some() {
        document.aliases = parse_aliases(&body)?;
    }
    if body.get("folder_id").is_some() {
        document.folder_id = match body.get("folder_id") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
                let folder = context
                    .store
                    .folder_by_id(value.trim())?
                    .ok_or(CloudError::NotFound)?;
                if folder.space_id != space_id {
                    return Err(CloudError::BadRequest(
                        "folder_id 不属于该知识库".to_owned(),
                    ));
                }
                Some(value.trim().to_owned())
            }
            _ => return Err(CloudError::BadRequest("字段 folder_id 非法".to_owned())),
        };
    }
    if body.get("sort_order").is_some() {
        document.sort_order = sort_order(&body)?;
    }
    document.revision += 1;
    document.updated_at = now_secs();
    context.store.update_document(&document)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.update",
        uuid,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::to_value(document)?))
}

/// 读取单个文档元数据。
fn get_doc(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Reader,
    )?;
    Ok(HttpResponse::json(200, &serde_json::to_value(document)?))
}

/// 软删除文档：写回收站快照，doc_uuid 与分享链接在恢复后仍有效。
fn delete_doc(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Editor,
    )?;
    let now = now_secs();
    context.store.insert_trash(&TrashEntry {
        trash_id: new_id(),
        entity_type: "document".to_owned(),
        entity_id: uuid.to_owned(),
        snapshot: serde_json::to_value(&document)?,
        deleted_by: Some(auth.user.user_id.clone()),
        deleted_at: now,
        purge_after: now + context.config.trash_retention_days.saturating_mul(86_400),
    })?;
    context.store.soft_delete_document(uuid, now)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.delete",
        uuid,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"deleted": uuid}),
    ))
}

/// 中文全文搜索：标题/别名与当前合并正文的小写子串匹配，按权限过滤（D135）。
///
/// 不承诺分词；显式 `space` 只能收窄结果，无法借搜索探测无权访问的私有库。
/// 空 `q` 直接返回空数组，绝不枚举知识库或正文。
fn search(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let query = validate_search_query(&request.query_param("q").unwrap_or_default())?;
    let scope = match request.query_param("scope") {
        Some(raw) => SearchScope::parse(&raw)?,
        None => SearchScope::default(),
    };
    if query.is_empty() {
        return Ok(HttpResponse::json(200, &serde_json::json!({"results": []})));
    }
    let space_filter = request
        .query_param("space")
        .filter(|space| !space.is_empty());
    let mut results = Vec::new();
    // visible_documents 已按成员关系过滤；无权限的显式 space 自然得到空列表（200）。
    for document in context
        .store
        .visible_documents(&auth.user.user_id, space_filter.as_deref())?
    {
        // 只搜标题时无需读正文：坏帧不该让一次标题搜索变成 500。
        let content = if scope == SearchScope::Title {
            String::new()
        } else {
            let (frames, _) = stored_body(context.store, &document.doc_uuid)?;
            rebuild_doc(&frames)?.text()
        };
        // 分别判断标题与正文命中：All 范围下标题命中但正文无关时，摘要必须来自标题，
        // 否则用户会看到一段不含关键词的正文，像是搜索结果错了。
        let title_hit = search_text_matches(
            &query,
            &document.title,
            &document.aliases,
            "",
            SearchScope::Title,
        );
        let content_hit = scope != SearchScope::Title
            && search_text_matches(&query, "", &[], &content, SearchScope::Content);
        let matched = match scope {
            SearchScope::All => title_hit || content_hit,
            SearchScope::Title => title_hit,
            SearchScope::Content => content_hit,
        };
        if !matched {
            continue;
        }
        let snippet_source = if title_hit && (scope == SearchScope::Title || !content_hit) {
            document.title.as_str()
        } else {
            content.as_str()
        };
        results.push(SearchHit {
            doc_uuid: DocUuid::new(&document.doc_uuid)?,
            space_id: SpaceId::new(&document.space_id)?,
            folder_id: document
                .folder_id
                .as_deref()
                .map(FolderId::new)
                .transpose()?,
            title: document.title.clone(),
            snippet: make_snippet(snippet_source, &query, SEARCH_SNIPPET_CHARS),
        });
    }
    // 结果按稳定 ID 排序并硬上限截断，避免把整个库一次性拉走。
    results.sort_by(|left, right| left.doc_uuid.as_str().cmp(right.doc_uuid.as_str()));
    results.truncate(SEARCH_RESULT_LIMIT);
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"results": results}),
    ))
}

/// 把纯逻辑层的配额错误映射为 413；诊断文案保持中文且指出具体配额名。
fn enforce_quota(current: u64, limit: u64, label: &str) -> Result<()> {
    check_quota(current, limit, label).map_err(|error| CloudError::TooLarge(error.to_string()))
}

/// 为一次写正文预留历史快照名额：先清理过期条目，再判定配额。
///
/// 必须在正文落库前调用，避免「正文已写入、历史却因 413 写不进去」的半提交状态。
fn prepare_revision_slot(
    context: &RequestContext<'_>,
    request: &HttpRequest,
    doc_uuid: &str,
    actor: &str,
) -> Result<()> {
    // 先按保留策略释放过期/超额条目，再判定配额：否则保留期已到的旧快照会占着
    // 名额，让一次正常编辑被误判成 413。
    prune_revisions(context, request, doc_uuid, actor)?;
    enforce_quota(
        context.store.count_revisions(doc_uuid)?,
        context.config.max_revisions_per_doc,
        "历史版本",
    )
}

/// 写一条 `MZR1` 文本快照，并按保留策略清理旧条目。
///
/// 快照只保存合并后的 UTF-8 文本：分享始终实时，历史不能生成固定版本链接（D129）。
fn insert_snapshot_revision(
    context: &RequestContext<'_>,
    request: &HttpRequest,
    doc_uuid: &str,
    author: &str,
    summary: &str,
    text: &str,
) -> Result<()> {
    let snapshot = encode_snapshot(text);
    let revision = Revision {
        revision_id: new_id(),
        doc_uuid: DocUuid::new(doc_uuid)?,
        author: UserId::new(author)?,
        created_at: now_secs(),
        summary: summary.to_owned(),
        snapshot,
    };
    context.store.insert_revision(&revision)?;
    // 写入后再清理一次：条数上限以「最新 N 条」为准，刚写入的快照一定在保留集合内。
    prune_revisions(context, request, doc_uuid, author)
}

/// 先占名额再写快照的便捷组合，供不存在半提交风险的回滚路径使用。
fn write_snapshot_revision(
    context: &RequestContext<'_>,
    request: &HttpRequest,
    doc_uuid: &str,
    author: &str,
    summary: &str,
    text: &str,
) -> Result<()> {
    prepare_revision_slot(context, request, doc_uuid, author)?;
    insert_snapshot_revision(context, request, doc_uuid, author, summary, text)
}

/// 惰性清理超出条数上限或保留期的历史快照，并逐条写审计。
fn prune_revisions(
    context: &RequestContext<'_>,
    request: &HttpRequest,
    doc_uuid: &str,
    actor: &str,
) -> Result<()> {
    let metas: Vec<RevisionMeta> = context
        .store
        .list_revisions(doc_uuid)?
        .into_iter()
        .map(|revision| RevisionMeta {
            revision_id: revision.revision_id,
            created_at: revision.created_at,
        })
        .collect();
    // 纯逻辑层按「天」接收保留期；服务层只负责把配置原样传入，不再自行换算成秒。
    let expired = plan_revision_retention(
        &metas,
        now_secs(),
        usize::try_from(context.config.max_revisions_per_doc).unwrap_or(usize::MAX),
        context.config.revision_retention_days,
    );
    for revision_id in expired {
        // 删除必须带上 doc_uuid：存储层按 (文档, 快照) 定位，防止跨文档误删。
        context.store.delete_revision(doc_uuid, &revision_id)?;
        write_audit(
            context,
            Some(actor),
            "revision.purge",
            &revision_id,
            request,
        );
    }
    Ok(())
}

/// 列举历史摘要（新→旧）；返回体绝不含快照字节，也绝不绑定分享。
fn list_revisions(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Reader,
    )?;
    let mut revisions = Vec::new();
    for revision in context.store.list_revisions(uuid)? {
        revisions.push(RevisionSummary {
            revision_id: revision.revision_id,
            doc_uuid: DocUuid::new(revision.doc_uuid.as_str())?,
            author: UserId::new(revision.author.as_str())?,
            created_at: revision.created_at,
            summary: revision.summary,
            size_bytes: revision.snapshot.len() as u64,
        });
    }
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"revisions": revisions}),
    ))
}

/// 回滚历史快照：先保存回滚前的正文为一条新历史，再替换正文并递增修订号。
///
/// `doc_uuid` 与分享链接都不动：分享永远是实时的，回滚只改变当前正文（D129）。
fn restore_revision(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let mut document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Editor,
    )?;
    let revision = context
        .store
        .revision_by_id(uuid, id)?
        .ok_or(CloudError::NotFound)?;
    let text = decode_snapshot(&revision.snapshot)
        .map_err(|error| CloudError::Storage(format!("历史快照损坏或不是合法 UTF-8：{error}")))?;
    let now = now_secs();
    // 保留天数为 0 表示关闭时间窗口：此时旧快照仍可回滚，只受条数上限约束。
    if context.config.revision_retention_days > 0
        && now.saturating_sub(revision.created_at)
            > context
                .config
                .revision_retention_days
                .saturating_mul(86_400)
    {
        return Err(CloudError::Gone("历史快照已过期或已清理".to_owned()));
    }

    let (old_frames, old_etag) = stored_body(context.store, uuid)?;
    let current = rebuild_doc(&old_frames)?;
    let before_text = current.text();
    // 回滚前快照必须先落库：一旦后续写正文失败，用户仍可从历史找回现场。
    write_snapshot_revision(
        context,
        request,
        uuid,
        &auth.user.user_id,
        "回滚前快照",
        &before_text,
    )?;

    // 目标文本按快照语义用 from_text 解释；写库时用差量替换当前 CRDT，
    // 直接追加 from_text 的完整帧会把旧正文拼在前面，违反回滚语义。
    let target = CrdtDoc::from_text(&text);
    let target_text = target.text();
    let base_state_vector = current.state_vector();
    let mut staged = current.fork();
    let old_length = staged.text().chars().count();
    staged
        .replace(0, old_length, &target_text)
        .map_err(|error| CloudError::Storage(format!("回滚正文替换失败：{error}")))?;
    let frame = staged
        .encode_diff(&base_state_vector)
        .map_err(|error| CloudError::Storage(format!("回滚差量编码失败：{error}")))?;
    let mut all_frames = old_frames;
    all_frames.push(frame.clone());
    let state_vector = staged.state_vector();
    let new_etag = content_etag(&state_vector, &all_frames);
    context.store.append_content_frames(
        uuid,
        std::slice::from_ref(&frame),
        Some(&old_etag),
        &new_etag,
    )?;
    document.revision += 1;
    document.updated_at = now;
    context.store.update_document(&document)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "revision.restore",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::to_value(document)?))
}

/// 从回收站快照取回文档实体；非文档条目或损坏快照不参与恢复/权限判定。
fn trash_document(entry: &crate::model::TrashEntry) -> Option<Document> {
    if entry.entity_type != "document" {
        return None;
    }
    serde_json::from_value(entry.snapshot.clone()).ok()
}

/// 回收站条目是否对当前用户可见：按快照所属空间二次校验角色。
fn trash_entry_visible(
    context: &RequestContext<'_>,
    entry: &crate::model::TrashEntry,
    user_id: &str,
) -> Result<bool> {
    let Some(document) = trash_document(entry) else {
        return Ok(false);
    };
    Ok(context
        .store
        .role_for(&document.space_id, user_id)?
        .is_some_and(|role| crate::model::role_satisfies(role, SpaceRole::Reader)))
}

/// 把回收站元数据映射为冻结视图；标题取快照里的原文，缺失时退回实体 ID。
///
/// 删除者 ID 来自服务端存储，出现非法值时属于数据损坏，按存储错误上报而不是
/// 静默丢弃，避免把「系统删除」伪装成「某个合法用户删除」。
fn trash_view(entry: &crate::model::TrashEntry) -> Result<TrashEntryView> {
    let title = entry
        .snapshot
        .get("title")
        .and_then(serde_json::Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or(&entry.entity_id)
        .to_owned();
    let deleted_by = entry
        .deleted_by
        .as_deref()
        .map(UserId::new)
        .transpose()
        .map_err(|error| CloudError::Storage(format!("回收站条目的删除者 ID 非法：{error}")))?;
    Ok(TrashEntryView {
        trash_id: entry.trash_id.clone(),
        entity_type: entry.entity_type.clone(),
        entity_id: entry.entity_id.clone(),
        deleted_by,
        deleted_at: entry.deleted_at,
        purge_after: entry.purge_after,
        title,
    })
}

/// 彻底清理一条回收站条目的附件引用；字节删除需要存储层补 delete 接口。
///
/// 这里只按正文中的 `/assets/{hash}` 去重后递减引用计数，引用归零前字节必须保留，
/// 否则同哈希的其它文档会读到空文件。`AssetStore` 目前只有 put/get，故字节 GC 留 TODO。
fn release_trash_assets(context: &RequestContext<'_>, doc_uuid: &str) -> Result<()> {
    let (frames, _) = stored_body(context.store, doc_uuid)?;
    if frames.is_empty() {
        return Ok(());
    }
    let text = rebuild_doc(&frames)?.text();
    let mut hashes = BTreeSet::new();
    for piece in text.split("/assets/").skip(1) {
        let hash: String = piece
            .chars()
            .take(64)
            .take_while(|ch| ch.is_ascii_hexdigit())
            .collect();
        if hash.len() == 64 {
            hashes.insert(hash);
        }
    }
    for hash in hashes {
        if let Some(asset) = context.store.asset_by_hash(&hash)? {
            context
                .store
                .set_asset_ref_count(&hash, asset.ref_count.saturating_sub(1))?;
            // TODO(C5): 引用计数归零后按哈希删除附件字节；当前 AssetStore 无 delete 接口，
            // 不在本阶段扩大存储 trait 的改动范围。保留字节不影响正确性，只多占空间。
        }
    }
    Ok(())
}

/// 惰性清扫到期回收站条目：逐条审计引用处理后再删元数据。
fn purge_expired_trash(context: &RequestContext<'_>, request: &HttpRequest) -> Result<()> {
    let entries = context.store.list_trash(None, usize::MAX)?;
    let metas: Vec<TrashMeta> = entries
        .iter()
        .map(|entry| TrashMeta {
            trash_id: entry.trash_id.clone(),
            purge_after: entry.purge_after,
        })
        .collect();
    // 惰性清扫可能由匿名请求触发（公开分享访问也会走列表端点之外的路径），
    // 审计只在确实带着有效凭证时记录操作者，不把 token 本身写进审计。
    let actor = authenticate(request, context)
        .ok()
        .map(|auth| auth.user.user_id);
    for trash_id in plan_trash_purge(&metas, now_secs()) {
        if let Some(entry) = entries.iter().find(|entry| entry.trash_id == trash_id)
            && let Some(document) = trash_document(entry)
        {
            release_trash_assets(context, &document.doc_uuid)?;
        }
        context.store.delete_trash(&trash_id)?;
        write_audit(context, actor.as_deref(), "trash.purge", &trash_id, request);
    }
    Ok(())
}

/// 列出回收站条目：先惰性清扫过期项，再按空间角色二次过滤。
fn list_trash(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    purge_expired_trash(context, request)?;
    let space_filter = request
        .query_param("space")
        .filter(|space| !space.is_empty());
    let limit = match request.query_param("limit") {
        None => 100_usize,
        Some(raw) if raw.trim().is_empty() => 100_usize,
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| CloudError::BadRequest("limit 必须是非负整数".to_owned()))?,
    };
    let mut entries = Vec::new();
    for entry in context.store.list_trash(space_filter.as_deref(), limit)? {
        if trash_entry_visible(context, &entry, &auth.user.user_id)? {
            entries.push(trash_view(&entry)?);
        }
    }
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"entries": entries}),
    ))
}

/// 恢复回收站文档：保留 doc_uuid、层级与分享；UUID/路径撞活文档一律 409。
fn restore_trash(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let entry = context.store.trash_by_id(id)?.ok_or(CloudError::NotFound)?;
    if entry.entity_type != "document" {
        return Err(CloudError::BadRequest(
            "当前只支持恢复 document 类型的回收站条目".to_owned(),
        ));
    }
    let mut document: Document = serde_json::from_value(entry.snapshot.clone())
        .map_err(|error| CloudError::Storage(format!("回收站文档快照损坏：{error}")))?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Editor,
    )?;
    let existing = context.store.document_by_uuid(&document.doc_uuid)?;
    if existing
        .as_ref()
        .is_some_and(|current| current.deleted_at.is_none())
    {
        return Err(CloudError::Conflict(
            "文档 UUID 已被活文档占用，拒绝覆盖".to_owned(),
        ));
    }
    // 路径冲突只和同空间的活文档比较；已软删除的同一文档不算冲突。
    let occupied: BTreeSet<String> = context
        .store
        .visible_documents(&auth.user.user_id, Some(&document.space_id))?
        .into_iter()
        .filter(|current| current.doc_uuid != document.doc_uuid)
        .flat_map(|current| {
            let mut paths = current.aliases;
            paths.push(format!("{}.md", current.title));
            paths
        })
        .filter_map(|path| normalize_path(&path).ok())
        .collect();
    for path in document
        .aliases
        .iter()
        .cloned()
        .chain(std::iter::once(format!("{}.md", document.title)))
    {
        if let Ok(path) = normalize_path(&path)
            && occupied.contains(&path)
        {
            return Err(CloudError::Conflict(
                "归一化路径已被同空间的活文档占用，拒绝覆盖".to_owned(),
            ));
        }
    }
    document.deleted_at = None;
    document.updated_at = now_secs();
    if existing.is_some() {
        context.store.update_document(&document)?;
    } else {
        context.store.insert_document(&document)?;
    }
    context.store.delete_trash(id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "trash.restore",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::to_value(document)?))
}

/// 立即清理回收站条目：删除元数据并递减附件引用，恢复路径不会调用这里。
fn purge_trash(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let entry = context.store.trash_by_id(id)?.ok_or(CloudError::NotFound)?;
    if let Some(document) = trash_document(&entry) {
        require_role(
            context,
            &auth.user.user_id,
            &document.space_id,
            SpaceRole::Editor,
        )?;
        release_trash_assets(context, &document.doc_uuid)?;
    }
    context.store.delete_trash(id)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "trash.purge",
        id,
        request,
    );
    Ok(HttpResponse::json(200, &serde_json::json!({"purged": id})))
}

/// 用量报告：仅成员可读；所有计数来自存储层聚合，不在此重复扫描正文帧。
fn usage(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let _auth = authenticate(request, context)?;
    let counts = context.store.usage_counts()?;
    let report = UsageReport {
        spaces: counts.spaces,
        documents: counts.documents,
        assets_bytes: counts.assets_bytes,
        shares: counts.shares,
        revisions: counts.revisions,
        trash_entries: counts.trash_entries,
    };
    Ok(HttpResponse::json(200, &serde_json::to_value(report)?))
}

/// 从存储帧重建 CRDT 文档；帧来自服务端自身存储，解码失败属于数据损坏。
///
/// # Errors
/// 任一帧不是合法 Yjs v1 更新时映射为存储错误，不把坏帧回传给客户端。
fn rebuild_doc(frames: &[Vec<u8>]) -> Result<CrdtDoc> {
    let mut doc = CrdtDoc::new();
    for frame in frames {
        doc.apply_update(frame)
            .map_err(|error| CloudError::Storage(format!("服务端正文帧无法解码：{error}")))?;
    }
    Ok(doc)
}

/// 读取正文帧与 etag；没有正文行的旧文档按空正文处理，etag 与空输入一致。
fn stored_body(store: &dyn CloudStore, doc_uuid: &str) -> Result<(Vec<Vec<u8>>, String)> {
    Ok(store
        .content_frames(doc_uuid)?
        .unwrap_or_else(|| (Vec::new(), content_etag(&[], &[]))))
}

/// 序列化冻结的 `DocBody`：避免服务端另建响应结构导致字段漂移。
fn content_response(
    doc_uuid: &str,
    state_vector: Vec<u8>,
    update_frames: Vec<Vec<u8>>,
    etag: String,
) -> Result<HttpResponse> {
    let body = DocBody {
        doc_uuid: DocUuid::new(doc_uuid)?,
        state_vector,
        update_frames,
        etag,
    };
    Ok(HttpResponse::json(200, &serde_json::to_value(body)?))
}

/// 读取文档正文：只读角色可见；`since` 为客户端已知状态向量，返回其后的增量帧。
///
/// 空 `since`（或缺省）等价于全量拉取；空增量不放入帧数组，避免客户端把空帧
/// 当成一次合法提交。
fn get_content(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Reader,
    )?;
    let (frames, etag) = stored_body(context.store, uuid)?;
    let doc = rebuild_doc(&frames)?;
    let since = request.query_param("since").filter(|raw| !raw.is_empty());
    let update_frames = match since {
        None => one_nonempty_frame(doc.encode_update()),
        Some(raw) => {
            let sv = decode_state_vector_param(&raw)?;
            validate_state_vector(&sv)?;
            let diff = doc.encode_diff(&sv).map_err(|error| {
                CloudError::BadRequest(format!("since 状态向量不是合法的 Yjs v1 编码：{error}"))
            })?;
            one_nonempty_frame(diff)
        }
    };
    content_response(uuid, doc.state_vector(), update_frames, etag)
}

/// 判断 Yjs v1 更新是否包含真实变更。
///
/// yrs 0.28 对「无变化」的差量仍返回两个字节 `Update::EMPTY_V1 = [0, 0]`，
/// 因此不能只看长度非零，否则会把「客户端已是最新」误判为漏拉远端帧。
fn has_crdt_changes(update: &[u8]) -> bool {
    !matches!(update, [] | [0, 0])
}

/// 无内容变化的差量不进入响应帧数组，因为空帧不是合法的后续提交。
fn one_nonempty_frame(frame: Vec<u8>) -> Vec<Vec<u8>> {
    if has_crdt_changes(&frame) {
        vec![frame]
    } else {
        Vec::new()
    }
}

/// 提交正文更新：两阶段校验 + 乐观并发 + 原子提交（CLOUD-SPEC §5.2）。
///
/// 第一阶段只做结构与 CRDT 解码校验，在 `current.fork()` 的暂存副本上逐帧应用；
/// 任何坏帧都整批 400，此时存储与审计均零改动。第二阶段先用当前文档的
/// `encode_diff(base_state_vector)` 检查客户端是否漏拉远端帧（漏拉 409），再用
/// 存储 etag 作为 CAS 条件写入。幂等键由 `handle_request` 统一处理：同键重试
/// 直接回放首次响应，不会重复追加帧。
fn post_content(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Editor,
    )?;
    // 旧请求没有 base_state_vector 时反序列化为 None，表示显式覆盖云端。
    let update: ContentUpdate = serde_json::from_slice(&request.body)?;
    validate_content_frames(&update.update_frames)?;
    if let Some(sv) = update.base_state_vector.as_deref() {
        validate_state_vector(sv)?;
    }

    let (old_frames, old_etag) = stored_body(context.store, uuid)?;
    let current = rebuild_doc(&old_frames)?;
    let mut staged = current.fork();
    // 第一阶段：暂存副本的变更绝不写回存储，坏帧整批拒绝且状态不变。
    for (index, frame) in update.update_frames.iter().enumerate() {
        staged.apply_update(frame).map_err(|error| {
            CloudError::BadRequest(format!(
                "第 {} 帧不是合法的 Yjs v1 更新：{error}",
                index + 1
            ))
        })?;
    }

    // 第二阶段：用当前文档判断客户端基准是否落后，再用 etag 做 CAS。
    // 显式传 None 只跳过基准检查，etag 检查仍然执行，避免静默覆盖并发写入。
    if let Some(sv) = update.base_state_vector.as_deref() {
        let missed = current.encode_diff(sv).map_err(|error| {
            CloudError::BadRequest(format!("base_state_vector 不是合法的 Yjs v1 编码：{error}"))
        })?;
        if has_crdt_changes(&missed) {
            return Err(CloudError::Conflict(
                "本地版本落后于服务端，请先拉取缺失内容并显式确认覆盖云端后重试".to_owned(),
            ));
        }
    }
    let mut all_frames = old_frames;
    all_frames.extend_from_slice(&update.update_frames);
    let state_vector = staged.state_vector();
    let new_etag = content_etag(&state_vector, &all_frames);
    // 历史名额必须在正文 CAS 前检查；否则正文成功而历史 413 会留下无法回滚的写入。
    prepare_revision_slot(context, request, uuid, &auth.user.user_id)?;
    context
        .store
        .append_content_frames(uuid, &update.update_frames, Some(&old_etag), &new_etag)?;
    // 快照记录合并后的全文，所以回滚只需按文本重建，不依赖客户端留下的 CRDT 帧。
    insert_snapshot_revision(
        context,
        request,
        uuid,
        &auth.user.user_id,
        update.summary.as_deref().unwrap_or_default(),
        &staged.text(),
    )?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.content.update",
        uuid,
        request,
    );
    content_response(uuid, state_vector, update.update_frames, new_etag)
}

/// 把导入纯 crate 的错误映射为服务端统一的 4xx/5xx；坏路径与坏 ZIP 都是参数错误。
fn map_import_error(error: ImportError) -> CloudError {
    match error {
        ImportError::Api(error) => CloudError::from(error),
        ImportError::Io(_) => CloudError::Storage(error.to_string()),
        ImportError::Decode(_)
        | ImportError::BadPath(_)
        | ImportError::Zip(_)
        | ImportError::Json(_) => CloudError::BadRequest(error.to_string()),
    }
}

/// 文档路径判定：与 `mazha-cloud-import` 的计划规则保持一致（`.md` / `.markdown`）。
///
/// 附件也有 `doc_uuid` 占位，服务端必须靠路径区分，绝不能给附件建文档记录。
fn is_document_path(path: &str) -> bool {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    matches!(extension.as_deref(), Some("md" | "markdown"))
}

/// 为没有携带 UUID 的导入文件派生稳定 ID。
///
/// 必须把 `space_id` 一起纳入哈希：纯路径派生的 UUID 在两个知识库导入同名
/// `README.md` 时会撞全局唯一键，导致第二个空间导入失败。带上空间后同一
/// 空间内 dry-run 与正式提交仍得到同一 UUID（预览可复现），跨空间互不影响。
fn stable_doc_uuid(space_id: &str, path: &str) -> Result<DocUuid> {
    let seed = format!("{space_id}:{path}");
    Ok(DocUuid::new(sha256_hex(seed.as_bytes()))?)
}

/// 合并请求条目与 ZIP 中的文件，供统一生成导入计划。
///
/// content/zip 均为 standard base64；整库导出 ZIP 的 `manifest.json` 会被剔除，
/// 其中的 `doc_uuid` 回填给同名文档，使 roundtrip 后 ID 与路径保持不变。
/// 同一路径同时出现在两处时以显式条目为准，避免计划把同一路径当成两次导入。
fn import_files(request: &ImportRequest) -> Result<Vec<ImportFile>> {
    let mut files: Vec<ImportFile> = Vec::new();
    for entry in &request.entries {
        let path = normalize_path(&entry.path).map_err(map_import_error)?;
        let doc_uuid = match entry.doc_uuid.clone() {
            Some(uuid) => Some(uuid),
            // 显式条目没有 UUID 时按 (空间, 路径) 派生，保证预览与提交一致。
            None => Some(stable_doc_uuid(request.space_id.as_str(), &path)?),
        };
        files.push(ImportFile {
            path: entry.path.clone(),
            bytes: decode_import_bytes(&entry.content)?,
            doc_uuid,
        });
    }
    let Some(zip) = request.zip.as_deref() else {
        return Ok(files);
    };
    let decoded = decode_zip(&decode_import_bytes(zip)?).map_err(map_import_error)?;
    let manifest: Option<SpaceManifest> = decoded
        .iter()
        .find(|file| file.path == MANIFEST_FILE_NAME)
        .map(|file| serde_json::from_slice(&file.bytes))
        .transpose()?;
    let uuid_by_path: HashMap<String, DocUuid> = manifest
        .map(|manifest| {
            manifest
                .documents
                .into_iter()
                .filter_map(|document| {
                    normalize_path(&document.path)
                        .ok()
                        .map(|path| (path, document.doc_uuid))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut occupied: BTreeSet<String> = files
        .iter()
        .filter_map(|file| normalize_path(&file.path).ok())
        .collect();
    for mut file in decoded {
        if file.path == MANIFEST_FILE_NAME {
            continue;
        }
        if !occupied.insert(file.path.clone()) {
            continue;
        }
        if is_document_path(&file.path) {
            // 整库 ZIP 的 manifest 携带原始 UUID 时优先恢复，否则按 (空间, 路径) 派生。
            file.doc_uuid = Some(match uuid_by_path.get(&file.path) {
                Some(uuid) => uuid.clone(),
                None => stable_doc_uuid(request.space_id.as_str(), &file.path)?,
            });
        }
        files.push(file);
    }
    Ok(files)
}

/// 把纯 crate 的计划转换为冻结的 API 计划响应。
///
/// `referenced_by` 从文档动作收集并按哈希去重后排序，附件自身动作的占位 UUID
/// 不进入 `documents`，避免客户端把附件误当成文档。
fn plan_response(
    plan: &ImportPlanData,
    space_id: &str,
    dry_run: bool,
) -> Result<ImportPlanResponse> {
    let mut documents = Vec::new();
    let mut conflicts = Vec::new();
    let mut references: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for action in &plan.actions {
        if action.action != ImportAction::Create {
            conflicts.push(ImportConflict {
                path: action.input_path.clone(),
                reason: "目标路径已存在".to_owned(),
                resolution: action.action.as_str().to_owned(),
                final_path: (action.action == ImportAction::Rename)
                    .then(|| action.final_path.clone()),
            });
        }
        if is_document_path(&action.input_path) {
            documents.push(PlannedDocument {
                path: action.final_path.clone(),
                doc_uuid: action.doc_uuid.clone(),
                action: action.action.as_str().to_owned(),
                size_bytes: u64::try_from(action.rewritten_bytes.len()).unwrap_or(u64::MAX),
            });
            for reference in &action.asset_refs {
                references
                    .entry(reference.asset_hash.clone())
                    .or_default()
                    .insert(reference.referenced_by.clone());
            }
        }
    }
    let mut assets = Vec::new();
    for action in &plan.actions {
        if is_document_path(&action.input_path) || action.action == ImportAction::Skip {
            continue;
        }
        let hash = sha256_hex(&action.rewritten_bytes);
        assets.push(PlannedAsset {
            asset_hash: hash.clone(),
            mime_type: guess_mime(&action.final_path, &action.rewritten_bytes),
            size_bytes: u64::try_from(action.rewritten_bytes.len()).unwrap_or(u64::MAX),
            referenced_by: references
                .get(&hash)
                .map(|paths| paths.iter().cloned().collect())
                .unwrap_or_default(),
        });
    }
    documents.sort_by(|left, right| left.path.cmp(&right.path));
    assets.sort_by(|left, right| left.asset_hash.cmp(&right.asset_hash));
    conflicts.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(ImportPlanResponse {
        dry_run,
        space_id: SpaceId::new(space_id)?,
        documents,
        assets,
        conflicts,
        total_bytes: plan.total_bytes(),
    })
}

/// 写入一篇导入文档，并原子提交首个正文帧。
///
/// 新建文档直接使用 `CrdtDoc::from_text` 的完整更新；覆盖已有文档时必须在原
/// CRDT 上生成「删除旧文本 + 插入新文本」的差量，否则简单追加帧只会把新旧正文
/// 拼在一起。同 UUID 再次导入视为更新，避免幂等重试时重复插入。
fn commit_document(
    context: &RequestContext<'_>,
    space_id: &str,
    action: &PlannedAction,
    order: usize,
    now: i64,
) -> Result<Document> {
    let text = std::str::from_utf8(&action.rewritten_bytes)
        .map_err(|_| CloudError::BadRequest("导入文档不是合法的 UTF-8 文本".to_owned()))?;
    let title = action
        .final_path
        .rsplit('/')
        .next()
        .unwrap_or(action.final_path.as_str())
        .to_owned();
    let sort_order = i32::try_from(order).unwrap_or(i32::MAX);

    let mut existing = context
        .store
        .document_by_uuid(action.doc_uuid.as_str())?
        .filter(|document| document.space_id == space_id);
    if existing.is_none() && action.action == ImportAction::Overwrite {
        // 路径相同但 UUID 不同（例如普通导入没有携带 ID）时，覆盖动作仍应落到
        // 目标端已有文档上，否则会留下两条同别名文档，读起来仍是旧内容。
        existing = context
            .store
            .list_documents(space_id)?
            .into_iter()
            .find(|document| {
                document
                    .aliases
                    .iter()
                    .any(|alias| alias == &action.final_path)
            });
    }

    let document = match existing {
        Some(mut current) => {
            current.title = title;
            current.aliases = vec![action.final_path.clone()];
            current.sort_order = sort_order;
            current.revision += 1;
            current.updated_at = now;
            current
        }
        None => {
            let created = Document {
                doc_uuid: action.doc_uuid.as_str().to_owned(),
                space_id: space_id.to_owned(),
                folder_id: None,
                title,
                aliases: vec![action.final_path.clone()],
                head: None,
                revision: 0,
                sort_order,
                deleted_at: None,
                created_at: now,
                updated_at: now,
            };
            context.store.insert_document(&created)?;
            created
        }
    };

    let (old_frames, old_etag) = stored_body(context.store, &document.doc_uuid)?;
    let (frame, all_frames, state_vector) = if old_frames.is_empty() {
        let fresh = CrdtDoc::from_text(text);
        let frame = fresh.encode_update();
        (frame.clone(), vec![frame], fresh.state_vector())
    } else {
        let before = rebuild_doc(&old_frames)?;
        let mut staged = before.fork();
        let length = staged.text().chars().count();
        staged
            .replace(0, length, text)
            .map_err(|error| CloudError::Storage(format!("导入覆盖正文失败：{error}")))?;
        // encode_diff 以覆盖前的状态向量为基准，应用后旧文本会被删除而非保留。
        let frame = staged
            .encode_diff(&before.state_vector())
            .map_err(|error| CloudError::Storage(format!("导入差量编码失败：{error}")))?;
        let mut all = old_frames;
        all.push(frame.clone());
        (frame, all, staged.state_vector())
    };
    let new_etag = content_etag(&state_vector, &all_frames);
    context.store.append_content_frames(
        &document.doc_uuid,
        std::slice::from_ref(&frame),
        Some(&old_etag),
        &new_etag,
    )?;
    context.store.update_document(&document)?;
    Ok(document)
}

/// 写入附件字节与元数据，按哈希去重并累计去重后的引用计数。
///
/// 字节来自计划中的**非文档动作**（文档动作的 `rewritten_bytes` 是正文，绝不能
/// 当成附件）；引用次数则来自文档动作的 `asset_refs`，按 `referenced_by` 去重，
/// 不重复统计同一文档对同一附件的多次引用。
fn commit_assets(
    context: &RequestContext<'_>,
    plan: &ImportPlanData,
    space_id: &str,
) -> Result<Vec<ApiAsset>> {
    let api_space = SpaceId::new(space_id)?;
    let mut references: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for action in &plan.actions {
        if !is_document_path(&action.input_path) || action.action == ImportAction::Skip {
            continue;
        }
        for reference in &action.asset_refs {
            references
                .entry(reference.asset_hash.clone())
                .or_default()
                .insert(reference.referenced_by.clone());
        }
    }

    // 同一哈希的多个附件路径只写一次；MIME 取排序最靠前的最终路径。
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut written = Vec::new();
    for action in &plan.actions {
        if is_document_path(&action.input_path) || action.action == ImportAction::Skip {
            continue;
        }
        let hash = sha256_hex(&action.rewritten_bytes);
        if !done.insert(hash.clone()) {
            continue;
        }
        let existing = context.store.asset_by_hash(&hash)?;
        // 哈希是全局键：若已被别的空间占用，拒绝导入以免把对方附件的归属改掉。
        if let Some(asset) = &existing
            && asset.space_id != api_space
        {
            return Err(CloudError::Conflict(
                "附件哈希已被其他知识库占用".to_owned(),
            ));
        }
        if existing.is_none() {
            let asset = ApiAsset {
                asset_hash: hash.clone(),
                space_id: api_space.clone(),
                mime_type: guess_mime(&action.final_path, &action.rewritten_bytes),
                size_bytes: u64::try_from(action.rewritten_bytes.len()).unwrap_or(u64::MAX),
                ref_count: 0,
            };
            context.store.insert_asset(&asset)?;
            // 先写字节再更新计数：读请求看到计数时文件一定已经可取回。
            context.assets.put(&hash, &action.rewritten_bytes)?;
        }
        // 即使本次没有文档引用（例如孤立的附件文件），也要把它计入结果。
        let added =
            u64::try_from(references.get(&hash).map_or(0, BTreeSet::len)).unwrap_or(u64::MAX);
        let previous = existing.map_or(0, |asset| asset.ref_count);
        context
            .store
            .set_asset_ref_count(&hash, previous.saturating_add(added))?;
        written.push(
            context
                .store
                .asset_by_hash(&hash)?
                .ok_or(CloudError::NotFound)?,
        );
    }
    written.sort_by(|left, right| left.asset_hash.cmp(&right.asset_hash));
    Ok(written)
}

/// 导入端点：先鉴权再按服务端当前状态重算计划；dry-run 只返回计划且零写入。
///
/// 幂等键由 `handle_request` 统一校验与回放。正式提交忽略任何客户端缓存的计划，
/// 以提交瞬间的目标端状态为准（防 TOCTOU）；三策略均由纯 crate 决策并落到审计。
fn import_space(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let payload: ImportRequest = serde_json::from_slice(&request.body)?;
    require_role(
        context,
        &auth.user.user_id,
        payload.space_id.as_str(),
        SpaceRole::Editor,
    )?;
    if context
        .store
        .space_by_id(payload.space_id.as_str())?
        .is_none()
    {
        return Err(CloudError::NotFound);
    }

    let files = import_files(&payload)?;
    let existing_paths: Vec<String> = context
        .store
        .list_documents(payload.space_id.as_str())?
        .into_iter()
        .flat_map(|document| document.aliases)
        .collect();
    let plan = plan_import(&files, &existing_paths, payload.policy).map_err(map_import_error)?;
    if plan.total_bytes() > context.config.max_upload_bytes {
        return Err(CloudError::TooLarge(
            "导入正文与附件总字节数超过上传上限".to_owned(),
        ));
    }
    let response_plan = plan_response(&plan, payload.space_id.as_str(), payload.dry_run)?;
    if payload.dry_run {
        // 预览必须零写入：不建文档、不写附件字节、不写审计（幂等缓存由统一入口负责）。
        return Ok(HttpResponse::json(
            200,
            &serde_json::to_value(response_plan)?,
        ));
    }

    let now = now_secs();
    let mut documents = Vec::new();
    let mut skipped = Vec::new();
    for (index, action) in plan.actions.iter().enumerate() {
        if action.action == ImportAction::Skip {
            skipped.push(action.final_path.clone());
        } else if is_document_path(&action.input_path) {
            let stored = commit_document(context, payload.space_id.as_str(), action, index, now)?;
            documents.push(crate::api_bridge::document_to_api(&stored)?);
        }
    }
    let assets = commit_assets(context, &plan, payload.space_id.as_str())?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.import",
        payload.space_id.as_str(),
        request,
    );
    let result = ImportResult {
        plan: response_plan,
        documents,
        assets,
        skipped,
    };
    Ok(HttpResponse::json(200, &serde_json::to_value(result)?))
}

/// 解析单文档导出格式；非法或缺省参数一律 400，避免悄悄回退成另一种下载类型。
fn export_format(request: &HttpRequest) -> Result<ExportFormat> {
    let raw = request.query_param("format").ok_or_else(|| {
        CloudError::BadRequest("缺少 format 参数，支持 md/html/pdf/docx/epub".to_owned())
    })?;
    match raw.as_str() {
        "md" => Ok(ExportFormat::Md),
        "html" => Ok(ExportFormat::Html),
        "pdf" => Ok(ExportFormat::Pdf),
        "docx" => Ok(ExportFormat::Docx),
        "epub" => Ok(ExportFormat::Epub),
        _ => Err(CloudError::BadRequest(format!(
            "不支持的导出格式：{raw}，支持 md/html/pdf/docx/epub"
        ))),
    }
}

/// 单文档导出：从当前 CRDT 合并文本渲染，五种格式共用冻结 Content-Type。
fn export_document(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        &document.space_id,
        SpaceRole::Reader,
    )?;
    let format = export_format(request)?;
    let (frames, _) = stored_body(context.store, uuid)?;
    let text = rebuild_doc(&frames)?.text();
    // Markdown/HTML 保留字符串副本供单测与日志核对；二进制格式只走 bytes。
    let response = match format {
        ExportFormat::Md => HttpResponse::utf8_bytes(200, format.content_type(), text),
        ExportFormat::Html => HttpResponse::utf8_bytes(
            200,
            format.content_type(),
            to_html_document(&text, &document.title, None),
        ),
        ExportFormat::Pdf => {
            let bytes = to_pdf(&text)
                .map_err(|error| CloudError::Storage(format!("PDF 导出失败：{error}")))?
                .bytes;
            HttpResponse::bytes(200, format.content_type(), bytes)
        }
        ExportFormat::Docx => {
            let bytes = to_docx(&text)
                .map_err(|error| CloudError::Storage(format!("DOCX 导出失败：{error}")))?;
            HttpResponse::bytes(200, format.content_type(), bytes)
        }
        ExportFormat::Epub => {
            let bytes = to_epub(&text, &document.title)
                .map_err(|error| CloudError::Storage(format!("EPUB 导出失败：{error}")))?;
            HttpResponse::bytes(200, format.content_type(), bytes)
        }
    };
    if u64::try_from(response.bytes.len()).unwrap_or(u64::MAX) > context.config.max_upload_bytes {
        return Err(CloudError::TooLarge("导出结果超过大小上限".to_owned()));
    }
    Ok(response)
}

/// 从文件夹 ID 沿父链拼出层级路径；遇到脏数据或环时立即停止，避免导出挂死。
fn folder_path(folders: &HashMap<String, Folder>, folder_id: Option<&str>) -> String {
    let mut names = Vec::new();
    let mut cursor = folder_id;
    let mut hops = 0;
    while let Some(id) = cursor {
        if hops > 10_000 {
            return String::new();
        }
        let Some(folder) = folders.get(id) else {
            break;
        };
        names.push(folder.name.clone());
        cursor = folder.parent_id.as_deref();
        hops += 1;
    }
    names.reverse();
    names.join("/")
}

/// 整库确定性 ZIP 导出：manifest、正文与附件全部按路径排序，重复导出逐字节一致。
fn export_space(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    id: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    require_role(context, &auth.user.user_id, id, SpaceRole::Reader)?;
    if context.store.space_by_id(id)?.is_none() {
        return Err(CloudError::NotFound);
    }
    let documents = context.store.list_documents(id)?;
    let folders: HashMap<String, Folder> = context
        .store
        .list_folders(id)?
        .into_iter()
        .map(|folder| (folder.folder_id.clone(), folder))
        .collect();
    let mut manifest_documents = Vec::new();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for document in &documents {
        // 旧文档可能没有别名，用 UUID 派生可读路径，保证导出包仍可再次导入。
        let raw_path = document
            .aliases
            .first()
            .cloned()
            .unwrap_or_else(|| format!("{}.md", document.doc_uuid));
        let path = normalize_path(&raw_path).map_err(map_import_error)?;
        let (frames, _) = stored_body(context.store, &document.doc_uuid)?;
        let text = rebuild_doc(&frames)?.text();
        manifest_documents.push(ManifestDocument {
            path: path.clone(),
            doc_uuid: DocUuid::new(&document.doc_uuid)?,
            title: document.title.clone(),
            folder_path: folder_path(&folders, document.folder_id.as_deref()),
        });
        files.push((path, text.into_bytes()));
    }
    manifest_documents.sort_by(|left, right| left.path.cmp(&right.path));
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut manifest_assets = Vec::new();
    for asset in context.store.list_assets(id)? {
        let bytes = context
            .assets
            .get(&asset.asset_hash)?
            .ok_or_else(|| CloudError::Storage(format!("附件 {} 的字节缺失", asset.asset_hash)))?;
        manifest_assets.push(ManifestAsset {
            asset_hash: asset.asset_hash.clone(),
            mime_type: asset.mime_type.clone(),
            size_bytes: asset.size_bytes,
        });
        files.push((format!("assets/{}", asset.asset_hash), bytes));
    }
    let manifest = SpaceManifest {
        version: MANIFEST_VERSION,
        space_id: SpaceId::new(id)?,
        documents: manifest_documents,
        assets: manifest_assets,
    };
    let zip_bytes = build_space_zip(&manifest, &files).map_err(map_import_error)?;
    if u64::try_from(zip_bytes.len()).unwrap_or(u64::MAX) > context.config.max_upload_bytes {
        return Err(CloudError::TooLarge("导出 ZIP 超过大小上限".to_owned()));
    }
    Ok(HttpResponse::bytes(200, "application/zip", zip_bytes))
}

/// 附件下载：先按哈希找到归属空间，再做角色校验，最后才读取字节。
fn get_asset(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    hash: &str,
) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let asset = context
        .store
        .asset_by_hash(hash)?
        .ok_or(CloudError::NotFound)?;
    require_role(
        context,
        &auth.user.user_id,
        asset.space_id.as_str(),
        SpaceRole::Reader,
    )?;
    let bytes = context.assets.get(hash)?.ok_or(CloudError::NotFound)?;
    Ok(HttpResponse::bytes(200, &asset.mime_type, bytes))
}

/// 管理分享前统一做鉴权、文档存在性与空间角色校验。
///
/// 分享路由路径里没有 `space_id`，必须从文档元数据反查所属空间，不能相信请求体。
/// 已软删除的文档不再允许管理分享（恢复后链接本身仍有效，见下）。
fn authorize_share_document(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
    required: SpaceRole,
) -> Result<(Authenticated, Document)> {
    let auth = authenticate(request, context)?;
    let document = context
        .store
        .document_by_uuid(uuid)?
        .filter(|document| document.deleted_at.is_none())
        .ok_or(CloudError::NotFound)?;
    require_role(context, &auth.user.user_id, &document.space_id, required)?;
    Ok((auth, document))
}

/// 创建文档分享：明文 token 只在此响应出现一次，库里只有 SHA-256 摘要。
fn create_share(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let (auth, document) = authorize_share_document(request, context, uuid, SpaceRole::Editor)?;
    enforce_quota(
        context.store.count_shares_for_doc(uuid)?,
        context.config.max_shares_per_doc,
        "分享数",
    )?;
    // 空体按空对象处理：password/expires_at 都是可选项，缺省即无密码、不过期。
    let payload: CreateShareRequest = serde_json::from_value(json_body(request)?)?;
    let now = now_secs();
    validate_share_request(&payload, now)?;
    let token = new_share_token();
    let token_hash = hash_share_token(&token);
    let password_hash = payload.password.as_deref().map(hash_password).transpose()?;
    let link = ShareLink {
        token_hash: token_hash.clone(),
        doc_uuid: DocUuid::new(uuid)?,
        permission: SharePermission::View,
        password_hash,
        expires_at: payload.expires_at,
        revoked_at: None,
        view_count: 0,
        created_by: UserId::new(auth.user.user_id.clone())?,
    };
    context.store.insert_share(&link)?;
    // 审计只写文档 UUID：token 即使被误记进日志也会让分享链接直接失效。
    write_audit(
        context,
        Some(&auth.user.user_id),
        "share.create",
        &document.doc_uuid,
        request,
    );
    Ok(HttpResponse::json(
        201,
        &serde_json::to_value(CreatedShare { link, token })?,
    ))
}

/// 列举文档分享：每条都清空密码哈希，且 ShareLink 本身从不包含明文 token。
fn list_shares(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let (_, document) = authorize_share_document(request, context, uuid, SpaceRole::Reader)?;
    let shares = context
        .store
        .list_shares(&document.doc_uuid)?
        .into_iter()
        .map(|mut share| {
            // 密码哈希属于凭据材料，列表接口既不需要展示也不应泄露给前端。
            share.password_hash = None;
            share
        })
        .collect::<Vec<_>>();
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"shares": shares}),
    ))
}

/// 撤销文档分享：只接受 token_hash，允许重复撤销（存储层保持首次撤销时间）。
fn revoke_share(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    uuid: &str,
) -> Result<HttpResponse> {
    let (auth, document) = authorize_share_document(request, context, uuid, SpaceRole::Editor)?;
    let token_hash = request
        .query_param("token_hash")
        .filter(|hash| !hash.is_empty())
        .ok_or_else(|| CloudError::BadRequest("缺少 token_hash 参数".to_owned()))?;
    context
        .store
        .revoke_share(&document.doc_uuid, &token_hash, now_secs())?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "share.revoke",
        &document.doc_uuid,
        request,
    );
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"revoked": true}),
    ))
}

/// 所有分享 HTML 响应共用的安全头；响应头是主防线，页面内 `<meta>` 只是补充。
fn share_html_response(status: u16, html: String) -> HttpResponse {
    let mut response = HttpResponse::utf8_bytes(status, "text/html; charset=utf-8", html);
    response
        .headers
        .push(("Content-Security-Policy".to_owned(), SHARE_CSP.to_owned()));
    response
        .headers
        .push(("X-Robots-Tag".to_owned(), "noindex, nofollow".to_owned()));
    response.headers.push((
        "Cache-Control".to_owned(),
        "private, no-store, max-age=0".to_owned(),
    ));
    response
        .headers
        .push(("Referrer-Policy".to_owned(), "no-referrer".to_owned()));
    response
        .headers
        .push(("X-Content-Type-Options".to_owned(), "nosniff".to_owned()));
    response
}

/// 已撤销/过期的分享返回 HTML 410 页而不是 JSON 错误，仍带同一套安全头。
fn gone_share_response() -> HttpResponse {
    share_html_response(410, render_gone_page())
}

/// 从 `Cookie` 头里取 `mz_share` 的值；只解析简单的 `name=value; ...` 形式。
fn share_cookie_value(header: &str) -> Option<&str> {
    header.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name == "mz_share").then_some(value.trim())
    })
}

/// 读取 `application/x-www-form-urlencoded` 的一个字段。
///
/// 最小解码只处理 `%XX` 与 `+`（空格）：浏览器原生表单不会发送 multipart，也不声明
/// charset 参数；不做 HTML 解析、不解释 `;`，避免把表单语法误当成密码内容。
fn form_field(body: &[u8], field: &str) -> Option<String> {
    let raw = std::str::from_utf8(body).ok()?;
    raw.split('&').find_map(|part| {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        (percent_decode(name) == field).then(|| percent_decode(value))
    })
}

/// 成功渲染正文页：每次都重新读当前合并文本，不缓存、不绑定 revision。
fn render_document_share(
    context: &RequestContext<'_>,
    document: &Document,
    share: &ShareLink,
    set_cookie: Option<String>,
) -> Result<HttpResponse> {
    let (frames, _) = stored_body(context.store, &document.doc_uuid)?;
    let text = rebuild_doc(&frames)?.text();
    let mut response = share_html_response(200, render_share_page(&document.title, &text));
    if let Some(cookie) = set_cookie {
        response.headers.push(("Set-Cookie".to_owned(), cookie));
    }
    // 只在真正展示正文时计数；密码表单和 410 页面不算一次浏览。
    context.store.increment_share_view(&share.token_hash)?;
    Ok(response)
}

/// 公开分享页 `GET/POST /s/{token}` 的公共流程。
///
/// 密码 cookie 无服务端会话：值为 `token_hash.SHA256(secret‖token_hash‖password_hash)`，
/// 每次请求都用库里的当前哈希重算，撤销、过期、改密立即生效。
fn serve_share(
    request: &HttpRequest,
    context: &RequestContext<'_>,
    token: &str,
) -> Result<HttpResponse> {
    let share_token = ShareToken::new(token)?;
    let token_hash = hash_share_token(share_token.as_str());
    let now = now_secs();
    let Some(share) = context.store.share_by_hash(&token_hash)? else {
        // 未知 token 与失效链接分开：未知一律 404，不泄露曾经存在与否。
        return Err(CloudError::NotFound);
    };
    if !share.is_active_at(now) {
        return Ok(gone_share_response());
    }
    let Some(document) = context
        .store
        .document_by_uuid(share.doc_uuid.as_str())?
        .filter(|document| document.deleted_at.is_none())
    else {
        return Ok(gone_share_response());
    };

    let secret = context.config.share_secret.as_bytes();
    let cookie = request
        .header("cookie")
        .and_then(share_cookie_value)
        .map(str::to_owned);
    let password_hash = share.password_hash.as_deref();
    let unlocked = match password_hash {
        None => true,
        Some(hash) => cookie
            .as_deref()
            .is_some_and(|value| password_cookie_matches(&share.token_hash, hash, secret, value)),
    };
    if unlocked {
        return render_document_share(context, &document, &share, None);
    }
    if request.method.eq_ignore_ascii_case("POST") {
        let supplied = form_field(&request.body, "password").unwrap_or_default();
        if let Some(hash) = password_hash
            && verify_password(&supplied, hash)
        {
            let value = password_cookie_value(&share.token_hash, hash, secret);
            let cookie = format!(
                "mz_share={value}; HttpOnly; SameSite=Strict; Path=/s/{}; Max-Age={SHARE_COOKIE_MAX_AGE}",
                share_token.as_str()
            );
            return render_document_share(context, &document, &share, Some(cookie));
        }
        return Ok(share_html_response(
            200,
            render_password_form(share_token.as_str(), true),
        ));
    }
    Ok(share_html_response(
        200,
        render_password_form(share_token.as_str(), false),
    ))
}

/// 把解耦响应写回 tiny_http；请求体按配置上限截断，避免内存耗尽。
pub fn serve(config: Config, store: Box<dyn CloudStore>) -> Result<()> {
    // 附件字节后端与元数据后端同源选择：内存模式整体可自测，生产模式落盘
    // 到 data_dir/assets，重启后字节仍在（元数据表也由 Postgres 持久化）。
    let assets: Box<dyn AssetStore> = if config.store_backend == "memory" {
        Box::new(MemoryAssets::new())
    } else {
        Box::new(FsAssets::new(
            PathBuf::from(&config.data_dir).join("assets"),
        ))
    };
    let server =
        Server::http(&config.bind).map_err(|error| CloudError::Storage(error.to_string()))?;
    for mut incoming in server.incoming_requests() {
        let mut headers: Vec<(String, String)> = incoming
            .headers()
            .iter()
            .map(|header| {
                (
                    header.field.as_str().as_str().to_owned(),
                    header.value.as_str().to_owned(),
                )
            })
            .collect();
        // 未认证请求的限流身份依赖 IP：反代应显式写入 X-Real-Ip，
        // 直连时由 tiny_http 的 socket 地址兜底，避免所有访客共用 anonymous 桶。
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-real-ip"))
            && let Some(address) = incoming.remote_addr()
        {
            headers.push(("x-real-ip".to_owned(), address.ip().to_string()));
        }
        let mut bytes = Vec::new();
        let limit = config.max_upload_bytes.saturating_add(1);
        let _ = incoming.as_reader().take(limit).read_to_end(&mut bytes);
        let response = if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > config.max_upload_bytes {
            HttpResponse::error(&CloudError::TooLarge("请求体超过上传上限".to_owned()))
        } else {
            let request = HttpRequest::new(
                incoming.method().as_str(),
                incoming.url(),
                &headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect::<Vec<_>>(),
                bytes,
            );
            let context = RequestContext {
                config: &config,
                store: store.as_ref(),
                assets: assets.as_ref(),
            };
            handle_request(&request, &context)
        };
        let mut tiny = Response::from_data(response.bytes).with_status_code(response.status);
        if let Ok(header) =
            Header::from_bytes(b"Content-Type".as_slice(), response.content_type.as_bytes())
        {
            tiny.add_header(header);
        }
        // 分享页的 CSP / noindex / no-store 等头必须真正写回 socket，
        // 只在 `HttpResponse.headers` 里存在而不发送等于没有安全边界。
        for (name, value) in &response.headers {
            if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                tiny.add_header(header);
            }
        }
        if incoming.respond(tiny).is_err() {
            // 客户端提前断开无需中断服务，下一请求继续处理。
            continue;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Config, HttpRequest, HttpResponse, RequestContext, handle_request};
    use crate::assets::{AssetStore, MemoryAssets};
    use crate::model::{SpaceRole, new_id, now_secs};
    use crate::store::{CloudStore, InMemoryCloudStore};
    use mazha_cloud_api::{
        ConflictPolicy, ContentUpdate, DocBody, DocUuid, ExportFormat, ImportEntry,
        ImportPlanResponse, ImportRequest, ImportResult, MANIFEST_VERSION, MAX_CONTENT_FRAME_BYTES,
        SpaceId, content_etag, encode_import_bytes, encode_state_vector_param,
    };
    use mazha_cloud_import::{parse_space_zip, sha256_hex};
    use mazha_crdt::CrdtDoc;
    use serde_json::{Value, json};

    // 每个测试线程独立持有一个附件后端，让同一用例内多次请求共享字节；
    // 内容寻址保证不同用例即使复用同一哈希也读到相同字节，不会互相污染。
    std::thread_local! {
        static TEST_ASSETS: MemoryAssets = MemoryAssets::new();
    }

    /// 在测试线程自己的附件后端上同步执行路由，避免把生命周期泄漏到测试外。
    fn with_test_assets<R>(action: impl FnOnce(&dyn AssetStore) -> R) -> R {
        TEST_ASSETS.with(|assets| action(assets))
    }

    /// 测试配置：可选开放注册、可选托管标记，均不依赖进程环境。
    fn test_config(registration: bool, hosted: bool) -> Config {
        Config::from_pairs([
            (
                "MAZHA_CLOUD_REGISTRATION_ENABLED",
                if registration { "true" } else { "false" },
            ),
            ("MAZHA_CLOUD_HOSTED", if hosted { "true" } else { "false" }),
        ])
    }

    /// 唯一幂等键，避免测试间互相命中回放缓存。
    fn fresh_key(tag: &str) -> String {
        format!("{tag}-{}", new_id())
    }

    /// 发起写请求（带幂等键与可选 Bearer）。
    fn call_write(
        store: &InMemoryCloudStore,
        config: &Config,
        method: &str,
        path: &str,
        key: &str,
        token: Option<&str>,
        body: Value,
    ) -> HttpResponse {
        let auth_header = token.map(|value| format!("Bearer {value}"));
        let mut headers: Vec<(&str, &str)> = vec![("Idempotency-Key", key)];
        if let Some(header) = auth_header.as_deref() {
            headers.push(("Authorization", header));
        }
        let request = HttpRequest::new(method, path, &headers, body.to_string());
        with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config,
                    store,
                    assets,
                },
            )
        })
    }

    /// 发起读请求（无需幂等键）。
    fn call_read(
        store: &InMemoryCloudStore,
        config: &Config,
        path: &str,
        token: Option<&str>,
    ) -> HttpResponse {
        let auth_header = token.map(|value| format!("Bearer {value}"));
        let headers: Vec<(&str, &str)> = auth_header
            .as_deref()
            .map(|header| vec![("Authorization", header)])
            .unwrap_or_default();
        let request = HttpRequest::new("GET", path, &headers, "");
        with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config,
                    store,
                    assets,
                },
            )
        })
    }

    /// 注册并登录，返回 session token；首个用户自动成为管理员。
    fn register_and_login(store: &InMemoryCloudStore, config: &Config, username: &str) -> String {
        let registered = call_write(
            store,
            config,
            "POST",
            "/api/v1/auth/register",
            &fresh_key("register"),
            None,
            json!({"username": username, "password": "password-123"}),
        );
        assert_eq!(registered.status, 201);
        let logged_in = call_write(
            store,
            config,
            "POST",
            "/api/v1/auth/login",
            &fresh_key("login"),
            None,
            json!({"username": username, "password": "password-123"}),
        );
        assert_eq!(logged_in.status, 200);
        logged_in.body_json().unwrap()["token"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// 创建知识库并返回 space_id。
    fn create_space(
        store: &InMemoryCloudStore,
        config: &Config,
        token: &str,
        slug: &str,
    ) -> String {
        let response = call_write(
            store,
            config,
            "POST",
            "/api/v1/spaces",
            &fresh_key("space"),
            Some(token),
            json!({"name": slug, "slug": slug}),
        );
        assert_eq!(response.status, 201, "{}", response.body);
        response.body_json().unwrap()["space_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// 实例发现必须返回冻结字段，hosted 仅做展示。
    #[test]
    fn instance_discovery_and_healthz() {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, true);
        let request = HttpRequest::new("GET", "/api/v1/instance", &[], "");
        let response = with_test_assets(|assets| {
            let context = RequestContext {
                config: &config,
                store: &store,
                assets,
            };
            handle_request(&request, &context)
        });
        assert_eq!(response.status, 200);
        let body = response.body_json().unwrap();
        assert_eq!(body["content_protocol"], "mazha-cloud/1");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["hosted"], true);
        assert_eq!(body["registration_enabled"], true);
        assert_eq!(body["max_upload_bytes"], config.max_upload_bytes);
        let capabilities = body["capabilities"].as_array().unwrap();
        for capability in ["content", "import", "export", "assets"] {
            assert!(
                capabilities.iter().any(|item| item == capability),
                "实例发现缺少能力 {capability}"
            );
        }
        let health_request = HttpRequest::new("GET", "/healthz", &[], "");
        let health = with_test_assets(|assets| {
            let context = RequestContext {
                config: &config,
                store: &store,
                assets,
            };
            handle_request(&health_request, &context)
        });
        assert_eq!(health.status, 200);
        assert_eq!(health.body_json().unwrap()["status"], "ok");
    }

    /// 路径分段与中文查询串解码（CJK 搜索入口）。
    #[test]
    fn route_parsing_decodes_query() {
        let request = HttpRequest::new(
            "GET",
            "/api/v1/search?q=%E4%B8%AD%E6%96%87+%E6%90%9C%E7%B4%A2&space=abc",
            &[],
            "",
        );
        assert_eq!(request.path(), "/api/v1/search");
        assert_eq!(request.segments(), vec!["api", "v1", "search"]);
        assert_eq!(request.query_param("q").unwrap(), "中文 搜索");
        assert_eq!(request.query_param("space").unwrap(), "abc");
    }

    /// 所有写接口必须携带 Idempotency-Key。
    #[test]
    fn writes_require_idempotency_key() {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, false);
        let request = HttpRequest::new(
            "POST",
            "/api/v1/auth/register",
            &[],
            json!({"username": "alice", "password": "password-123"}).to_string(),
        );
        let response = with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config: &config,
                    store: &store,
                    assets,
                },
            )
        });
        assert_eq!(response.status, 400);
        let body = response.body_json().unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Idempotency-Key")
        );
        assert_eq!(store.count_users().unwrap(), 0);
    }

    /// 同一幂等键重放返回原响应且不重复建库。
    #[test]
    fn idempotent_replay_does_not_duplicate_space() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let key = fresh_key("same-space");
        let body = json!({"name": "知识库", "slug": "notes"});
        let first = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/spaces",
            &key,
            Some(&token),
            body.clone(),
        );
        let second = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/spaces",
            &key,
            Some(&token),
            body,
        );
        assert_eq!(first.status, 201);
        assert_eq!(second.status, 201);
        assert_eq!(
            first.body_json().unwrap()["space_id"],
            second.body_json().unwrap()["space_id"]
        );
        let spaces = call_read(&store, &config, "/api/v1/spaces", Some(&token));
        assert_eq!(
            spaces.body_json().unwrap()["spaces"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    /// 密码/token 不明文落库，首个账号为管理员。
    #[test]
    fn local_account_stores_hashes_only() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let user = store.user_by_username("alice").unwrap().unwrap();
        assert!(user.is_admin);
        assert!(!user.password_hash.contains("password-123"));
        assert!(user.password_hash.starts_with("$argon2"));
        let credentials = store.list_credentials(&user.user_id).unwrap();
        assert_eq!(credentials.len(), 1);
        assert_ne!(credentials[0].token_hash, token);
        assert!(!credentials[0].token_hash.contains(&token));
    }

    /// 注册开关：首个管理员可引导，后续用户受开关控制。
    #[test]
    fn registration_switch_blocks_later_users() {
        let store = InMemoryCloudStore::new();
        let closed = test_config(false, false);
        register_and_login(&store, &closed, "alice");
        let blocked = call_write(
            &store,
            &closed,
            "POST",
            "/api/v1/auth/register",
            &fresh_key("blocked"),
            None,
            json!({"username": "bob", "password": "password-123"}),
        );
        assert_eq!(blocked.status, 403);
        assert_eq!(blocked.body_json().unwrap()["error"]["message"], "权限不足");
        let open = test_config(true, false);
        let allowed = call_write(
            &store,
            &open,
            "POST",
            "/api/v1/auth/register",
            &fresh_key("allowed"),
            None,
            json!({"username": "bob", "password": "password-123"}),
        );
        assert_eq!(allowed.status, 201);
        assert_eq!(allowed.body_json().unwrap()["is_admin"], false);
    }

    /// 设备授权码：浏览器确认后换 device token，短码一次性失效。
    #[test]
    fn device_authorization_flow() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let code_response = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/device/code",
            &fresh_key("code"),
            None,
            json!({"client_name": "Mazha Desktop"}),
        );
        assert_eq!(code_response.status, 200);
        let code = code_response.body_json().unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(code.len(), 6);
        assert!(
            code_response.body_json().unwrap()["verification_uri"]
                .as_str()
                .unwrap()
                .contains(&code)
        );
        let unconfirmed = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/device/token",
            &fresh_key("early"),
            None,
            json!({"code": code}),
        );
        assert_eq!(unconfirmed.status, 409);
        let confirmed = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/device/confirm",
            &fresh_key("confirm"),
            Some(&token),
            json!({"code": code}),
        );
        assert_eq!(confirmed.status, 200);
        let exchanged = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/device/token",
            &fresh_key("exchange"),
            None,
            json!({"code": code}),
        );
        assert_eq!(exchanged.status, 200);
        let device_token = exchanged.body_json().unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(exchanged.body_json().unwrap()["kind"], "device");
        let replay = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/device/token",
            &fresh_key("replay"),
            None,
            json!({"code": code}),
        );
        assert_eq!(replay.status, 401);
        let spaces = call_read(&store, &config, "/api/v1/spaces", Some(&device_token));
        assert_eq!(spaces.status, 200);
    }

    /// PAT 明文只返回一次，存储里只有摘要。
    #[test]
    fn pat_token_is_returned_once_only() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let response = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/pats",
            &fresh_key("pat"),
            Some(&token),
            json!({"name": "cli", "scopes": ["spaces:read"]}),
        );
        assert_eq!(response.status, 201);
        let pat = response.body_json().unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let credentials = store
            .list_credentials(&store.user_by_username("alice").unwrap().unwrap().user_id)
            .unwrap();
        assert!(
            credentials
                .iter()
                .all(|credential| credential.token_hash != pat)
        );
        assert!(
            credentials
                .iter()
                .any(|credential| credential.token_hash.len() == 64)
        );
    }

    /// 角色由服务端强制；403 文案对存在/不存在的私有库完全一致。
    #[test]
    fn roles_are_enforced_and_forbidden_is_opaque() {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, false);
        let admin_token = register_and_login(&store, &config, "alice");
        let bob_token = register_and_login(&store, &config, "bob");
        let space_id = create_space(&store, &config, &admin_token, "private-notes");
        let forbidden_existing = call_read(
            &store,
            &config,
            &format!("/api/v1/spaces/{space_id}"),
            Some(&bob_token),
        );
        let forbidden_missing = call_read(
            &store,
            &config,
            "/api/v1/spaces/does-not-exist",
            Some(&bob_token),
        );
        assert_eq!(forbidden_existing.status, 403);
        assert_eq!(forbidden_missing.status, 403);
        assert_eq!(forbidden_existing.body, forbidden_missing.body);
        assert_eq!(
            forbidden_existing.body_json().unwrap()["error"]["code"],
            "forbidden"
        );
        store
            .set_member_role(
                &space_id,
                &store.user_by_username("bob").unwrap().unwrap().user_id,
                SpaceRole::Reader,
            )
            .unwrap();
        assert_eq!(
            call_read(
                &store,
                &config,
                &format!("/api/v1/spaces/{space_id}"),
                Some(&bob_token)
            )
            .status,
            200
        );
        let reader_write = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/folders"),
            &fresh_key("reader-write"),
            Some(&bob_token),
            json!({"name": "不该创建"}),
        );
        assert_eq!(reader_write.status, 403);
        let bob_id = store.user_by_username("bob").unwrap().unwrap().user_id;
        store
            .set_member_role(&space_id, &bob_id, SpaceRole::Editor)
            .unwrap();
        assert_eq!(
            call_write(
                &store,
                &config,
                "POST",
                &format!("/api/v1/spaces/{space_id}/folders"),
                &fresh_key("editor-write"),
                Some(&bob_token),
                json!({"name": "允许创建"}),
            )
            .status,
            201
        );
        assert_eq!(
            call_write(
                &store,
                &config,
                "DELETE",
                &format!("/api/v1/spaces/{space_id}"),
                &fresh_key("editor-delete"),
                Some(&bob_token),
                json!({}),
            )
            .status,
            403
        );
        assert_eq!(
            call_write(
                &store,
                &config,
                "POST",
                &format!("/api/v1/spaces/{space_id}/members"),
                &fresh_key("editor-member"),
                Some(&bob_token),
                json!({"user_id": bob_id, "role": "reader"}),
            )
            .status,
            403
        );
    }

    /// 多级文件夹 CRUD、改名、排序与移动防环。
    #[test]
    fn folder_tree_crud_and_cycle_prevention() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let space_id = create_space(&store, &config, &token, "folders");
        let make = |name: &str, parent: Option<&str>, order: i32, key: &str| {
            call_write(
                &store,
                &config,
                "POST",
                &format!("/api/v1/spaces/{space_id}/folders"),
                key,
                Some(&token),
                json!({"name": name, "parent_id": parent, "sort_order": order}),
            )
        };
        let root = make("根目录", None, 0, &fresh_key("root"));
        let root_id = root.body_json().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let child = make("子目录", Some(&root_id), 1, &fresh_key("child"));
        let child_id = child.body_json().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let grand = make("孙目录", Some(&child_id), 2, &fresh_key("grand"));
        let grand_id = grand.body_json().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(store.list_folders(&space_id).unwrap().len(), 3);
        let renamed = call_write(
            &store,
            &config,
            "PATCH",
            &format!("/api/v1/folders/{child_id}"),
            &fresh_key("rename"),
            Some(&token),
            json!({"name": "改名子目录", "sort_order": 9}),
        );
        assert_eq!(renamed.status, 200);
        assert_eq!(renamed.body_json().unwrap()["name"], "改名子目录");
        assert_eq!(renamed.body_json().unwrap()["sort_order"], 9);
        let cycle = call_write(
            &store,
            &config,
            "PATCH",
            &format!("/api/v1/folders/{root_id}/move"),
            &fresh_key("cycle"),
            Some(&token),
            json!({"parent_id": grand_id}),
        );
        assert_eq!(cycle.status, 409);
        assert!(
            cycle.body_json().unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("自身")
        );
        let moved = call_write(
            &store,
            &config,
            "PATCH",
            &format!("/api/v1/folders/{child_id}/move"),
            &fresh_key("move"),
            Some(&token),
            json!({"parent_id": null}),
        );
        assert_eq!(moved.status, 200);
        assert_eq!(moved.body_json().unwrap()["parent_id"], Value::Null);
        let deleted = call_write(
            &store,
            &config,
            "DELETE",
            &format!("/api/v1/folders/{root_id}"),
            &fresh_key("delete-root"),
            Some(&token),
            json!({}),
        );
        assert_eq!(deleted.status, 200);
        assert_eq!(store.list_folders(&space_id).unwrap().len(), 2);
    }

    /// 文档改名不重建 UUID，搜索按权限过滤，软删除进回收站。
    #[test]
    fn document_rename_search_and_soft_delete() {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, false);
        let admin_token = register_and_login(&store, &config, "alice");
        register_and_login(&store, &config, "bob");
        let bob_token = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/auth/login",
            &fresh_key("bob-login"),
            None,
            json!({"username": "bob", "password": "password-123"}),
        )
        .body_json()
        .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let space_id = create_space(&store, &config, &admin_token, "docs");
        let created = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("doc"),
            Some(&admin_token),
            json!({"title": "原始标题", "aliases": ["别名甲"]}),
        );
        assert_eq!(created.status, 201);
        let uuid = created.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let patched = call_write(
            &store,
            &config,
            "PATCH",
            &format!("/api/v1/spaces/{space_id}/docs/{uuid}"),
            &fresh_key("rename-doc"),
            Some(&admin_token),
            json!({"title": "中文搜索标题"}),
        );
        let patched_body = patched.body_json().unwrap();
        assert_eq!(patched_body["doc_uuid"], uuid);
        assert_eq!(patched_body["revision"], 1);
        assert_eq!(patched_body["title"], "中文搜索标题");
        let search = call_read(
            &store,
            &config,
            "/api/v1/search?q=%E4%B8%AD%E6%96%87",
            Some(&admin_token),
        );
        assert_eq!(search.status, 200);
        assert_eq!(
            search.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let outsider = call_read(
            &store,
            &config,
            "/api/v1/search?q=%E4%B8%AD%E6%96%87",
            Some(&bob_token),
        );
        assert_eq!(
            outsider.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let deleted = call_write(
            &store,
            &config,
            "DELETE",
            &format!("/api/v1/docs/{uuid}"),
            &fresh_key("delete-doc"),
            Some(&admin_token),
            json!({}),
        );
        assert_eq!(deleted.status, 200);
        assert!(
            store
                .document_by_uuid(&uuid)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_some()
        );
        let after = call_read(
            &store,
            &config,
            "/api/v1/search?q=%E4%B8%AD%E6%96%87",
            Some(&admin_token),
        );
        assert_eq!(
            after.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    /// 审计写入动作与目标，且绝不记录 token 明文。
    #[test]
    fn audit_records_writes_without_token() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let space_id = create_space(&store, &config, &token, "audit");
        let entries = store.list_audit(50).unwrap();
        assert!(entries.iter().any(|entry| entry.action == "account.login"));
        assert!(
            entries
                .iter()
                .any(|entry| entry.action == "space.create" && entry.target_id == space_id)
        );
        let serialized = serde_json::to_string(&entries).unwrap();
        assert!(!serialized.contains(&token));
        assert!(!serialized.contains("password-123"));
    }

    /// 认证失败与坏 JSON 的固定映射。
    #[test]
    fn unauthorized_and_bad_json_mapping() {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, false);
        let no_auth = call_read(&store, &config, "/api/v1/spaces", None);
        assert_eq!(no_auth.status, 401);
        assert_eq!(
            no_auth.body_json().unwrap()["error"]["code"],
            "unauthorized"
        );
        let bad_token = call_read(&store, &config, "/api/v1/spaces", Some("not-a-real-token"));
        assert_eq!(bad_token.status, 401);
        let token = register_and_login(&store, &config, "alice");
        let request = HttpRequest::new(
            "POST",
            "/api/v1/spaces",
            &[
                ("Idempotency-Key", "bad-json"),
                ("Authorization", &format!("Bearer {token}")),
            ],
            "{ broken json",
        );
        let response = with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config: &config,
                    store: &store,
                    assets,
                },
            )
        });
        assert_eq!(response.status, 400);
        assert_eq!(
            response.body_json().unwrap()["error"]["code"],
            "bad_request"
        );
    }

    /// PAT 的 scopes 在服务端生效：只读 PAT 可读但不可写。
    #[test]
    fn pat_scopes_are_enforced_server_side() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let pat = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/pats",
            &fresh_key("read-only-pat"),
            Some(&token),
            json!({"name": "readonly", "scopes": ["spaces:read"]}),
        );
        let pat_token = pat.body_json().unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            call_read(&store, &config, "/api/v1/spaces", Some(&pat_token)).status,
            200
        );
        let blocked = call_write(
            &store,
            &config,
            "POST",
            "/api/v1/spaces",
            &fresh_key("pat-write"),
            Some(&pat_token),
            json!({"name": "越权", "slug": "forbidden"}),
        );
        assert_eq!(blocked.status, 403);
        assert_eq!(blocked.body_json().unwrap()["error"]["message"], "权限不足");
    }

    /// 契约中的 /spaces/{id}/folders/{folder_id} 子路径与 /folders/{id} 等价。
    #[test]
    fn space_scoped_folder_paths_work() {
        let store = InMemoryCloudStore::new();
        let config = test_config(false, false);
        let token = register_and_login(&store, &config, "alice");
        let space_id = create_space(&store, &config, &token, "alias");
        let created = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/folders"),
            &fresh_key("alias-folder"),
            Some(&token),
            json!({"name": "别名路径"}),
        );
        let folder_id = created.body_json().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = format!("/api/v1/spaces/{space_id}/folders/{folder_id}");
        assert_eq!(call_read(&store, &config, &path, Some(&token)).status, 200);
        let renamed = call_write(
            &store,
            &config,
            "PATCH",
            &path,
            &fresh_key("alias-rename"),
            Some(&token),
            json!({"name": "改名成功"}),
        );
        assert_eq!(renamed.body_json().unwrap()["name"], "改名成功");
        assert_eq!(
            call_write(
                &store,
                &config,
                "DELETE",
                &path,
                &fresh_key("alias-delete"),
                Some(&token),
                json!({}),
            )
            .status,
            200
        );
    }

    /// 内容测试夹具：注册所有者、建空间与空文档，返回可直接调用的编辑 token。
    struct ContentFixture {
        /// 与路由共享的内存存储。
        store: InMemoryCloudStore,
        /// 不依赖进程环境的配置。
        config: Config,
        /// 文档所有者的 session token。
        token: String,
        /// 新创建的空文档 UUID。
        uuid: String,
    }

    /// 构造内容协议测试夹具，并确认建文档时正文行已初始化为空。
    fn content_fixture() -> ContentFixture {
        let store = InMemoryCloudStore::new();
        // 夹具允许注册第二个用户，便于越权用例验证 403 不泄露正文。
        let config = test_config(true, false);
        let token = register_and_login(&store, &config, "owner");
        let space_id = create_space(&store, &config, &token, "content-space");
        let created = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("content-doc"),
            Some(&token),
            json!({"title": "正文测试"}),
        );
        assert_eq!(created.status, 201, "{}", created.body);
        let uuid = created.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let (frames, etag) = store.content_frames(&uuid).unwrap().unwrap();
        assert!(frames.is_empty(), "新文档不应带历史帧");
        assert_eq!(
            etag,
            content_etag(&[], &[]),
            "空正文必须用冻结算法计算 etag"
        );
        ContentFixture {
            store,
            config,
            token,
            uuid,
        }
    }

    /// 在本地 CRDT 上追加一段文本，返回本次增量帧与编辑前的状态向量。
    fn push_frame(doc: &mut CrdtDoc, chunk: &str) -> (Vec<u8>, Vec<u8>) {
        let base = doc.state_vector();
        doc.push(chunk).expect("本地插入应成功");
        let frame = doc.encode_diff(&base).expect("本地差量应可编码");
        (frame, base)
    }

    /// 用冻结的 ContentUpdate 序列化请求体，避免测试手写字段遗漏 base_state_vector。
    fn post_content_request(
        fixture: &ContentFixture,
        frames: Vec<Vec<u8>>,
        base: Option<Vec<u8>>,
        key: &str,
    ) -> HttpResponse {
        let update = ContentUpdate {
            update_frames: frames,
            base_state_vector: base,
            summary: None,
        };
        let body = serde_json::to_value(update).expect("ContentUpdate 必须可序列化");
        call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/content", fixture.uuid),
            key,
            Some(&fixture.token),
            body,
        )
    }

    /// 读取正文，`since` 为已编码的 base64url 状态向量。
    fn get_content_request(fixture: &ContentFixture, since: Option<&str>) -> HttpResponse {
        let path = match since {
            Some(param) => format!("/api/v1/docs/{}/content?since={param}", fixture.uuid),
            None => format!("/api/v1/docs/{}/content", fixture.uuid),
        };
        call_read(&fixture.store, &fixture.config, &path, Some(&fixture.token))
    }

    /// 把响应解析为冻结的 DocBody，验证与客户端模型没有字段漂移。
    fn parse_body(response: &HttpResponse) -> DocBody {
        serde_json::from_str(&response.body).expect("响应必须可解析为 DocBody")
    }

    /// 从帧数组还原文档，用于验证 CJK/CRLF 在传输后逐字保真。
    fn decode_frames(frames: &[Vec<u8>]) -> CrdtDoc {
        let mut doc = CrdtDoc::new();
        for frame in frames {
            doc.apply_update(frame).expect("响应帧必须可解码");
        }
        doc
    }

    /// 全量拉取与 since 增量都要保留中文、CRLF 和帧顺序；etag 不随拉取方式变化。
    #[test]
    fn content_full_and_since_incremental_preserve_cjk_crlf() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, _empty_sv) = push_frame(&mut local, "# 标题\r\n中文段落\r\n");
        let created = post_content_request(
            &fixture,
            vec![first.clone()],
            None,
            &fresh_key("content-first"),
        );
        assert_eq!(created.status, 200, "{}", created.body);
        assert_eq!(parse_body(&created).update_frames, vec![first.clone()]);

        let (second, before_second) = push_frame(&mut local, "第二行：中文与 CRLF\r\n");
        let appended = post_content_request(
            &fixture,
            vec![second.clone()],
            Some(before_second.clone()),
            &fresh_key("content-second"),
        );
        assert_eq!(appended.status, 200, "{}", appended.body);

        let full = parse_body(&get_content_request(&fixture, None));
        let expected = "# 标题\r\n中文段落\r\n第二行：中文与 CRLF\r\n";
        assert_eq!(full.doc_uuid.as_str(), fixture.uuid);
        assert_eq!(decode_frames(&full.update_frames).text(), expected);
        assert_eq!(full.state_vector, local.state_vector());

        let since = encode_state_vector_param(&before_second);
        let incremental = parse_body(&get_content_request(&fixture, Some(&since)));
        assert_eq!(incremental.update_frames, vec![second.clone()]);
        assert_eq!(
            incremental.etag, full.etag,
            "etag 描述服务端状态而非拉取方式"
        );
        let mut merged = decode_frames(&[first]);
        merged
            .apply_update(&incremental.update_frames[0])
            .expect("增量帧应可应用");
        assert_eq!(merged.text(), expected);
    }

    /// 坏帧与合法帧同批提交时整批 400，帧数组与 etag 一律零改动。
    #[test]
    fn bad_frame_rejects_whole_batch_without_store_changes() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, _) = push_frame(&mut local, "先写入的中文\r\n");
        assert_eq!(
            post_content_request(
                &fixture,
                vec![first.clone()],
                None,
                &fresh_key("valid-first")
            )
            .status,
            200
        );
        let (valid, _) = push_frame(&mut local, "同批的合法帧\r\n");
        let before = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let audit_count = fixture.store.list_audit(100).unwrap().len();
        let rejected = post_content_request(
            &fixture,
            vec![valid, vec![0xff, 0xff, 0xff, 0xff]],
            None,
            &fresh_key("bad-batch"),
        );
        assert_eq!(rejected.status, 400, "{}", rejected.body);
        assert_eq!(
            rejected.body_json().unwrap()["error"]["code"],
            "bad_request"
        );
        assert!(
            rejected.body_json().unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("第 2 帧")
        );
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap(),
            before,
            "坏帧不得写入任何一帧，etag 也必须保持原值"
        );
        assert_eq!(
            fixture.store.list_audit(100).unwrap().len(),
            audit_count,
            "失败批次不应写审计"
        );
    }

    /// 客户端基准版本落后时返回 409，并提示先拉取、再显式确认覆盖。
    #[test]
    fn stale_base_state_vector_conflicts() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, before_first) = push_frame(&mut local, "第一版\r\n");
        assert_eq!(
            post_content_request(&fixture, vec![first], None, &fresh_key("stale-first")).status,
            200
        );
        let (second, before_second) = push_frame(&mut local, "第二版\r\n");
        assert_eq!(
            post_content_request(
                &fixture,
                vec![second],
                Some(before_second),
                &fresh_key("stale-second")
            )
            .status,
            200
        );
        let (third, _) = push_frame(&mut local, "第三版\r\n");
        let before = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let conflicted = post_content_request(
            &fixture,
            vec![third],
            Some(before_first),
            &fresh_key("stale-conflict"),
        );
        assert_eq!(conflicted.status, 409, "{}", conflicted.body);
        let message = conflicted.body_json().unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(message.contains("先拉取"), "文案应给出恢复步骤：{message}");
        assert!(message.contains("确认"), "文案应要求显式确认：{message}");
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap(),
            before
        );
    }

    /// 非法 since 参数统一 400，且不会触发存储读取之外的写操作。
    #[test]
    fn invalid_since_returns_bad_request() {
        let fixture = content_fixture();
        let invalid_base64 = get_content_request(&fixture, Some("@@@"));
        assert_eq!(invalid_base64.status, 400);
        assert!(
            invalid_base64.body_json().unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("since")
        );
        // base64url 合法但 Yjs 状态向量解码失败时同样按参数错误返回。
        let invalid_vector = encode_state_vector_param(&[0xff, 0xff]);
        let invalid_yjs = get_content_request(&fixture, Some(&invalid_vector));
        assert_eq!(invalid_yjs.status, 400, "{}", invalid_yjs.body);
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap()
                .0
                .len(),
            0
        );
    }

    /// 存储层 etag CAS 不匹配必须 409 且帧不变；匹配时才能提交。
    #[test]
    fn etag_mismatch_conflicts_at_store() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, _) = push_frame(&mut local, "首帧\r\n");
        let (second, _) = push_frame(&mut local, "次帧\r\n");
        assert_eq!(
            post_content_request(
                &fixture,
                vec![first.clone()],
                None,
                &fresh_key("etag-first")
            )
            .status,
            200
        );
        let (frames, etag) = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let mismatch = fixture.store.append_content_frames(
            &fixture.uuid,
            std::slice::from_ref(&second),
            Some("W/\"stale\""),
            "W/\"next\"",
        );
        assert!(matches!(
            mismatch,
            Err(crate::error::CloudError::Conflict(_))
        ));
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap(),
            (frames, etag.clone())
        );
        let matched = fixture.store.append_content_frames(
            &fixture.uuid,
            std::slice::from_ref(&second),
            Some(&etag),
            "W/\"committed\"",
        );
        assert!(matched.is_ok());
        let (after, current_etag) = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        assert_eq!(after, vec![first, second]);
        assert_eq!(current_etag, "W/\"committed\"");
    }

    /// 单帧超过冻结上限返回 413，空正文的 etag 不受影响。
    #[test]
    fn oversized_frame_returns_payload_too_large() {
        let fixture = content_fixture();
        let before = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let oversized = vec![vec![0x11; MAX_CONTENT_FRAME_BYTES + 1]];
        let response =
            post_content_request(&fixture, oversized, None, &fresh_key("oversized-frame"));
        assert_eq!(response.status, 413, "{}", response.body);
        assert_eq!(response.body_json().unwrap()["error"]["code"], "too_large");
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap(),
            before
        );
    }

    /// 正文端点按空间角色强制授权；403 文案固定且不泄露文档 UUID 或内容。
    #[test]
    fn content_roles_are_enforced_and_opaque() {
        let fixture = content_fixture();
        let bob = register_and_login(&fixture.store, &fixture.config, "bob");
        let path = format!("/api/v1/docs/{}/content", fixture.uuid);
        let forbidden_read = call_read(&fixture.store, &fixture.config, &path, Some(&bob));
        let forbidden_write = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &path,
            &fresh_key("bob-content"),
            Some(&bob),
            json!({"update_frames": [[1, 2, 3]]}),
        );
        assert_eq!(forbidden_read.status, 403);
        assert_eq!(forbidden_write.status, 403);
        assert_eq!(forbidden_read.body, forbidden_write.body);
        let error = forbidden_read.body_json().unwrap();
        assert_eq!(error["error"]["code"], "forbidden");
        assert_eq!(error["error"]["message"], "权限不足");
        assert!(!forbidden_read.body.contains(&fixture.uuid));
        assert_eq!(
            fixture
                .store
                .content_frames(&fixture.uuid)
                .unwrap()
                .unwrap()
                .0
                .len(),
            0
        );
    }

    /// 同幂等键回放首次响应，不会重复追加帧，也不会覆盖后续写入的结果。
    #[test]
    fn content_idempotent_replay_returns_first_response() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, _) = push_frame(&mut local, "第一次写入\r\n");
        let key = fresh_key("content-replay");
        let initial = post_content_request(&fixture, vec![first.clone()], None, &key);
        assert_eq!(initial.status, 200);
        let (second, before_second) = push_frame(&mut local, "第二次写入\r\n");
        let later = post_content_request(
            &fixture,
            vec![second.clone()],
            Some(before_second),
            &fresh_key("content-later"),
        );
        assert_eq!(later.status, 200);
        let replay = post_content_request(&fixture, vec![first], None, &key);
        assert_eq!(replay, initial, "同键回放必须与首次响应逐字一致");
        let (frames, etag) = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        assert_eq!(frames.len(), 2, "回放不得再次追加帧");
        assert_eq!(etag, parse_body(&later).etag);
    }

    /// 三批写入后，since 只返回缺失的变更（yrs 会合并成一个 v1 更新帧）。
    #[test]
    fn three_batches_incremental_returns_only_missing_frames() {
        let fixture = content_fixture();
        let mut local = CrdtDoc::new();
        let (first, _sv0) = push_frame(&mut local, "甲\r\n");
        assert_eq!(
            post_content_request(&fixture, vec![first.clone()], None, &fresh_key("batch-1")).status,
            200
        );
        let (second, sv1) = push_frame(&mut local, "乙\r\n");
        assert_eq!(
            post_content_request(
                &fixture,
                vec![second.clone()],
                Some(sv1.clone()),
                &fresh_key("batch-2")
            )
            .status,
            200
        );
        let (third, sv2) = push_frame(&mut local, "丙\r\n");
        assert_eq!(
            post_content_request(
                &fixture,
                vec![third.clone()],
                Some(sv2.clone()),
                &fresh_key("batch-3")
            )
            .status,
            200
        );

        let from_first = parse_body(&get_content_request(
            &fixture,
            Some(&encode_state_vector_param(&sv1)),
        ));
        // yrs 的 encode_diff 把第二、三批的缺失变更合并为一个 v1 帧，
        // 协议只要求「不返回客户端已有内容」，不要求保留原始分批边界。
        assert_eq!(from_first.update_frames.len(), 1);
        let from_second = parse_body(&get_content_request(
            &fixture,
            Some(&encode_state_vector_param(&sv2)),
        ));
        assert_eq!(from_second.update_frames.len(), 1);
        assert_eq!(from_first.state_vector, local.state_vector());

        let mut merged = decode_frames(std::slice::from_ref(&first));
        for frame in &from_first.update_frames {
            merged.apply_update(frame).expect("增量帧应可应用");
        }
        assert_eq!(merged.text(), local.text(), "CJK 与 CRLF 必须逐字一致");

        let mut latest = decode_frames(&[first, second]);
        latest
            .apply_update(&from_second.update_frames[0])
            .expect("最新增量帧应可应用");
        assert_eq!(latest.text(), local.text());
    }

    /// C3 导入测试夹具：拥有者 token、目标空间与同步存储。
    struct ImportFixture {
        /// 与路由共享的内存元数据存储。
        store: InMemoryCloudStore,
        /// 不依赖进程环境的配置。
        config: Config,
        /// 空间拥有者的 session token。
        token: String,
        /// 新建的目标空间 ID。
        space_id: String,
    }

    /// 构造带一个可用空间的导入夹具；注册开关打开以便同用例再建其他用户。
    fn import_fixture(slug: &str) -> ImportFixture {
        let store = InMemoryCloudStore::new();
        let config = test_config(true, false);
        let token = register_and_login(&store, &config, "alice");
        let space_id = create_space(&store, &config, &token, slug);
        ImportFixture {
            store,
            config,
            token,
            space_id,
        }
    }

    /// 构造一个导入条目，正文/ZIP 统一用冻结的 standard base64 编码。
    fn import_entry(path: &str, bytes: &[u8], doc_uuid: Option<&str>) -> ImportEntry {
        ImportEntry {
            path: path.to_owned(),
            content: encode_import_bytes(bytes),
            doc_uuid: doc_uuid
                .map(DocUuid::new)
                .transpose()
                .expect("测试 doc_uuid 必须合法"),
        }
    }

    /// 调用导入端点；幂等键由调用方显式给出，便于验证回放与零写入。
    fn call_import(fixture: &ImportFixture, request: &ImportRequest, key: &str) -> HttpResponse {
        call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            "/api/v1/import",
            key,
            Some(&fixture.token),
            serde_json::to_value(request).expect("ImportRequest 必须可序列化"),
        )
    }

    /// 直接读取存储中的合并正文，用于验证导入后没有新旧正文拼接。
    fn stored_text(store: &InMemoryCloudStore, uuid: &str) -> String {
        let (frames, _) = store.content_frames(uuid).unwrap().unwrap();
        decode_frames(&frames).text()
    }

    /// 建一篇带别名与初始正文的文档，供三种冲突策略共用。
    fn create_doc_with_body(
        store: &InMemoryCloudStore,
        config: &Config,
        token: &str,
        space_id: &str,
        path: &str,
        body: &str,
    ) -> String {
        let created = call_write(
            store,
            config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("conflict-doc"),
            Some(token),
            json!({"title": "冲突目标", "aliases": [path]}),
        );
        assert_eq!(created.status, 201, "{}", created.body);
        let uuid = created.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let update = ContentUpdate {
            update_frames: vec![CrdtDoc::from_text(body).encode_update()],
            base_state_vector: None,
            summary: Some("导入初始正文".to_owned()),
        };
        let written = call_write(
            store,
            config,
            "POST",
            &format!("/api/v1/docs/{uuid}/content"),
            &fresh_key("conflict-body"),
            Some(token),
            serde_json::to_value(update).unwrap(),
        );
        assert_eq!(written.status, 200, "{}", written.body);
        uuid
    }

    /// dry-run 只返回计划：文档、附件、审计都零写入，响应仍带冻结字段。
    #[test]
    fn import_dry_run_writes_nothing() {
        let fixture = import_fixture("dry-run-space");
        let body = "试导入\r\n";
        let request = ImportRequest {
            space_id: SpaceId::new(&fixture.space_id).unwrap(),
            dry_run: true,
            policy: ConflictPolicy::Rename,
            entries: vec![import_entry("笔记/试.md", body.as_bytes(), None)],
            zip: None,
        };
        let audit_before = fixture.store.list_audit(100).unwrap().len();
        let response = call_import(&fixture, &request, &fresh_key("import-dry-run"));
        assert_eq!(response.status, 200, "{}", response.body);
        let plan: ImportPlanResponse = serde_json::from_str(&response.body).unwrap();
        assert!(plan.dry_run);
        assert_eq!(plan.space_id.as_str(), fixture.space_id);
        assert_eq!(plan.documents.len(), 1);
        assert_eq!(plan.documents[0].path, "笔记/试.md");
        assert_eq!(plan.documents[0].action, "create");
        assert_eq!(plan.total_bytes, body.len() as u64);
        assert!(
            fixture
                .store
                .list_documents(&fixture.space_id)
                .unwrap()
                .is_empty()
        );
        assert!(
            fixture
                .store
                .list_assets(&fixture.space_id)
                .unwrap()
                .is_empty()
        );
        assert_eq!(fixture.store.list_audit(100).unwrap().len(), audit_before);
    }

    /// 两个知识库导入同名文件必须得到不同 UUID：doc_uuid 是全局唯一键，
    /// 只按路径派生会让第二个空间撞键；同时预览与正式提交仍须稳定一致。
    #[test]
    fn same_path_imports_into_two_spaces_get_distinct_uuids() {
        let fixture = import_fixture("uuid-space-a");
        let other_space = create_space(
            &fixture.store,
            &fixture.config,
            &fixture.token,
            "uuid-space-b",
        );
        let body = "同名文件\r\n";
        let make_request = |space: &str, dry_run: bool| ImportRequest {
            space_id: SpaceId::new(space).unwrap(),
            dry_run,
            policy: ConflictPolicy::Rename,
            entries: vec![import_entry("README.md", body.as_bytes(), None)],
            zip: None,
        };
        let preview_a = call_import(
            &fixture,
            &make_request(&fixture.space_id, true),
            &fresh_key("uuid-preview-a"),
        );
        assert_eq!(preview_a.status, 200, "{}", preview_a.body);
        let plan_a: ImportPlanResponse = serde_json::from_str(&preview_a.body).unwrap();
        let first = call_import(
            &fixture,
            &make_request(&fixture.space_id, false),
            &fresh_key("uuid-commit-a"),
        );
        assert_eq!(first.status, 200, "{}", first.body);
        let first_uuid = serde_json::from_str::<ImportResult>(&first.body)
            .unwrap()
            .documents[0]
            .doc_uuid
            .clone();
        assert_eq!(
            plan_a.documents[0].doc_uuid, first_uuid,
            "预览与提交的 UUID 必须一致"
        );

        let second = call_import(
            &fixture,
            &make_request(&other_space, false),
            &fresh_key("uuid-commit-b"),
        );
        assert_eq!(second.status, 200, "{}", second.body);
        let second_uuid = serde_json::from_str::<ImportResult>(&second.body)
            .unwrap()
            .documents[0]
            .doc_uuid
            .clone();
        assert_ne!(first_uuid, second_uuid, "跨空间同名文件不得共用 doc_uuid");
        assert_eq!(stored_text(&fixture.store, second_uuid.as_str()), body);
    }

    /// 导入写端点必须携带幂等键，且校验发生在鉴权与JSON解析之前。
    #[test]
    fn import_requires_idempotency_key() {
        let fixture = import_fixture("import-key-space");
        let request = HttpRequest::new(
            "POST",
            "/api/v1/import",
            &[("Authorization", &format!("Bearer {}", fixture.token))],
            json!({"space_id": fixture.space_id}).to_string(),
        );
        let response = with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config: &fixture.config,
                    store: &fixture.store,
                    assets,
                },
            )
        });
        assert_eq!(response.status, 400);
        assert!(
            response.body_json().unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Idempotency-Key")
        );
        assert!(
            fixture
                .store
                .list_documents(&fixture.space_id)
                .unwrap()
                .is_empty()
        );
    }

    /// CJK、CRLF、front-matter 与 wiki-link 必须逐字进入 CRDT 正文。
    #[test]
    fn import_preserves_cjk_crlf_front_matter_and_wiki_link() {
        let fixture = import_fixture("fidelity-space");
        let source = "---\r\ntitle: 中文标题\r\ntags: [甲, 乙]\r\n---\r\n# 标题\r\n\r\n[[wiki链接]] 与 ![图](图.png)\r\n末行\r\n";
        let request = ImportRequest {
            space_id: SpaceId::new(&fixture.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![import_entry(
                "笔记/中文.md",
                source.as_bytes(),
                Some("fidelity-uuid-甲"),
            )],
            zip: None,
        };
        let response = call_import(&fixture, &request, &fresh_key("import-fidelity"));
        assert_eq!(response.status, 200, "{}", response.body);
        let result: ImportResult = serde_json::from_str(&response.body).unwrap();
        assert_eq!(result.documents.len(), 1);
        assert_eq!(result.documents[0].doc_uuid.as_str(), "fidelity-uuid-甲");
        assert_eq!(stored_text(&fixture.store, "fidelity-uuid-甲"), source);
        let content = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/docs/fidelity-uuid-甲/content",
            Some(&fixture.token),
        );
        assert_eq!(content.status, 200);
        assert_eq!(
            decode_frames(&parse_body(&content).update_frames).text(),
            source
        );
    }

    /// 三种冲突策略都由纯 crate 决策，服务端必须按计划写入或不写。
    #[test]
    fn import_rename_skip_and_overwrite_policies() {
        let old = "旧正文\r\n";
        let new = "新正文\r\n";

        let rename = import_fixture("rename-space");
        let rename_uuid = create_doc_with_body(
            &rename.store,
            &rename.config,
            &rename.token,
            &rename.space_id,
            "README.md",
            old,
        );
        let rename_request = ImportRequest {
            space_id: SpaceId::new(&rename.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![import_entry("README.md", new.as_bytes(), None)],
            zip: None,
        };
        let renamed = call_import(&rename, &rename_request, &fresh_key("import-rename"));
        assert_eq!(renamed.status, 200, "{}", renamed.body);
        let rename_result: ImportResult = serde_json::from_str(&renamed.body).unwrap();
        assert_eq!(rename_result.plan.documents[0].action, "rename");
        assert_eq!(rename_result.plan.documents[0].path, "README-1.md");
        assert_eq!(
            rename.store.list_documents(&rename.space_id).unwrap().len(),
            2
        );
        assert_eq!(stored_text(&rename.store, &rename_uuid), old);
        let renamed_uuid = rename_result.documents[0].doc_uuid.as_str();
        assert_eq!(stored_text(&rename.store, renamed_uuid), new);

        let skip = import_fixture("skip-space");
        let skip_uuid = create_doc_with_body(
            &skip.store,
            &skip.config,
            &skip.token,
            &skip.space_id,
            "README.md",
            old,
        );
        let skip_request = ImportRequest {
            space_id: SpaceId::new(&skip.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Skip,
            entries: vec![import_entry("README.md", new.as_bytes(), None)],
            zip: None,
        };
        let skipped = call_import(&skip, &skip_request, &fresh_key("import-skip"));
        assert_eq!(skipped.status, 200, "{}", skipped.body);
        let skip_result: ImportResult = serde_json::from_str(&skipped.body).unwrap();
        assert_eq!(skip_result.skipped, vec!["README.md"]);
        assert_eq!(skip_result.plan.conflicts[0].resolution, "skip");
        assert_eq!(skip.store.list_documents(&skip.space_id).unwrap().len(), 1);
        assert_eq!(stored_text(&skip.store, &skip_uuid), old);

        let overwrite = import_fixture("overwrite-space");
        let overwrite_uuid = create_doc_with_body(
            &overwrite.store,
            &overwrite.config,
            &overwrite.token,
            &overwrite.space_id,
            "README.md",
            old,
        );
        let overwrite_request = ImportRequest {
            space_id: SpaceId::new(&overwrite.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Overwrite,
            entries: vec![import_entry(
                "README.md",
                new.as_bytes(),
                Some(&overwrite_uuid),
            )],
            zip: None,
        };
        let overwritten = call_import(
            &overwrite,
            &overwrite_request,
            &fresh_key("import-overwrite"),
        );
        assert_eq!(overwritten.status, 200, "{}", overwritten.body);
        let overwrite_result: ImportResult = serde_json::from_str(&overwritten.body).unwrap();
        assert_eq!(overwrite_result.plan.documents[0].action, "overwrite");
        assert_eq!(
            overwrite
                .store
                .list_documents(&overwrite.space_id)
                .unwrap()
                .len(),
            1
        );
        // 覆盖必须在原 CRDT 上删除旧文本，而不是把新旧正文拼接在一起。
        assert_eq!(stored_text(&overwrite.store, &overwrite_uuid), new);
    }

    /// 相对资源链接改写为 `/assets/{hash}`，附件字节可按哈希下载且引用去重。
    #[test]
    fn import_rewrites_relative_assets_and_serves_bytes() {
        let fixture = import_fixture("asset-space");
        let asset_bytes = vec![0x00, 0xff, 0x80];
        let source = "![图](../附件/图.png)\r\n链接：[文件](../附件/图.png)\r\n";
        let request = ImportRequest {
            space_id: SpaceId::new(&fixture.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![
                import_entry("笔记/一.md", source.as_bytes(), None),
                import_entry("附件/图.png", &asset_bytes, None),
            ],
            zip: None,
        };
        let response = call_import(&fixture, &request, &fresh_key("import-assets"));
        assert_eq!(response.status, 200, "{}", response.body);
        let result: ImportResult = serde_json::from_str(&response.body).unwrap();
        let hash = sha256_hex(&asset_bytes);
        let expected = format!("![图](/assets/{hash})\r\n链接：[文件](/assets/{hash})\r\n");
        assert_eq!(
            stored_text(&fixture.store, result.documents[0].doc_uuid.as_str()),
            expected
        );
        assert_eq!(result.assets.len(), 1);
        assert_eq!(result.assets[0].asset_hash, hash);
        assert_eq!(result.assets[0].ref_count, 1, "同一文档多次引用只计一次");

        let downloaded = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/assets/{hash}"),
            Some(&fixture.token),
        );
        assert_eq!(downloaded.status, 200);
        assert_eq!(downloaded.content_type, "image/png");
        assert_eq!(downloaded.bytes, asset_bytes);
    }

    /// 五种单文档导出格式共用冻结 Content-Type，Markdown 响应体就是合并正文。
    #[test]
    fn export_document_supports_all_five_formats() {
        let fixture = import_fixture("export-space");
        let source = "# 中文标题\r\n\r\n正文含 CRLF 与 [wiki](链接)。\r\n";
        let request = ImportRequest {
            space_id: SpaceId::new(&fixture.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![import_entry("笔记/导出.md", source.as_bytes(), None)],
            zip: None,
        };
        let imported = call_import(&fixture, &request, &fresh_key("import-export"));
        assert_eq!(imported.status, 200, "{}", imported.body);
        let uuid = serde_json::from_str::<ImportResult>(&imported.body)
            .unwrap()
            .documents[0]
            .doc_uuid
            .clone();

        for format in [
            ExportFormat::Md,
            ExportFormat::Html,
            ExportFormat::Pdf,
            ExportFormat::Docx,
            ExportFormat::Epub,
        ] {
            let response = call_read(
                &fixture.store,
                &fixture.config,
                &format!("/api/v1/docs/{uuid}/export?format={}", format.as_str()),
                Some(&fixture.token),
            );
            assert_eq!(response.status, 200, "{}", response.body);
            assert_eq!(response.content_type, format.content_type());
            assert!(!response.bytes.is_empty());
            match format {
                ExportFormat::Md => {
                    assert_eq!(response.body, source);
                    assert_eq!(response.bytes, source.as_bytes());
                }
                ExportFormat::Html => {
                    assert!(response.body.contains("中文"));
                    assert_eq!(response.bytes, response.body.as_bytes());
                }
                ExportFormat::Pdf => assert!(response.bytes.starts_with(b"%PDF")),
                ExportFormat::Docx | ExportFormat::Epub => {
                    assert!(response.bytes.starts_with(b"PK"))
                }
            }
        }
        let invalid = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/api/v1/docs/{uuid}/export?format=txt"),
            Some(&fixture.token),
        );
        assert_eq!(invalid.status, 400);
    }

    /// 整库导出确定性 ZIP 可逐字节复现，导入后保留 doc_uuid、路径与附件。
    #[test]
    fn space_export_zip_is_byte_identical_and_roundtrips() {
        let source = import_fixture("zip-source-space");
        let asset_bytes = vec![0x11, 0x22, 0xff];
        let source_text = "![图](../附件/图.png)\r\n中文正文\r\n";
        let import_request = ImportRequest {
            space_id: SpaceId::new(&source.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![
                import_entry(
                    "笔记/一.md",
                    source_text.as_bytes(),
                    Some("roundtrip-uuid-甲"),
                ),
                import_entry("附件/图.png", &asset_bytes, None),
            ],
            zip: None,
        };
        let imported = call_import(&source, &import_request, &fresh_key("zip-source-import"));
        assert_eq!(imported.status, 200, "{}", imported.body);
        let hash = sha256_hex(&asset_bytes);
        let rewritten = format!("![图](/assets/{hash})\r\n中文正文\r\n");

        let first = call_read(
            &source.store,
            &source.config,
            &format!("/api/v1/spaces/{}/export", source.space_id),
            Some(&source.token),
        );
        let second = call_read(
            &source.store,
            &source.config,
            &format!("/api/v1/spaces/{}/export", source.space_id),
            Some(&source.token),
        );
        assert_eq!(first.status, 200, "{}", first.body);
        assert_eq!(second.status, 200);
        assert_eq!(first.content_type, "application/zip");
        assert_eq!(first.bytes, second.bytes, "同状态导出必须逐字节一致");

        let zip = parse_space_zip(&first.bytes).unwrap();
        assert_eq!(zip.manifest.version, MANIFEST_VERSION);
        assert_eq!(zip.manifest.space_id.as_str(), source.space_id);
        assert_eq!(zip.manifest.documents.len(), 1);
        assert_eq!(zip.manifest.documents[0].path, "笔记/一.md");
        assert_eq!(
            zip.manifest.documents[0].doc_uuid.as_str(),
            "roundtrip-uuid-甲"
        );
        assert_eq!(zip.manifest.assets.len(), 1);
        assert_eq!(zip.manifest.assets[0].asset_hash, hash);
        assert!(
            zip.files
                .iter()
                .any(|(path, bytes)| path == "笔记/一.md" && bytes == rewritten.as_bytes())
        );
        assert!(
            zip.files
                .iter()
                .any(|(path, bytes)| *path == format!("assets/{hash}") && bytes == &asset_bytes)
        );

        let destination = import_fixture("zip-destination-space");
        let roundtrip_request = ImportRequest {
            space_id: SpaceId::new(&destination.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: Vec::new(),
            zip: Some(encode_import_bytes(&first.bytes)),
        };
        let restored = call_import(
            &destination,
            &roundtrip_request,
            &fresh_key("zip-roundtrip"),
        );
        assert_eq!(restored.status, 200, "{}", restored.body);
        let result: ImportResult = serde_json::from_str(&restored.body).unwrap();
        assert_eq!(result.documents.len(), 1);
        assert_eq!(result.documents[0].doc_uuid.as_str(), "roundtrip-uuid-甲");
        let document = destination
            .store
            .document_by_uuid("roundtrip-uuid-甲")
            .unwrap()
            .unwrap();
        assert_eq!(document.aliases, vec!["笔记/一.md"]);
        assert_eq!(
            stored_text(&destination.store, "roundtrip-uuid-甲"),
            rewritten
        );
        let downloaded = call_read(
            &destination.store,
            &destination.config,
            &format!("/assets/{hash}"),
            Some(&destination.token),
        );
        assert_eq!(downloaded.status, 200);
        assert_eq!(downloaded.bytes, asset_bytes);
    }

    /// 越权导出与附件下载只返回固定 403，不泄露正文、空间 ID 或附件哈希。
    #[test]
    fn import_export_assets_are_forbidden_without_leaking_content() {
        let fixture = import_fixture("forbidden-space");
        let secret = "私有正文-不应泄露\r\n";
        let asset_bytes = b"private-asset-bytes".to_vec();
        let request = ImportRequest {
            space_id: SpaceId::new(&fixture.space_id).unwrap(),
            dry_run: false,
            policy: ConflictPolicy::Rename,
            entries: vec![
                import_entry("私密.md", secret.as_bytes(), Some("secret-uuid-甲")),
                import_entry("私密.bin", &asset_bytes, None),
            ],
            zip: None,
        };
        let imported = call_import(&fixture, &request, &fresh_key("forbidden-import"));
        assert_eq!(imported.status, 200, "{}", imported.body);
        let hash = sha256_hex(&asset_bytes);
        let bob = register_and_login(&fixture.store, &fixture.config, "bob");

        let doc_export = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/docs/secret-uuid-甲/export?format=md",
            Some(&bob),
        );
        let space_export = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/api/v1/spaces/{}/export", fixture.space_id),
            Some(&bob),
        );
        let missing_space = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/spaces/missing-space/export",
            Some(&bob),
        );
        let asset_download = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/assets/{hash}"),
            Some(&bob),
        );
        for response in [&doc_export, &space_export, &missing_space, &asset_download] {
            assert_eq!(response.status, 403);
            assert_eq!(response.body_json().unwrap()["error"]["code"], "forbidden");
            assert!(!response.body.contains(secret));
            assert!(!response.body.contains(&fixture.space_id));
            assert!(!response.body.contains(&hash));
        }
        assert_eq!(space_export.body, missing_space.body);

        let missing_asset = call_read(
            &fixture.store,
            &fixture.config,
            "/assets/ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            Some(&fixture.token),
        );
        assert_eq!(missing_asset.status, 404);
    }

    /// 分享测试夹具：拥有者 token、空间、带正文的文档与刚创建的分享 token。
    struct ShareFixture {
        /// 与路由共享的内存元数据存储。
        store: InMemoryCloudStore,
        /// 不依赖进程环境的配置。
        config: Config,
        /// 文档所有者的 session token。
        token: String,
        /// 文档所属空间。
        space_id: String,
        /// 被分享文档的 UUID。
        uuid: String,
        /// 创建响应中的明文 token。
        share_token: String,
        /// 落库的 token 摘要。
        token_hash: String,
    }

    /// 分享页初始正文；正文里带有可唯一识别的旧标记。
    const SHARE_BODY: &str = "# 分享标题\n\n正文甲：实时内容\n";

    /// 构造带一篇有正文文档的分享夹具；password/expires_at 按需写入请求体。
    fn share_fixture(slug: &str, password: Option<&str>, expires_at: Option<i64>) -> ShareFixture {
        let source = import_fixture(slug);
        let uuid = create_doc_with_body(
            &source.store,
            &source.config,
            &source.token,
            &source.space_id,
            "分享测试.md",
            SHARE_BODY,
        );
        let mut request = json!({});
        if let Some(password) = password {
            request["password"] = json!(password);
        }
        if let Some(expires_at) = expires_at {
            request["expires_at"] = json!(expires_at);
        }
        let created = call_write(
            &source.store,
            &source.config,
            "POST",
            &format!("/api/v1/docs/{uuid}/shares"),
            &fresh_key("share-create"),
            Some(&source.token),
            request,
        );
        assert_eq!(created.status, 201, "{}", created.body);
        let body = created.body_json().unwrap();
        ShareFixture {
            store: source.store,
            config: source.config,
            token: source.token,
            space_id: source.space_id,
            uuid,
            share_token: body["token"].as_str().unwrap().to_owned(),
            token_hash: body["link"]["token_hash"].as_str().unwrap().to_owned(),
        }
    }

    /// 发起不带 Idempotency-Key 的公开分享页请求（模拟浏览器表单/普通 GET）。
    fn call_public(
        store: &InMemoryCloudStore,
        config: &Config,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> HttpResponse {
        let request = HttpRequest::new(method, path, headers, body.as_bytes().to_vec());
        with_test_assets(|assets| {
            handle_request(
                &request,
                &RequestContext {
                    config,
                    store,
                    assets,
                },
            )
        })
    }

    /// 读取响应头，缺失时返回空串，便于逐项断言。
    fn response_header<'a>(response: &'a HttpResponse, name: &str) -> &'a str {
        response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }

    /// 分享页（含密码表单与 410 页）必须带齐冻结的安全响应头。
    fn assert_share_headers(response: &HttpResponse) {
        assert_eq!(
            response_header(response, "Content-Security-Policy"),
            crate::share_page::SHARE_CSP
        );
        assert_eq!(
            response_header(response, "X-Robots-Tag"),
            "noindex, nofollow"
        );
        assert_eq!(
            response_header(response, "Cache-Control"),
            "private, no-store, max-age=0"
        );
        assert_eq!(response_header(response, "Referrer-Policy"), "no-referrer");
        assert_eq!(
            response_header(response, "X-Content-Type-Options"),
            "nosniff"
        );
        assert_eq!(response.content_type, "text/html; charset=utf-8");
    }

    /// 从 Set-Cookie 头取出 `name=value` 部分，供后续请求回传。
    fn share_cookie(response: &HttpResponse) -> String {
        response_header(response, "Set-Cookie")
            .split(';')
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    /// 把文档正文整体替换为新文本；用差量帧保证旧文本被删除而非拼接。
    fn replace_body(fixture: &ShareFixture, text: &str) {
        let (frames, _) = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let before = decode_frames(&frames);
        let mut staged = before.fork();
        let length = staged.text().chars().count();
        staged.replace(0, length, text).expect("覆盖正文应成功");
        let frame = staged
            .encode_diff(&before.state_vector())
            .expect("覆盖差量应可编码");
        let update = ContentUpdate {
            update_frames: vec![frame],
            base_state_vector: None,
            summary: None,
        };
        let response = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/content", fixture.uuid),
            &fresh_key("share-body-update"),
            Some(&fixture.token),
            serde_json::to_value(update).unwrap(),
        );
        assert_eq!(response.status, 200, "{}", response.body);
    }

    /// 创建响应是明文 token 唯一出现处；列举只含哈希与安全的分享元数据。
    #[test]
    fn share_create_returns_token_once_and_list_hides_secrets() {
        let fixture = share_fixture("share-create", Some("口令-2026"), None);
        assert_eq!(fixture.share_token.len(), 64);
        assert!(
            fixture
                .share_token
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_eq!(fixture.token_hash.len(), 64);
        assert_ne!(fixture.token_hash, fixture.share_token);

        let listed = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/api/v1/docs/{}/shares", fixture.uuid),
            Some(&fixture.token),
        );
        assert_eq!(listed.status, 200, "{}", listed.body);
        let body = listed.body_json().unwrap();
        let shares = body["shares"].as_array().unwrap();
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0]["token_hash"], fixture.token_hash);
        assert_eq!(shares[0]["permission"], "view");
        assert_eq!(shares[0]["doc_uuid"], fixture.uuid);
        assert!(shares[0]["password_hash"].is_null());
        assert!(!listed.body.contains(&fixture.share_token));
        assert!(!listed.body.contains("口令-2026"));

        // 审计只记文档 UUID，不记明文 token 或密码。
        let audit = serde_json::to_string(&fixture.store.list_audit(100).unwrap()).unwrap();
        assert!(audit.contains("share.create"));
        assert!(audit.contains(&fixture.uuid));
        assert!(!audit.contains(&fixture.share_token));
        assert!(!audit.contains("口令-2026"));

        // 角色由服务端强制：Reader 可列举，不可创建或撤销分享。
        let bob = register_and_login(&fixture.store, &fixture.config, "reader-bob");
        let bob_id = fixture
            .store
            .user_by_username("reader-bob")
            .unwrap()
            .unwrap()
            .user_id;
        fixture
            .store
            .set_member_role(&fixture.space_id, &bob_id, SpaceRole::Reader)
            .unwrap();
        let path = format!("/api/v1/docs/{}/shares", fixture.uuid);
        assert_eq!(
            call_read(&fixture.store, &fixture.config, &path, Some(&bob)).status,
            200
        );
        let reader_create = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &path,
            &fresh_key("reader-share"),
            Some(&bob),
            json!({}),
        );
        assert_eq!(reader_create.status, 403);
        let reader_revoke = call_write(
            &fixture.store,
            &fixture.config,
            "DELETE",
            &format!("{path}?token_hash={}", fixture.token_hash),
            &fresh_key("reader-revoke"),
            Some(&bob),
            json!({}),
        );
        assert_eq!(reader_revoke.status, 403);

        let missing_hash = call_write(
            &fixture.store,
            &fixture.config,
            "DELETE",
            &path,
            &fresh_key("share-no-hash"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(missing_hash.status, 400);
        assert!(
            missing_hash.body_json().unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("token_hash")
        );
    }

    /// 分享页每次读当前合并正文：更新后刷新即见新内容；未知 token 与不存在的入口按路由处理。
    #[test]
    fn share_page_is_live_and_has_security_headers() {
        let fixture = share_fixture("share-live", None, None);
        let path = format!("/s/{}", fixture.share_token);
        let first = call_public(&fixture.store, &fixture.config, "GET", &path, &[], "");
        assert_eq!(first.status, 200, "{}", first.body);
        assert!(first.body.contains("正文甲：实时内容"));
        assert!(first.body.contains("<h1>分享标题</h1>"));
        assert!(!first.body.contains("<script"));
        assert_share_headers(&first);

        let updated = "# 分享标题\n\n正文乙：刷新后应立即可见\n";
        replace_body(&fixture, updated);
        let second = call_public(&fixture.store, &fixture.config, "GET", &path, &[], "");
        assert_eq!(second.status, 200);
        assert!(second.body.contains("正文乙：刷新后应立即可见"));
        assert!(!second.body.contains("正文甲：实时内容"));
        let share = fixture
            .store
            .share_by_hash(&fixture.token_hash)
            .unwrap()
            .unwrap();
        assert_eq!(share.view_count, 2, "成功访问才计入浏览量");

        let unknown = call_public(
            &fixture.store,
            &fixture.config,
            "GET",
            &format!("/s/{}", "a".repeat(64)),
            &[],
            "",
        );
        assert_eq!(unknown.status, 404);
        let malformed = call_public(&fixture.store, &fixture.config, "GET", "/s/short", &[], "");
        assert_eq!(malformed.status, 400);

        // 契约边界：没有整库分享，也没有按 revision 固定内容的分享入口。
        for path in [
            format!("/api/v1/spaces/{}/shares", fixture.space_id),
            format!("/api/v1/docs/{}/revisions/1/shares", fixture.uuid),
            format!("/api/v1/spaces/{}/shares?revision=1", fixture.space_id),
        ] {
            let response = call_read(&fixture.store, &fixture.config, &path, Some(&fixture.token));
            assert_eq!(response.status, 404, "不应存在的路由：{path}");
        }
    }

    /// 密码分享：无 cookie 显示表单，POST 明文密码校验后写安全 cookie，回传后显示正文。
    #[test]
    fn password_share_uses_form_and_stateless_cookie() {
        let fixture = share_fixture("share-password", Some("口令-2026"), None);
        let path = format!("/s/{}", fixture.share_token);
        let form = call_public(&fixture.store, &fixture.config, "GET", &path, &[], "");
        assert_eq!(form.status, 200);
        assert!(form.body.contains("输入分享密码"));
        assert!(form.body.contains("name=\"password\""));
        assert!(!form.body.contains("正文甲：实时内容"));
        assert_share_headers(&form);

        let bad = call_public(
            &fixture.store,
            &fixture.config,
            "POST",
            &path,
            &[],
            "password=%E9%94%99%E8%AF%AF",
        );
        assert_eq!(bad.status, 200, "匿名表单提交必须豁免幂等键");
        assert!(bad.body.contains("密码错误，请重试"));

        let good = call_public(
            &fixture.store,
            &fixture.config,
            "POST",
            &path,
            &[],
            "password=%E5%8F%A3%E4%BB%A4-2026",
        );
        assert_eq!(good.status, 200, "{}", good.body);
        assert!(good.body.contains("正文甲：实时内容"));
        let cookie = share_cookie(&good);
        let set_cookie = response_header(&good, "Set-Cookie");
        assert!(cookie.starts_with("mz_share="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(set_cookie.contains(&format!("Path=/s/{}", fixture.share_token)));
        assert!(set_cookie.contains("Max-Age="));
        assert_share_headers(&good);

        let unlocked = call_public(
            &fixture.store,
            &fixture.config,
            "GET",
            &path,
            &[("Cookie", &cookie)],
            "",
        );
        assert_eq!(unlocked.status, 200);
        assert!(unlocked.body.contains("正文甲：实时内容"));
        assert_eq!(
            fixture
                .store
                .share_by_hash(&fixture.token_hash)
                .unwrap()
                .unwrap()
                .view_count,
            2,
            "只有成功展示正文的两次请求计数"
        );

        // 伪造 cookie 不通过；列举接口也不泄露密码哈希。
        let forged = call_public(
            &fixture.store,
            &fixture.config,
            "GET",
            &path,
            &[("Cookie", "mz_share=deadbeef")],
            "",
        );
        assert!(forged.body.contains("输入分享密码"));
        let listed = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/api/v1/docs/{}/shares", fixture.uuid),
            Some(&fixture.token),
        )
        .body;
        assert!(!listed.contains("password_hash"));
        assert!(!listed.contains("口令-2026"));
    }

    /// 撤销与过期都返回带安全头的 410 中文失效页。
    #[test]
    fn revoked_and_expired_shares_return_gone_page() {
        let revoked = share_fixture("share-revoke", None, None);
        let path = format!("/s/{}", revoked.share_token);
        let revoke = call_write(
            &revoked.store,
            &revoked.config,
            "DELETE",
            &format!(
                "/api/v1/docs/{}/shares?token_hash={}",
                revoked.uuid, revoked.token_hash
            ),
            &fresh_key("share-revoke"),
            Some(&revoked.token),
            json!({}),
        );
        assert_eq!(revoke.status, 200, "{}", revoke.body);
        assert_eq!(revoke.body_json().unwrap()["revoked"], true);
        assert!(!revoke.body.contains(&revoked.share_token));
        let gone = call_public(&revoked.store, &revoked.config, "GET", &path, &[], "");
        assert_eq!(gone.status, 410);
        assert!(gone.body.contains("分享链接已撤销或过期"));
        assert_share_headers(&gone);

        // 创建时只允许未来时间；夹具含 Argon2 注册/登录，直接改写内存状态来
        // 模拟过期，避免 sleep 受机器负载影响造成偶发失败。
        let expired = share_fixture("share-expire", None, Some(now_secs() + 3600));
        expired
            .store
            .set_share_expires_at(&expired.token_hash, Some(now_secs() - 1))
            .expect("改写分享过期时间成功");
        let gone = call_public(
            &expired.store,
            &expired.config,
            "GET",
            &format!("/s/{}", expired.share_token),
            &[],
            "",
        );
        assert_eq!(gone.status, 410, "{}", gone.body);
        assert!(gone.body.contains("分享链接已撤销或过期"));
        assert_share_headers(&gone);
    }

    /// C5 路由夹具：独立存储/配置、已登录 owner、一个空间与一篇空正文文档。
    struct C5Fixture {
        /// 与路由共享的内存存储。
        store: InMemoryCloudStore,
        /// 可由用例覆盖配额/保留期/限流的不依赖进程环境配置。
        config: Config,
        /// 文档所有者的 session token。
        token: String,
        /// 新建知识库 ID。
        space_id: String,
        /// 新建文档 UUID。
        uuid: String,
    }

    /// 构造 C5 配置：默认允许注册，用例可用 overrides 覆盖配额与限流。
    fn c5_config(overrides: &[(&str, &str)]) -> Config {
        let mut pairs = vec![
            ("MAZHA_CLOUD_REGISTRATION_ENABLED", "true"),
            ("MAZHA_CLOUD_HOSTED", "false"),
        ];
        pairs.extend_from_slice(overrides);
        Config::from_pairs(pairs)
    }

    /// 构造 C5 夹具，标题统一为「码札笔记」以便搜索断言。
    fn c5_fixture(slug: &str, overrides: &[(&str, &str)]) -> C5Fixture {
        let store = InMemoryCloudStore::new();
        let config = c5_config(overrides);
        let token = register_and_login(&store, &config, "owner");
        let space_id = create_space(&store, &config, &token, slug);
        let created = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("c5-doc"),
            Some(&token),
            json!({"title": "码札笔记"}),
        );
        assert_eq!(created.status, 201, "{}", created.body);
        let uuid = created.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        C5Fixture {
            store,
            config,
            token,
            space_id,
            uuid,
        }
    }

    /// 用差量帧把文档正文整体替换为 `text`，并附带历史摘要。
    ///
    /// 空正文用全量帧，非空正文用 `replace` 差量，避免新旧文本拼接。
    fn set_text(fixture: &C5Fixture, text: &str, summary: &str) -> HttpResponse {
        let (frames, _) = fixture
            .store
            .content_frames(&fixture.uuid)
            .unwrap()
            .unwrap();
        let frame = if frames.is_empty() {
            CrdtDoc::from_text(text).encode_update()
        } else {
            let before = decode_frames(&frames);
            let mut staged = before.fork();
            let length = staged.text().chars().count();
            staged.replace(0, length, text).expect("覆盖正文应成功");
            staged
                .encode_diff(&before.state_vector())
                .expect("覆盖差量应可编码")
        };
        let update = ContentUpdate {
            update_frames: vec![frame],
            base_state_vector: None,
            summary: Some(summary.to_owned()),
        };
        call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/content", fixture.uuid),
            &fresh_key("c5-content"),
            Some(&fixture.token),
            serde_json::to_value(update).unwrap(),
        )
    }

    /// 从回收站列表响应中取出第一条条目的 ID。
    fn first_trash_id(response: &HttpResponse) -> String {
        response.body_json().unwrap()["entries"][0]["trash_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// 中文搜索：三态范围、权限过滤、空查询与非法参数都按 D135 契约处理。
    #[test]
    fn chinese_search_respects_scope_and_permissions() {
        let fixture = c5_fixture("c5-search", &[]);
        // 正文故意不含标题关键词「码札」，才能区分 title / content 两种范围。
        let written = set_text(&fixture, "# 标题不重复\r\n正文：山茶花开放。\r\n", "初始");
        assert_eq!(written.status, 200, "{}", written.body);

        let all = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札&scope=all",
            Some(&fixture.token),
        );
        assert_eq!(all.status, 200, "{}", all.body);
        let results = all.body_json().unwrap()["results"].clone();
        assert_eq!(results.as_array().unwrap().len(), 1);
        assert_eq!(results[0]["doc_uuid"], fixture.uuid);
        assert_eq!(results[0]["title"], "码札笔记");
        assert!(results[0]["snippet"].as_str().unwrap().contains("码札"));
        assert!(results[0]["snippet"].as_str().unwrap().chars().count() <= 96);

        let title_hit = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札&scope=title",
            Some(&fixture.token),
        );
        assert_eq!(
            title_hit.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let title_miss = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=山茶花&scope=title",
            Some(&fixture.token),
        );
        assert!(
            title_miss.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let content_hit = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=山茶花&scope=content",
            Some(&fixture.token),
        );
        let content_results = content_hit.body_json().unwrap()["results"].clone();
        assert_eq!(content_results.as_array().unwrap().len(), 1);
        assert!(
            content_results[0]["snippet"]
                .as_str()
                .unwrap()
                .contains("山茶花")
        );
        let content_miss = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札&scope=content",
            Some(&fixture.token),
        );
        assert!(
            content_miss.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // 空 q 不枚举知识库；未知空间与无角色用户都得到空结果而不是 403 泄露。
        let empty = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=",
            Some(&fixture.token),
        );
        assert!(
            empty.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let wrong_space = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札&space=not-a-space",
            Some(&fixture.token),
        );
        assert!(
            wrong_space.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let outsider = register_and_login(&fixture.store, &fixture.config, "outsider");
        let denied = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札",
            Some(&outsider),
        );
        assert_eq!(denied.status, 200);
        assert!(
            denied.body_json().unwrap()["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let bad_scope = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=码札&scope=All",
            Some(&fixture.token),
        );
        assert_eq!(bad_scope.status, 400);
        assert!(bad_scope.body.contains("scope"));
        let control = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/search?q=%0A",
            Some(&fixture.token),
        );
        assert_eq!(control.status, 400);
        assert!(control.body.contains("控制字符"));
    }

    /// 历史列表不泄露快照字节；回滚保留 doc_uuid 与实时分享，跨文档/未知/过期分别 404/410。
    #[test]
    fn history_lists_summaries_and_restores_without_breaking_shares() {
        let fixture = c5_fixture("c5-history", &[]);
        assert_eq!(set_text(&fixture, "第一版：清晨", "初始版本").status, 200);
        assert_eq!(set_text(&fixture, "第二版：午后", "第二次编辑").status, 200);

        let shared = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/shares", fixture.uuid),
            &fresh_key("c5-share"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(shared.status, 201, "{}", shared.body);
        let share_token = shared.body_json().unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        let listed = call_read(
            &fixture.store,
            &fixture.config,
            &format!("/api/v1/docs/{}/revisions", fixture.uuid),
            Some(&fixture.token),
        );
        assert_eq!(listed.status, 200, "{}", listed.body);
        assert!(!listed.body.contains("snapshot"));
        assert!(!listed.body.contains("MZR1"));
        let revisions = listed.body_json().unwrap()["revisions"].clone();
        let rows = revisions.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        // 同一秒内两个快照的先后顺序由 revision_id 决定，测试只按摘要定位，不赌随机 ID。
        let older = rows
            .iter()
            .find(|row| row["summary"] == "初始版本")
            .expect("缺少初始快照");
        let newer = rows
            .iter()
            .find(|row| row["summary"] == "第二次编辑")
            .expect("缺少第二次快照");
        assert_eq!(older["doc_uuid"], fixture.uuid);
        assert!(newer["size_bytes"].as_u64().unwrap() > 4);
        let older_id = older["revision_id"].as_str().unwrap().to_owned();

        let restored = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/revisions/{older_id}/restore", fixture.uuid),
            &fresh_key("c5-restore-rev"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(restored.status, 200, "{}", restored.body);
        assert_eq!(stored_text(&fixture.store, &fixture.uuid), "第一版：清晨");
        assert_eq!(fixture.store.list_shares(&fixture.uuid).unwrap().len(), 1);
        let live = call_public(
            &fixture.store,
            &fixture.config,
            "GET",
            &format!("/s/{share_token}"),
            &[],
            "",
        );
        assert_eq!(live.status, 200);
        assert!(live.body.contains("第一版：清晨"));

        let missing = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!(
                "/api/v1/docs/{}/revisions/not-a-revision/restore",
                fixture.uuid
            ),
            &fresh_key("c5-restore-missing"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(missing.status, 404);
        let other = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/spaces/{}/docs", fixture.space_id),
            &fresh_key("c5-other-doc"),
            Some(&fixture.token),
            json!({"title": "另一篇"}),
        );
        let other_uuid = other.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let cross = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{other_uuid}/revisions/{older_id}/restore"),
            &fresh_key("c5-restore-cross"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(cross.status, 404);

        // 过期快照由 HTTP 层按保留天数判定 410；存储层仍保留行以便审计。
        let expired = c5_fixture(
            "c5-expired",
            &[("MAZHA_CLOUD_REVISION_RETENTION_DAYS", "1")],
        );
        let owner_id = expired
            .store
            .user_by_username("owner")
            .unwrap()
            .unwrap()
            .user_id;
        let stale = mazha_cloud_api::Revision {
            revision_id: "stale-revision".to_owned(),
            doc_uuid: DocUuid::new(&expired.uuid).unwrap(),
            author: mazha_cloud_api::UserId::new(owner_id).unwrap(),
            created_at: now_secs() - 2 * 86_400,
            summary: "过期快照".to_owned(),
            snapshot: mazha_cloud_history::encode_snapshot("旧文本"),
        };
        expired.store.insert_revision(&stale).unwrap();
        let gone = call_write(
            &expired.store,
            &expired.config,
            "POST",
            &format!(
                "/api/v1/docs/{}/revisions/stale-revision/restore",
                expired.uuid
            ),
            &fresh_key("c5-restore-expired"),
            Some(&expired.token),
            json!({}),
        );
        assert_eq!(gone.status, 410, "{}", gone.body);
        assert!(gone.body.contains("过期"));
    }

    /// 回收站：恢复保留正文与分享；路径冲突 409；彻底清理后条目消失且文档仍删除。
    #[test]
    fn trash_restore_conflict_and_purge_are_scoped() {
        let fixture = c5_fixture("c5-trash", &[]);
        assert_eq!(set_text(&fixture, "草稿正文", "初始").status, 200);
        let shared = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/shares", fixture.uuid),
            &fresh_key("c5-trash-share"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(shared.status, 201);

        let deleted = call_write(
            &fixture.store,
            &fixture.config,
            "DELETE",
            &format!("/api/v1/docs/{}", fixture.uuid),
            &fresh_key("c5-delete"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(deleted.status, 200, "{}", deleted.body);
        assert!(
            fixture
                .store
                .document_by_uuid(&fixture.uuid)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_some()
        );

        let listed = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/trash",
            Some(&fixture.token),
        );
        assert_eq!(listed.status, 200, "{}", listed.body);
        let entries = listed.body_json().unwrap()["entries"].clone();
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["entity_id"], fixture.uuid);
        assert_eq!(entries[0]["entity_type"], "document");
        assert!(entries[0]["deleted_by"].is_string());
        assert!(entries[0]["purge_after"].as_i64().unwrap() > now_secs());
        let trash_id = first_trash_id(&listed);

        let restored = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/trash/{trash_id}/restore"),
            &fresh_key("c5-trash-restore"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(restored.status, 200, "{}", restored.body);
        assert!(
            fixture
                .store
                .document_by_uuid(&fixture.uuid)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_none()
        );
        assert_eq!(stored_text(&fixture.store, &fixture.uuid), "草稿正文");
        assert_eq!(fixture.store.list_shares(&fixture.uuid).unwrap().len(), 1);
        let empty = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/trash",
            Some(&fixture.token),
        );
        assert!(
            empty.body_json().unwrap()["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // 同空间活文档已占用归一化路径时，恢复必须 409，不能覆盖活文档。
        let occupied = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/spaces/{}/docs", fixture.space_id),
            &fresh_key("c5-occupied-doc"),
            Some(&fixture.token),
            json!({"title": "冲突文档", "aliases": ["冲突文档.md"]}),
        );
        let occupied_uuid = occupied.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let duplicate = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/spaces/{}/docs", fixture.space_id),
            &fresh_key("c5-duplicate-doc"),
            Some(&fixture.token),
            json!({"title": "冲突文档", "aliases": ["冲突文档.md"]}),
        );
        let duplicate_uuid = duplicate.body_json().unwrap()["doc_uuid"]
            .as_str()
            .unwrap()
            .to_owned();
        let deleted_duplicate = call_write(
            &fixture.store,
            &fixture.config,
            "DELETE",
            &format!("/api/v1/docs/{duplicate_uuid}"),
            &fresh_key("c5-delete-duplicate"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(deleted_duplicate.status, 200);
        let pending = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/trash",
            Some(&fixture.token),
        );
        let pending_id = first_trash_id(&pending);
        let clash = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/trash/{pending_id}/restore"),
            &fresh_key("c5-trash-clash"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(clash.status, 409, "{}", clash.body);
        assert!(clash.body.contains("路径"));

        let purged = call_write(
            &fixture.store,
            &fixture.config,
            "DELETE",
            &format!("/api/v1/trash/{pending_id}"),
            &fresh_key("c5-purge"),
            Some(&fixture.token),
            json!({}),
        );
        assert_eq!(purged.status, 200, "{}", purged.body);
        let after = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/trash",
            Some(&fixture.token),
        );
        assert!(
            after.body_json().unwrap()["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            fixture
                .store
                .document_by_uuid(&duplicate_uuid)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_some()
        );

        let bad_limit = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/trash?limit=abc",
            Some(&fixture.token),
        );
        assert_eq!(bad_limit.status, 400);
        assert!(bad_limit.body.contains("limit"));

        let usage = call_read(
            &fixture.store,
            &fixture.config,
            "/api/v1/usage",
            Some(&fixture.token),
        );
        assert_eq!(usage.status, 200, "{}", usage.body);
        let report = usage.body_json().unwrap();
        assert_eq!(report["trash_entries"], 0);
        assert!(report["revisions"].as_u64().unwrap() > 0);
        assert!(report["documents"].as_u64().unwrap() >= 2);
        assert_eq!(
            call_read(&fixture.store, &fixture.config, "/api/v1/usage", None).status,
            401
        );
        assert_eq!(occupied_uuid.len(), 32);
    }

    /// 配额：文档/分享/历史上限都返回中文 413，历史超限不污染已合并正文。
    #[test]
    fn quotas_return_payload_too_large_without_partial_writes() {
        let store = InMemoryCloudStore::new();
        let config = c5_config(&[("MAZHA_CLOUD_MAX_DOCS_PER_SPACE", "1")]);
        let token = register_and_login(&store, &config, "owner");
        let space_id = create_space(&store, &config, &token, "c5-doc-quota");
        let first = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("c5-quota-first"),
            Some(&token),
            json!({"title": "第一篇"}),
        );
        assert_eq!(first.status, 201);
        let second = call_write(
            &store,
            &config,
            "POST",
            &format!("/api/v1/spaces/{space_id}/docs"),
            &fresh_key("c5-quota-second"),
            Some(&token),
            json!({"title": "第二篇"}),
        );
        assert_eq!(second.status, 413, "{}", second.body);
        assert!(second.body.contains("文档数"));
        assert!(second.body.contains("上限"));

        let shares = c5_fixture("c5-share-quota", &[("MAZHA_CLOUD_MAX_SHARES_PER_DOC", "1")]);
        let first_share = call_write(
            &shares.store,
            &shares.config,
            "POST",
            &format!("/api/v1/docs/{}/shares", shares.uuid),
            &fresh_key("c5-share-one"),
            Some(&shares.token),
            json!({}),
        );
        assert_eq!(first_share.status, 201);
        let second_share = call_write(
            &shares.store,
            &shares.config,
            "POST",
            &format!("/api/v1/docs/{}/shares", shares.uuid),
            &fresh_key("c5-share-two"),
            Some(&shares.token),
            json!({}),
        );
        assert_eq!(second_share.status, 413, "{}", second_share.body);
        assert!(second_share.body.contains("分享数"));

        let revisions = c5_fixture(
            "c5-revision-quota",
            &[("MAZHA_CLOUD_MAX_REVISIONS_PER_DOC", "1")],
        );
        assert_eq!(set_text(&revisions, "允许的一版", "第一版").status, 200);
        let blocked = set_text(&revisions, "不该写入", "第二版");
        assert_eq!(blocked.status, 413, "{}", blocked.body);
        assert!(blocked.body.contains("历史版本"));
        assert_eq!(stored_text(&revisions.store, &revisions.uuid), "允许的一版");
        assert_eq!(revisions.store.count_revisions(&revisions.uuid).unwrap(), 1);
    }

    /// 限流：写请求按用户/IP 分桶返回 429 + Retry-After，公开分享提交与 metrics 不受影响。
    #[test]
    fn rate_limit_returns_retry_after_and_keeps_public_share_free() {
        let fixture = c5_fixture("c5-rate", &[]);
        let limited = c5_config(&[
            ("MAZHA_CLOUD_RATE_LIMIT_PER_MIN", "1"),
            ("MAZHA_CLOUD_RATE_LIMIT_BURST", "1"),
        ]);
        let credentials = json!({"username": "owner", "password": "password-123"});
        let first = call_write(
            &fixture.store,
            &limited,
            "POST",
            "/api/v1/auth/login",
            &fresh_key("c5-rate-first"),
            None,
            credentials.clone(),
        );
        assert_eq!(first.status, 200, "{}", first.body);
        let blocked = call_write(
            &fixture.store,
            &limited,
            "POST",
            "/api/v1/auth/login",
            &fresh_key("c5-rate-second"),
            None,
            credentials,
        );
        assert_eq!(blocked.status, 429, "{}", blocked.body);
        assert_eq!(response_header(&blocked, "Retry-After"), "60");
        assert!(blocked.body.contains("频繁"));

        let shared = call_write(
            &fixture.store,
            &fixture.config,
            "POST",
            &format!("/api/v1/docs/{}/shares", fixture.uuid),
            &fresh_key("c5-rate-share"),
            Some(&fixture.token),
            json!({"password": "口令-2026"}),
        );
        assert_eq!(shared.status, 201);
        let share_token = shared.body_json().unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        // 匿名桶已耗尽，但浏览器密码表单必须仍可提交，不能被写限流误伤。
        let form = call_public(
            &fixture.store,
            &limited,
            "POST",
            &format!("/s/{share_token}"),
            &[("Content-Type", "application/x-www-form-urlencoded")],
            "password=%E5%8F%A3%E4%BB%A4-2026",
        );
        assert_eq!(form.status, 200, "{}", form.body);
        assert!(!form.body.contains("输入分享密码"));

        let metrics = call_read(&fixture.store, &limited, "/metrics", None);
        assert_eq!(metrics.status, 200);
        assert!(metrics.body.contains("mazha_cloud_up 1"));
    }
}
