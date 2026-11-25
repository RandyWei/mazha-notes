# docs — 设计文档

- `ADR/`：架构决策记录（按序号，如 `ADR-001-*.md`）。
  - [`ADR-001-self-authored-markdown-parser.md`](ADR/ADR-001-self-authored-markdown-parser.md)：Markdown 解析采用自研行扫描（D23）。
  - `ADR/cloud/`：云空间 ADR-001–ADR-006（独立子目录，避免与上面的历史 ADR-001 编号冲突；C0 契约冻结，见 `CLOUD-SPEC.md`）。
    - [`ADR-001-stable-cloud-docuuid.md`](ADR/cloud/ADR-001-stable-cloud-docuuid.md)：云文档使用稳定 DocUuid（D120）。
    - [`ADR-002-cloud-truth-local-cache.md`](ADR/cloud/ADR-002-cloud-truth-local-cache.md)：云端为文档真相、本地为缓存与离线副本（D119）。
    - [`ADR-003-local-account.md`](ADR/cloud/ADR-003-local-account.md)：本地用户名/密码账号，OIDC 后置（D130）。
    - [`ADR-004-postgres-default.md`](ADR/cloud/ADR-004-postgres-default.md)：默认 Postgres，SQLite 仅开发自测（D125）。
    - [`ADR-005-hosting-boundary.md`](ADR/cloud/ADR-005-hosting-boundary.md)：免费自部署 + 收费官方托管边界（D128）。
    - [`ADR-006-cloud-content-protocol.md`](ADR/cloud/ADR-006-cloud-content-protocol.md)：云内容协议重新定义，不复用旧同步 wire（D122/D131）。
- [`CLOUD-SPEC.md`](CLOUD-SPEC.md)：语雀式云空间的冻结接口契约（数据模型 / 双模式门控 / API 与错误码 / 云内容协议 / 文档级实时分享 / 存储部署）；C0 已冻结，关联 `SPEC.md` §14 D118–D131，实现变更须先改契约。
- [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md)：语雀式云空间（多级知识库 / 文档 / 文档级实时分享 / 导入导出 / 免费自部署 + 收费官方托管 / Local-only 无云模式）规划；方向已拍板并记入 `SPEC.md` §14 D118–D131，接口细节已收敛为 `CLOUD-SPEC.md`，规划正本仍以本文为准。
- [`CLOUD-INTEGRATION-CHECKLIST.md`](CLOUD-INTEGRATION-CHECKLIST.md)：Local-only L1–L7 与 Cloud C1–C15 的可执行验收清单（怎么制造 / 期望现象 / 失败判定）；静态可检部分由 [`../scripts/verify-local-only.sh`](../scripts/verify-local-only.sh) 自动跑。
- 已舍弃的同步模式（历史归档）：`SYNC-SPEC.md`、`SYNC-INTEGRATION-CHECKLIST.md`（E1–E8）仅作历史参考，不再是契约或验收入口；旧同步 crate 已于 C0（0.1.136）删除。新验收见 `CLOUD-SPACE-PLAN.md` §10 与 `CLOUD-INTEGRATION-CHECKLIST.md`。
- 开放问题 / spike 结论：见 `SPEC.md` §13。

> 原则（SPEC §0）：任何影响接口/架构的决定先记入本目录与 SPEC 变更记录，再实现。
