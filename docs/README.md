# docs — 设计文档

- `ADR/`：架构决策记录（按序号，如 `ADR-001-*.md`）。
  - [`ADR-001-self-authored-markdown-parser.md`](ADR/ADR-001-self-authored-markdown-parser.md)：Markdown 解析采用自研行扫描（D23）。
- [`CLOUD-SPACE-PLAN.md`](CLOUD-SPACE-PLAN.md)：语雀式云空间（多级知识库 / 文档 / 文档级实时分享 / 导入导出 / 免费自部署 + 收费官方托管 / Local-only 无云模式）规划；方向已拍板并记入 `SPEC.md` §14 D118–D131，接口细节待收敛为 `CLOUD-SPEC.md` 后再实现。
- 已舍弃的同步模式（历史归档）：`SYNC-SPEC.md`、`SYNC-INTEGRATION-CHECKLIST.md`（E1–E8）仅作历史参考，不再是契约或验收入口；旧同步 crate 将在 C0 清理。新验收见 `CLOUD-SPACE-PLAN.md` §10 的 Local-only L1–L7 / Cloud C1–C15。
- 开放问题 / spike 结论：见 `SPEC.md` §13。

> 原则（SPEC §0）：任何影响接口/架构的决定先记入本目录与 SPEC 变更记录，再实现。