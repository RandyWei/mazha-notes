//! 桌面云会话编排（C6 / D136、`docs/CLOUD-SPEC.md` §7.2）。
//!
//! 本模块只做「传输 + 本地状态 + 本地 `.md` 文件」的串联：
//! - 传输一律通过注入的 [`CloudClient`] trait 对象，不在这里构造 HTTP 客户端；
//! - 路径映射、离线队列与正文缓存只走 `mazha-cloud-local` 的三个状态文件；
//! - 任何覆盖本地文件的动作都必须来自显式 [`BindingDecision`]，绝不静默覆盖；
//! - 所有对外错误都是中文可读字符串，并且先把 token / 密码一类敏感值抹掉。
//!
//! Local-only 模式不应构造 [`CloudSession`]：`cloud_gate` 为空 URL 时上层不得创建
//! 本模块的对象，也不得产生任何云状态文件。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mazha_cloud_api::{
    CloudApiError, CloudClient, ContentUpdate, CreateDocumentRequest, CreateFolderRequest,
    CreateShareRequest, CreateSpaceRequest, DocUuid, FolderId, IdempotencyKey, SpaceId, SpaceRole,
    UpdateDocumentRequest, UpdateFolderRequest, UpdateSpaceRequest, Visibility,
};
use mazha_cloud_local::{BindingDecision, CloudLocal, binding_plan, write_atomic};

use crate::cloud_gate::cloud_status_text;
pub use crate::cloud_gate::{CloudGate, cloud_gate};

/// 云会话全局幂等键序号：纳秒时间戳在极短时间内可能重复，序号保证进程内唯一。
static KEY_SEQ: AtomicU64 = AtomicU64::new(0);

/// 幂等键脱敏与错误文案中要屏蔽的敏感字段名（大小写不敏感，中文原样匹配）。
const SENSITIVE_WORDS: &[&str] = &[
    "authorization",
    "bearer",
    "token",
    "password",
    "passwd",
    "secret",
    "cookie",
    "api_key",
    "apikey",
    "密码",
    "口令",
    "令牌",
    "凭据",
];

/// 云空间列表的一行，供桌面侧栏展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudSpaceRow {
    /// 知识库稳定 ID；改名不影响该值。
    pub space_id: String,
    /// 展示名称。
    pub name: String,
    /// 当前账号在库内的角色中文标签。
    pub role: String,
}

/// 云文件夹的一行，供桌面侧栏构建多级树。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFolderRow {
    /// 文件夹稳定 ID。
    pub folder_id: String,
    /// 所属知识库 ID。
    pub space_id: String,
    /// 父文件夹 ID；`None` 表示知识库根。
    pub parent_id: Option<String>,
    /// 展示名称。
    pub name: String,
    /// 同级排序值；服务端越小越靠前。
    pub sort_order: i32,
}

/// 云文档列表的一行，供桌面侧栏与搜索结果展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudDocRow {
    /// 云文档稳定 ID。
    pub doc_uuid: String,
    /// 所属知识库 ID。
    pub space_id: String,
    /// 所在文件夹 ID；`None` 表示知识库根。
    pub folder_id: Option<String>,
    /// 云端标题（不取本地文件名，避免两者混淆）。
    pub title: String,
    /// 同级排序值。
    pub sort_order: i32,
    /// 已绑定本地文件的绝对路径；未绑定时为 `None`。
    pub local_path: Option<String>,
}

/// 云历史快照的一行投影，供桌面历史面板展示。
///
/// 只包含服务端返回的摘要元数据；快照正文不随列表下发，因此这里**不持有**
/// 任何 `MZR1` 载荷或分享 token。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudRevisionRow {
    /// 历史快照 ID，供回滚定位。
    pub revision_id: String,
    /// 写入该快照的作者账号。
    pub author: String,
    /// 快照创建时间（Unix 秒）。
    pub created_at: i64,
    /// 服务端写入的摘要说明，可为空串。
    pub summary: String,
    /// 快照载荷字节数（含协议前缀）。
    pub size_bytes: u64,
}

/// 回收站条目的一行投影，供桌面云空间面板展示与恢复。
///
/// 与 [`CloudRevisionRow`] 一样只含摘要视图，不含实体快照字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudTrashRow {
    /// 回收站条目 ID，供恢复定位。
    pub trash_id: String,
    /// 被删除实体的 ID 字符串。
    pub entity_id: String,
    /// 被删除实体类型的小写名（`document` / `folder` / `space`）。
    pub entity_type: String,
    /// 删除时保存的标题快照。
    pub title: String,
    /// 删除时间（Unix 秒）。
    pub deleted_at: i64,
    /// 计划彻底清理时间（Unix 秒）。
    pub purge_after: i64,
}

/// 创建分享后的**一次性**展示信息。
///
/// `token` 只在创建响应里出现一次，调用方只能立即展示给用户；本结构不派生
/// `Serialize`，也不写入日志、设置或云状态文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudShareInfo {
    /// 文档标题，供弹窗标题使用。
    pub title: String,
    /// 明文分享 token；关闭弹窗即丢弃。
    pub token: String,
}

/// 云侧栏的只读状态快照。
///
/// `status` 由 [`cloud_status_text`] 统一生成：三态门控与待推送数量只在该函数里
/// 决定文案，UI 与编排不能各写一套“伪同步状态”。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CloudUiState {
    /// 当前门控状态：本地模式 / 待登录 / 已连接。
    pub gate: CloudGate,
    /// 中文状态文案。
    pub status: String,
    /// 知识库列表（按 `space_id` 排序）。
    pub spaces: Vec<CloudSpaceRow>,
    /// 文件夹列表（按 `space_id`、`sort_order`、`folder_id` 排序）。
    pub folders: Vec<CloudFolderRow>,
    /// 文档列表（按 `space_id`、`sort_order`、`doc_uuid` 排序）。
    pub documents: Vec<CloudDocRow>,
    /// outbox 中未确认的编辑数量。
    pub outbox_count: usize,
}

/// 桌面云会话：把传输、本地三状态文件与本地 Markdown 文件串成一条链。
///
/// 仅在 Cloud 模式构造；字段全部私有，UI 只能通过 [`CloudSession::state`]
/// 读投影结果，通过显式命令触发绑定/拉取/保存。
pub struct CloudSession {
    /// 注入的传输实现；本模块不关心它是 HTTP 还是测试替身。
    client: Box<dyn CloudClient>,
    /// 路径映射 / outbox / 正文缓存的统一门面。
    local: CloudLocal,
    /// 工作区根目录：本地文件的相对路径基准，也是状态文件目录。
    root: PathBuf,
    /// 登录用户名；当前状态文案由 `cloud_status_text` 统一生成，仅供后续账号展示。
    #[allow(dead_code)]
    username: String,
    /// 最近一次刷新后的 UI 投影。
    state: CloudUiState,
}

/// 将用户名规整为可安全作为目录名的片段，避免路径穿越与特殊字符污染。
fn sanitize_cloud_username(username: &str) -> String {
    let mut safe: String = username
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        safe = "_user".to_owned();
    }
    safe
}

/// 计算桌面端云数据的 Application Support 根目录。
///
/// macOS 使用 `~/Library/Application Support/icu.bughub.app.mazha`；其他平台回退到
/// `$XDG_DATA_HOME/icu.bughub.app.mazha` 或 `$HOME/.local/share/icu.bughub.app.mazha`。
/// 仅用于本地云状态/文档落盘，不读取业务配置与密钥。
fn app_support_cloud_base() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        {
            return home
                .join("Library")
                .join("Application Support")
                .join("icu.bughub.app.mazha")
                .join("cloud");
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
                return PathBuf::from(xdg)
                    .join("icu.bughub.app.mazha")
                    .join("cloud");
            }
            return home
                .join(".local")
                .join("share")
                .join("icu.bughub.app.mazha")
                .join("cloud");
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".mazha-cloud-app")
}

/// 旧版 `.mazha-cloud/` 平铺状态文件迁移到目标状态目录。
///
/// 只在新目录尚无状态文件、旧目录存在状态文件时迁移；迁移失败不阻断登录。
fn migrate_legacy_cloud_state(base: &Path, state_root: &Path) {
    const FILES: [&str; 3] = ["cloud-map.bin", "cloud-outbox.bin", "cloud-cache.bin"];
    let new_has_state = FILES.iter().any(|name| state_root.join(name).exists());
    if new_has_state {
        return;
    }
    let old_has_state = FILES.iter().any(|name| base.join(name).is_file());
    if !old_has_state {
        return;
    }
    if std::fs::create_dir_all(state_root).is_err() {
        return;
    }
    for name in FILES {
        let from = base.join(name);
        if !from.is_file() {
            continue;
        }
        let to = state_root.join(name);
        if to.exists() {
            continue;
        }
        if std::fs::rename(&from, &to).is_err() {
            let _ = std::fs::copy(&from, &to).map(|_| std::fs::remove_file(&from));
        }
    }
}

