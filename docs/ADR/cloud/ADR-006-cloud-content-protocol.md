# ADR-006：云内容协议重新定义，不复用旧同步 wire

- 关联：`SPEC.md` §14 D122（经 D131 修订）/D126/D131、`CLOUD-SPACE-PLAN.md` §3/§5.3/§6.8/§10-C11、`CLOUD-SPEC.md` §5
- 日期：2026-11-25
- 状态来源：C0 契约冻结

## 状态

已采纳（Accepted）；D122 中「复用 `MZS0` 九消息 / 旧路由」的表述作废，以本决策为准。

## 背景

旧同步协议（`MZS0` 线上编码、九种消息、`/sync/v0/*`、工作区/设备 ID、服务端游标与墓碑 GC、快照确认）服务于「本地文件为真相的增量日志中继」，已被 D131 整体舍弃。云空间的数据真相在服务端，文档身份是 `DocUuid`，因此内容协议必须按新架构重新定义，只继承 CRDT 内容原则。

## 决策

- 内容端点为 `GET /api/v1/docs/{uuid}/content?since=<state-vector>` 与 `POST /api/v1/docs/{uuid}/content`（写接口带 `Idempotency-Key`）；正文用 **Yjs v1 更新帧 + 状态向量**。
- 服务端用 `mazha-crdt` **两阶段校验**后合并，不盲中继；**坏帧整批拒绝、零改动**。
- 离线编辑进 `mazha-cloud-local` 的新 outbox（不写 `.mazha/sync-state.bin`），联网后推送；冲突/覆盖须显式确认，**不静默丢数据**；交互按云模式重做，不复用 D104 横幅。
- `GET /api/v1/docs/{uuid}/events`（可选 SSE）只提示刷新，不作为合并指令。
- **明确不沿用**：`MZS0` wire、九种消息、`/sync/v0/{hello,pull,push,snapshot,subscribe}`、工作区/设备 ID、服务端游标、墓碑中继/GC、旧快照确认、旧 token 语义；不读不迁 `*.ws` 与 `*.mazha/sync-state.bin`。

## 后果

- 收益：协议与已舍弃的同步模式彻底解耦；服务端可校验合并结果，内容原则由新 crate 单测与 C11 承接；分享页读取的是服务端最新合并结果。
- 代价：`mazha-crdt` 两阶段校验与 outbox 需在新 crate 中重新实现和单测；旧同步 E1–E8 不再作为基线，不能靠旧测试证明新协议正确（规划 RC6）。
- 安全与诊断：坏帧返回 `400`，超限 `413`，重试依赖 `Idempotency-Key`（`CLOUD-SPEC.md` §4.4）。

## 备选方案

1. 复用 `MZS0` 与 `/sync/v0/*`：与 D131 冲突，且协议绑定工作区 ID/游标/墓碑，无法表达云文档身份（否决）。
2. 纯文本覆盖（不用 CRDT）：实现最简，但离线多端并发编辑会静默丢数据（否决）。
3. 服务端盲中继、客户端自行合并：无法保证坏帧零改动与分享页一致性（否决）。
