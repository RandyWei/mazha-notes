# 码札云空间接口契约（Cloud Spec）

> 状态：**C0 契约冻结（2026-11-25）**。本文只冻结云空间的接口与数据契约，不含实现进度；按 `SPEC.md` §0，后续实现若改动本文接口，须先改 `SPEC.md` 与本契约。
>
> 关联决策：`SPEC.md` §14 D118–D131；其中 D131 修订 D122 的旧 wire 表述、D126 的「crate 保留」表述，并以编号更大的决策为准。变更记录见 `SPEC.md` §15（0.1.135）。
>
> 与规划文档的关系：[`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) 是方向与规划正本（目标/非目标、关键流程、分期、风险、验收矩阵）；本文是它的接口冻结视图，不引入新决策。两者冲突时以规划正本与 `SPEC.md` §14 为准。
>
> 历史归档：[`SYNC-SPEC.md`](SYNC-SPEC.md) 与 [`SYNC-INTEGRATION-CHECKLIST.md`](SYNC-INTEGRATION-CHECKLIST.md)（E1–E8）已按 D131 归档，仅作历史参考，不再是契约或验收入口；旧同步模式整体舍弃，只保留 CRDT 帧与「不静默丢数据」的内容原则（见 §5）。
>
> 关联 ADR：[`ADR/cloud/`](ADR/cloud/) 下 ADR-001–ADR-006 记录本契约的六项架构取舍。

---

## 0. 契约口径

- 「必须」表示 C0 冻结的硬约束；「可选」表示规划中明确允许的实现分支（SSE、S3、密码、SQLite 自测）；未列出的行为不构成本契约承诺。
- 本文的 API 路径与字段名沿用 [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) §4–§5；规划未给出子路径的设备授权按 `auth` 命名空间收敛，语义不得改变。
- 客户端只做 UI 禁用与可读性提示；**权限与配额必须由服务端强制**（D123 / 规划 §5.2）。

---

## 1. 范围与目标 / 非目标

### 1.1 目标（沿用规划 §2.1 G1–G10，不另立目标）

| 编号 | 目标 |
| --- | --- |
| G1 | 仅 Cloud 模式下，知识库 / 文档 / 分享以服务端为唯一真相，不依赖任何客户端在线。 |
| G2 | 多级知识库树：建库、改名、排序、删除；库内多级文件夹与文档 CRUD；路径变化不破坏身份与链接。 |
| G3 | 导入：本地单文件、文件夹、zip 上云；保留 CJK/CRLF、front-matter、wiki-link，附件上传并改写地址。 |
| G4 | 导出：单文档 Markdown 与既有四格式；整库 zip（目录结构 + 附件），可重新导入（roundtrip）。 |
| G5 | 文档级实时只读分享；撤销、过期、可选密码；不做整库、不做固定版本。 |
| G6 | 多端登录同一本地账号同读；本地缓存与离线编辑经 CRDT 收敛。 |
| G7 | 免费自部署与收费官方托管双交付形态，运行同一套代码与数据格式，可完整导出迁出。 |
| G8 | Local-only 一等模式：行为等同「开发同步功能之前的版本」，零云请求、零云/同步线程、零云状态文件。 |
| G9 | 显式模式切换：主动配置实例并登录才进入 Cloud；首次绑定本地目录三选一，绝不静默覆盖。 |
| G10 | 旧同步模式功能整体清零（D131），仓库中不再有可运行的旧同步模式。 |

### 1.2 非目标（沿用规划 §2.2 N1–N10）

N1 实时多人光标/选区协作；N2 组织/团队/审批流；N3 首版云端在线编辑器（Web 只做文档只读分享页）；N4 端到端加密；N5 免费官方托管；N6 旧同步任何残留；N7 整库分享；N8 SQLite 默认；N9 OIDC / 企业 IdP；N10 固定版本分享。

---

## 2. 术语与数据模型

### 2.1 运行模式与实体总览

`RunMode::{LocalOnly, Cloud}`：无 `cloud_server_url` 即 Local-only；配置实例并登录后进入 Cloud（规划 §1 / D118）。`Instance` 是一次部署（一个域名 / 一个 Postgres 数据库），既可是用户免费自部署，也可是收费官方托管。

下表字段与不变量取自规划 §4；「关键不变量」列是冻结的校验口径。

| 实体 | 关键字段 | 关键不变量 |
| --- | --- | --- |
| `InstanceConfig` | `version`、`content_protocol:"mazha-cloud/1"`、`capabilities`、`registration_enabled`、`max_upload_bytes`、`hosted:bool` | 由 `/api/v1/instance` 返回；`hosted` 只用于展示，**不改变功能与数据格式**；版本/能力不兼容须给可读错误。 |
| `LocalAccount` | `user_id`、用户名、密码哈希、创建时间、状态 | 首个账号为管理员；实例内本地账号，不接 OIDC（D130）。 |
| `Credential` | `token_hash`、类型（`pat`/`session`/`device`）、`scopes`、过期时间 | token 不明文落库；桌面只存系统密钥链/环境变量，不写设置文件；服务端只存哈希。 |
| `CloudSpace` | `space_owner`、存储用量、默认配额 | 账号级存储根；账号下可建多个知识库。 |
| `KnowledgeBase` | `space_id`、`slug`（URL 用）、名称、简介、图标、可见性（`private`/`unlisted`/`public`）、排序、归档标记 | 角色 `owner`/`editor`/`reader` 由服务端强制；**可见性不等于整库分享**，不生成整库链接。 |
| `Folder` | `folder_id`、`space_id`、`parent_id`、名称、排序 | **多级**层级；移动时校验 `parent` 不在自身子树，防环；文档路径变化不影响 `doc_uuid`。 |
| `Document` | `doc_uuid`、`space_id`、`folder_id`、标题、`aliases`、`head`（内容帧引用）、`revision`、`deleted_at`、排序 | `doc_uuid` 恒定；标题/别名/路径可变；改名不得实现为「删旧建新」（D120）。 |
| `DocBody` | `doc_uuid`、Yjs v1 全量/增量帧、`etag` | 服务端用 `mazha-crdt` 两阶段校验后合并，不盲中继；不沿用旧 `MZS0` 九消息。 |
| `Revision` | `revision_id`、`doc_uuid`、快照帧、作者、时间、摘要 | **仅历史/回滚**；分享一律实时，不提供按 revision 生成链接（D129）。 |
| `Asset` | `asset_hash`、`space_id`、MIME、字节数、引用计数 | 内容哈希去重，URL 稳定；删除文档不立即删除仍被引用的附件。 |
| `ShareLink` | `token_hash`、**`doc_uuid`（唯一目标类型）**、权限 `view`、密码哈希、`expires_at`、`revoked_at`、浏览数、创建者 | token 高熵 ≥ 128 bit；不含 `space_id` 目标；每次请求查库取最新正文；撤销/过期即时失效。 |
| `AuditLog` | 时间、操作者、动作、目标 ID、IP/UA | 供自部署管理员排查误删/泄露；**不记录 token / 凭据**。 |
| `Trash` | 原实体快照、删除者、计划清理时间 | 软删除 → 恢复 → 到期彻底清理，保留期可配；恢复保留 `doc_uuid` 与分享链接。 |

### 2.2 内容 / 元数据分层

- **正文**：Yjs v1 更新帧（继续 CRDT，支持离线合并与多端收敛），存于 `DocBody`，`bytea`（规划 §4 / §8）；服务端校验后合并。
- **元数据 / 权限 / 分享**：普通 REST JSON；绝不把权限、标题、分享 token 塞进 Y.Text（延续 `SPEC.md` §6.5）。
- **本地文件身份**：Local-only 下本地 `.md` 仍以工作区相对路径为标识；`DocUuid` 只用于云侧，两者互不迁移（D120）。`cloud-map.bin` 与离线 outbox 是 Cloud 模式的新状态文件（D131）。

---

## 3. 双模式门控契约

1. 启动读 `settings.json`；`cloud_server_url` 为空 → `RunMode::LocalOnly`。
2. Local-only **必须**：不构造云客户端与云本地编排；不请求 `/api/v1/instance`；不启动同步/订阅/云线程；不读密钥链与 token；不写 `.mazha/sync-state.bin` / `.mazha/cloud-map.bin`；不显示云空间入口、同步状态、「立即同步」、冲突/快照横幅；没有登录、上云分享、云配置提示。状态栏仅保留文件/行数/光标/导出提示（规划 §6.1 / §7 / D118）。
3. 配置 `cloud_server_url` 但未登录 → 只显示「登录云空间」入口，**不进入半云态、不回退为伪同步状态**（D118 / 规划 §6.1）。
4. `settings.json` 中残留的旧 `sync_server_url` / 工作区 ID / 设备 ID / 旧 token 字段一律**忽略**：不迁移、不提示、不报错、不连接（D126 / D131 / L5）。
5. **D117 的 `validate_sync_inputs` / `initial_sync_phase` 不存在**（D131 修订 D118 中「只在 Cloud 模式调用」的早期表述）；Cloud 模式使用新的云配置校验。不读不迁 `*.ws` 与 `*.mazha/sync-state.bin`（规划 §7 / §8）。

---

## 4. API 端点与分层

本节冻结路径、语义与错误映射；未列出的响应字段以规划 §4 的实体字段为准。

### 4.1 发现、账号与设备授权

| 方法 | 路径 | 语义 |
| --- | --- | --- |
| `GET` | `/api/v1/instance` | 返回 `version`、`content_protocol:"mazha-cloud/1"`、`capabilities`、`registration_enabled`、`max_upload_bytes`、`hosted:bool`；客户端进入 Cloud 前先请求，不兼容给可读错误。 |
| `POST` | `/api/v1/auth/register` | 本地用户名/密码注册，受 `registration_enabled` 控制；首用户为管理员。 |
| `POST` | `/api/v1/auth/login` | 本地账号登录，换取会话/凭据。 |
| `POST` | `/api/v1/auth/logout` | 注销当前凭据。 |
| `POST` | `/api/v1/auth/device/code` | 设备授权码：桌面显示短码与授权地址。 |
| `POST` | `/api/v1/auth/device/token` | 用户在浏览器以本地账号登录并确认后，客户端用短码换 `device` token 并存系统密钥链。 |

`PAT` 供脚本/CLI；**不保留旧 Bearer 工作区 token**，不接 OIDC（D130 / D131）。

### 4.2 知识库 / 文件夹 / 文档 / 搜索 / 导入导出

| 方法 | 路径 | 语义 |
| --- | --- | --- |
| `GET/POST/PATCH/DELETE` | `/api/v1/spaces` | 知识库 CRUD；列表带调用者 `role`。 |
| `GET/POST/PATCH/DELETE` | `/api/v1/spaces/{id}/folders` | 多级文件夹树；移动防环、排序。 |
| `GET/POST/PATCH` | `/api/v1/spaces/{id}/docs` | 文档元数据、移动、排序。 |
| `DELETE` | `/api/v1/docs/{uuid}` | 软删除 → `Trash`。 |
| `GET` | `/api/v1/docs/{uuid}/revisions` | 历史快照（**不用于分享**）。 |
| `POST` | `/api/v1/docs/{uuid}/revisions/{id}/restore` | 历史回滚。 |
| `GET` | `/api/v1/search?q=&space=&scope=` | 全文搜索，结果按权限过滤。 |
| `POST` | `/api/v1/import` | 单文件 / 文件夹 / zip；先 dry-run 再上传正文与附件。 |
| `GET` | `/api/v1/docs/{uuid}/export?format=` | 单文档 `md`/`html`/`pdf`/`docx`/`epub`。 |
| `GET` | `/api/v1/spaces/{id}/export` | 整库 zip（目录结构 + 附件 + `manifest.json`），可再导入。 |

### 4.3 内容 / 分享 / 运维

| 方法 | 路径 | 语义 |
| --- | --- | --- |
| `GET` | `/api/v1/docs/{uuid}/content?since=<state-vector>` | 取服务端当前状态向量/快照与缺失的 Yjs 更新帧，详见 §5。 |
| `POST` | `/api/v1/docs/{uuid}/content` | 提交 Yjs 更新帧 + `Idempotency-Key`，服务端校验后合并。 |
| `GET` | `/api/v1/docs/{uuid}/events`（可选） | SSE 变更通知；只是「请刷新」提示，不是合并指令。 |
| `POST/GET/DELETE` | `/api/v1/docs/{uuid}/shares` | 仅文档级实时分享的创建/列举/撤销，详见 §6。 |
| `GET` | `/s/{token}` | 文档实时只读分享页（HTML），严格只读渲染。 |
| `GET` | `/assets/*` | 附件访问（FS/S3 由存储层决定）。 |
| `GET` | `/healthz` | 健康检查。 |
| `GET` | `/metrics` | 可观测指标（无 token / 凭据）。 |

**旧路由全部不存在**：`/sync/v0/{hello,pull,push,snapshot,subscribe}`（D131）。

### 4.4 写接口与错误映射

- 所有写接口（`POST`/`PATCH`/`DELETE`）必须携带 `Idempotency-Key`，重试安全（规划 §5.2）。
- 错误码固定映射：

| HTTP | 语义 |
| --- | --- |
| `400` | 参数错误 / 坏帧。 |
| `401` | 未认证。 |
| `403` | 权限不足，**不泄露资源是否存在**。 |
| `404` | 不存在（含已撤销/过期的分享 token 对应页）。 |
| `409` | 冲突 / 过期 revision。 |
| `413` | 超出配额或附件大小上限。 |
| `429` | 限流。 |

- 角色（编辑/导出/分享/删除）由**服务端**按 `owner`/`editor`/`reader` 强制；桌面与移动端只做 UI 禁用，不作为安全边界（D123）。

---

## 5. 云内容协议（新协议，不复用旧同步 wire）

1. `GET /api/v1/docs/{uuid}/content?since=<state-vector>`：返回服务端当前状态向量/快照与缺失的 Yjs v1 更新帧；客户端用 `mazha-crdt` 合并。
2. `POST /api/v1/docs/{uuid}/content`：提交 Yjs v1 更新帧 + `Idempotency-Key`；服务端用 `mazha-crdt` **两阶段校验**后合并；**坏帧整批拒绝、零改动**，不盲中继。
3. 离线编辑进入 `mazha-cloud-local` 的**新 outbox**（不写 `.mazha/sync-state.bin`），联网后推送；冲突/覆盖须显式确认，交互按云模式重做，不复用 D104 横幅与旧状态文件（规划 §5.3 / §6.8）。**不静默丢数据**是硬原则。
4. `GET /api/v1/docs/{uuid}/events`（可选 SSE）：只提示刷新，收到后重新拉内容；不把通知当合并指令。
5. 首次把本地目录绑定到云知识库时必须让用户选「导入本地 / 采用云端 / 保留副本」，绝不静默覆盖（G9）。
6. **明确删除项（D122 经 D131 修订，D126）**：不沿用 `MZS0` wire、九种消息、`/sync/v0/*` 旧路由、工作区 ID / 设备 ID、服务端游标、墓碑中继与 GC、旧快照确认路径、旧 token 语义；不读不迁 `*.ws` 与 `*.mazha/sync-state.bin`。只保留 Yjs v1 帧、坏帧两阶段校验与「不静默丢数据」原则（见 ADR-006）。

### 5.1 wire 细节（D132，C2 冻结）

- `since` 查询参数：服务端当前状态向量字节的 **base64url 无填充**字符串；`None`/空串表示全量拉取。客户端用 `mazha-cloud-api::encode_state_vector_param` 编码，服务端用 `decode_state_vector_param` 解码并校验长度。
- `DocBody`：`doc_uuid` + `state_vector`（服务端当前 Yjs v1 状态向量字节）+ `update_frames`（相对 `since` 缺失的帧；全量拉取时为完整帧）+ `etag`（对状态向量与全部已存帧计算的 SHA-256 弱标签 `W/"<hex>"`）。`POST` 响应回显本次接受的新帧与最新状态向量/etag。
- `ContentUpdate`：`update_frames`（Yjs v1 帧数组）+ `base_state_vector`（客户端编辑前看到的版本，`None` 仅用于首次/显式确认写入）。
- 单次提交上限：最多 64 帧，单帧最大 1 MiB（超限 413）。

### 5.2 两阶段校验与乐观并发（D132）

1. **第一阶段**：API 层做帧数/长度结构校验；服务端在 `CrdtDoc::fork()` 的暂存副本上逐帧解码并应用，任何坏帧整批返回 400，存储零改动。
2. **第二阶段**：用暂存文档计算 `base_state_vector` 之后的增量；增量非空说明客户端漏拉远端帧 → 409（提示先拉取并显式确认）；提交前在存储层再比对 `etag`，不匹配同样 409。成功写入后返回新 `DocBody`。
3. 正文帧按写入顺序持久化（bincode 编码的 `Vec<Vec<u8>>` 存入 `doc_bodies.frame` bytea）；读取时重建 `CrdtDoc` 计算状态向量，不另设状态列。幂等键仍覆盖 `POST`，同键重试回放首次响应。

### 5.3 本地状态文件（D132）

- `mazha-cloud-local` 纯 Rust（无 GUI/async/网络/线程）管理三类新文件，均在配置目录下 temp + rename 原子写入：
  - `cloud-map.bin`：工作区相对路径 ↔ 稳定 `DocUuid` 绑定；
  - `cloud-outbox.bin`：离线编辑的 Yjs 帧队列，联网后按 `base_state_vector` 推送；
  - `cloud-cache.bin`：每篇文档的本地 CRDT 全量帧、状态向量与 etag 缓存。
- 首次把本地目录绑定到云知识库时，调用方必须显式选 `ImportLocal`（导入本地）/ `AdoptCloud`（采用云端）/ `KeepCopy`（保留副本）；库只生成计划与冲突提示，绝不静默覆盖任一侧。
- 任何情况下都不读写 `*.ws`、`.mazha/sync-state.bin` 或旧 D104 横幅；Local-only 模式不构造该 crate、不产生这些文件。

---

### 5.4 导入 / 导出 / 附件（D133，C3 冻结）

- **导入两阶段**：`POST /api/v1/import` 的 `dry_run: bool` 为 `true` 时只返回 `ImportPlanResponse`，不写任何文档/附件；正式提交服务端**重新计算计划**（防 TOCTOU），按 `ConflictPolicy::{Rename, Skip, Overwrite}` 执行，默认 `Rename`，`Overwrite` 必须显式指定，绝不静默覆盖。计划列出每条路径的结果（创建/改名/跳过/覆盖）、`doc_uuid`、附件数量与哈希。
- **输入**：`ImportRequest { space_id, dry_run, policy, entries: Vec<ImportEntry>, zip: Option<String> }`；`ImportEntry { path, content, doc_uuid }` 中 `content` 为 **standard base64**，`path` 为工作区相对路径（拒绝 `..`/绝对/控制字符，CJK 允许）。zip 为 standard base64 的 ZIP 字节，服务端解压后与 `entries` 合并，统一按路径字典序计划。正文保留 CJK/CRLF/front-matter/wiki-link 原文，以 `CrdtDoc::from_text` 生成首个 Yjs v1 帧写入既有 content 协议。
- **附件**：`AssetStore` trait 默认 `FsAssets`（`data/assets/<hash[0..2]>/<hash>`，可选 S3），按 SHA-256 内容哈希去重并维护 `ref_count`；PG `assets(asset_hash, space_id, mime_type, size_bytes, ref_count)`（新增迁移 002，只增不删）。正文中的相对图片/链接改写为 `/assets/<hash>`，`http(s):`/`data:`/绝对/锚点不改；`GET /assets/{hash}` 只读；删除文档只减引用，仍被引用不删文件。
- **导出**：单文档 `GET /api/v1/docs/{uuid}/export?format=md|html|pdf|docx|epub` 用当前 CRDT 合并文本与 `mazha-export` 生成；整库 `GET /api/v1/spaces/{id}/export` 返回确定性 ZIP：条目按路径字典序、固定 DOS 时间戳（1980-01-01）、固定压缩级别、无随机字段；包含 `manifest.json`（version/space_id/documents[path,doc_uuid,title,folder_path]/assets[hash,mime,size]）+ 目录结构 + 附件，可重新导入并保持 `doc_uuid`/路径一致（roundtrip）。
- **身份边界**：`DocUuid` 在实例内全局唯一（正文按 UUID 直接寻址）。普通文件导入按 `(space_id, 归一化路径)` 派生稳定 ID，使预览与提交一致且跨库同名不冲突；改名动作生成独立 ID，否则服务端会命中原文档原地改写、等价于静默覆盖。备份 ZIP 回灌同一实例须显式 `overwrite`，跨空间复用同一 UUID 返回 409，绝不静默换身份。
- **纯 crate**：`mazha-cloud-import` 负责计划、冲突策略、链接改写、manifest 与确定性 ZIP 构造/解析；无网络/GUI/async/线程，Local-only 不构造、不读写旧同步状态文件。

## 6. 分享契约（仅文档级、实时、只读）

### 6.1 C4 wire 冻结（D134）

- **管理路由**：`POST /api/v1/docs/{uuid}/shares` 用 `CreateShareRequest{password?, expires_at?}`（权限固定 `view`、目标固定该 `doc_uuid`，都不进请求体），返回 `CreatedShare{link: ShareLink, token: String}`——**明文 token 仅在创建响应出现一次**；`GET /api/v1/docs/{uuid}/shares` 返回 `{"shares": [ShareLink...]}`（列表不含明文）；`DELETE /api/v1/docs/{uuid}/shares?token_hash=<hash>` 用哈希撤销。两条写路由要求 `Idempotency-Key`，分享至少 Editor 角色，服务端强制。
- **token**：服务端 `OsRng` 生成 32 字节随机数 → 64 位小写十六进制（URL 安全，≥128 bit），服务端只存 `token_hash = sha256(token)` 十六进制；`ShareToken::new` 校验入站 token（22–256 URL 安全字符），未知 token 一律 404，不泄露是否存在。
- **密码与有效期**：`password` 用 `auth::hash_password`（Argon2id）落库；`expires_at` 必须是未来 Unix 秒。`GET /s/{token}` 有密码且 cookie 无效时返回只读密码表单；`POST /s/{token}` 以 `application/x-www-form-urlencoded` 提交 `password`，验证通过写 `HttpOnly; SameSite=Strict; Path=/s/{token}` cookie，值为 `token_hash.SHA256(secret‖token_hash‖password_hash)`。cookie 无独立有效期：每次请求查库判断撤销/过期/改密，撤销或过期立即返回 `410 Gone`。
- **只读页**：`GET /s/{token}` 每次从服务端 `stored_body` + `rebuild_doc` 读该 `doc_uuid` 当前合并文本渲染，**不缓存正文、不绑定 revision**；`mazha-export::to_html` 结果经 `ammonia` 白名单净化（仅保留排版标签、URL scheme 限 `http/https/mailto/相对路径`，链接自动 `rel=noopener noreferrer`），响应头强制 `Content-Security-Policy`（`default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:`）、`X-Robots-Tag: noindex, nofollow`、`Cache-Control: private, no-store, max-age=0`、`Referrer-Policy: no-referrer`、`X-Content-Type-Options: nosniff`。正文片段禁止脚本与内联事件，离线未同步保存不会反映。
- **存储**：PG 迁移 `003_shares.sql` 只增不删；`CloudStore` 增 `insert_share` / `share_by_hash` / `list_shares` / `revoke_share` / `increment_share_view`；`CloudError::Gone` 映射 410。`Config.share_secret` 来自 `MAZHA_CLOUD_SHARE_SECRET`，缺省进程内随机（重启使旧 cookie 失效），不写日志/设置文件。
- **边界**：不存在整库分享、不存在按 revision 生成链接的入口；恢复回收站文档保留 `doc_uuid` 与原分享链接（C10）。

1. 目标类型只有 `doc_uuid`；`ShareLink` **不含 `space_id` 目标**；不做整库分享，不做固定 revision 分享（D124 / D129 / N7 / N10）。
2. token 高熵 ≥ 128 bit，服务端只存哈希；权限固定 `view`；密码可选；支持有效期与撤销。
3. **实时语义**：每次请求 `/s/{token}` 都从服务端读取该 `doc_uuid` 的当前合并结果。任一端保存并**成功同步到云端**后，访客下一次请求即显示最新内容；**离线尚未同步的本地保存不会即时反映**，需在产品文案中说明。
4. 撤销/过期后即时失效（缓存页返回 `404`/`410`）；分享页设 `unlisted`（有 token 才能访问，不进搜索/枚举）、短缓存与 `noindex`。
5. 渲染由 `mazha-md` + `mazha-export::to_html` + `Theme` 生成 HTML；**禁止脚本、严格 CSP、链接 `rel=noopener`**；D56 标签白名单是基础，不等同于完整转义策略（规划 §5.4）。
6. 知识库 `public` 可见性只影响成员与公开列举，不生成整库或固定 revision 链接；恢复 `Trash` 中的文档保留原分享链接。

---

## 7. 存储、部署与交付边界

### 7.1 C5 wire 冻结（D135）

- **历史**：快照载荷为 `b"MZR1"` + 合并正文 UTF-8 字节（无 CRDT 帧）。`GET /api/v1/docs/{uuid}/revisions` → `{"revisions":[RevisionSummary{revision_id,doc_uuid,author,created_at,summary,size_bytes}]}`（新→旧，不含快照、不绑定分享）。`POST /api/v1/docs/{uuid}/revisions/{id}/restore`（Editor + 幂等键）先写回滚前快照再替换正文，保留 `doc_uuid` 与分享链接、递增 `revision`；未知 id 404、已清理/过期 410、跨文档 404；审计 `revision.restore` / `revision.purge`。
- **回收站**：`GET /api/v1/trash?space=&limit=` → `{"entries":[TrashEntryView{trash_id,entity_type,entity_id,deleted_by,deleted_at,purge_after,title}]}`；`POST /api/v1/trash/{id}/restore` 保留 `doc_uuid`/层级/分享，UUID 或路径撞活文档均 409 不覆盖；`DELETE /api/v1/trash/{id}` 立即清理并递减附件引用计数；`purge_after` 到期由列举/启动惰性清扫并写审计，引用计数归零才删字节。
- **搜索**：`GET /api/v1/search?q=&space=&scope=all|title|content`，空 `q` 返回空结果；中文按 Unicode 标量小写子串匹配（不承诺分词），内容命中取当前合并正文；`space` 只能收窄，无权限返回空结果 200；结果仅 `SearchHit{doc_uuid,space_id,folder_id,title,snippet}`（snippet ≤96 字），不含 token/cookie。
- **配额 / 限流**：写接口进程内令牌桶按用户（否则 IP）限流，超限 429 + `Retry-After`；文档数/分享数/历史条数超限 413 + 中文诊断；参数错误 400，禁止 500 掩盖。`GET /api/v1/usage` → `UsageReport{spaces,documents,assets_bytes,shares,revisions,trash_entries}`；`/metrics` 不含凭据。默认值见 SPEC D135。
- **存储 / 纯逻辑**：迁移 `004_history.sql` 只增不删（`revisions` 表、清理索引；复用 `trash`）。新 crate `mazha-cloud-history` 承载快照编解码、保留/清理计划、匹配与 snippet、配额判定；无网络/GUI/async/线程，Local-only 不构造。

### 7.2 C6 客户端 / 门控冻结（D136）

- **三态门控**：`cloud_gate(server_url, has_token)` → `LocalOnly | NeedsLogin | Connected`。空 URL 不得构造 `HttpClient`/`CloudSession`/`CloudLocal`/token 存储，不得出现云 UI、云状态文件或云文案；未登录只显示「登录云空间」，登录后才有云侧栏。
- **传输**：`mazha-cloud-http` 用同步 `ureq` 实现全部 39 个 `CloudClient` 方法；Bearer token 与 `Idempotency-Key` 只进请求头，不进日志；二进制字段按模型定义的字节数组传输；错误体 `{"error":{"code","message"}}` 映射为冻结的 `CloudApiError`，服务端 410 → `NotFound`，网络/解码失败 → 客户端专用 `Transport`（503）。
- **编排**：`CloudSession` 通过 `dyn CloudClient` 注入传输，本地状态只走 `mazha-cloud-local` 三文件；首绑定三选一必须显式确认；拉取写回本地文件、保存走 outbox → `post_content` → ack/`record_push`；400/409/413/429 只显示中文诊断，绝不静默覆盖。
- **令牌**：macOS 走 `security-framework` 键链，`MAZHA_CLOUD_TOKEN` 仅作回退；settings.json 与日志绝不写明文 token；仅 Cloud 模式读取。
- **E2E 实测兼容口径（不翻案）**：注册响应不含 `password_hash` ⇒ 该字段反序列化缺省为空串；新建未写正文的文档 `head` 可为 `null` ⇒ 反序列化为空串；设备码 JSON 字段名为 `code` ⇒ `DeviceCode.device_code` 加 `serde(alias = "code")`。三者都是入站兼容，不改冻结 wire/出站序列化。`login`/`exchange_device_token` 返回一次性明文 `IssuedToken`，`list_revisions` 返回 `RevisionSummary`；认证与 dry-run 等 trait 无 key 参数的写端点由传输层生成一次性 `Idempotency-Key`；连接/解码失败映射为客户端专用 `Transport`(503)，服务端 `From` 映射为 `Storage`。
- **验收（0.1.142）**：根 fmt/clippy/test **909**、桌面 **130**、`verify-local-only.sh` PASS 9 / FAIL 0；内存后端真实 HTTP E2E（登录 / CRUD / 多级文件夹 / 绑定拉推 / 冲突 409 / 历史搜索回收站用量 / 4xx 与 503 映射）全过。GUI 运行时按 `CLOUD-INTEGRATION-CHECKLIST.md` 手工验收。

| 项 | 冻结口径 |
| --- | --- |
| 数据库 | `CloudStore` trait：`PostgresStore` **默认**（正文帧 `bytea`，搜索/FTS 与审计走索引）；`SqliteStore` **仅供本地开发自测**，不进部署主路径（D125 / N8）。 |
| schema | 迁移**只增不删**；`mzctl migrate` 管理版本；旧客户端至少兼容两个 API 版本；实例发现接口声明能力（规划 §8）。 |
| 附件 | `AssetStore` trait：`FsAssets` 默认（`data/assets/`），`S3Assets` 可选；不把附件塞进数据库大字段；按哈希去重并维护引用计数。 |
| 运维命令 | `mzctl init` / `migrate` / `check` / `backup` / `verify` / `restore`（C7 实现，`init` 为 `migrate` 别名）；本地目录导入走 `POST /api/v1/import` API（C3），非独立 mzctl 子命令；**没有** `mzctl migrate-sync`，不读旧 `*.ws`。 |
| 交付形态 | 单二进制 + `docker-compose.yml`；连接串等配置走环境变量；TLS 由反代终结；`/healthz`、`/metrics`（无 token）、结构化日志。 |
| 免费自部署 | 代码 AGPL-3.0 开源，任何人可自行部署、修改、长期使用，**不收软件费用**；用户自担服务器、备份、升级与安全；须文档写明「定期备份 Postgres + assets」。 |
| 收费官方托管 | 项目方运营的公网实例，按需付费免运维；与自部署**同一套代码与数据格式、同一功能**，必须提供完整导出（文档 + 附件 + `manifest.json`）以便随时迁出（D128）。定价、SLA、区域与隐私政策见 `docs/HOSTING.md`（Q9 / C8），**不做功能差异**（Q10）。 |

### 7.3 C7 自部署加固冻结（D137）

- **备份格式 v1**：目录含 `backup-manifest.json`（`format_version`/`created_at`/`database_dump_sha256`/`assets: BTreeMap<相对路径, SHA-256>`/`tool_version`，**不含任何凭据或连接串**）+ `database.dump`（`pg_dump --format=custom`）+ `assets/<hash[0..2]>/<hash>` 逐字节副本。清单字段以字典序输出保证确定性；格式版本高于工具上界时拒绝恢复。
- **校验**：`mzctl verify` 纯文件校验，逐字节比对 dump 与清单列出的每个资产 SHA-256；清单相对路径只含常规组件，拒绝 `..`/绝对/符号链接；备份目录非空拒绝覆盖；允许备份后新增的资产文件（不属本次清单）。
- **凭据边界**：`split_database_url` 拆出不含密码的 URL 供命令行使用，密码只写入 `PGPASSWORD` 环境变量传给 `pg_dump`/`pg_restore`；所有诊断输出经 `redact_database_url` 显示为 `user:***@host`。
- **迁移诊断**：`PgStore::applied_migrations()` / `table_counts()` 只读，表名来自 14 张核心表常量白名单，不接受外部输入；`mzctl check` 用它输出版本、行数与资产目录。
- **限流并发**：进程内令牌桶由 `Mutex` 保护，8 线程争抢同一 key 时放行次数恰好等于突发容量；`per_min == 0` 表示关闭限流（此时不做令牌校验）。多实例部署由反代统一限流。
- **部署产物**：多阶段 `Dockerfile`（编译阶段 Rust，运行阶段仅可执行 + CA 证书 + 非 root 用户）、仅回环端口映射的 `docker-compose.yml`（Postgres 16 命名卷 + 服务端健康依赖）、`.dockerignore`、`.env.example` 与 `docs/DEPLOY.md`（全新部署 / Caddy+Nginx TLS 反代 / 只增迁移升级 / 备份恢复 / 回滚 / 健康检查 / 迁出）。
- **验收**：本机无真实 Postgres 与 `pg_dump`，备份运行时路径仅以纯 `ops` 单测 + 编译 / clippy 覆盖，C13 全新部署与备份恢复按 `docs/DEPLOY.md` 在有 PG 机器手工验收；根 fmt/clippy/test **919**、桌面 **130**、`verify-local-only.sh` PASS 9 / FAIL 0。

### 7.4 C8 收费官方托管冻结（D138）

- **功能一致（Q10）**：托管 = `MAZHA_CLOUD_HOSTED=true` 的自部署实例。`hosted` 只写入 `/api/v1/instance` 的展示字段与计量诊断，**不开启、不关闭任何功能**；同一镜像、同一数据格式、同一 wire。自部署免费、托管付费购买的是免运维 / 备份 / SLA / 支持，不是功能门。
- **计量边界**：服务端 `billing.rs` 纯逻辑，不连支付 / 网络 / 数据库 / GUI；`PlanTier{SelfHosted, Starter, Pro}`、`PlanLimits` 与 `UsageCounts` 一一对应，`STARTER_LIMITS` / `PRO_LIMITS` 为建议上限（金额只在 `docs/HOSTING.md` 公布，不进 wire）；`meter(tier, &UsageCounts)` 按固定顺序产出 `Overage` 中文诊断，`recommend_tier` 推荐最小满足档位。**自部署档永不计量 / 判超额**；用量一律取服务端 `usage_counts()`，不信任客户端上报；超额只产诊断，不静默丢数据、不静默拒写。
- **运维诊断**：`mzctl bill <self-hosted|starter|pro|auto>` 只读计量：连库取 `usage_counts()`、打印中文用量与超额项，不做扣费 / 写入；`auto` 按用量推荐档位。
- **数据隔离**：所有端点服务端按 `user_id + role` 强制过滤；分享只绑 `doc_uuid`、token 只存 SHA-256、密码 Argon2id + 无状态签名 cookie；附件按哈希去重但字节读取仍经文档权限判定；写请求进程内令牌桶 + 反代统一限流；`/metrics` 不含凭据。
- **运营文档**：`docs/HOSTING.md`（Q9 建议价 ¥29/¥99 月或 ¥290/¥990 年、区域 / SLA ≥99.9% / 每日备份保留 ≥30 天、隐私要点；Q8b 名称与 Logo 保留商标专用权，AGPL 不授予商标许可）与 `docs/MIGRATION-DRILL.md`（C15 迁出演练：整库 ZIP→导入与 `mzctl backup`→`restore` 两条路径，断言 `doc_uuid` / 附件哈希 / 分享 / 历史一致，季度演练）。价格与政策为运营建议值，正式文本由运营 / 法务定稿，**不改代码契约与 wire**。
- **迁出接口口径**：整库导出 `GET /api/v1/spaces/{id}/export` 返回确定性 ZIP 字节（无 `format` 参数）；导入 `POST /api/v1/import` 为 JSON（`space_id` / `zip`: standard base64 / `policy`: `rename|overwrite|skip` / `dry_run`），**非 multipart**；`doc_uuid` 稳定，恢复 / 回滚 / 跨实例导入不漂移。
- **验收**：计费纯逻辑 6 条无 DB / 网络单测；C15 迁出演练按 `docs/MIGRATION-DRILL.md` 由运营手工执行（本机无真实托管实例）；根 fmt/clippy/test **925**、桌面 **130**、`verify-local-only.sh` PASS 9 / FAIL 0。C0–C8 全部完成。

---

## 8. 验收口径

验收不在本文重复定义，统一以 [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) §10 为准：

- Local-only **L1–L7**（零云活动、无旧同步残留、与同步前逐字节一致、残留旧配置被忽略、配置后才出现登录入口）。
- Cloud **C1–C15**（发现协商、本地账号与设备授权、多级文件夹、多端同读、导入导出 roundtrip、实时分享、附件、中文搜索、历史与回收站、离线收敛、自部署迁移、4xx 诊断、托管/自部署同代码可迁出）。
- 工程门禁沿用 `AGENTS.md` 与规划 §10.2；本文不改变测试编号与判定。

---

## 9. 决策索引（D118–D138，供追溯）

| 决策 | 本契约落点 |
| --- | --- |
| D118 双模式 | §1 / §3 |
| D119 Cloud 为真相 | §1 / §2 |
| D120 云文档稳定 ID | §2 / ADR-001 |
| D121 多级知识库树 | §2 / §4.2 |
| D122 内容/元数据分层 | §2.2 / §5（旧 wire 表述由 D131 修订） |
| D123 身份与权限 | §4.1 / §4.4 |
| D124 分享仅文档级 | §6 |
| D125 存储与部署默认 | §7 |
| D126 旧同步不保留 / 无迁移 | §3 / §5 |
| D127 双清单测试基线 | §8 |
| D128 收费托管 + 免费自部署 | §7 |
| D129 分享实时 | §6 |
| D130 本地账号 | §4.1 |
| D131 同步彻底舍弃 | §0 / §3 / §5 / §6 / §8 |
| D132–D135 C0–C3 / C5 云空间实现 | §1–§7 |
| D136 桌面门控 + HTTP 传输 | §7.2 |
| D137 自部署加固 | §7.3 |
| D138 收费托管准备 | §7.4 + `docs/HOSTING.md` / `docs/MIGRATION-DRILL.md` |