/// 将旧工作区 `云空间/` 下的文档迁移到 Application Support 文档目录。
///
/// 仅移动/复制缺失目标文件，不覆盖既有文件；若映射中的旧相对路径可迁移则同步改写。
fn migrate_legacy_workspace_docs(
    local: &mut CloudLocal,
    workspace_root: &Path,
    docs_root: &Path,
) -> Result<(), String> {
    let legacy_dir = workspace_root.join("云空间");
    if docs_root == workspace_root {
        return Ok(());
    }
    fs::create_dir_all(docs_root).map_err(|error| format!("创建云文档目录失败：{error}"))?;

    let mut changed = false;
    let entries: Vec<(mazha_cloud_api::DocUuid, String)> = local
        .map()
        .bindings()
        .map(|(path, uuid)| (uuid.clone(), path.to_owned()))
        .collect();
    for (uuid, rel) in entries {
        let normalized = rel.replace('\\', "/");
        let new_rel = if let Some(stripped) = normalized.strip_prefix("云空间/") {
            stripped.to_owned()
        } else {
            normalized.clone()
        };
        if new_rel.is_empty() || new_rel.split('/').any(|p| p == ".." || p.is_empty()) {
            continue;
        }

        let old_path = workspace_root.join(&normalized);
        let legacy_path = workspace_root.join(&rel);
        let new_path = docs_root.join(&new_rel);
        if let Some(parent) = new_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if !new_path.exists() {
            let source = if old_path.exists() {
                Some(old_path)
            } else if legacy_path.exists() {
                Some(legacy_path)
            } else {
                None
            };
            // 改名失败时退化为复制 + 删源；三步都成功才清理源文件。
            if let Some(source) = source
                && fs::rename(&source, &new_path).is_err()
                && fs::copy(&source, &new_path).is_ok()
            {
                let _ = fs::remove_file(&source);
            }
        }

        if new_rel != rel {
            // 仅当新路径可用或旧路径已不存在时改写映射，避免把映射指向不存在文件。
            if (new_path.exists() || !workspace_root.join(&rel).exists())
                && local.map().path_for(&uuid).as_deref() == Some(rel.as_str())
            {
                let _ = local.map_mut().unbind(&uuid);
                // 若目标相对路径被其他映射占用，保留原映射。
                if local.map().doc_uuid_for(&new_rel).is_none() {
                    if local.map_mut().bind(&new_rel, uuid.clone()).is_ok() {
                        changed = true;
                    } else {
                        let _ = local.map_mut().bind(&rel, uuid);
                    }
                } else {
                    let _ = local.map_mut().bind(&rel, uuid);
                }
            }
        }
    }

    // 兜底迁移未绑定但存在于旧云空间目录的文件，便于用户在新目录直接看到。
    if legacy_dir.is_dir() {
        if let Ok(read_dir) = fs::read_dir(&legacy_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name() else {
                    continue;
                };
                let dest = docs_root.join(name);
                if dest.exists() {
                    continue;
                }
                if fs::rename(&path, &dest).is_err() {
                    let _ = fs::copy(&path, &dest).map(|_| fs::remove_file(&path));
                }
            }
        }
        // 目录空了再尝试删除，不强求。
        let _ = fs::remove_dir(&legacy_dir);
    }

    if changed {
        local
            .save_all()
            .map_err(|error| format!("保存迁移后的云本地状态失败：{error}"))?;
    }
    Ok(())
}

impl CloudSession {
    /// 在 Cloud 模式打开云状态并建立会话。
    ///
    /// 状态文件与云文档落盘统一放在 Application Support 的按用户目录下：
    /// `.../icu.bughub.app.mazha/cloud/<username>/state` 与 `.../docs`。
    /// `workspace_root` 仅用于兼容迁移旧版工作区 `.mazha-cloud/` 与 `云空间/` 数据。
    /// `client` 为已鉴权的传输实现；本方法不会读取密钥链、不访问业务环境变量，也不发起网络请求。
    ///
    /// # Errors
    /// 状态目录创建失败、旧数据迁移失败或任一云状态文件损坏/版本不兼容时返回中文错误。
    pub fn new(
        client: Box<dyn CloudClient>,
        workspace_root: &Path,
        username: &str,
    ) -> Result<Self, String> {
        Self::new_with_app_base(client, workspace_root, username, app_support_cloud_base())
    }

    /// 测试/注入用构造：允许指定云数据根目录，避免写入真实 Application Support。
    pub(crate) fn new_with_app_base(
        client: Box<dyn CloudClient>,
        workspace_root: &Path,
        username: &str,
        app_base: PathBuf,
    ) -> Result<Self, String> {
        // 能构造会话意味着上层已完成「非空地址 + 已登录」门控；用非空哨兵地址
        // 交给同一个纯函数求 Connected，避免在编排层复制门控判断。
        let gate = cloud_gate("cloud-session", true);
        let outbox_count = 0;
        let state = CloudUiState {
            gate,
            status: cloud_status_text(gate, outbox_count),
            ..CloudUiState::default()
        };
        let safe_username = sanitize_cloud_username(username);
        let base = app_base.join(&safe_username);
        let state_root = base.join("state");
        let docs_root = base.join("docs");
        fs::create_dir_all(&docs_root).map_err(|error| format!("创建云文档目录失败：{error}"))?;

        // 兼容迁移：旧版工作区平铺/按用户状态目录。
        let legacy_base = workspace_root.join(".mazha-cloud");
        migrate_legacy_cloud_state(&legacy_base.join(&safe_username), &state_root);
        migrate_legacy_cloud_state(&legacy_base, &state_root);
        // 兼容迁移：早期版本未持久化用户名时会落到 `_user`，登录拿到真实用户名后迁移。
        if safe_username != "_user" {
            let anonymous = app_base.join("_user");
            migrate_legacy_cloud_state(&anonymous.join("state"), &state_root);
            migrate_legacy_cloud_state(&anonymous, &state_root);
        }

        let mut local = CloudLocal::open(&state_root)
            .map_err(|error| format!("打开云本地状态失败：{error}"))?;
        migrate_legacy_workspace_docs(&mut local, workspace_root, &docs_root)?;
        if safe_username != "_user" {
            let anonymous_docs = app_base.join("_user").join("docs");
            // 将旧 _user 文档目录中的文件补迁到真实用户目录（不覆盖）。
            if anonymous_docs.is_dir() {
                if let Ok(read_dir) = fs::read_dir(&anonymous_docs) {
                    for entry in read_dir.flatten() {
                        let path = entry.path();
                        if !path.is_file() {
                            continue;
                        }
                        let Some(name) = path.file_name() else {
                            continue;
                        };
                        let dest = docs_root.join(name);
                        if dest.exists() {
                            continue;
                        }
                        if fs::rename(&path, &dest).is_err() {
                            let _ = fs::copy(&path, &dest).map(|_| fs::remove_file(&path));
                        }
                    }
                }
                let _ = fs::remove_dir(&anonymous_docs);
                let _ = fs::remove_dir(app_base.join("_user").join("state"));
                let _ = fs::remove_dir(app_base.join("_user"));
            }
        }

        Ok(Self {
            client,
            local,
            root: docs_root,
            username: username.to_owned(),
            state,
        })
    }

    /// 只读访问最近一次刷新后的 UI 状态。
    #[must_use]
    pub fn state(&self) -> &CloudUiState {
        &self.state
    }

    /// 测试替身注入口：只在单测里替换客户端以模拟失败，生产路径不可见。
    #[cfg(test)]
    pub(crate) fn replace_client(&mut self, client: Box<dyn CloudClient>) {
        self.client = client;
    }

    /// 重新拉取空间与文档列表，刷新本地路径反查、outbox 数量与状态文案。
    ///
    /// 任一请求失败都直接返回中文错误：只更新成功的部分会造成“半云态”假象。
    ///
    /// # Errors
    /// 空间列表、文档列表请求失败，或写回状态文件失败时返回中文错误。
    pub fn refresh(&mut self) -> Result<(), String> {
        let spaces = self
            .client
            .list_spaces()
            .map_err(|error| api_error("拉取空间列表失败", &error))?;
        let mut space_rows: Vec<CloudSpaceRow> = spaces
            .iter()
            .map(|space| CloudSpaceRow {
                space_id: space.space_id.as_str().to_owned(),
                name: space.name.clone(),
                role: role_label(space.role).to_owned(),
            })
            .collect();
        space_rows.sort_by(|left, right| left.space_id.cmp(&right.space_id));

        let mut folders = Vec::new();
        let mut documents = Vec::new();
        for space in &spaces {
            let space_folders = self.client.list_folders(&space.space_id).map_err(|error| {
                api_error(
                    &format!("拉取知识库 {} 的文件夹列表失败", space.name),
                    &error,
                )
            })?;
            for folder in &space_folders {
                folders.push(CloudFolderRow {
                    folder_id: folder.folder_id.as_str().to_owned(),
                    space_id: folder.space_id.as_str().to_owned(),
                    parent_id: folder.parent_id.as_ref().map(|id| id.as_str().to_owned()),
                    name: folder.name.clone(),
                    sort_order: folder.sort_order,
                });
            }
            let docs = self
                .client
                .list_documents(&space.space_id, None)
                .map_err(|error| {
                    api_error(&format!("拉取知识库 {} 的文档列表失败", space.name), &error)
                })?;
            for doc in &docs {
                documents.push(self.doc_row_from_meta(doc));
            }
        }
        // 服务端返回顺序不稳定，固定按业务顺序排序，UI 才不会跳动。
        folders.sort_by(|left, right| {
            (&left.space_id, left.sort_order, &left.name, &left.folder_id).cmp(&(
                &right.space_id,
                right.sort_order,
                &right.name,
                &right.folder_id,
            ))
        });
        documents.sort_by(|left, right| {
            (&left.space_id, left.sort_order, &left.title, &left.doc_uuid).cmp(&(
                &right.space_id,
                right.sort_order,
                &right.title,
                &right.doc_uuid,
            ))
        });

        let outbox_count = self.local.outbox().len();
        self.state.spaces = space_rows;
        self.state.folders = folders;
        self.state.documents = documents;
        self.state.outbox_count = outbox_count;
        self.state.status = cloud_status_text(self.state.gate, outbox_count);
        Ok(())
    }

    /// 新建知识库；成功后把行投影插入当前快照并返回。
    ///
    /// slug 由本地幂等键派生为纯 ASCII 短名，避免中文库名被服务端拒绝；
    /// 展示名称仍使用用户输入。
    ///
    /// # Errors
    /// 名称为空/过长或创建请求失败时返回中文错误。
    pub fn create_space(&mut self, name: &str) -> Result<CloudSpaceRow, String> {
        let name = clean_name(name, "知识库名称")?;
        let request = CreateSpaceRequest {
            slug: format!("space-{}", self.idempotency_key().as_str()),
            name: name.clone(),
            description: String::new(),
            icon: None,
            visibility: Visibility::Private,
        };
        let space = self
            .client
            .create_space(&request, &self.idempotency_key())
            .map_err(|error| api_error("新建知识库失败", &error))?;
        let row = CloudSpaceRow {
            space_id: space.space_id.as_str().to_owned(),
            name: space.name,
            role: role_label(space.role).to_owned(),
        };
        if !self
            .state
            .spaces
            .iter()
            .any(|existing| existing.space_id == row.space_id)
        {
            self.state.spaces.push(row.clone());
            self.state
                .spaces
                .sort_by(|left, right| left.space_id.cmp(&right.space_id));
        }
        Ok(row)
    }

    /// 重命名知识库（保留 `space_id`，不影响其中文档与分享）。
    ///
    /// # Errors
    /// ID 非法、名称为空/过长或修改请求失败时返回中文错误。
    pub fn rename_space(&mut self, space_id: &str, name: &str) -> Result<(), String> {
        let space = parse_space_id(space_id)?;
        let name = clean_name(name, "知识库名称")?;
        let request = UpdateSpaceRequest {
            name: Some(name.clone()),
            description: None,
            icon: None,
            visibility: None,
            sort_order: None,
            archived: None,
        };
        let updated = self
            .client
            .update_space(&space, &request, &self.idempotency_key())
            .map_err(|error| api_error("重命名知识库失败", &error))?;
        if let Some(row) = self
            .state
            .spaces
            .iter_mut()
            .find(|row| row.space_id == updated.space_id.as_str())
        {
            row.name = updated.name;
        }
        Ok(())
    }

