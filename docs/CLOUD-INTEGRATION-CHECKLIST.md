# 码札云空间验收清单（Cloud Integration Checklist）

> 状态：**C1 建立（2026-11-25），随实现逐阶段更新**。本文把 [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) §10 的 Local-only L1–L7 / Cloud C1–C15 矩阵**可执行化**，供执行者照单逐项勾选；**不定义新契约**，字段、路径、错误码一律以 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) 为准。
>
> 契约正本：[`CLOUD-SPEC.md`](CLOUD-SPEC.md)（接口冻结视图）；规划正本：[`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) §10（测试与验收矩阵）/ §11（分期与退出标准）；决策见 [`SPEC.md`](../SPEC.md) §14 D118–D138（冲突时以编号更大的 D138 为准）。
>
> 历史归档：旧同步模式的 [`SYNC-SPEC.md`](SYNC-SPEC.md) 与 [`SYNC-INTEGRATION-CHECKLIST.md`](SYNC-INTEGRATION-CHECKLIST.md)（E1–E8）按 D131 **仅作历史档案，不再是契约或产品验收入口**。本文不沿用旧 wire（`MZS0`/九消息）、旧路由（`/sync/v0/*`）、工作区/设备 ID、旧 Bearer 工作区 token 与 `.mazha/sync-state.bin`。
>
> 自动检查：[`../scripts/verify-local-only.sh`](../scripts/verify-local-only.sh) 覆盖 L7 与 L1/L2/L5 的**静态可检部分**；抓包、线程列表、状态栏、浏览器刷新等运行时判定仍按本文手工执行。

---

## 0. 怎么用这份清单

1. 每项三段：**怎么制造 / 期望现象 / 失败判定**（沿用旧清单写作风格，语义全部来自云契约）。制造步骤只描述如何触发场景，不重复接口定义。
2. 阶段标记分两类：

   | 标记 | 含义 |
   | --- | --- |
   | **C1 已可验** | 当前阶段即可按文执行；静态部分可先跑脚本，运行时部分在本机完成。 |
   | **后续阶段待验（Cx）** | 依赖 [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md) §11 对应阶段落地后再验；未落地时勾选框保持空白，不要提前判 PASS。 |

3. **分享实时语义统一口径**（C7 / C15 共用，判定以「刷新后的页面内容」为准）：
   - 任一端**保存并成功同步到云端**后，访客下一次请求/刷新 `/s/{token}` 即显示该 `doc_uuid` 的最新合并结果；
   - **离线尚未同步的本地保存不会即时反映**，产品文案必须写明这一点，不能把「本地已保存」等同于「云端已更新」；
   - 分享目标只有 `doc_uuid`：**没有整库分享，没有固定 revision 分享**；`Revision` 只服务历史与回滚（D124/D129）。
4. **测试边界**：本机没有 `psql` / `pg_ctl` / `initdb`，默认门禁不得依赖真实 Postgres 或公网实例；服务端集成测试约定见本文 §5。
5. 所有写接口（`POST`/`PATCH`/`DELETE`）按 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) §4.4 携带 `Idempotency-Key`；错误码映射 `400/401/403/404/409/413/429`，`403` 不泄露资源是否存在。

---

## 1. 验收前置（每阶段先过）

### 1.1 工程门禁

在仓库根执行（提交前门禁，见 `AGENTS.md` 与规划 §10.2）：

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

桌面为独立 workspace，另在其目录执行 `cargo fmt --check && cargo clippy -- -D warnings && cargo test && cargo build`。有红色项先不要进入端到端验收；测试计数以 `HANDOFF.md` 为准，数字差异本身不判失败。

### 1.2 环境与隔离

- 云服务端只绑 `127.0.0.1` 的本机端口；TLS 由反代终结（C7 阶段才做反代 hardening），**不要**把明文服务暴露到局域网/公网。
- 验证用的本地配置与凭据与日常环境隔离；token 只进系统密钥链/环境变量，不写 `settings.json`、日志、命令行或明文文件。
- Local-only 项使用全新配置（或清空 `cloud_server_url`）启动；L5 故意写入旧字段时指向不可达地址，避免误连真实服务。

### 1.3 静态自动检查

```bash
bash scripts/verify-local-only.sh
```

脚本对当前 C0 后代码库应全 PASS；失败时按输出的 `文件:行号` 定位残留并报告主 agent，不在本清单里改他人文件。脚本 PASS 只代表静态可检部分通过，不替代 L1/L2 的抓包与状态栏核对。

---

## 2. Local-only L1–L7（守住「和同步前一样」且「旧同步不存在」）

> Local-only 判据来自 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) §3 与规划 §6.1/§7；`cloud_server_url` 为空即 `RunMode::LocalOnly`。

### L1 全新安装 / 清空云配置启动：零云活动

> 阶段：**C1 已可验（静态部分）**；**后续阶段待验（C6 运行时门控落地）**

**怎么制造**

1. 用全新配置目录，或把 `settings.json` 的 `cloud_server_url` 清空，移除云/令牌相关环境变量；从启动台与本地目录两条路径各启动一次桌面。
2. 打开一个含中文与 CRLF 的 `.md`，静置并做几次普通编辑/保存。
3. 用系统工具抓包、看线程列表与打开的文件句柄（`lsof` / 活动监视器 / `fs_usage`）。

**期望现象**

- 没有任何到云实例的 HTTP(S) 请求，特别是没有 `GET /api/v1/instance`；没有云客户端、云本地编排、同步/订阅线程。
- 不读密钥链与 token；不写 `.mazha/sync-state.bin`、`.mazha/cloud-map.bin` 或新的云 outbox。
- 状态栏只有文件/行数/光标/导出提示（D59/D83）。

**失败判定**

- 抓到任意云请求、出现云/订阅线程、读取密钥链、生成任何 `.mazha/*` 云状态文件，或出现云配置/同步提示 → L1 失败。
- 自动脚本 PASS 不能替代抓包；脚本命中残留时按 `文件:行号` 处理。

### L2 状态栏无旧文案；无云空间入口与旧同步命令

> 阶段：**C1 已可验（静态文案扫描）**；**后续阶段待验（C6 运行时 UI）**

**怎么制造**

1. 同 L1 以 Local-only 启动，逐项查看状态栏、文件菜单、命令面板、设置页与侧栏。
2. 对照脚本的 L2 静态项（旧状态栏文案与旧命令入口不得留在活动代码中）。

**期望现象**

- 无「同步未配置」「未打开工作区」「立即同步」「冲突/快照确认」等旧文案或横幅；无「云空间」侧栏、登录、设备授权、上云分享、云配置入口。
- 设置页不显示旧同步字段；状态栏仅保留文件/行数/光标/导出提示。

**失败判定**

- 出现任一旧文案、旧命令入口、冲突/快照横幅，或设置页仍展示旧同步字段 → L2 失败（旧字段被忽略属 L5，展示出来即是失败）。

### L3 本地 `.md` 新建 / 编辑 / 保存 / 重命名 / 删除逐字节一致

> 阶段：**C1 已可验**

**怎么制造**

1. Local-only 下新建、打开、编辑、保存、重命名、删除一个含 CJK、英文、emoji、CRLF、front-matter 与 wiki-link 的 `.md`。
2. 以 C0 恢复后的 Local-only 行为为基线（等同「同步开发前的版本」），对同一组操作产物做逐字节比对。

**期望现象**

- 文件字节完全一致，不重排、不改写 CRLF/BOM、不丢 front-matter 与 wiki-link；重命名/删除语义与基线一致。
- 全过程不产生 `.mazha/` 下的云状态文件。

**失败判定**

- 字节差异、编码/换行被改写、重命名变成「删旧建新」语义差异、产生云状态文件 → L3 失败。

### L4 本地搜索 / 四格式导出 / 图片公式表格渲染一致

> 阶段：**C1 已可验**

**怎么制造**

1. 对同一文档执行本地全文搜索（中文关键词与路径），并导出 `html`/`pdf`/`docx`/`epub` 四格式。
2. 在文档中加入图片、公式、表格，目视比对渲染，与基线逐项核对。

**期望现象**

- 搜索命中集与基线一致；四格式导出成功且内容一致；图片、公式、表格渲染与基线一致（D82–D87）；导出反馈仍走既有状态栏提示位。

**失败判定**

- 缺任一格式、导出失败无提示、裂图、公式/表格丢失、搜索结果不同 → L4 失败。

### L5 残留旧配置被忽略，不迁移、不提示、不报错

> 阶段：**C1 已可验**（单测 + 运行时 + 静态脚本）

**怎么制造**

1. 在隔离的 `settings.json` 中故意写回 `sync_server_url`、`sync_workspace_id`、`sync_device_id`、`sync_interval_secs`（地址指向不可达主机），并设置假的 `MAZHA_SYNC_TOKEN`。
2. 以 Local-only 启动并编辑保存；再检查 `settings.json` 回写内容与 `.mazha/` 目录。

**期望现象**

- 旧字段被忽略：不报错、不提示、不连接该地址、不生成 `.mazha/*`；重新序列化设置时不写回旧键。
- `obsolete_sync_keys_are_ignored` 单测通过；脚本的 L5 静态项 PASS。

**失败判定**

- 出现「同步未配置」等提示、尝试连接该地址、旧键被写回、生成状态文件，或缺少旧键忽略单测 → L5 失败。

### L6 配置 `cloud_server_url` 后才出现登录入口，未登录不进半云态

> 阶段：**后续阶段待验（C6 桌面云 UI / D130）**

**怎么制造**

1. Local-only 启动，确认无登录/云空间入口；写入 `cloud_server_url`（指向本机实例）但**不登录**，重启。
2. 再走本地账号登录，观察侧栏与状态变化。

**期望现象**

- 未配置时始终是 Local-only；配置但未登录时只显示「登录云空间」入口，不进入半云态、不显示伪同步状态；登录后出现云空间侧栏。

**失败判定**

- 未配置就出现云入口；配置未登录即读写云端或显示同步状态；登录后仍无云空间入口 → L6 失败。

### L7 仓库 / 产物无旧同步残留，旧文档已归档

> 阶段：**C1 已可验（脚本）**；**后续阶段待验（C6 完整产物复核）**

**怎么制造**

1. `bash scripts/verify-local-only.sh`，逐项核对 PASS/FAIL。
2. 对源码树与构建产物再做一次 `grep -R` / `find` 复核（脚本已覆盖活动代码、Cargo、CI 与历史文档头部）。

**期望现象**

- 脚本全 PASS：无 `crates/mazha-sync*`、无 `platforms/desktop/src/{sync,token_store}.rs`、根 workspace members 无同步 crate、CI 无旧引用；两份旧文档顶部有「历史/归档/舍弃」声明。
- 构建产物中无可运行的旧同步模式：无 `/sync/v0/{hello,pull,push,snapshot,subscribe}` 路由、无 `MZS0` wire 可触达。

**失败判定**

- 脚本任一 FAIL，或产物中出现旧路由/旧 crate 符号 → L7 失败；按脚本输出的文件:行号定位并报告主 agent，不自行修改他人文件。

---

## 3. Cloud C1–C15（服务端为唯一真相，显式配置后才进入）

> Cloud 判据来自 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) §4–§7；服务端角色/配额强制，客户端只做 UI 禁用（D123）。

### C1 实例冷启动 + `/api/v1/instance` + 发现协商

> 阶段：**C1 已可验**

**怎么制造**

1. 本机启动 `mazha-cloud-server`，未登录先请求 `GET /api/v1/instance` 与 `GET /healthz`。
2. 自部署实例与带 `hosted` 标记的实例各请求一次；用测试夹具把 `content_protocol`/`version`/`capabilities` 改成不兼容值，观察客户端提示。
3. 反代前缀场景只填根地址（如 `https://host/mz`），检查是否拼出重复路径。

**期望现象**

- `/api/v1/instance` 返回 `version`、`content_protocol:"mazha-cloud/1"`、`capabilities`、`registration_enabled`、`max_upload_bytes`、`hosted:bool`；自部署与托管返回同一形状。
- `hosted` 只用于展示，不改变功能与数据格式；客户端进入 Cloud 前先请求发现接口，版本/能力不兼容给可读错误，不进入半云态；`/healthz` 200。

**失败判定**

- 字段缺失、协议串写成旧值（如 `mazha-sync/0`）、`hosted` 改变功能、版本不匹配无可读错误或直接崩溃、未发现就连业务 API → C1 失败。

### C2 首本地管理员 / 设备授权码 / PAT / token 不明文 / 无 OIDC

> 阶段：**C1 已可验（服务端 + 脚本静态）**；**后续阶段待验（C6 桌面授权 UI）**

**怎么制造**

1. 全新实例在 `registration_enabled` 控制下注册第一个本地用户名/密码账号，检查其角色；再尝试第二个账号。
2. `POST /api/v1/auth/device/code` 取短码与授权地址，浏览器用本地账号登录确认后 `POST /api/v1/auth/device/token` 换 `device` token；另发一个 `PAT` 供脚本/CLI。
3. 在数据库、日志、`settings.json`、命令行参数中搜索 token；检查 UI/API 是否有 OIDC/企业 IdP 入口，旧 Bearer 工作区 token 是否仍可用。

**期望现象**

- 首个账号为管理员，后续账号受 `registration_enabled` 与管理员控制；PAT 可用，桌面 token 只进系统密钥链/环境变量。
- 服务端只存 `token_hash`，token 不明文落库/日志/设置文件/命令行；无 OIDC 入口，旧 Bearer 工作区 token 与 `/sync/v0/*` 不可用。

**失败判定**

- 第二用户自动管理员、注册开关无效、token 明文出现、旧 token 仍能访问、出现 OIDC/企业 IdP 入口 → C2 失败。

### C3 知识库 + 多级文件夹 CRUD / 改名 / 移动防环 / 排序

> 阶段：**C1 已可验**

**怎么制造**

1. 以 owner 建知识库，改名称/slug/简介/图标/可见性，排序、归档、删除；列表核对返回的 `role`。
2. 在库内建 `A/B/C` 三级文件夹，改名、排序；把 `A` 移动到它自己的子目录 `A/B/C` 下；把某文档从 `A/B` 移到 `A/C` 后再改名。
3. 以 reader 账号尝试写；对写接口重复发送同一 `Idempotency-Key`。

**期望现象**

- 多级层级成立；移动防环拒绝（400 参数错误或 409 冲突，以契约 §4.4 为准）且树不变；改名/移动后 `doc_uuid` 与分享链接不变，排序稳定。
- 角色由服务端强制，reader 写返回 `403` 且不泄露资源是否存在；重试安全，不产生重复实体。

**失败判定**

- 环被允许、路径变化导致 `doc_uuid` 改变或「删旧建新」、reader 能写、重试产生重复实体、403 泄露存在性 → C3 失败。

### C4 云端建文档 → 桌面 / 移动 / Web 三端读取一致

> 阶段：**后续阶段待验（C2 内容协议 + C6 桌面 UI；移动 Phase 6 / Web C4）**

**怎么制造**

1. 在云端建文档并提交两批 Yjs v1 更新帧（含中文与 CRLF）；用 `mazha-cloud-api` 的 `encode_state_vector_param` 把第一批后的状态向量编码为 `?since=`，再拉取增量。
2. 用 `mazha-cloud-local::LocalCache` 在另两个「客户端」实例中分别应用拉取结果（桌面/移动/Web 的真实 UI 分别由 C6/Phase 6/C4 阶段接入）；让一端离线修改进入 outbox，联网推送后再拉。

**期望现象**

- 三个客户端实例对同一 `doc_uuid` 读到相同的当前合并文本，CJK/CRLF 保真且任一客户端不在线不影响云端文档存在；`?since=` 只返回缺失帧，`state_vector` 与 `etag` 三端一致。
- 正文只含 Markdown 源文本，不混入元数据/权限/分享 token；坏帧提交返回 400 且服务端帧与 etag 零改动。

**失败判定**

- 某端内容不同或缺字、必须某端在线才能读、增量返回重复帧、坏帧被部分应用、正文混入元数据/权限/分享 token → C4 失败。

### C5 单文件 / 文件夹 / zip 导入：dry-run、重名、附件改写

> 阶段：**C3 层可执行（桌面/CLI UI 留后续阶段）**

**怎么制造**

1. 用 `mazha-cloud-import` 把含 CJK/CRLF/front-matter/wiki-link 与相对图片的多级目录编成 `ImportEntry[]`（或 base64 ZIP），`POST /api/v1/import` 先带 `dry_run=true`，再以同一 payload 正式提交。
2. 故意制造重名路径：分别用 `rename`/`skip`/`overwrite` 策略提交；导入后 `GET /assets/{hash}` 取附件，`GET .../content` 读正文。

**期望现象**

- dry-run 返回逐条计划（创建/改名/跳过/覆盖 + `doc_uuid` + 附件哈希/数量）且服务端零写入（再次列举文档数量不变）。
- 正式提交保留 CJK/CRLF/front-matter/wiki-link 原文；默认 `rename` 绝不静默覆盖，`skip`/`overwrite` 严格按显式策略；正文相对图片改写为 `/assets/<hash>`，`http(s):`/`data:`/锚点不变，附件可取回。
- 未读取旧 `*.ws`/`.mazha/sync-state.bin`；与 C12 的导入计划语义一致（统一走 `POST /api/v1/import`，无独立 `mzctl import-local` 子命令）。

**失败判定**

- dry-run 有写入、跳过 dry-run 直接写入、默认静默覆盖、中文/换行损坏、附件裂图、读到旧 `*.ws` → C5 失败。

### C6 单文档四格式导出 + 整库 zip → 再导入 roundtrip

> 阶段：**C3 层可执行（Web/桌面下载入口留后续阶段）**

**怎么制造**

1. 对同一文档依次 `GET /api/v1/docs/{uuid}/export?format=md|html|pdf|docx|epub`，检查 Content-Type 与非空字节。
2. `GET /api/v1/spaces/{id}/export` 取整库 ZIP，用 `mazha-cloud-import::parse_space_zip` 解析 manifest/目录/附件；对同一库重复导出并逐字节比对；把 ZIP 作为 `zip` 字段导入到一个空库。

**期望现象**

- 五种格式均成功，Markdown 导出文本与当前 CRDT 正文逐字节一致。
- 整库 ZIP 条目按路径字典序、时间戳固定、压缩级别固定，重复导出字节一致；含 `manifest.json`、目录结构与附件；重新导入后 `doc_uuid`、路径层级、附件哈希一致（roundtrip）。

**失败判定**

- 任一格式失败、ZIP 缺 manifest/附件、重复导出字节不同、再导入后 `doc_uuid` 或路径不一致 → C6 失败。

### C7 文档级实时分享（重点）

> 阶段：**C4 已完成（0.1.140，服务端只读页 + 分享 CRUD；真实 HTTP E2E 51 项全过；桌面/移动/Web UI 接入仍待 C6/Phase 6/C4-Web）**

**怎么制造**

1. A 端对**一篇**文档 `POST /api/v1/docs/{uuid}/shares` 生成 token，设置有效期/密码；访客打开 `/s/{token}`。
2. A 端保存并**成功同步到云端**后，访客**刷新**同一 `/s/{token}`；另让一端在**离线**状态编辑保存但不推送，访客再刷新。
3. 用该 token 尝试列举空间/访问另一文档；撤销后刷新、到期后刷新；检查响应头 CSP/`noindex`、链接 `rel=noopener` 与脚本注入。
4. 在 UI 与 API 中寻找「整库分享」「按 revision 生成链接」入口。

**期望现象**

- 任一端保存并成功同步到云端后刷新 `/s/{token}` 即最新；**离线未同步的本地保存不会即时反映**，产品文案明确说明。
- 每次请求都从服务端读取该 `doc_uuid` 当前合并结果；`ShareLink` 只含 `doc_uuid`，权限固定 `view`；没有整库分享，没有固定 revision 分享。
- token 高熵 ≥128 bit 且服务端只存哈希；分享设为 `unlisted`（不进搜索/枚举）、短缓存、`noindex`、严格 CSP、`rel=noopener`、禁止脚本；密码/有效期/撤销即时失效（404/410）；严格只读渲染。

**失败判定**

- 离线未同步保存被提前反映，或已成功同步但刷新仍是旧内容 → C7 失败；越权访问其它文档/空间、撤销过期仍可见、可执行脚本/无 CSP、出现整库或固定 revision 入口 → C7 失败。

### C8 图片 / 附件：上传、去重、裂图、引用计数

> 阶段：**后续阶段待验（C3）**

**怎么制造**

1. 上传同一图片两次；删除引用它的文档后再次访问 `/assets/*`；再删除唯一引用并观察清理与审计。
2. 检查附件是否落进数据库大字段。

**期望现象**

- 按 `asset_hash` 去重、URL 稳定；删除文档不立即删除仍被引用的附件；引用计数为 0 后才可清理并写审计；附件走 FS/S3（`FsAssets` 默认、`S3Assets` 可选），不塞数据库大字段。

**失败判定**

- 重复上传产生两份、删文档即裂图、附件进数据库大字段、仍有引用却被清理 → C8 失败。

### C9 中文搜索 + 权限隔离

> 阶段：**C5 已可验（服务端 + 真实 HTTP E2E；桌面 UI 留 C6）**

**怎么制造**

1. 导入中文文档；用 owner/editor/reader 与无权限账号分别请求 `GET /api/v1/search?q=&space=&scope=`，搜私有库的标题与正文关键词。
2. 搜索 `unlisted`/`public` 库，并尝试用分享 token 搜到内容。

**期望现象**

- 中文子串命中；结果按权限过滤，reader 搜不到私有库；`403` 不泄露资源是否存在；分享 token 不进搜索/枚举。

**失败判定**

- 中文搜不到、越权可见、私有库可被枚举、分享链接或 token 出现在结果中 → C9 失败。

### C10 历史版本 / 回滚 / 回收站恢复 / 分享链接保持

> 阶段：**C5 已可验（服务端 + 真实 HTTP E2E；桌面 UI 留 C6）**

**怎么制造**

1. 对同一文档多次保存生成 `Revision`；删除进 `Trash` 后恢复；用 `POST /api/v1/docs/{uuid}/revisions/{id}/restore` 回滚。
2. 恢复后访问删除前生成的分享链接，并检查历史是否可生成分享链接。

**期望现象**

- `Revision` 只服务历史/回滚，不生成分享链接；恢复保留 `doc_uuid` 与原分享链接；到期清理写审计并清理引用为 0 的附件；分享始终实时，不指向某个 revision。

**失败判定**

- 恢复后 `doc_uuid` 变化或链接失效、历史可生成固定版本分享、到期未清理或无审计 → C10 失败。

### C11 离线编辑 → 联网收敛 / 首次绑定三选一 / 不静默丢数据

> 阶段：**后续阶段待验（C2 内容协议 + C6 桌面门控）**

**怎么制造**

1. 两端同读一文档后断网，各自离线编辑并调用 `LocalCache::stage_local_edit` 入 `cloud-outbox.bin`；联网后一端先推送，另一端用过期 `base_state_vector` 推送；再提交一批含坏帧的请求。
2. 首次把本地目录绑定到云知识库时制造同名文件；检查落盘文件清单是否只有 `cloud-map.bin`/`cloud-outbox.bin`/`cloud-cache.bin`。

**期望现象**

- 离线编辑先进新 outbox，联网后由 `mazha-crdt` 两阶段校验合并；坏帧整批 400 且服务端帧/etag 零改动；过期 `base_state_vector` 返回 409 并要求先拉取、显式确认（返回冲突计划，不静默推送）。
- 首次绑定必须显式给 `ImportLocal`/`AdoptCloud`/`KeepCopy` 三选一，库自身不覆盖任一侧；不复用 D104 横幅与旧状态文件，不读写 `*.ws`/`.mazha/sync-state.bin`。

**失败判定**

- 静默覆盖或静默选择、坏帧被部分应用、过期版本仍静默写入、旧状态文件被读写、冲突不提示 → C11 失败。

### C12 本地目录 / zip 导入云端（`POST /api/v1/import`）

> 阶段：**C3 实现完成（库 + HTTP 端点 + 纯逻辑单测）**；CLI 不作为独立子命令，统一走导入 API（D137/CLOUD-SPEC §7）；C0 已保证不读旧 `*.ws`

**怎么制造**

1. 用 `mazha-cloud-import` 把含多级子目录、中文与图片（并放入旧 `*.ws` 与 `.mazha/sync-state.bin` 作诱饵）的目录编成 `ImportEntry[]` 或 base64 ZIP，`POST /api/v1/import`（先 `dry_run=true`，再正式提交）。
2. 尝试执行 `mzctl import-local` / `mzctl migrate-sync`（应报未知子命令）。

**期望现象**

- 文档身份与附件不丢，目录层级映射为 `Folder` 树；导入成功；未读/未迁移 `*.ws` 与旧状态文件；`mzctl` 只有 `init|migrate|check|backup|verify|restore|bill`，**没有** `mzctl import-local` 或 `mzctl migrate-sync`。

**失败判定**

- 身份丢失、附件裂图、读到旧 `*.ws`、`mzctl` 存在 `import-local`/`migrate-sync` → C12 失败。

### C13 自部署升级 / Postgres schema 迁移 / 备份恢复

> 阶段：**C7 实现完成（0.1.143 / D137，产物与单测已过；本机无真实 PG/`pg_dump`，以下运行时项待有 PG 机器手工验收）**

**怎么制造**

1. 全新机器按 [`DEPLOY.md`](DEPLOY.md) 用单二进制 + `docker-compose.yml` 启动（`.env` 填强随机密码）；用 `curl /healthz` 确认存活。执行 `mzctl init` / `mzctl migrate` 升级一次（服务端启动亦会自动幂等迁移），`mzctl check` 读版本与行数。
2. `mzctl backup <目录>` 后用 `mzctl verify <目录>` 纯校验，再到新机器 `mzctl restore <目录>`，比对文档、附件与审计行数。
3. 篡改 `database.dump` 或任一资产字节后 `mzctl verify` 必须失败；清单版本超上界、路径含 `..`/符号链接必须拒绝。

**期望现象**

- 免费自部署功能完整；schema 迁移只增不删、旧客户端至少兼容两个 API 版本；备份含 Postgres 转储 + 附件目录一致性副本 + 带 SHA-256 的清单（无凭据）；新机器数据与附件一致；文档写明「定期备份 Postgres + assets」；密码只经 `PGPASSWORD` 传递，进程命令行与清单均不含密码。

**失败判定**

- 无法全新部署、迁移删列/丢数据、备份缺附件、恢复后数据不一致、篡改校验仍通过、清单泄露密码 → C13 失败。

### C14 配额 / 限流 / 坏请求 / 坏帧：4xx 与诊断文案

> 阶段：**C1 已可验（基础错误码映射）**；**C5 已可验（配额 413 / 限流 429 + 单测与真实 HTTP E2E）**

**怎么制造**

1. 分别制造缺参、未认证、越权、不存在、过期 revision、超 `max_upload_bytes`、超限流，以及坏 Yjs 帧。
2. 对写接口省略/重复 `Idempotency-Key`；请求 `GET /metrics` 与 `GET /healthz`。

**期望现象**

- `400/401/403/404/409/413/429` 按 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) §4.4 映射；`403` 不泄露存在性；坏帧整批拒绝、零改动并给可读字段诊断；写接口重试安全；`/metrics` 不含 token/凭据，`/healthz` 正常。

**失败判定**

- 错误码错配、用 500 掩盖参数错误、坏帧部分落库、无诊断文案、metrics 泄露凭据 → C14 失败。

### C15 收费官方托管与免费自部署：同代码同格式、可完整迁出

> 阶段：**C8 实现完成（0.1.144 / D138，产物已备；运营实例与迁出演练手工）**
> 契约与运营文本见 [`HOSTING.md`](HOSTING.md)（Q9/Q10/Q8b）与 [`MIGRATION-DRILL.md`](MIGRATION-DRILL.md)。

**怎么制造**

1. 用同一镜像/二进制分别部署为自部署与官方托管；在托管实例建库、导入附件、开文档分享。
2. 从托管实例做完整导出（文档 + 附件 + `manifest.json`），导入自建实例；比较实时分享行为。

**期望现象**

- 同一套代码与数据格式、功能无差异，`hosted` 只影响展示/运维与计费；托管数据可完整导出迁出，不锁功能、不锁数据；实时分享行为与自部署一致（遵循本文 §0 的实时口径）。

**失败判定**

- 功能差异、导出缺附件/manifest、导入后身份丢失、分享行为不一致 → C15 失败。

---

## 4. 分享实时语义的验收口径（C7 / C15 共用）

| 判定对象 | 通过条件 | 失败示例 |
| --- | --- | --- |
| 已同步内容 | 某端保存并**成功同步到云端**后，访客刷新 `/s/{token}` 即为最新 | 已显示「同步成功」但刷新仍是旧正文 |
| 离线保存 | 本地保存但未推送时，分享页**不**提前反映，且 UI/文档有明确提示 | 离线编辑立即出现在分享页，或文案把「已保存」说成「已同步」 |
| 目标类型 | 只有 `doc_uuid`，无整库、无固定 revision 入口 | 出现「分享整个知识库」「按版本生成链接」 |
| 失效与安全 | 撤销/过期即时 404/410；`unlisted`、`noindex`、短缓存、严格 CSP、`rel=noopener`、无脚本 | 撤销后仍可见、页面可执行脚本、被搜索引擎枚举 |

> 该口径不新增契约，只是把 D124/D129 与 [`CLOUD-SPEC.md`](CLOUD-SPEC.md) §6 落成「刷新后看什么」的判定动作。

---

## 5. 服务端集成测试与默认门禁边界

- 本机**没有** `psql` / `pg_ctl` / `initdb`：`cargo test --workspace` 等默认门禁**必须走 `InMemoryCloudStore`**，不得启动真实 Postgres、不得访问真实公网实例，也不得把数据库可用性作为默认测试前置条件。
- 真实 Postgres 集成测试通过环境变量 `TEST_DATABASE_URL` 提供连接串，测试函数标注 `#[ignore]`；未设置该变量时跳过且不失败，只有显式设置连接串并运行 ignored 测试才连库。
- 需要在本机手动 curl 验证 C1–C3 时，可用 `MAZHA_CLOUD_STORE=memory MAZHA_CLOUD_BIND=127.0.0.1:<端口>` 启动服务端；该模式启动时打印醒目警告、重启即丢数据，**仅用于开发自测**，生产默认仍为 Postgres 且库不可用时直接退出。
- 需要本地端口的测试只绑 `127.0.0.1`，端口由测试自行分配；分享页测试断言 HTML 结构、CSP、`noindex`、`rel=noopener` 与「刷新取最新」，不依赖外网资源。
- 最终工程门禁仍为根三门禁 + 桌面四门禁（见 §1.1），不因新增集成测试而放宽 `-D warnings` 或改为公网联调。

---

## 6. 自动脚本与手工验收的对应关系

| 编号 | 脚本静态项（[`verify-local-only.sh`](../scripts/verify-local-only.sh)） | 运行时手工项 | 阶段 |
| --- | --- | --- | --- |
| L1 | 活动代码/Cargo/CI 无旧同步引用（含 `validate_sync_inputs`、`MAZHA_SYNC_TOKEN`） | 抓包、线程列表、文件句柄断言零云活动 | C1 静态 / C6 运行时 |
| L2 | 无「同步未配置」「立即同步」文案 | 状态栏、菜单、命令面板、设置页目视 | C1 静态 / C6 运行时 |
| L5 | `obsolete_sync_keys_are_ignored` 单测存在 | 残留旧键不报错/不连接/不写回 | C1 已可验 |
| L7 | 无 sync crate/文件/member/CI 引用；旧文档有归档声明 | 构建产物复核旧路由与旧 wire 不可触达 | C1 静态 / C6 产物 |

其余 L3/L4 与 C1–C15 均为手工/集成测试项，按本文 §2/§3 与规划 §10.2 执行；脚本不判定这些项。

---

## 7. 联调完成勾选栏

**Local-only**

- [ ] 工程门禁全绿；`verify-local-only.sh` 全 PASS
- [ ] L1 抓包/线程/文件句柄零云活动
- [ ] L2 无旧同步文案、入口与命令
- [ ] L3 本地文件操作逐字节一致
- [ ] L4 本地搜索与四格式导出一致
- [ ] L5 残留旧配置被忽略、不写回
- [ ] L6 配置后才出现登录入口，未登录不半云
- [ ] L7 无旧同步残留、旧文档已归档

**Cloud**

- [ ] C1 `/api/v1/instance` 发现协商与版本不匹配提示
- [ ] C2 首管理员 / 设备授权码 / PAT / token 不明文 / 无 OIDC
- [ ] C3 知识库 + 多级文件夹 CRUD / 防环 / 排序
- [ ] C4 三端同读一致
- [ ] C5 导入 dry-run / 重名 / 附件改写
- [ ] C6 四格式导出 + 整库 zip roundtrip
- [ ] C7 文档级实时分享（含离线未同步不即时反映的反例）
- [ ] C8 附件上传 / 去重 / 引用计数
- [ ] C9 中文搜索 + 权限隔离
- [ ] C10 历史 / 回滚 / 回收站 / 分享链接保持
- [ ] C11 离线收敛 / 三选一 / 不静默丢数据
- [ ] C12 本地目录/zip 导入（`POST /api/v1/import`）身份与附件不丢，无 `mzctl import-local`
- [ ] C13 自部署升级 / 迁移 / 备份恢复
- [ ] C14 4xx 与诊断文案 / 坏帧零改动

### C6 桌面门控与云空间编排（0.1.142 / D136，静态与 E2E 已过，运行时待手工）

> 阶段：**C6 静态与真实 HTTP E2E 已完成（根 909 / 桌面 130 / L1–L7 PASS 9·FAIL 0）**；以下为桌面 GUI 运行时手工项。

- [ ] Local-only（空 `cloud_server_url`）：零云请求、零云线程、零密钥链读取、无 `.mazha-cloud/` 状态文件、无云 UI/云文案；抓包与文件句柄复核
- [ ] 已配置 URL 但未登录：仅显示「登录云空间」，不出现云侧栏半云态；token 不写 settings.json / 日志
- [ ] 用户登录（`云空间：登录 用户名 密码`）：Bearer token 入系统密钥链（macOS）或 `MAZHA_CLOUD_TOKEN`（其它平台），退出登录后可重新登录
- [ ] 命令面板：刷新 / 拉取 / 推送 / 首绑定三选一（导入本地 / 采用云端 / 保留副本）/ 历史 / 回滚 / 回收站 / 恢复 / 搜索 / 用量均可用且中文提示
- [ ] 保存联动：本地保存成功后尽力推送，失败只写状态栏中文诊断、保留 outbox 且不覆盖本地文件；400/409/413/429/503 文案可操作且不含 token/密码
- [ ] 冲突与坏帧：过期基线 409 不静默覆盖；坏帧 400 零改动；回收站恢复冲突 409 不覆盖活文档
- [ ] 传输映射：410 → `NotFound`、连接失败 → `Transport`(503)；`MAZHA_CLOUD_E2E_URL` 下 `cargo test -p mazha-cloud-http --test http_e2e -- --ignored` 全过
- [ ] C15 托管与自部署同代码可迁出（见下方 C15 运行时小节）

### C7 自部署加固（0.1.143 / D137，产物与单测已过，运行时待有 PG 机器手工）

> 阶段：**C7 实现完成（根 919 / 桌面 130 / L1–L7 PASS 9·FAIL 0）**；本机无真实 Postgres / `pg_dump`，以下运行时项按 [`DEPLOY.md`](DEPLOY.md) 手工验收。

- [ ] 全新机器 `cp .env.example .env`（填强随机密码）后 `docker compose up -d --build`，`curl /healthz` 返回 200；`mzctl init|migrate` 幂等、`mzctl check` 输出版本与 14 张表行数
- [ ] 经 Caddy/Nginx TLS 反代访问公网域名生效；服务端端口仅回环绑定，未直接暴露公网
- [ ] `mzctl backup` 生成清单 + dump + 资产副本，`mzctl verify` 通过；清单不含密码/连接串，`pg_dump` 命令行与进程环境外无密码泄露（核对 `/proc`/日志）
- [ ] 篡改 dump / 资产字节后 `mzctl verify` 失败；清单版本超上界、路径含 `..`/符号链接被拒绝；备份目录非空拒绝覆盖
- [ ] 新机器 `mzctl restore` 后文档、附件、审计行数一致；回滚到旧镜像 + 旧备份可恢复
- [ ] 限流并发压测（`config::tests::rate_limiter_never_oversells_under_contention`）全绿，突发额度不超发；`per_min=0` 关闭限流语义符合预期

### C15 收费托管 / 免费自部署同代码可迁出（0.1.144 / D138，产物已备，运营实例与演练手工）

> 阶段：**C8 实现完成（根 925 / 桌面 130 / L1–L7 PASS 9·FAIL 0）**；本机无真实托管实例，以下按 [`MIGRATION-DRILL.md`](MIGRATION-DRILL.md) 与 [`HOSTING.md`](HOSTING.md) 手工验收。

- [ ] 同一镜像 / 二进制分别以 `MAZHA_CLOUD_HOSTED=false` 与 `true` 部署：建库、导入附件、开文档分享全可用；`/api/v1/instance` 的 `hosted` 只影响展示，功能与 wire 无差异（Q10）
- [ ] 计费诊断：`mzctl bill starter|pro|self-hosted|auto` 按服务端 `usage_counts()` 输出中文用量与超额项；自部署档永不判超额，`auto` 推荐最小满足档位；不扣费、不写入、超额不静默丢数据
- [ ] 数据隔离：跨用户改 `space_id` 越权被拒；附件按哈希猜取仍经文档权限判定；token / 密码 / 分享密钥不进日志、设置文件、`/metrics` 与备份清单
- [ ] 路径 A：托管实例 `GET /api/v1/spaces/{id}/export` 取 ZIP → base64 填入 `POST /api/v1/import` 的 `zip` 字段，先 `dry_run=true` 再写入；文档正文（含中文/CRLF）、附件字节、`doc_uuid`、文件夹层级一致
- [ ] 路径 B：`mzctl backup` + `verify` 后在新机器 `mzctl restore` + `check`，文档 / 资产 / 分享 / 历史行数一致；按 `doc_uuid` 抽查正文与附件，分享刷新取最新、回收站保留
- [ ] 功能一致性抽查表（多级文件夹 / 正文同步 / 文档级分享 / 历史回收站 / 中文搜索）两端行为一致；撤销分享 410、`noindex`/CSP 行为一致
- [ ] 运营文本落地：定价 / SLA ≥99.9% / 区域 / 隐私正式文本由运营与法务定稿；Q8b 名称与 Logo 商标申请另行推进；每季度做一次迁出演练并记入台账

**收尾**：清理本机临时 token、临时配置与临时数据库；确认未把默认门禁绑定到真实公网或数据库。
