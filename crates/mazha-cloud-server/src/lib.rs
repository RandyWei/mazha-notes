//! 码札云空间服务端（C1 底座，同步风格）。
//!
//! 契约见 `docs/CLOUD-SPEC.md`：实例发现、本地账号与设备授权、知识库/多级文件夹/文档
//! CRUD、Postgres 持久化与审计；Yjs v1 正文帧协议留待 C2。`hosted` 只影响展示。
//!
//! # 模块边界
//! - [`config`]：环境变量配置。
//! - [`api_bridge`]：服务端扩展实体与 `mazha-cloud-api` 冻结模型的纯转换。
//! - [`model`]：服务端实体扩展层（冻结枚举直接复用 API crate）。
//! - [`auth`]：Argon2id 密码哈希与 token 摘要，明文只返回一次。
//! - [`store`]：同步 `CloudStore` trait 与 `InMemoryCloudStore`；`PgStore` 为默认后端。
//! - [`assets`]：附件字节的 `AssetStore` 后端（文件系统 / 内存），元数据仍在 `CloudStore`。
//! - [`http`]：与 socket 解耦的路由分发 `handle_request` 与 tiny_http 启动器。
//! - [`share_page`]：文档分享只读页渲染与无状态密码 cookie 校验；页面无脚本、
//!   严格 CSP，正文先经白名单净化再输出（D134）。

// 纯数据路由与状态机较长，拆成小函数后仍会触发 pedantic 的行数/文档类提示；
// 这些提示不影响契约实现，按 crate 统一收敛，其它 lint 继续按工作区 -D warnings 执行。
#![allow(clippy::too_many_lines, clippy::missing_errors_doc)]

pub mod api_bridge;
pub mod assets;
pub mod auth;
pub mod billing;
pub mod config;
pub mod error;
pub mod http;
pub mod model;
pub mod ops;
pub mod pg;
pub mod share_page;
pub mod store;