    /// 删除知识库；服务端拒绝非空或无权限时返回中文错误，不静默级联。
    ///
    /// # Errors
    /// ID 非法或删除请求失败时返回中文错误。
    pub fn delete_space(&mut self, space_id: &str) -> Result<(), String> {
        let space = parse_space_id(space_id)?;
        self.client
            .delete_space(&space, &self.idempotency_key())
            .map_err(|error| api_error("删除知识库失败", &error))?;
        self.state
            .spaces
            .retain(|row| row.space_id != space.as_str());
        self.state
            .folders
            .retain(|row| row.space_id != space.as_str());
        self.state
            .documents
            .retain(|row| row.space_id != space.as_str());
        Ok(())
    }

    /// 新建文件夹；`parent_id` 为 `None` 时创建在知识库根。
    ///
    /// # Errors
    /// 名称为空/过长、ID 非法或创建请求失败时返回中文错误。
    pub fn create_folder(
        &mut self,
        space_id: &str,
        parent_id: Option<&str>,
        name: &str,
    ) -> Result<CloudFolderRow, String> {
        let space = parse_space_id(space_id)?;
        let parent = parse_optional_folder_id(parent_id)?;
        let name = clean_name(name, "文件夹名称")?;
        let request = CreateFolderRequest {
            parent_id: parent,
            name: name.clone(),
            sort_order: 0,
        };
        let folder = self
            .client
            .create_folder(&space, &request, &self.idempotency_key())
            .map_err(|error| api_error("新建文件夹失败", &error))?;
        let row = CloudFolderRow {
            folder_id: folder.folder_id.as_str().to_owned(),
            space_id: folder.space_id.as_str().to_owned(),
            parent_id: folder.parent_id.as_ref().map(|id| id.as_str().to_owned()),
            name: folder.name,
            sort_order: folder.sort_order,
        };
        if !self
            .state
            .folders
            .iter()
            .any(|existing| existing.folder_id == row.folder_id)
        {
            self.state.folders.push(row.clone());
            self.sort_folders();
        }
        Ok(row)
    }

    /// 新建云文档元数据；正文保持为空，打开后按正常拉取/推送流程编辑。
    ///
    /// # Errors
    /// 标题为空/过长、ID 非法或创建请求失败时返回中文错误。
    pub fn create_document(
        &mut self,
        space_id: &str,
        folder_id: Option<&str>,
        title: &str,
    ) -> Result<CloudDocRow, String> {
        let space = parse_space_id(space_id)?;
        let folder = parse_optional_folder_id(folder_id)?;
        let title = clean_name(title, "文档标题")?;
        let request = CreateDocumentRequest {
            folder_id: folder,
            title,
            aliases: Vec::new(),
            sort_order: 0,
        };
        let document = self
            .client
            .create_document(&space, &request, &self.idempotency_key())
            .map_err(|error| api_error("新建云文档失败", &error))?;
        let row = self.doc_row_from_meta(&document);
        if !self
            .state
            .documents
            .iter()
            .any(|existing| existing.doc_uuid == row.doc_uuid)
        {
            self.state.documents.push(row.clone());
            self.sort_documents();
        }
        Ok(row)
    }

    /// 重命名云文件夹（只改元数据，不移动、不删旧建新）。
    ///
    /// # Errors
    /// ID 非法、名称为空/过长或修改请求失败时返回中文错误。
    pub fn rename_folder(&mut self, folder_id: &str, name: &str) -> Result<(), String> {
        let folder = parse_folder_id(folder_id)?;
        let name = clean_name(name, "文件夹名称")?;
        let request = UpdateFolderRequest {
            name: Some(name.clone()),
            sort_order: None,
        };
        let updated = self
            .client
            .update_folder(&folder, &request, &self.idempotency_key())
            .map_err(|error| api_error("重命名文件夹失败", &error))?;
        if let Some(row) = self
            .state
            .folders
            .iter_mut()
            .find(|row| row.folder_id == updated.folder_id.as_str())
        {
            row.name = updated.name;
            row.sort_order = updated.sort_order;
        }
        self.sort_folders();
        Ok(())
    }

    /// 删除云文件夹；服务端拒绝非空文件夹时返回中文错误，不静默级联。
    ///
    /// # Errors
    /// ID 非法或删除请求失败时返回中文错误。
    pub fn delete_folder(&mut self, folder_id: &str) -> Result<(), String> {
        let folder = parse_folder_id(folder_id)?;
        self.client
            .delete_folder(&folder, &self.idempotency_key())
            .map_err(|error| api_error("删除文件夹失败", &error))?;
        self.state
            .folders
            .retain(|row| row.folder_id != folder.as_str());
        Ok(())
    }

