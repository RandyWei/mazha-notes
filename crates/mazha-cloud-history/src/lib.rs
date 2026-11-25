//! 码札云历史 / 回收站 / 中文搜索 / 配额限流的纯 Rust 逻辑（C5，D135）。
//!
//! 本 crate 只做确定性计算与判定：文本快照编解码、历史保留计划、回收站清理计划、
//! 中文小写子串匹配与字符安全 snippet、配额与令牌桶判定。所有时间都由调用方注入，
//! 不访问时钟、文件系统、网络、线程或 GUI；因此可在无 UI 环境下直接单测。
//! 公开项在根模块扁平重导出，搜索范围复用 `mazha-cloud-api` 的冻结枚举。

mod error;
mod quota;
mod retention;
mod search;
mod snapshot;

pub use error::HistoryError;
pub use quota::{TokenBucket, check_quota};
pub use retention::{RevisionMeta, TrashMeta, plan_revision_retention, plan_trash_purge};
pub use search::{make_snippet, search_text_matches};
pub use snapshot::{SNAPSHOT_MAGIC, decode_snapshot, encode_snapshot};
