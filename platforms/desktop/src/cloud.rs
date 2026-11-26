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
    CloudApiError, CloudClient, ContentUpdate, DocUuid, IdempotencyKey, SearchScope, SpaceRole,
    validate_search_query,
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

/// 云文档列表的一行，供桌面侧栏与搜索结果展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudDocRow {
    /// 云文档稳定 ID。
    pub doc_uuid: String,
    /// 所属知识库 ID。
    pub space_id: String,
    /// 云端标题（不取本地文件名，避免两者混淆）。
    pub title: String,
    /// 已绑定本地文件的绝对路径；未绑定时为 `None`。
    pub local_path: Option<String>,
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
    /// 文档列表（按 `space_id`、`doc_uuid` 排序）。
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

impl CloudSession {
    /// 在 Cloud 模式打开工作区 `local_root` 下的三个云状态文件并建立会话。
    ///
    /// `client` 为已鉴权的传输实现，`username` 只用于展示上下文；本方法不会
    /// 读取密钥链、不访问环境变量，也不发起任何网络请求。
    ///
    /// # Errors
    /// 状态文件目录创建失败或任一云状态文件损坏/版本不兼容时返回中文错误。
    pub fn new(
        client: Box<dyn CloudClient>,
        local_root: &Path,
        username: &str,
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
        let local =
            CloudLocal::open(local_root).map_err(|error| format!("打开云本地状态失败：{error}"))?;
        Ok(Self {
            client,
            local,
            root: local_root.to_path_buf(),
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

        let mut documents = Vec::new();
        for space in &spaces {
            let docs = self
                .client
                .list_documents(&space.space_id, None)
                .map_err(|error| {
                    api_error(&format!("拉取知识库 {} 的文档列表失败", space.name), &error)
                })?;
            for doc in &docs {
                documents.push(self.doc_row(
                    doc.doc_uuid.as_str(),
                    doc.space_id.as_str(),
                    &doc.title,
                ));
            }
        }
        // 服务端返回顺序不稳定，固定按 (space_id, doc_uuid) 排序，UI 才不会跳动。
        documents.sort_by(|left, right| {
            (&left.space_id, &left.doc_uuid).cmp(&(&right.space_id, &right.doc_uuid))
        });

        let outbox_count = self.local.outbox().len();
        self.state.spaces = space_rows;
        self.state.documents = documents;
        self.state.outbox_count = outbox_count;
        self.state.status = cloud_status_text(self.state.gate, outbox_count);
        Ok(())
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
                    self.send_staged(&uuid, &staged)?;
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
            title: meta.title.clone(),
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
    /// 进程重启后可重试，绝不静默丢掉本地编辑。
    ///
    /// # Errors
    /// 参数非法、读取文件、暂存编辑、入队、推送或保存状态失败时返回中文错误。
    pub fn push(&mut self, doc_uuid: &str, local_path: &Path) -> Result<(), String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let text =
            fs::read_to_string(local_path).map_err(|error| format!("读取本地文件失败：{error}"))?;
        let staged = self
            .local
            .cache_mut()
            .stage_local_edit(&uuid, &text)
            .map_err(|error| format!("暂存本地编辑失败：{error}"))?;
        if staged.frame.is_empty() {
            // 没有实际改动就不发请求：服务端把空批次视为无效写（400）。
            return Ok(());
        }
        self.send_staged(&uuid, &staged)
    }

    /// 中文全文搜索；结果只包含可见文档的稳定行投影，不含任何凭据。
    ///
    /// # Errors
    /// 查询词非法或搜索请求失败时返回中文错误。
    pub fn search(&self, q: &str) -> Result<Vec<CloudDocRow>, String> {
        let query =
            validate_search_query(q).map_err(|error| api_error("搜索关键词无效", &error))?;
        let hits = self
            .client
            .search(&query, None, SearchScope::All)
            .map_err(|error| api_error("搜索云文档失败", &error))?;
        Ok(hits
            .iter()
            .map(|hit| self.doc_row(hit.doc_uuid.as_str(), hit.space_id.as_str(), &hit.title))
            .collect())
    }

    /// 历史列表的中文安全文本；摘要只来自服务端元数据，不含快照字节。
    ///
    /// # Errors
    /// 参数非法或历史请求失败时返回中文错误。
    pub fn history_lines(&self, doc_uuid: &str) -> Result<Vec<String>, String> {
        let uuid = parse_doc_uuid(doc_uuid)?;
        let revisions = self
            .client
            .list_revisions(&uuid)
            .map_err(|error| api_error("拉取历史列表失败", &error))?;
        Ok(revisions
            .iter()
            .enumerate()
            .map(|(index, revision)| {
                format!(
                    "{}．{}｜作者：{}｜时间（Unix 秒）：{}｜摘要：{}｜{} 字节",
                    index + 1,
                    revision.revision_id,
                    revision.author,
                    revision.created_at,
                    revision.summary,
                    revision.size_bytes
                )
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

    /// 回收站列表的中文安全文本；不含实体快照与任何凭据。
    ///
    /// # Errors
    /// 回收站请求失败时返回中文错误。
    pub fn trash_lines(&self) -> Result<Vec<String>, String> {
        let entries = self
            .client
            .list_trash(None, 100)
            .map_err(|error| api_error("拉取回收站失败", &error))?;
        Ok(entries
            .iter()
            .map(|entry| {
                format!(
                    "{}｜{}｜{}｜删除时间（Unix 秒）：{}｜计划清理：{}",
                    entry.trash_id,
                    entry.entity_type,
                    entry.title,
                    entry.deleted_at,
                    entry.purge_after
                )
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
    pub fn usage_text(&self) -> Result<String, String> {
        let report = self
            .client
            .usage()
            .map_err(|error| api_error("拉取用量信息失败", &error))?;
        Ok(format!(
            "知识库：{}｜文档：{}｜附件：{} 字节｜分享：{}｜历史：{}｜回收站：{}",
            report.spaces,
            report.documents,
            report.assets_bytes,
            report.shares,
            report.revisions,
            report.trash_entries
        ))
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
    fn send_staged(
        &mut self,
        uuid: &DocUuid,
        staged: &mazha_cloud_local::StagedEdit,
    ) -> Result<(), String> {
        let frames = vec![staged.frame.clone()];
        let entry_id = self
            .local
            .outbox_mut()
            .enqueue(uuid, frames.clone(), staged.base_state_vector.clone())
            .map_err(|error| format!("写入待推送队列失败：{error}"))?;
        // 先原子落盘 outbox，再发网络：发送失败或进程崩溃后仍有条目可重放。
        let update = ContentUpdate {
            update_frames: frames,
            base_state_vector: Some(staged.base_state_vector.clone()),
            summary: None,
        };
        let key = self.idempotency_key();
        let response = match self.client.post_content(uuid, &update, &key) {
            Ok(response) => response,
            Err(error) => return Err(push_error(&error)),
        };
        // 先更新内存缓存再确认队列：确认会原子删除条目，若缓存更新失败宁可
        // 保留队列让下一次重试重放，也不能把未确认的编辑悄悄丢掉。
        self.local
            .cache_mut()
            .record_push(&response)
            .map_err(|error| format!("记录云端正文基线失败：{error}"))?;
        self.local
            .outbox_mut()
            .ack(&entry_id)
            .map_err(|error| format!("确认待推送条目失败：{error}"))?;
        self.local
            .save_all()
            .map_err(|error| format!("保存云本地状态失败：{error}"))?;
        Ok(())
    }

    /// 把工作区绝对路径收敛为映射使用的正斜杠相对路径。
    fn relative_path(&self, path: &Path) -> Result<String, String> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| "本地文件必须位于工作区目录内".to_owned())?;
        let raw = relative
            .to_str()
            .ok_or_else(|| "本地文件路径不是合法 UTF-8，无法建立云映射".to_owned())?;
        let normalized = raw.replace('\\', "/");
        if normalized.is_empty() || normalized.split('/').any(|part| part == "..") {
            return Err("本地文件路径必须是工作区内的规范相对路径".to_owned());
        }
        Ok(normalized)
    }

    /// 由云文档元数据与本地映射构造一行投影。
    fn doc_row(&self, doc_uuid: &str, space_id: &str, title: &str) -> CloudDocRow {
        let local_path = DocUuid::new(doc_uuid)
            .ok()
            .and_then(|uuid| self.local.map().path_for(&uuid))
            .map(|relative| self.root.join(relative).to_string_lossy().into_owned());
        CloudDocRow {
            doc_uuid: doc_uuid.to_owned(),
            space_id: space_id.to_owned(),
            title: title.to_owned(),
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
        fn list_folders(&self, _: &SpaceId) -> Result<Vec<Folder>, CloudApiError> {
            stub()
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

    /// 用夹具与临时工作区造一个会话；本地文件写入 `local_text`。
    fn session_with(
        dir: &TempDir,
        uuid: &DocUuid,
        space_id: &SpaceId,
        cloud_text: &str,
        local_text: &str,
    ) -> CloudSession {
        let path = dir.path().join("甲.md");
        fs::write(&path, local_text).expect("写本地夹具");
        let client = server_fixture(uuid, space_id, cloud_text, local_text);
        CloudSession::new(Box::new(client), dir.path(), "测试用户").expect("构造会话")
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
        let path = dir.path().join("甲.md");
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
        let path = dir.path().join("甲.md");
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
        let path = dir.path().join("甲.md");
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");

        session
            .bind_document(&path, uuid.as_str(), BindingDecision::KeepCopy)
            .expect("首绑定成功");

        assert_eq!(fs::read_to_string(&path).expect("读本地文件"), "本地正文");
        let copy = dir.path().join("甲.云端副本.md");
        assert_eq!(fs::read_to_string(copy).expect("读副本"), "云端正文");
        assert_eq!(session.local.outbox().len(), 0);
    }

    /// 拉取只在云端基线真的变化时写文件；重复拉取不得覆盖用户的本地改动。
    #[test]
    fn pull_writes_file_only_when_changed() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-拉取").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let path = dir.path().join("甲.md");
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
        let path = dir.path().join("甲.md");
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
        let path = dir.path().join("甲.md");
        let mut session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        session.pull(uuid.as_str(), &path).expect("建立云端基线");
        fs::write(&path, "本地新编辑").expect("模拟编辑");

        // 直接替换测试替身配置：重新造同一基线帧，只把推送错误换成带敏感词的诊断。
        let (body, post_response) = fixtures(&uuid, "云端正文", "本地正文");
        let boxed = Box::new(FakeClient {
            spaces: Vec::new(),
            docs: BTreeMap::new(),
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
        let path = dir.path().join("甲.md");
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

    /// 用量、搜索、历史、回收站都返回安全中文文本；幂等键合法且进程内唯一。
    #[test]
    fn read_only_commands_and_idempotency_key_are_safe() {
        let dir = tempfile::tempdir().expect("临时目录");
        let uuid = DocUuid::new("doc-只读").expect("合法 ID");
        let space = SpaceId::new("space-甲").expect("合法 ID");
        let session = session_with(&dir, &uuid, &space, "云端正文", "本地正文");
        assert!(
            session
                .history_lines(uuid.as_str())
                .expect("历史列表")
                .is_empty()
        );
        assert!(session.trash_lines().expect("回收站").is_empty());
        assert!(session.usage_text().expect("用量").contains("知识库：1"));
        assert!(session.search("中文").expect("搜索").is_empty());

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
}