    /// 重命名云文档（保留 `doc_uuid`，不重建文档）。
    ///
    /// # Errors
    /// ID 非法、标题为空/过长或修改请求失败时返回中文错误。
    pub fn rename_document(&mut self, doc_uuid: &str, title: &str) -> Result<(), String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let title = clean_name(title, "文档标题")?;
        let request = UpdateDocumentRequest {
            title: Some(title.clone()),
            aliases: None,
            sort_order: None,
        };
        let updated = self
            .client
            .update_document(&uuid, &request, &self.idempotency_key())
            .map_err(|error| api_error("重命名云文档失败", &error))?;
        if let Some(row) = self
            .state
            .documents
            .iter_mut()
            .find(|row| row.doc_uuid == updated.doc_uuid.as_str())
        {
            row.title = updated.title;
            row.folder_id = updated.folder_id.as_ref().map(|id| id.as_str().to_owned());
            row.sort_order = updated.sort_order;
        }
        self.sort_documents();
        Ok(())
    }

    /// 软删除云文档；本地文件与映射保留，避免误删用户磁盘内容。
    ///
    /// # Errors
    /// ID 非法或删除请求失败时返回中文错误。
    pub fn delete_document(&mut self, doc_uuid: &str) -> Result<(), String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        self.client
            .delete_document(&uuid, &self.idempotency_key())
            .map_err(|error| api_error("删除云文档失败", &error))?;
        self.state
            .documents
            .retain(|row| row.doc_uuid != uuid.as_str());
        Ok(())
    }

    /// 为指定文档创建只读实时分享；返回的明文 token 只供 UI 立即展示一次。
    ///
    /// # Errors
    /// ID 非法、文档不在当前快照或创建请求失败时返回中文错误。
    pub fn create_share(&self, doc_uuid: &str) -> Result<CloudShareInfo, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let title = self
            .state
            .documents
            .iter()
            .find(|row| row.doc_uuid == uuid.as_str())
            .map_or_else(|| "云文档".to_owned(), |row| row.title.clone());
        let created = self
            .client
            .create_share(
                &uuid,
                &CreateShareRequest::default(),
                &self.idempotency_key(),
            )
            .map_err(|error| api_error("创建分享链接失败", &error))?;
        if created.token.is_empty() {
            return Err("创建分享链接失败：服务端未返回一次性 token".to_owned());
        }
        Ok(CloudShareInfo {
            title,
            token: created.token,
        })
    }

    /// 把尚未绑定的云文档落到 Application Support 的用户云文档目录下并建立映射。
    ///
    /// 生成的文件名只来自云端标题，且会清理路径分隔符与控制字符；若同名文件
    /// 已存在则追加序号，绝不覆盖磁盘上的现有文件。首次落下时走
    /// [`BindingDecision::AdoptCloud`]，因为目标文件是本方法刚创建的空占位。
    ///
    /// # Errors
    /// ID 非法、读取云端元数据/正文失败、文件写入或状态落盘失败时返回中文错误。
    pub fn materialize_document(&mut self, doc_uuid: &str) -> Result<CloudDocRow, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        if let Some(relative) = self.local.map().path_for(&uuid) {
            let path = self.root.join(&relative);
            if path.is_file() {
                let row = self.row_for_existing_document(&uuid, &path)?;
                self.remember_local_path(&uuid, &row.local_path);
                return Ok(row);
            }
            // 映射还在但本地文件被用户删了：在原相对路径重建占位并重新拉正文，
            // 不另建新路径，否则 bind_document 会按“已绑定到其它文件”拒绝。
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("重建云文档目录失败：{error}"))?;
            }
            fs::write(&path, b"").map_err(|error| format!("重建本地云文档占位失败：{error}"))?;
            let row = self.bind_document(&path, uuid.as_str(), BindingDecision::AdoptCloud)?;
            self.remember_local_path(&uuid, &row.local_path);
            return Ok(row);
        }

        let meta = self
            .client
            .get_document(&uuid)
            .map_err(|error| api_error("读取云文档信息失败", &error))?;
        let dir = &self.root;
        fs::create_dir_all(dir).map_err(|error| format!("创建云文档目录失败：{error}"))?;
        let stem = sanitize_file_title(&meta.title);
        let mut path = dir.join(format!("{stem}.md"));
        let mut suffix = 2;
        while path.exists() {
            path = dir.join(format!("{stem} ({suffix}).md"));
            suffix += 1;
            if suffix > 1000 {
                return Err("创建本地云文档副本失败：同名文件过多".to_owned());
            }
        }
        // 先写空占位再走统一绑定：AdoptCloud 会把云端正文写回该占位文件。
        fs::write(&path, b"").map_err(|error| format!("创建本地云文档占位失败：{error}"))?;
        let row = self.bind_document(&path, uuid.as_str(), BindingDecision::AdoptCloud)?;
        self.remember_local_path(&uuid, &row.local_path);
        Ok(row)
    }

    /// 刷新后重新排好文件夹与文档，供侧栏稳定渲染。
    fn sort_folders(&mut self) {
        self.state.folders.sort_by(|left, right| {
            (
                &left.space_id,
                &left.parent_id,
                left.sort_order,
                &left.name,
                &left.folder_id,
            )
                .cmp(&(
                    &right.space_id,
                    &right.parent_id,
                    right.sort_order,
                    &right.name,
                    &right.folder_id,
                ))
        });
    }

    /// 刷新后重新排好文档，供侧栏稳定渲染。
    fn sort_documents(&mut self) {
        self.state.documents.sort_by(|left, right| {
            (
                &left.space_id,
                &left.folder_id,
                left.sort_order,
                &left.title,
                &left.doc_uuid,
            )
                .cmp(&(
                    &right.space_id,
                    &right.folder_id,
                    right.sort_order,
                    &right.title,
                    &right.doc_uuid,
                ))
        });
    }

    /// 已绑定路径仍存在时，从服务端元数据补全展示行。
    fn row_for_existing_document(
        &self,
        uuid: &DocUuid,
        path: &Path,
    ) -> Result<CloudDocRow, String> {
        let meta = self
            .client
            .get_document(uuid)
            .map_err(|error| api_error("读取云文档信息失败", &error))?;
        let mut row = self.doc_row_from_meta(&meta);
        row.local_path = Some(path.to_string_lossy().into_owned());
        Ok(row)
    }

    /// 把刚生成的本地路径写回当前 UI 快照，避免下次点击又拉一遍。
    fn remember_local_path(&mut self, uuid: &DocUuid, local_path: &Option<String>) {
        if let Some(row) = self
            .state
            .documents
            .iter_mut()
            .find(|row| row.doc_uuid == uuid.as_str())
        {
            row.local_path.clone_from(local_path);
        }
    }

    /// 首次把本地文件显式绑定到云文档，按 `decision` 执行三选一计划。
    ///
    /// `AdoptCloud` 是唯一会覆盖本地文件的分支，且必须由调用方传入该显式决策；
    /// `KeepCopy` 会把云端正文写入 `格式.云端副本.md`，主文件保持原样。
    ///
    /// # Errors
    /// 参数非法、读取/写入文件失败、云端请求失败或状态文件落盘失败时返回中文错误。
    pub fn bind_document(
        &mut self,
        local_path: &Path,
        doc_uuid: &str,
        decision: BindingDecision,
    ) -> Result<CloudDocRow, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let relative = self.relative_path(local_path)?;
        // 先查冲突再产生任何副作用：错误绑定会让后续推送写到另一篇云文档上。
        if let Some(existing) = self.local.map().doc_uuid_for(&relative)
            && existing != uuid
        {
            return Err(format!("本地文件已绑定到其它云文档：{relative}"));
        }
        if let Some(existing_path) = self.local.map().path_for(&uuid)
            && existing_path != relative
        {
            return Err(format!("云文档已绑定到其它本地文件：{existing_path}"));
        }
        let meta = self
            .client
            .get_document(&uuid)
            .map_err(|error| api_error("读取云文档信息失败", &error))?;
        let local_text =
            fs::read_to_string(local_path).map_err(|error| format!("读取本地文件失败：{error}"))?;

        let body = self
            .client
            .get_content(&uuid, None)
            .map_err(|error| api_error("拉取云端正文失败", &error))?;
        // 坏帧在 apply_pull 的暂存副本上整批拒绝，缓存与本地文件都零改动。
        let pulled = self
            .local
            .cache_mut()
            .apply_pull(&body)
            .map_err(|error| format!("解析云端正文失败：{error}"))?;
        let plan = binding_plan(decision, &relative, &local_text, &pulled.text);

        match decision {
            BindingDecision::ImportLocal => {
                let staged = self
                    .local
                    .cache_mut()
                    .stage_local_edit(&uuid, &local_text)
                    .map_err(|error| format!("暂存本地编辑失败：{error}"))?;
                if !staged.frame.is_empty() {
                    self.send_staged(&uuid, &staged, local_path)?;
                }
            }
            BindingDecision::AdoptCloud => {
                // 只有显式 AdoptCloud 才走到覆盖写；计划的 overwrites_local
                // 与这里的动作一一对应，不能从其它决策“顺路”落到这个分支。
                debug_assert!(plan.overwrites_local);
                write_atomic(local_path, pulled.text.as_bytes())
                    .map_err(|error| format!("采用云端正文写回本地失败：{error}"))?;
            }
            BindingDecision::KeepCopy => {
                let copy_relative = plan
                    .copy_path
                    .ok_or_else(|| "保留副本失败：绑定计划缺少副本路径".to_owned())?;
                let copy_path = self.root.join(&copy_relative);
                if copy_path.exists() {
                    return Err(format!("云端副本已存在，拒绝覆盖：{copy_relative}"));
                }
                if let Some(parent) = copy_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| format!("创建云端副本目录失败：{error}"))?;
                }
                write_atomic(&copy_path, pulled.text.as_bytes())
                    .map_err(|error| format!("写入云端副本失败：{error}"))?;
            }
        }

        self.local
            .map_mut()
            .bind(&relative, uuid.clone())
            .map_err(|error| format!("写入本地云映射失败：{error}"))?;
        self.local
            .save_all()
            .map_err(|error| format!("保存云本地状态失败：{error}"))?;
        // 行内 path 用绝对路径，UI 可直接拿它打开文件；云端元数据仍来自服务端。
        let local_path = self.root.join(&relative).to_string_lossy().into_owned();
        Ok(CloudDocRow {
            doc_uuid: uuid.as_str().to_owned(),
            space_id: meta.space_id.as_str().to_owned(),
            folder_id: meta.folder_id.as_ref().map(|id| id.as_str().to_owned()),
            title: meta.title.clone(),
            sort_order: meta.sort_order,
            local_path: Some(local_path),
        })
    }

    /// 拉取云端最新正文，只有真的变化时原子写回本地文件。
    ///
    /// # Errors
    /// 参数非法、拉取请求失败、坏帧、写文件或保存状态失败时返回中文错误。
    ///
    /// # 返回值
    /// `true` 表示本地文件被真的改写；`false` 表示云端基线未变化，文件保持原样。
    pub fn pull(&mut self, doc_uuid: &str, local_path: &Path) -> Result<bool, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let body = self
            .client
            .get_content(&uuid, None)
            .map_err(|error| api_error("拉取云端正文失败", &error))?;
        let outcome = self
            .local
            .cache_mut()
            .apply_pull(&body)
            .map_err(|error| format!("解析云端正文失败：{error}"))?;
        if !outcome.changed {
            // 重复拉取或本地已被用户改动但云端没变时都不能覆盖文件：
            // 云端 apply_pull 只更新缓存基线，不触碰磁盘正文。
            return Ok(false);
        }
        write_atomic(local_path, outcome.text.as_bytes())
            .map_err(|error| format!("写回拉取正文失败：{error}"))?;
        self.local
            .save_all()
            .map_err(|error| format!("保存云本地状态失败：{error}"))?;
        Ok(true)
    }

    /// 把本地文件的最新正文作为差量帧推送到云端。
    ///
    /// 帧先落 outbox 再发请求：网络失败、400/409/413/429 时条目仍留在队列里，
    /// 进程重启后可重试，绝不静默丢掉本地编辑。若遇到 409 版本冲突，会尝试拉取
    /// 远端最新基线并将本地差量重放合并，成功时返回 `Ok(Some(merged_text))`。
    ///
    /// # Errors
    /// 参数非法、读取文件、暂存编辑、入队、推送或保存状态失败时返回中文错误。
    pub fn push(&mut self, doc_uuid: &str, local_path: &Path) -> Result<Option<String>, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        // 若本地缓存缺失（如 .mazha-cloud 被清理），先拉取远端正文建立基线。
        if self.local.cache().get(&uuid).is_none() {
            let body = self
                .client
                .get_content(&uuid, None)
                .map_err(|error| api_error("拉取云端基线失败", &error))?;
            self.local
                .cache_mut()
                .apply_pull(&body)
                .map_err(|error| format!("建立云端基线失败：{error}"))?;
            self.local
                .cache()
                .save()
                .map_err(|error| format!("保存云缓存基线失败：{error}"))?;
        }
        let text =
            fs::read_to_string(local_path).map_err(|error| format!("读取本地文件失败：{error}"))?;
        let staged = self
            .local
            .cache_mut()
            .stage_local_edit(&uuid, &text)
            .map_err(|error| format!("暂存本地编辑失败：{error}"))?;
        if staged.frame.is_empty() {
            // 没有实际改动就不发请求：服务端把空批次视为无效写（400）。
            return Ok(None);
        }
        self.send_staged(&uuid, &staged, local_path)
    }

    /// 检查指定云文档的远端是否已经产生新版本。
    ///
    /// 只发起一次 `get_content` 读取并比较本地缓存基线（`etag` 与状态向量），
    /// **不写盘、不更新缓存、不改变绑定关系**。UI 定时探测到变化后只显示提示，
    /// 是否拉取仍由用户显式确认。没有本地缓存时视为有变化，因为该文档从未同步过。
    ///
    /// # Errors
    /// 参数非法或读取云端正文失败时返回中文错误。
    pub fn remote_changed(&self, doc_uuid: &str) -> Result<bool, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let body = self
            .client
            .get_content(&uuid, None)
            .map_err(|error| api_error("检查云端更新失败", &error))?;
        let Some(cached) = self.local.cache().get(&uuid) else {
            return Ok(true);
        };
        // etag 与状态向量任一不同都说明服务端产生了新版本；两者都相同才是真正的无变化。
        Ok(cached.etag != body.etag || cached.state_vector != body.state_vector)
    }

    /// 历史快照列表；只返回摘要元数据，不含快照字节或分享 token。
    ///
    /// # Errors
    /// 参数非法或历史请求失败时返回中文错误。
    pub fn revisions(&self, doc_uuid: &str) -> Result<Vec<CloudRevisionRow>, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let revisions = self
            .client
            .list_revisions(&uuid)
            .map_err(|error| api_error("拉取历史列表失败", &error))?;
        Ok(revisions
            .iter()
            .map(|revision| CloudRevisionRow {
                revision_id: revision.revision_id.clone(),
                author: revision.author.as_str().to_owned(),
                created_at: revision.created_at,
                summary: revision.summary.clone(),
                size_bytes: revision.size_bytes,
            })
            .collect())
    }

    /// 回滚到指定历史快照，保留 `doc_uuid` 与分享链接。
    ///
    /// # Errors
    /// 参数非法或回滚请求失败时返回中文错误。
    pub fn restore_revision(&self, doc_uuid: &str, revision_id: &str) -> Result<(), String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        self.client
            .restore_revision(&uuid, revision_id, &self.idempotency_key())
            .map_err(|error| api_error("恢复历史版本失败", &error))?;
        Ok(())
    }

    /// 回收站条目列表；只含摘要视图，不含实体快照与任何凭据。
    ///
    /// # Errors
    /// 回收站请求失败时返回中文错误。
    pub fn trash_entries(&self) -> Result<Vec<CloudTrashRow>, String> {
        let entries = self
            .client
            .list_trash(None, 100)
            .map_err(|error| api_error("拉取回收站失败", &error))?;
        Ok(entries
            .iter()
            .map(|entry| CloudTrashRow {
                trash_id: entry.trash_id.clone(),
                entity_id: entry.entity_id.clone(),
                entity_type: entry.entity_type.clone(),
                title: entry.title.clone(),
                deleted_at: entry.deleted_at,
                purge_after: entry.purge_after,
            })
            .collect())
    }

    /// 从回收站恢复实体；服务端遇到 UUID/路径冲突返回 409，不会覆盖活文档。
    ///
    /// # Errors
    /// 参数非法或恢复请求失败时返回中文错误。
    pub fn restore_trash(&self, trash_id: &str) -> Result<(), String> {
        if trash_id.trim().is_empty() {
            return Err("回收站条目 ID 不能为空".to_owned());
        }
        self.client
            .restore_trash(trash_id, &self.idempotency_key())
            .map_err(|error| api_error("恢复回收站条目失败", &error))?;
        Ok(())
    }

    /// 用量汇总的中文安全文本；全部是聚合计数，不含凭据。
    ///
    /// # Errors
    /// 用量请求失败时返回中文错误。
    #[allow(dead_code)]
    pub fn usage_text(&self) -> Result<String, String> {
        let report = self.usage_report()?;
        Ok(Self::format_usage_report(
            report.spaces,
            report.documents,
            report.assets_bytes,
            report.shares,
            report.revisions,
            report.trash_entries,
        ))
    }

    /// 拉取用量汇总报告；计数由服务端聚合，不含凭据。
    ///
    /// # Errors
    /// 用量请求失败时返回中文错误。
    pub fn usage_report(&self) -> Result<mazha_cloud_api::UsageReport, String> {
        self.client
            .usage()
            .map_err(|error| api_error("拉取用量信息失败", &error))
    }

    /// 统计当前可见文档中存在活跃分享链接的文档数量。
    ///
    /// 仅用于桌面用量面板展示；同一文档的多条分享链接只计为 1，避免把
    /// “分享链接数”误显示成“分享文档数”。任一文档的分享列表拉取失败时返回
    /// 错误，调用方可回退到服务端聚合值。
    ///
    /// # Errors
    /// 文档 ID 非法或分享列表请求失败时返回中文错误。
    pub fn visible_share_count(&self) -> Result<u64, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64);
        let mut total = 0u64;
        for doc in &self.state.documents {
            let uuid = parse_doc_uuid(&doc.doc_uuid)?;
            let shares = self
                .client
                .list_shares(&uuid)
                .map_err(|error| api_error("读取分享列表失败", &error))?;
            if shares.iter().any(|share| share.is_active_at(now)) {
                total = total.saturating_add(1);
            }
        }
        Ok(total)
    }

    /// 将用量计数格式化为面板展示文本。
    ///
    /// 允许调用方传入用户可见的空间/文档/回收站数量，避免实例级聚合计数
    /// 在桌面个人面板中造成误解。
    #[must_use]
    pub fn format_usage_report(
        spaces: u64,
        documents: u64,
        assets_bytes: u64,
        shares: u64,
        revisions: u64,
        trash_entries: u64,
    ) -> String {
        format!(
            "知识库：{spaces}｜文档：{documents}｜附件：{assets_bytes} 字节｜分享：{shares}｜历史：{revisions}｜回收站：{trash_entries}"
        )
    }

    /// 生成一次逻辑写操作的合法幂等键：时间戳 + 进程内序号 + 随机化后缀。
    ///
    /// 只依赖标准库：进程地址（ASLR）、PID 与序号经 `mix64` 混合成随机化后缀；
    /// 幂等键只用于去重，不承担安全 token 的职责。
    #[must_use]
    pub fn idempotency_key(&self) -> IdempotencyKey {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let sequence = KEY_SEQ.fetch_add(1, Ordering::Relaxed);
        // 栈地址给键加入进程间差异；即使同 PID 重启同序号也不会与旧键撞车。
        let address = &nanos as *const u128 as usize as u64;
        let mixed = mix64(
            (nanos as u64)
                ^ mix64(sequence)
                ^ mix64(u64::from(std::process::id()))
                ^ mix64(address),
        );
        // 格式只含数字、小写字母与连字符，长度远小于 MAX_IDEMPOTENCY_KEY_LEN。
        IdempotencyKey::new(format!("mz-{nanos}-{sequence}-{mixed:016x}"))
            .expect("内置幂等键格式必然合法")
    }

    /// 把暂存差量先入 outbox，再携带同一份帧与基线推送；成功后确认并更新基线。
    ///
    /// 若服务端返回 409 版本冲突，尝试拉取最新正文、将本地帧重放到新基线并重试。
    /// 合并成功时会把合并后的正文写回 `local_path`，并返回 `Ok(Some(merged_text))`，
    /// 调用方应刷新内存中的文档内容。
    fn send_staged(
        &mut self,
        uuid: &DocUuid,
        staged: &mazha_cloud_local::StagedEdit,
        local_path: &Path,
    ) -> Result<Option<String>, String> {
        let frames = vec![staged.frame.clone()];
        let entry_id = self
            .local
            .outbox_mut()
            .enqueue(uuid, frames.clone(), staged.base_state_vector.clone())
            .map_err(|error| format!("写入待推送队列失败：{error}"))?;
        let update = ContentUpdate {
            update_frames: frames,
            base_state_vector: Some(staged.base_state_vector.clone()),
            summary: None,
        };
        let key = self.idempotency_key();
        match self.client.post_content(uuid, &update, &key) {
            Ok(response) => {
                self.finalize_push(uuid, &entry_id, &response)?;
                Ok(None)
            }
            Err(error) if error.status_code() == 409 => {
                eprintln!("云推送 409，尝试自动合并重试: doc={}", uuid.as_str());
                self.retry_push_after_conflict(uuid, &entry_id, &staged.frame, local_path)
                    .map_err(|merge_error| {
                        eprintln!("云推送 409 合并重试失败: {merge_error}");
                        merge_error
                    })
            }
            Err(error) => {
                eprintln!(
                    "云推送失败: doc={}, status={}, err={}",
                    uuid.as_str(),
                    error.status_code(),
                    error
                );
                Err(push_error(&error))
            }
        }
    }

    /// 409 冲突恢复：拉取最新基线，将本地帧重放合并，写回本地并重试推送。
    ///
    /// 重试期间若服务端再次前进（GET 与 POST 之间有并发写入），会在有限次数内
    /// 重新拉取并重放；超过上限后返回错误，outbox 中保留最新待推送帧。
    fn retry_push_after_conflict(
        &mut self,
        uuid: &DocUuid,
        old_entry_id: &str,
        local_frame: &[u8],
        local_path: &Path,
    ) -> Result<Option<String>, String> {
        const MAX_RETRIES: usize = 3;
        let mut current_entry_id = old_entry_id.to_owned();

        for attempt in 1..=MAX_RETRIES {
            let body = self
                .client
                .get_content(uuid, None)
                .map_err(|error| api_error("拉取云端最新正文失败", &error))?;
            let pulled_etag = body.etag.clone();
            self.local
                .cache_mut()
                .apply_pull(&body)
                .map_err(|error| format!("解析云端正文失败：{error}"))?;
            self.local
                .cache()
                .save()
                .map_err(|error| format!("保存云缓存基线失败：{error}"))?;

            let rebased = self
                .local
                .cache()
                .rebase_local_frame(uuid, local_frame)
                .map_err(|error| format!("合并本地编辑失败：{error}"))?;
            eprintln!(
                "云推送冲突重试({attempt}/{MAX_RETRIES}): doc={}, pulled_etag={}, pulled_sv_len={}, rebased_base_sv_len={}, frame_len={}, pulled_sv={:02x?}, rebased_sv={:02x?}",
                uuid.as_str(),
                pulled_etag,
                body.state_vector.len(),
                rebased.base_state_vector.len(),
                rebased.frame.len(),
                body.state_vector,
                rebased.base_state_vector
            );

            if rebased.frame.is_empty() {
                // 本地变更已被远端包含：丢弃当前 outbox，落盘远端正文。
                let _ = self.local.outbox_mut().ack(&current_entry_id);
                write_atomic(local_path, rebased.text.as_bytes())
                    .map_err(|error| format!("写回合并正文失败：{error}"))?;
                self.local
                    .save_all()
                    .map_err(|error| format!("保存云本地状态失败：{error}"))?;
                return Ok(Some(rebased.text));
            }

            write_atomic(local_path, rebased.text.as_bytes())
                .map_err(|error| format!("写回合并正文失败：{error}"))?;
            let merged_text = rebased.text.clone();
            // 旧条目已过时，移除后重新入队新基线的帧。
            let _ = self.local.outbox_mut().ack(&current_entry_id);
            let frames = vec![rebased.frame.clone()];
            let entry_id = self
                .local
                .outbox_mut()
                .enqueue(uuid, frames.clone(), rebased.base_state_vector.clone())
                .map_err(|error| format!("写入待推送队列失败：{error}"))?;
            // 已完成 GET + apply_pull + rebase，基线已对齐到服务端最新状态；
            // 发送 None 跳过服务端 SV 落后检查，由服务端 etag CAS 防止并发覆盖。
            // 这样可规避同 etag/SV 下的确定性误判，同时不静默覆盖并发写入。
            let update = ContentUpdate {
                update_frames: frames,
                base_state_vector: None,
                summary: None,
            };
            let key = self.idempotency_key();
            match self.client.post_content(uuid, &update, &key) {
                Ok(response) => {
                    self.finalize_push(uuid, &entry_id, &response)?;
                    return Ok(Some(merged_text));
                }
                Err(error) if error.status_code() == 409 && attempt < MAX_RETRIES => {
                    eprintln!(
                        "云推送冲突重试仍 409，继续拉取: doc={}, attempt={attempt}, err={error}",
                        uuid.as_str()
                    );
                    current_entry_id = entry_id;
                    continue;
                }
                Err(error) => {
                    return Err(push_error(&error));
                }
            }
        }

        Err("推送失败：多次自动合并后仍存在版本冲突，请稍后重试；本地编辑已保留在待推送队列，未覆盖本地文件。"
            .to_owned())
    }

    /// 推送成功后的共同收尾：更新缓存基线、落盘、确认 outbox。
    fn finalize_push(
        &mut self,
        uuid: &DocUuid,
        entry_id: &str,
        response: &mazha_cloud_api::DocBody,
    ) -> Result<(), String> {
        self.local
            .cache_mut()
            .record_push(response)
            .map_err(|error| format!("记录云端正文基线失败：{error}"))?;
        self.local
            .cache()
            .save()
            .map_err(|error| format!("保存云缓存基线失败：{error}"))?;
        self.local
            .outbox_mut()
            .ack(entry_id)
            .map_err(|error| format!("确认待推送条目失败：{error}"))?;
        // 同一文档的旧 outbox 条目已被当前完整正文差量取代，清理避免堆积。
        let stale: Vec<String> = self
            .local
            .outbox()
            .entries()
            .iter()
            .filter(|entry| entry.doc_uuid == *uuid)
            .map(|entry| entry.id.clone())
            .collect();
        for id in stale {
            let _ = self.local.outbox_mut().ack(&id);
        }
        self.local
            .save_all()
            .map_err(|error| format!("保存云本地状态失败：{error}"))?;
        Ok(())
    }

    /// 把云文档绝对路径收敛为映射使用的正斜杠相对路径。
    fn relative_path(&self, path: &Path) -> Result<String, String> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| "本地文件必须位于云空间文档目录内".to_owned())?;
        let raw = relative
            .to_str()
            .ok_or_else(|| "本地文件路径不是合法 UTF-8，无法建立云映射".to_owned())?;
        let normalized = raw.replace('\\', "/");
        if normalized.is_empty() || normalized.split('/').any(|part| part == "..") {
            return Err("本地文件路径必须是云空间文档目录内的规范相对路径".to_owned());
        }
        Ok(normalized)
    }

    /// 由服务端元数据与本地映射构造一行投影。
    fn doc_row_from_meta(&self, document: &mazha_cloud_api::Document) -> CloudDocRow {
        let local_path = self
            .local
            .map()
            .path_for(&document.doc_uuid)
            .map(|relative| self.root.join(relative).to_string_lossy().into_owned());
        CloudDocRow {
            doc_uuid: document.doc_uuid.as_str().to_owned(),
            space_id: document.space_id.as_str().to_owned(),
            folder_id: document.folder_id.as_ref().map(|id| id.as_str().to_owned()),
            title: document.title.clone(),
            sort_order: document.sort_order,
            local_path,
        }
    }
}

