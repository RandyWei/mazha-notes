//! tiny_http 同步 HTTP 路由（不依赖 socket 的纯分发函数 + 启动器）。
//!
//! `handle_request` 只接收普通结构体、通过 `CloudStore` 读写状态，便于单测直接构造
//! 请求；`serve` 负责 tiny_http 适配、请求体上限与响应写回。所有权限在服务端强制，
//! 客户端 UI 禁用不是安全边界（D123）。

use mazha_cloud_api::{
    CONTENT_PROTOCOL, ContentUpdate, DocBody, DocUuid, IdempotencyKey, content_etag,
    decode_state_vector_param, validate_content_frames, validate_state_vector,
};
use mazha_crdt::CrdtDoc;
use std::io::Read;
use tiny_http::{Header, Response, Server};

use crate::auth::{
    hash_password, hash_token, issue_credential, new_device_code, normalize_code, verify_password,
};
use crate::config::Config;
use crate::error::{CloudError, Result};
use crate::model::{
    AccountStatus, AuditEntry, CredentialKind, Document, Folder, InstanceInfo, KnowledgeBase,
    SpaceRole, TrashEntry, Visibility, new_id, now_secs,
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
];
const DEVICE_CODE_TTL_SECONDS: i64 = 600;
const SESSION_TTL_SECONDS: i64 = 30 * 24 * 3600;
const TRASH_RETENTION_SECONDS: i64 = 30 * 24 * 3600;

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
    /// 响应正文（JSON 或纯文本）。
    pub body: String,
    /// Content-Type 值。
    pub content_type: String,
    /// 额外响应头。
    pub headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// 构造 JSON 响应。
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self {
            status,
            body: value.to_string(),
            content_type: "application/json; charset=utf-8".to_owned(),
            headers: Vec::new(),
        }
    }

    /// 从缓存的 JSON 字符串还原响应（幂等回放保留原始状态码）。
    pub fn cached_json(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            content_type: "application/json; charset=utf-8".to_owned(),
            headers: Vec::new(),
        }
    }

    /// 构造纯文本响应。
    pub fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_owned(),
            content_type: "text/plain; charset=utf-8".to_owned(),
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

/// 路由分发所需上下文：配置与存储；生命周期由调用方持有。
pub struct RequestContext<'a> {
    /// 服务端配置。
    pub config: &'a Config,
    /// 同步存储实现。
    pub store: &'a dyn CloudStore,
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

/// 统一入口：校验幂等键 → 回放或分发 → 保存成功响应。
pub fn handle_request(request: &HttpRequest, context: &RequestContext<'_>) -> HttpResponse {
    let write = is_write(&request.method);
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
        ("DELETE", ["api", "v1", "docs", uuid]) => delete_doc(request, context, uuid),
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
        purge_after: now + TRASH_RETENTION_SECONDS,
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

/// 最小搜索：标题/别名 LIKE，结果按空间角色过滤，不返回私有库内容。
fn search(request: &HttpRequest, context: &RequestContext<'_>) -> Result<HttpResponse> {
    let auth = authenticate(request, context)?;
    let query = request.query_param("q").unwrap_or_default();
    let space_filter = request.query_param("space");
    let mut results = context.store.search_documents(&query, &auth.user.user_id)?;
    if let Some(space) = space_filter {
        results.retain(|document| document.space_id == space);
    }
    Ok(HttpResponse::json(
        200,
        &serde_json::json!({"results": results}),
    ))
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
    context
        .store
        .append_content_frames(uuid, &update.update_frames, Some(&old_etag), &new_etag)?;
    write_audit(
        context,
        Some(&auth.user.user_id),
        "document.content.update",
        uuid,
        request,
    );
    content_response(uuid, state_vector, update.update_frames, new_etag)
}

/// 把解耦响应写回 tiny_http；请求体按配置上限截断，避免内存耗尽。
pub fn serve(config: Config, store: Box<dyn CloudStore>) -> Result<()> {
    let server =
        Server::http(&config.bind).map_err(|error| CloudError::Storage(error.to_string()))?;
    for mut incoming in server.incoming_requests() {
        let headers: Vec<(String, String)> = incoming
            .headers()
            .iter()
            .map(|header| {
                (
                    header.field.as_str().as_str().to_owned(),
                    header.value.as_str().to_owned(),
                )
            })
            .collect();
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
            };
            handle_request(&request, &context)
        };
        let mut tiny = Response::from_string(response.body).with_status_code(response.status);
        if let Ok(header) =
            Header::from_bytes(b"Content-Type".as_slice(), response.content_type.as_bytes())
        {
            tiny.add_header(header);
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
    use crate::model::{SpaceRole, new_id};
    use crate::store::{CloudStore, InMemoryCloudStore};
    use mazha_cloud_api::{
        ContentUpdate, DocBody, MAX_CONTENT_FRAME_BYTES, content_etag, encode_state_vector_param,
    };
    use mazha_crdt::CrdtDoc;
    use serde_json::{Value, json};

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
        handle_request(&request, &RequestContext { config, store })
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
        handle_request(&request, &RequestContext { config, store })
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
        let context = RequestContext {
            config: &config,
            store: &store,
        };
        let response = handle_request(
            &HttpRequest::new("GET", "/api/v1/instance", &[], ""),
            &context,
        );
        assert_eq!(response.status, 200);
        let body = response.body_json().unwrap();
        assert_eq!(body["content_protocol"], "mazha-cloud/1");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["hosted"], true);
        assert_eq!(body["registration_enabled"], true);
        assert_eq!(body["max_upload_bytes"], config.max_upload_bytes);
        assert!(
            body["capabilities"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == "content"))
        );
        let health = handle_request(&HttpRequest::new("GET", "/healthz", &[], ""), &context);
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
        let response = handle_request(
            &request,
            &RequestContext {
                config: &config,
                store: &store,
            },
        );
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
        let response = handle_request(
            &request,
            &RequestContext {
                config: &config,
                store: &store,
            },
        );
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
}
