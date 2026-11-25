//! 码札云空间导入 / 导出纯逻辑（C3）。
//!
//! 本 crate 负责导入计划与默认改名冲突策略、相对资源链接改写，以及确定性
//! `manifest.json` / ZIP 构造与解析。全部为纯 Rust：无 GUI、async、网络与线程；
//! Local-only 模式不构造本 crate。所有公开项在根模块扁平重导出，复用
//! `mazha-cloud-api` 的冻结模型，不在此另造冲突策略或 ID 类型。

mod error;
mod links;
mod path;
mod plan;
mod zip_io;

pub use error::ImportError;
pub use links::rewrite_asset_links;
pub use path::{guess_mime, normalize_path, sha256_hex};
pub use plan::{AssetRef, ImportAction, ImportFile, ImportPlanData, PlannedAction, plan_import};
pub use zip_io::{MANIFEST_FILE_NAME, SpaceZip, build_space_zip, decode_zip, parse_space_zip};