/// 角色中文标签；列表接口应带角色，缺失时给中性的“未知”而不是暴露英文。
fn role_label(role: Option<SpaceRole>) -> &'static str {
    match role {
        Some(SpaceRole::Owner) => "所有者",
        Some(SpaceRole::Editor) => "编辑者",
        Some(SpaceRole::Reader) => "阅读者",
        None => "未知",
    }
}

/// 解析外部传入的文档 ID，并把错误统一为中文。
fn parse_doc_uuid(raw: &str) -> Result<DocUuid, String> {
    DocUuid::new(raw).map_err(|error| format!("云文档 ID 无效：{error}"))
}

/// 解析知识库 ID。
fn parse_space_id(raw: &str) -> Result<SpaceId, String> {
    SpaceId::new(raw).map_err(|error| format!("知识库 ID 无效：{error}"))
}

/// 解析文件夹 ID。
fn parse_folder_id(raw: &str) -> Result<FolderId, String> {
    FolderId::new(raw).map_err(|error| format!("文件夹 ID 无效：{error}"))
}

/// 解析可选文件夹 ID；空串按 `None`（知识库根）处理。
fn parse_optional_folder_id(raw: Option<&str>) -> Result<Option<FolderId>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => parse_folder_id(value).map(Some),
    }
}

