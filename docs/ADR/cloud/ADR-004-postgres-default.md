# ADR-004：默认 Postgres（对比 SQLite）

- 关联：`SPEC.md` §14 D125、`CLOUD-SPACE-PLAN.md` §3/§4/§8/§12.2、`CLOUD-SPEC.md` §7
- 日期：2026-11-25
- 状态来源：C0 契约冻结

## 状态

已采纳（Accepted）；SQLite 仅保留为开发自测分支。

## 背景

云空间需要全文搜索（含中文子串）、权限过滤、审计、回收站、配额与并发写入；正文是 Yjs v1 帧。存储选型直接影响部署形态、搜索质量与迁移路径，必须在 C1 服务端底座前定下来。

## 决策

- `CloudStore` trait 的默认实现是 **`PostgresStore`**；正文帧用 `bytea`，搜索/FTS 与审计利用 Postgres 索引（D125）。
- `SqliteStore` **仅供本地开发自测**，不进部署主路径、不作为交付默认（N8）。
- 附件不走数据库大字段：`AssetStore` 默认 `FsAssets`（`data/assets/`），`S3Assets` 可选；按哈希去重并维护引用计数。
- schema 迁移只增不删，`mzctl migrate` 管理版本；旧客户端至少兼容两个 API 版本，发现接口声明能力。
- 交付为单二进制 + `docker-compose.yml`，Postgres 连接串走环境变量，TLS 由反代终结。

## 后果

- 收益：并发、FTS、审计与备份恢复路径清晰；自部署与官方托管可跑同一实现与格式（D128）。
- 代价：自部署者需运维 Postgres，文档必须写明备份责任边界（定期备份 Postgres + assets）；中文搜索质量先用 FTS/trigram 保底，量大再评估分词器（规划 RC5）。
- 部署与验收：`mzctl backup/restore` 与临时 Postgres 集成测试覆盖 C13；SQLite 分支不参与 C13 验收。

## 备选方案

1. SQLite 作默认：部署简单，但并发、FTS 与运维能力不足，难以支撑多用户知识库（否决，N8）。
2. Postgres + 附件存数据库大字段：备份统一但膨胀快、磁盘成本高（否决，规划 RC4）。
3. 换用其他数据库（如 MongoDB）：无既有运维与 FTS 基础，增加迁移与团队成本（否决）。