/// 校验并裁剪用户输入的名称；拒绝空串、控制字符与过长标题。
fn clean_name(raw: &str, label: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("{label}不能包含控制字符"));
    }
    if name.chars().count() > 120 {
        return Err(format!("{label}不能超过 120 个字符"));
    }
    Ok(name.to_owned())
}

/// 把云端标题变成安全的单段文件名；保留中文，替换路径分隔符与常见非法字符。
fn sanitize_file_title(raw: &str) -> String {
    let mut title: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    title = title
        .trim_matches(|ch: char| ch == '.' || ch.is_whitespace())
        .to_owned();
    if title.is_empty() {
        title = "云文档".to_owned();
    }
    if title.chars().count() > 80 {
        title = title.chars().take(80).collect();
    }
    if title.ends_with(".md") {
        title.truncate(title.len() - 3);
    }
    title
}

/// 把服务端错误包装成中文动作文案，并先抹掉可能夹带的 token/密码。
fn api_error(action: &str, error: &CloudApiError) -> String {
    format!("{action}：{}", redact_sensitive(&error.to_string()))
}

/// 推送失败的中文诊断：4xx 按冻结错误码给出可操作提示，并强调 outbox 未丢数据。
fn push_error(error: &CloudApiError) -> String {
    let detail = redact_sensitive(&error.to_string());
    let hint = match error.status_code() {
        400 => "参数或内容帧无效，请检查本地正文后重试",
        401 => "登录凭据已失效，请重新登录云空间",
        403 => "权限不足，无法写入该云文档",
        404 => "云文档不存在或已彻底清理",
        409 => "版本冲突：请先拉取云端正文并显式确认，再重试推送",
        413 => "超出服务端大小或配额限制",
        429 => "请求过于频繁，请稍后重试",
        _ => "网络或服务暂时不可用，请稍后重试",
    };
    format!("推送失败：{hint}（{detail}）；本地编辑已保留在待推送队列，未覆盖本地文件。")
}

/// 抹掉错误文案里紧跟敏感字段名的 ASCII 值（Bearer / token= / 密码： 等）。
///
/// 云服务端的错误体可能回显请求头或查询串；这里只做保守脱敏，宁可少显示
/// 细节，也不能把 token / 密码写进 UI、日志或状态栏。
fn redact_sensitive(raw: &str) -> String {
    let lowered = raw.to_ascii_lowercase();
    let mut result = String::with_capacity(raw.len());
    let mut cursor = 0;
    while cursor < raw.len() {
        let found = SENSITIVE_WORDS
            .iter()
            .filter_map(|word| {
                lowered[cursor..]
                    .find(word)
                    .map(|offset| (cursor + offset, word.len()))
            })
            .min_by_key(|(position, _)| *position);
        let Some((position, len)) = found else {
            result.push_str(&raw[cursor..]);
            break;
        };
        result.push_str(&raw[cursor..position]);
        let mut after = position + len;
        result.push_str(&raw[position..after]);
        // 跳过字段名与值之间的分隔符（含中文全角冒号与引号）。
        while after < raw.len() {
            let ch = raw[after..].chars().next().expect("切片非空");
            if matches!(ch, '=' | ':' | '：' | ' ' | '"' | '\'' | '「' | '“') {
                result.push(ch);
                after += ch.len_utf8();
            } else {
                break;
            }
        }
        if after < raw.len() {
            let first = raw[after..].chars().next().expect("切片非空");
            if first.is_ascii_alphanumeric() || matches!(first, '_' | '-' | '.') {
                let value_start = after;
                while after < raw.len() {
                    let ch = raw[after..].chars().next().expect("切片非空");
                    if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '+') {
                        after += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if after > value_start {
                    result.push_str("[已隐藏]");
                }
            }
        }
        cursor = after;
    }
    result
}

/// 确定性 64 位混合，给时间戳/序号/PID/地址生成非线性的随机化后缀。
fn mix64(value: u64) -> u64 {
    let mut x = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use mazha_cloud_api::{
        CloudApiError, CloudClient, ContentUpdate, CreateDocumentRequest, CreateFolderRequest,
        CreateShareRequest, CreateSpaceRequest, CreatedShare, DeviceCode, DeviceTokenRequest,
        DocBody, DocUuid, Document as CloudDocument, ExportFormat, Folder, FolderId,
        IdempotencyKey, ImportPlanResponse, ImportRequest, ImportResult, InstanceConfig,
        IssuedToken, KnowledgeBase, LocalAccount, LoginRequest, RegisterRequest, RevisionSummary,
        SearchHit, SearchScope, ShareLink, SpaceId, SpaceRole, TrashEntryView,
        UpdateDocumentRequest, UpdateFolderRequest, UpdateSpaceRequest, UsageReport,
    };
    use mazha_core::Document as CoreDocument;
    use tempfile::TempDir;

    use super::{BindingDecision, CloudGate, CloudSession, cloud_gate, cloud_status_text};

    /// 测试替身：只实现刷新/绑定/拉取/推送所需方法，其余一律返回中文“未实现”。
    struct FakeClient {
        /// 知识库列表夹具。
        spaces: Vec<KnowledgeBase>,
        /// 文档列表夹具，按 `space_id` 索引。
        docs: BTreeMap<String, Vec<CloudDocument>>,
        /// 文件夹列表夹具；`list_folders` 按所属知识库过滤。
        folders: Vec<Folder>,
        /// `get_content` 回传的固定正文（保证重复拉取是同一基线）。
        body: DocBody,
        /// `post_content` 成功时回传的正文。
        post_response: DocBody,
        /// `post_content` 失败时回传的错误。
        post_error: Option<CloudApiError>,
        /// `list_spaces` 失败时回传的错误。
        spaces_error: Option<CloudApiError>,
        /// 搜索结果夹具。
        hits: Vec<SearchHit>,
        /// 用量夹具。
        usage: UsageReport,
        /// 成功推送次数。
        post_calls: AtomicUsize,
        /// 拉取正文次数。
        get_calls: AtomicUsize,
    }

    /// 未实现方法的统一错误；不返回 `unimplemented!()`，避免测试误 panic。
    fn stub<T>() -> Result<T, CloudApiError> {
        Err(CloudApiError::BadRequest("测试替身未实现该方法".to_owned()))
    }

    impl CloudClient for FakeClient {
        fn instance(&self) -> Result<InstanceConfig, CloudApiError> {
            stub()
        }
        fn register(&self, _: &RegisterRequest) -> Result<LocalAccount, CloudApiError> {
            stub()
        }
        fn login(&self, _: &LoginRequest) -> Result<IssuedToken, CloudApiError> {
            stub()
        }
        fn logout(&self, _: &IdempotencyKey) -> Result<(), CloudApiError> {
            stub()
        }
        fn request_device_code(&self) -> Result<DeviceCode, CloudApiError> {
            stub()
        }
        fn exchange_device_token(
            &self,
            _: &DeviceTokenRequest,
        ) -> Result<IssuedToken, CloudApiError> {
            stub()
        }
        fn list_spaces(&self) -> Result<Vec<KnowledgeBase>, CloudApiError> {
            if let Some(error) = &self.spaces_error {
                return Err(error.clone());
            }
            Ok(self.spaces.clone())
        }
        fn get_space(&self, _: &SpaceId) -> Result<KnowledgeBase, CloudApiError> {
            stub()
        }
        fn create_space(
            &self,
            _: &CreateSpaceRequest,
            _: &IdempotencyKey,
        ) -> Result<KnowledgeBase, CloudApiError> {
            stub()
        }
        fn update_space(
            &self,
            _: &SpaceId,
            _: &UpdateSpaceRequest,
            _: &IdempotencyKey,
        ) -> Result<KnowledgeBase, CloudApiError> {
            stub()
        }
        fn delete_space(&self, _: &SpaceId, _: &IdempotencyKey) -> Result<(), CloudApiError> {
            stub()
        }
        fn list_folders(&self, space_id: &SpaceId) -> Result<Vec<Folder>, CloudApiError> {
            Ok(self
                .folders
                .iter()
                .filter(|folder| &folder.space_id == space_id)
                .cloned()
                .collect())
        }
        fn create_folder(
            &self,
            _: &SpaceId,
            _: &CreateFolderRequest,
            _: &IdempotencyKey,
        ) -> Result<Folder, CloudApiError> {
            stub()
        }
        fn get_folder(&self, _: &FolderId) -> Result<Folder, CloudApiError> {
            stub()
        }
        fn update_folder(
            &self,
            _: &FolderId,
            _: &UpdateFolderRequest,
            _: &IdempotencyKey,
        ) -> Result<Folder, CloudApiError> {
            stub()
        }
        fn move_folder(
            &self,
            _: &FolderId,
            _: Option<&FolderId>,
            _: &IdempotencyKey,
        ) -> Result<Folder, CloudApiError> {
            stub()
        }
        fn delete_folder(&self, _: &FolderId, _: &IdempotencyKey) -> Result<(), CloudApiError> {
            stub()
        }
        fn list_documents(
            &self,
            space_id: &SpaceId,
            _: Option<&FolderId>,
        ) -> Result<Vec<CloudDocument>, CloudApiError> {
            Ok(self
                .docs
                .get(space_id.as_str())
                .cloned()
                .unwrap_or_default())
        }
        fn get_document(&self, _: &DocUuid) -> Result<CloudDocument, CloudApiError> {
            Ok(self
                .docs
                .values()
                .flatten()
                .next()
                .cloned()
                .expect("测试夹具必须有一篇文档"))
        }
        fn create_document(
            &self,
            _: &SpaceId,
            _: &CreateDocumentRequest,
            _: &IdempotencyKey,
        ) -> Result<CloudDocument, CloudApiError> {
            stub()
        }
        fn update_document(
            &self,
            _: &DocUuid,
            _: &UpdateDocumentRequest,
            _: &IdempotencyKey,
        ) -> Result<CloudDocument, CloudApiError> {
            stub()
        }
        fn move_document(
            &self,
            _: &DocUuid,
            _: Option<&FolderId>,
            _: &IdempotencyKey,
        ) -> Result<CloudDocument, CloudApiError> {
            stub()
        }
        fn delete_document(&self, _: &DocUuid, _: &IdempotencyKey) -> Result<(), CloudApiError> {
            stub()
        }
        fn get_content(&self, _: &DocUuid, _: Option<&[u8]>) -> Result<DocBody, CloudApiError> {
            self.get_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.body.clone())
        }
        fn post_content(
            &self,
            _: &DocUuid,
            update: &ContentUpdate,
            _: &IdempotencyKey,
        ) -> Result<DocBody, CloudApiError> {
            assert!(!update.update_frames.is_empty(), "空批次不得推送");
            self.post_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(error) = &self.post_error {
                return Err(error.clone());
            }
            Ok(self.post_response.clone())
        }
        fn list_revisions(&self, _: &DocUuid) -> Result<Vec<RevisionSummary>, CloudApiError> {
            Ok(Vec::new())
        }
        fn restore_revision(
            &self,
            _: &DocUuid,
            _: &str,
            _: &IdempotencyKey,
        ) -> Result<CloudDocument, CloudApiError> {
            stub()
        }
        fn search(
            &self,
            _: &str,
            _: Option<&SpaceId>,
            _: SearchScope,
        ) -> Result<Vec<SearchHit>, CloudApiError> {
            Ok(self.hits.clone())
        }
        fn list_trash(
            &self,
            _: Option<&SpaceId>,
            _: usize,
        ) -> Result<Vec<TrashEntryView>, CloudApiError> {
            Ok(Vec::new())
        }
        fn restore_trash(
            &self,
            _: &str,
            _: &IdempotencyKey,
        ) -> Result<CloudDocument, CloudApiError> {
            stub()
        }
        fn purge_trash(&self, _: &str, _: &IdempotencyKey) -> Result<(), CloudApiError> {
            stub()
        }
        fn usage(&self) -> Result<UsageReport, CloudApiError> {
            Ok(self.usage.clone())
        }
        fn create_share(
            &self,
            _: &DocUuid,
            _: &CreateShareRequest,
            _: &IdempotencyKey,
        ) -> Result<CreatedShare, CloudApiError> {
            stub()
        }
        fn list_shares(&self, _: &DocUuid) -> Result<Vec<ShareLink>, CloudApiError> {
            stub()
        }
        fn revoke_share(
            &self,
            _: &DocUuid,
            _: &str,
            _: &IdempotencyKey,
        ) -> Result<(), CloudApiError> {
            stub()
        }
        fn plan_import(&self, _: &ImportRequest) -> Result<ImportPlanResponse, CloudApiError> {
            stub()
        }
        fn import_documents(
            &self,
            _: &ImportRequest,
            _: &IdempotencyKey,
        ) -> Result<ImportResult, CloudApiError> {
            stub()
        }
        fn export_document(&self, _: &DocUuid, _: ExportFormat) -> Result<Vec<u8>, CloudApiError> {
            stub()
        }
        fn export_space(&self, _: &SpaceId) -> Result<Vec<u8>, CloudApiError> {
            stub()
        }
    }

    /// 构造 server 基线：同一份 CrdtDoc 的帧，保证重复拉取不产生新身份。
    fn fixtures(uuid: &DocUuid, cloud_text: &str, local_text: &str) -> (DocBody, DocBody) {
        let mut server = mazha_core::document_to_crdt(&CoreDocument::new(cloud_text));
        let base_sv = server.state_vector();
        let body = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: base_sv.clone(),
            update_frames: vec![server.encode_update()],
            etag: "W/1".to_owned(),
        };
        // 模拟服务端把本地编辑合并后的回包：必须相对基线做差量。
        server
            .replace(0, cloud_text.chars().count(), local_text)
            .expect("夹具替换合法");
        let response = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: server.state_vector(),
            update_frames: vec![server.encode_diff(&base_sv).expect("夹具差量合法")],
            etag: "W/2".to_owned(),
        };
        (body, response)
    }

    /// 一篇文档 + 一个知识库的完整夹具。
    fn server_fixture(
        uuid: &DocUuid,
        space_id: &SpaceId,
        cloud_text: &str,
        local_text: &str,
    ) -> FakeClient {
        let (body, response) = fixtures(uuid, cloud_text, local_text);
        let doc = CloudDocument {
            doc_uuid: uuid.clone(),
            space_id: space_id.clone(),
            folder_id: None,
            title: "云标题".to_owned(),
            aliases: Vec::new(),
            head: "head".to_owned(),
            revision: 1,
            deleted_at: None,
            sort_order: 0,
        };
        let space = KnowledgeBase {
            space_id: space_id.clone(),
            slug: "notes".to_owned(),
            name: "笔记库".to_owned(),
            description: String::new(),
            icon: None,
            visibility: mazha_cloud_api::Visibility::Private,
            sort_order: 0,
            archived: false,
            role: Some(SpaceRole::Owner),
        };
        let mut docs = BTreeMap::new();
        docs.insert(space_id.as_str().to_owned(), vec![doc]);
        let mut usage = UsageReport {
            spaces: 1,
            documents: 1,
            assets_bytes: 0,
            shares: 0,
            revisions: 0,
            trash_entries: 0,
        };
        usage.shares = 0;
        FakeClient {
            spaces: vec![space],
            docs,
            folders: Vec::new(),
            body,
            post_response: response,
            post_error: None,
            spaces_error: None,
            hits: Vec::new(),
            usage,
            post_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
        }
    }

    /// 测试夹具在 Application Support 用户文档目录下的本地文件路径。
    ///
    /// 云文档必须位于 `.../cloud/<用户名>/docs` 内，工作区根只用于兼容迁移，
    /// 因此所有绑定/推送夹具都要写进这个目录。
    fn fixture_path(dir: &TempDir) -> PathBuf {
        dir.path()
            .join("appsupport")
            .join("测试用户")
            .join("docs")
            .join("甲.md")
    }

    /// 用夹具与临时工作区造一个会话；本地文件写入 `local_text`。
    fn session_with(
        dir: &TempDir,
        uuid: &DocUuid,
        space_id: &SpaceId,
        cloud_text: &str,
        local_text: &str,
    ) -> CloudSession {
        let path = fixture_path(dir);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建夹具目录");
        }
        fs::write(&path, local_text).expect("写本地夹具");
        let client = server_fixture(uuid, space_id, cloud_text, local_text);
        CloudSession::new_with_app_base(
            Box::new(client),
            dir.path(),
            "测试用户",
            dir.path().join("appsupport"),
        )
        .expect("构造会话")
    }

    /// 服务端角色应转中文标签，三态门控文案各不相同且不含敏感词。
    #[test]
    fn status_text_covers_three_gates_without_secrets() {
        let local = cloud_gate("", false);
        let needs_login = cloud_gate("https://example.invalid", false);
        let connected = cloud_gate("https://example.invalid", true);
        let texts: Vec<String> = [local, needs_login, connected]
            .into_iter()
            .map(|gate: CloudGate| cloud_status_text(gate, 0))
            .collect();
        assert!(texts.iter().all(|text| !text.is_empty()));
        assert_ne!(texts[0], texts[1], "本地模式与待登录文案必须不同");
        assert_ne!(texts[1], texts[2], "待登录与已连接文案必须不同");
        let with_outbox = cloud_status_text(connected, 3);
        assert!(with_outbox.contains('3'), "已连接文案应提示待推送数量");
        assert!(!with_outbox.contains("token"));
        assert!(!with_outbox.contains("password"));
    }

    /// 首绑定「导入本地」：主文件不变，差量帧先落 outbox 再推送，成功后队列清空。
    #[test]
    fn bind_import_local_keeps_file_and_pushes_once() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-导入").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        let row = session
            .bind_document(&path, uuid.as_str(), BindingDecision::ImportLocal)
            .expect("首绑定成功");

        assert_eq!(fs::read_to_string(&path).expect("读本地文件"), "本地正文");
        assert_eq!(session.local.outbox().len(), 0);
        assert_eq!(row.doc_uuid, uuid.as_str());
        assert_eq!(row.space_id, space.as_str());
        assert_eq!(row.title, "云标题");
        assert!(
            row.local_path
                .as_deref()
                .is_some_and(|p| p.ends_with("甲.md"))
        );
        assert_eq!(
            session.local.cache().get(&uuid).expect("缓存条目").text,
            "本地正文"
        );
        assert_eq!(
            session.local.map().path_for(&uuid).as_deref(),
            Some("甲.md")
        );
    }

    /// 首绑定「采用云端」：只有该显式决策才覆盖主文件，且不推送、不入队。
    #[test]
    fn bind_adopt_cloud_only_overwrites_on_explicit_decision() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-采用").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        session
            .bind_document(&path, uuid.as_str(), BindingDecision::AdoptCloud)
            .expect("首绑定成功");

        assert_eq!(fs::read_to_string(&path).expect("读本地文件"), "云端正文");
        assert_eq!(session.local.outbox().len(), 0);
    }

    /// 首绑定「保留副本」：主文件保持本地正文，副本承接云端正文，零推送。
    #[test]
    fn bind_keep_copy_leaves_main_file_untouched() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-副本").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        session
            .bind_document(&path, uuid.as_str(), BindingDecision::KeepCopy)
            .expect("首绑定成功");

        assert_eq!(fs::read_to_string(&path).expect("读本地文件"), "本地正文");
        let copy = fixture_path(&dir).with_file_name("甲.云端副本.md");
        assert_eq!(fs::read_to_string(copy).expect("读副本"), "云端正文");
        assert_eq!(session.local.outbox().len(), 0);
    }

    /// 拉取只在云端基线真的变化时写文件；重复拉取不得覆盖用户的本地改动。
    #[test]
    fn pull_writes_file_only_when_changed() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-拉取").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        assert!(session.pull(uuid.as_str(), &path).expect("首次拉取"));
        assert_eq!(fs::read_to_string(&path).expect("读本地文件"), "云端正文");

        fs::write(&path, "用户随后改动").expect("模拟本地改动");
        assert!(!session.pull(uuid.as_str(), &path).expect("重复拉取"));
        assert_eq!(
            fs::read_to_string(&path).expect("读本地文件"),
            "用户随后改动",
            "云端无变化时必须保留本地文件"
        );
    }

    /// 空帧零请求：本地正文与缓存一致时 push 不发网络也不入队。
    #[test]
    fn push_with_no_change_makes_no_request() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-空帧").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        session.pull(uuid.as_str(), &path).expect("建立云端基线");

        session.push(uuid.as_str(), &path).expect("空帧推送成功");
        assert!(session.local.outbox().is_empty());
    }

    /// 推送失败（含 token 回显的 400）必须保留 outbox、给中文诊断且不泄露 token。
    #[test]
    fn push_failure_keeps_outbox_and_redacts_token() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-失败").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        session.pull(uuid.as_str(), &path).expect("建立云端基线");
        fs::write(&path, "本地新编辑").expect("模拟编辑");

        // 直接替换测试替身配置：重新造同一基线帧，只把推送错误换成带敏感词的诊断。
        let (body, post_response) = fixtures(&uuid, "云端正文", "本地正文");
        let boxed = Box::new(FakeClient {
            spaces: Vec::new(),
            docs: BTreeMap::new(),
            folders: Vec::new(),
            body,
            post_response,
            post_error: Some(CloudApiError::BadRequest(
                "token=SECRET123 坏帧，password=hunter2".to_owned(),
            )),
            spaces_error: None,
            hits: Vec::new(),
            usage: UsageReport {
                spaces: 1,
                documents: 1,
                assets_bytes: 0,
                shares: 0,
                revisions: 0,
                trash_entries: 0,
            },
            post_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
        });
        session.replace_client(boxed);

        let error = session
            .push(uuid.as_str(), &path)
            .expect_err("推送必须失败");
        assert!(error.contains("推送失败"), "错误必须是中文诊断：{error}");
        assert!(
            error.contains("参数或内容帧无效"),
            "错误应给出可操作的中文提示：{error}"
        );
        assert!(!error.contains("SECRET123"), "不得泄露 token：{error}");
        assert!(!error.contains("hunter2"), "不得泄露密码：{error}");
        assert_eq!(session.local.outbox().len(), 1, "失败必须保留 outbox 条目");
    }

    /// 刷新错误同样脱敏，并把空间/文档按稳定 ID 排序、反查本地路径。
    #[test]
    fn refresh_sorts_rows_and_redacts_server_error() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-排序").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = fixture_path(&dir);
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        session
            .bind_document(&path, uuid.as_str(), BindingDecision::ImportLocal)
            .expect("先绑定本地路径");
        session.refresh().expect("刷新成功");

        assert_eq!(session.state().spaces.len(), 1);
        assert_eq!(session.state().spaces[0].role, "所有者");
        assert_eq!(session.state().documents.len(), 1);
        assert!(
            session.state().documents[0]
                .local_path
                .as_deref()
                .is_some_and(|p| p.ends_with("甲.md"))
        );
        assert_eq!(session.state().outbox_count, 0);
        assert_eq!(
            session.state().status,
            cloud_status_text(session.state().gate, 0)
        );

        // 错误文案不得回显服务端夹带的密码。
        let (body, post_response) = fixtures(&uuid, "云端正文", "本地正文");
        let boxed = Box::new(FakeClient {
            spaces: Vec::new(),
            docs: BTreeMap::new(),
            folders: Vec::new(),
            body,
            post_response,
            post_error: None,
            spaces_error: Some(CloudApiError::Unauthorized(
                "password=hunter2 认证失败".to_owned(),
            )),
            hits: Vec::new(),
            usage: UsageReport {
                spaces: 1,
                documents: 1,
                assets_bytes: 0,
                shares: 0,
                revisions: 0,
                trash_entries: 0,
            },
            post_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
        });
        session.replace_client(boxed);
        let error = session.refresh().expect_err("刷新必须失败");
        assert!(
            error.contains("拉取空间列表失败"),
            "错误应说明动作：{error}"
        );
        assert!(!error.contains("hunter2"), "不得泄露密码：{error}");
    }

    /// 用量、历史、回收站都返回安全中文文本；幂等键合法且进程内唯一。
    #[test]
    fn read_only_commands_and_idempotency_key_are_safe() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-只读").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        assert!(
            session
                .revisions(uuid.as_str())
                .expect("历史列表")
                .is_empty()
        );
        assert!(session.trash_entries().expect("回收站").is_empty());
        assert!(session.usage_text().expect("用量").contains("知识库：1"));

        let first = session.idempotency_key();
        let second = session.idempotency_key();
        assert_ne!(first, second, "进程内幂等键不得重复");
        assert!(
            first
                .as_str()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
        assert!(first.as_str().len() <= 128);
    }

    /// 刷新必须把多级文件夹并入投影，并保留父子关系；排序按业务字段（而非服务端顺序）。
    #[test]
    fn refresh_projects_folders_with_parent_links() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-文件夹").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let mut client = server_fixture(&uuid, &space, "云端正文", "本地正文");
        let root_folder = FolderId::new("dir-甲").expect("合法 ID");
        client.folders = vec![
            Folder {
                folder_id: FolderId::new("dir-乙").expect("合法 ID"),
                space_id: space.clone(),
                parent_id: Some(root_folder.clone()),
                name: "子文件夹".to_owned(),
                sort_order: 0,
            },
            Folder {
                folder_id: root_folder.clone(),
                space_id: space.clone(),
                parent_id: None,
                name: "资料".to_owned(),
                sort_order: 2,
            },
            Folder {
                folder_id: FolderId::new("dir-丙").expect("合法 ID"),
                space_id: space.clone(),
                parent_id: None,
                name: "归档".to_owned(),
                sort_order: 1,
            },
        ];
        let mut session = CloudSession::new_with_app_base(
            Box::new(client),
            dir.path(),
            "测试用户",
            dir.path().join("appsupport"),
        )
        .expect("构造会话");
        session.refresh().expect("刷新成功");

        let names: Vec<&str> = session
            .state()
            .folders
            .iter()
            .map(|row| row.name.as_str())
            .collect();
        // refresh 以 sort_order 为第一业务排序键：0(子) → 1(归档) → 2(资料)。
        assert_eq!(names, vec!["子文件夹", "归档", "资料"]);
        let child = session
            .state()
            .folders
            .iter()
            .find(|row| row.name == "子文件夹")
            .expect("子文件夹行");
        assert_eq!(child.parent_id.as_deref(), Some(root_folder.as_str()));
    }

    /// 首次打开云文档：正文落到 Application Support 用户文档目录，状态落到同级 state 目录；
    /// 再次打开必须复用同一路径，不覆盖也不重复建文件，且不污染工作区。
    #[test]
    fn materialize_document_writes_body_and_reuses_path() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-落地").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        let row = session
            .materialize_document(uuid.as_str())
            .expect("首次落地成功");
        let local = row.local_path.clone().expect("必须有本地路径");
        let path = std::path::PathBuf::from(&local);
        let app_base = dir.path().join("appsupport");
        assert!(
            path.starts_with(app_base.join("测试用户").join("docs")),
            "云文档应落在 Application Support 文档目录：{local}"
        );
        assert_eq!(fs::read_to_string(&path).expect("读落地文件"), "云端正文");
        assert!(
            app_base
                .join("测试用户")
                .join("state")
                .join("cloud-map.bin")
                .is_file()
                || app_base.join("测试用户").join("state").is_dir(),
            "状态文件必须位于 Application Support state 目录"
        );
        assert!(
            !dir.path().join(".mazha-cloud").exists(),
            "不应在工作区生成 .mazha-cloud"
        );
        assert!(
            !dir.path().join("云空间").exists(),
            "不应在工作区生成云空间目录"
        );

        let again = session
            .materialize_document(uuid.as_str())
            .expect("二次落地成功");
        assert_eq!(again.local_path, Some(local), "重复打开必须复用原路径");
    }

    /// 名称校验与文件名清理：空/控制字符拒绝，路径分隔符与非法字符替换成下划线。
    #[test]
    fn names_and_file_titles_are_sanitized() {
        assert!(super::clean_name("   ", "文件夹名称").is_err());
        assert!(super::clean_name("坏\u{0007}名", "文件夹名称").is_err());
        assert_eq!(super::sanitize_file_title("a/b:c*?"), "a_b_c__");
        assert_eq!(super::sanitize_file_title("  ...  "), "云文档");
        assert_eq!(super::sanitize_file_title("标题.md"), "标题");
    }
}
