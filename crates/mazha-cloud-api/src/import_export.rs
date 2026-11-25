//! 导入 / 导出 / 附件的 wire 模型（CLOUD-SPEC §5.4，D133 冻结）。
//!
//! 本模块只定义跨端一致的纯数据结构：导入请求/计划/结果与整库导出 manifest。
//! 不解压 ZIP、不解释 Markdown、不访问网络或磁盘；正文与 ZIP 的字节统一以
//! **standard base64**（`+` / `/` 与 `=` 填充）放在字符串字段中，由传输层用
//! [`crate::encode_import_bytes`] / [`crate::decode_import_bytes`] 编解码。
//! 内容协议自身的 `since` 参数使用 base64url 无填充，二者不可混用。

use serde::{Deserialize, Serialize};

use crate::id::{DocUuid, SpaceId};
use crate::model::{Asset, Document};

/// 整库导出 `manifest.json` 的格式版本。
///
/// 版本变化必须显式升级该常量并让 `mazha-cloud-import` 的解析器同步；
/// 导入端遇到更高版本应拒绝而非猜测新布局。
pub const MANIFEST_VERSION: u32 = 1;

/// 导入路径冲突时的处理策略（冻结为小写 wire 值）。
///
/// 默认值是 [`ConflictPolicy::Rename`]：同名时改名，绝不静默覆盖。
/// [`ConflictPolicy::Overwrite`] 只能由调用方显式传入，服务端不得自行推断；
/// [`ConflictPolicy::Skip`] 则保留目标端原文并记入冲突列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictPolicy {
    /// 为冲突路径追加序号，保留双方内容；这是缺省且最安全的策略。
    Rename,
    /// 跳过冲突条目，目标端原有文档与附件不变。
    Skip,
    /// 用导入内容替换目标端文档；必须显式指定，绝不静默覆盖。
    Overwrite,
}

impl Default for ConflictPolicy {
    /// 默认策略为改名：缺少 `policy` 字段的旧请求不会被误判为覆盖。
    fn default() -> Self {
        Self::Rename
    }
}

impl ConflictPolicy {
    /// 返回协议中的小写策略名，供查询参数、日志与测试共用。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }
}

/// 导入清单中的单个条目。
///
/// `path` 是工作区相对路径（允许 CJK，拒绝 `..`、绝对路径与控制字符，
/// 路径合法性由导入 crate 在生成计划时校验）；`content` 是文档原文的
/// **standard base64** 字节，解码后保留 CJK、CRLF、front-matter 与 wiki-link
/// 原文，再由服务端用 `CrdtDoc::from_text` 生成首个 Yjs v1 帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportEntry {
    /// 工作区相对路径，也是冲突检测与计划排序的键。
    pub path: String,
    /// 文档原文的 standard base64 编码。
    pub content: String,
    /// 整库 zip roundtrip 时携带的稳定文档 ID；普通文件导入可省略。
    ///
    /// 旧格式没有该字段，缺省反序列化为 `None`，序列化时不写出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_uuid: Option<DocUuid>,
}

/// 计划中一条冲突及其最终处置结果。
///
/// 无论采用哪种策略都必须留下可审计记录；`resolution` 为 `rename`/`skip`/
/// `overwrite` 之一，`final_path` 仅在改名后指向实际写入路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportConflict {
    /// 发生冲突的导入路径。
    pub path: String,
    /// 冲突原因（例如目标路径已存在文档），供 UI 向用户说明。
    pub reason: String,
    /// 实际采用的冲突策略名。
    pub resolution: String,
    /// 改名后的最终路径；其它策略为 `None`。
    pub final_path: Option<String>,
}

/// 计划中的单篇文档动作。
///
/// `action` 冻结为 `create` / `rename` / `skip` / `overwrite` 四值，
/// 必须与实际写入行为一致；`size_bytes` 为解码后的正文字节数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedDocument {
    /// 工作区相对路径（改名动作下为最终路径）。
    pub path: String,
    /// 将创建或复用的稳定文档 ID，dry-run 与正式提交应保持一致。
    pub doc_uuid: DocUuid,
    /// 计划动作：`create` / `rename` / `skip` / `overwrite`。
    pub action: String,
    /// 解码后的正文字节数。
    pub size_bytes: u64,
}

/// 计划中的单个去重附件。
///
/// 附件按 SHA-256 内容哈希去重；`referenced_by` 列出引用它的文档路径，
/// 便于服务端正确累加 `ref_count`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedAsset {
    /// SHA-256 十六进制内容哈希，也是 `GET /assets/{hash}` 的键。
    pub asset_hash: String,
    /// 附件 MIME 类型。
    pub mime_type: String,
    /// 附件字节数。
    pub size_bytes: u64,
    /// 引用该附件的文档路径列表（字典序，便于复现）。
    pub referenced_by: Vec<String>,
}

/// `POST /api/v1/import` 的计划响应（dry-run 与正式提交共用）。
///
/// `dry_run` 回显本次请求是否为预览；`documents` 按路径字典序排列，
/// `conflicts` 记录全部冲突，`total_bytes` 是所有解码后正文与附件字节之和。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPlanResponse {
    /// 本次计划是否来自 dry-run（为 `true` 时服务端零写入）。
    pub dry_run: bool,
    /// 导入目标知识库。
    pub space_id: SpaceId,
    /// 按路径字典序排列的文档动作列表。
    pub documents: Vec<PlannedDocument>,
    /// 去重后的附件列表，含内容哈希与引用者。
    pub assets: Vec<PlannedAsset>,
    /// 冲突及策略结果列表。
    pub conflicts: Vec<ImportConflict>,
    /// 正文字节数与附件字节数之和，供配额预检。
    pub total_bytes: u64,
}

/// 正式提交导入后的结果：服务端重算的计划 + 实际写入的实体。
///
/// 响应中的 `plan` 是服务端**重新计算**后的计划，而非客户端 dry-run 缓存；
/// 跳过条目同时出现在 `plan.conflicts` 与 `skipped` 中，便于 UI 分类展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportResult {
    /// 服务端在正式提交时重算的计划（`dry_run` 为 `false`）。
    pub plan: ImportPlanResponse,
    /// 实际创建/更新的文档元数据。
    pub documents: Vec<Document>,
    /// 实际写入或复用（引用计数递增）的附件元数据。
    pub assets: Vec<Asset>,
    /// 因 `skip` 策略未导入的路径列表。
    pub skipped: Vec<String>,
}

/// 单文档导出的五种格式（`?format=` 与 `Content-Type` 的唯一来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    /// 原始 Markdown（合并后的 CRDT 文本）。
    Md,
    /// HTML，禁止脚本并采用严格 CSP。
    Html,
    /// PDF，由 `mazha-export` 生成。
    Pdf,
    /// Office Open XML 文档。
    Docx,
    /// EPUB 电子书。
    Epub,
}

impl ExportFormat {
    /// 返回查询参数与 manifest 中使用的格式名。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Html => "html",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Epub => "epub",
        }
    }

    /// 返回下载响应的 `Content-Type`；文本文档显式标注 UTF-8 编码。
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match self {
            Self::Md => "text/markdown; utf-8",
            Self::Html => "text/html; utf-8",
            Self::Pdf => "application/pdf",
            Self::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Self::Epub => "application/epub+zip",
        }
    }
}

/// 整库 manifest 中的文档条目。
///
/// `path` 为工作区相对路径，`folder_path` 为云端文件夹层级路径；
/// 二者一并保存，roundtrip 时才能同时恢复 `doc_uuid` 与目录结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDocument {
    /// 工作区相对路径（例如 `笔记/一.md`）。
    pub path: String,
    /// 稳定文档 ID，roundtrip 后必须保持不变。
    pub doc_uuid: DocUuid,
    /// 文档标题。
    pub title: String,
    /// 云端文件夹层级路径，根目录为空串。
    pub folder_path: String,
}

/// 整库 manifest 中的附件条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAsset {
    /// SHA-256 十六进制内容哈希。
    pub asset_hash: String,
    /// 附件 MIME 类型。
    pub mime_type: String,
    /// 附件字节数。
    pub size_bytes: u64,
}

/// 整库确定性 ZIP 中的 `manifest.json` 根对象。
///
/// 写入端必须按 `version`、`space_id`、`documents`（路径字典序）、`assets`
/// （哈希字典序）的固定顺序序列化，保证同内容得到同字节；`version` 冻结为
/// [`MANIFEST_VERSION`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceManifest {
    /// manifest 格式版本。
    pub version: u32,
    /// 被导出的知识库 ID。
    pub space_id: SpaceId,
    /// 文档列表。
    pub documents: Vec<ManifestDocument>,
    /// 去重附件列表。
    pub assets: Vec<ManifestAsset>,
}

#[cfg(test)]
mod tests {
    use super::{
        ConflictPolicy, ExportFormat, ImportConflict, ImportEntry, ImportPlanResponse,
        ImportResult, MANIFEST_VERSION, ManifestAsset, ManifestDocument, PlannedAsset,
        PlannedDocument, SpaceManifest,
    };
    use crate::id::{DocUuid, SpaceId};
    use crate::model::{Asset, Document};

    fn assert_roundtrip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("序列化失败");
        let decoded: T = serde_json::from_str(&json).expect("反序列化失败");
        assert_eq!(&decoded, value, "冻结字段 roundtrip 不一致：{json}");
    }

    fn ids() -> (SpaceId, DocUuid) {
        (
            SpaceId::new("知识库-甲").unwrap(),
            DocUuid::new("文档-uuid-甲").unwrap(),
        )
    }

    #[test]
    fn manifest_version_is_frozen_to_one() {
        assert_eq!(MANIFEST_VERSION, 1);
    }

    #[test]
    fn conflict_policy_wire_values_and_default_are_frozen() {
        assert_eq!(
            serde_json::to_string(&ConflictPolicy::Rename).unwrap(),
            "\"rename\""
        );
        assert_eq!(
            serde_json::to_string(&ConflictPolicy::Skip).unwrap(),
            "\"skip\""
        );
        assert_eq!(
            serde_json::to_string(&ConflictPolicy::Overwrite).unwrap(),
            "\"overwrite\""
        );
        for (policy, name) in [
            (ConflictPolicy::Rename, "rename"),
            (ConflictPolicy::Skip, "skip"),
            (ConflictPolicy::Overwrite, "overwrite"),
        ] {
            let decoded: ConflictPolicy = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(decoded, policy);
            assert_eq!(policy.as_str(), name);
            assert_roundtrip(&policy);
        }
        // 旧请求缺少 policy 字段时必须落到最安全的 rename，绝不变成覆盖。
        assert_eq!(ConflictPolicy::default(), ConflictPolicy::Rename);
        assert!(serde_json::from_str::<ConflictPolicy>("\"RENAME\"").is_err());
    }

    #[test]
    fn export_format_wire_values_content_types_and_roundtrip() {
        let expected = [
            (ExportFormat::Md, "md", "text/markdown; utf-8"),
            (ExportFormat::Html, "html", "text/html; utf-8"),
            (ExportFormat::Pdf, "pdf", "application/pdf"),
            (
                ExportFormat::Docx,
                "docx",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (ExportFormat::Epub, "epub", "application/epub+zip"),
        ];
        for (format, name, content_type) in expected {
            assert_eq!(format.as_str(), name);
            assert_eq!(format.content_type(), content_type);
            assert_eq!(
                serde_json::to_string(&format).unwrap(),
                format!("\"{name}\"")
            );
            let decoded: ExportFormat = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(decoded, format);
            assert_roundtrip(&format);
        }
        assert!(serde_json::from_str::<ExportFormat>("\"PDF\"").is_err());
    }

    #[test]
    fn import_entry_roundtrip_keeps_binary_content_and_optional_uuid() {
        // 0x00 / 0xff 与 CJK 字节混排：base64 字符串必须无损往返。
        let raw = [0x00, 0xff, b'Z', 0x80, 0x0a];
        let mut bytes = "# 中文\n".as_bytes().to_vec();
        bytes.extend_from_slice(&raw);
        let (_, doc_uuid) = ids();
        let entry = ImportEntry {
            path: "目录/文档-甲.md".to_owned(),
            content: crate::encode_import_bytes(&bytes),
            doc_uuid: Some(doc_uuid),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("doc_uuid"));
        assert!(json.contains("目录/文档-甲.md"));
        assert_roundtrip(&entry);

        let plain = ImportEntry {
            path: "a.md".to_owned(),
            content: crate::encode_import_bytes(b"plain"),
            doc_uuid: None,
        };
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("doc_uuid"), "None 字段不应写入 JSON");
        let old: ImportEntry =
            serde_json::from_str(r#"{"path":"a.md","content":"cGxhaW4="}"#).unwrap();
        assert_eq!(old, plain);
    }

    #[test]
    fn import_plan_response_roundtrip_with_chinese_and_binary_bytes() {
        let (space_id, doc_uuid) = ids();
        // 正文以 standard base64 承载二进制字节；计划里保存解码后的长度。
        let binary = b"\x00\xff\xe4\xb8\xad".to_vec();
        let plan = ImportPlanResponse {
            dry_run: true,
            space_id,
            documents: vec![PlannedDocument {
                path: "目录/一 中文.md".to_owned(),
                doc_uuid,
                action: "create".to_owned(),
                size_bytes: binary.len() as u64,
            }],
            assets: vec![PlannedAsset {
                asset_hash: "sha256-中文哈希".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 4096,
                referenced_by: vec!["目录/一 中文.md".to_owned()],
            }],
            conflicts: vec![ImportConflict {
                path: "目录/重复.md".to_owned(),
                reason: "目标已存在".to_owned(),
                resolution: "rename".to_owned(),
                final_path: Some("目录/重复 2.md".to_owned()),
            }],
            total_bytes: binary.len() as u64 + 4096,
        };
        let json = serde_json::to_string(&plan).unwrap();
        assert!(json.contains("\"dry_run\":true"));
        assert!(json.contains("中文"));
        assert_roundtrip(&plan);
    }

    #[test]
    fn import_result_roundtrip_with_documents_and_assets() {
        let (space_id, doc_uuid) = ids();
        let plan = ImportPlanResponse {
            dry_run: false,
            space_id: space_id.clone(),
            documents: vec![PlannedDocument {
                path: "文档.md".to_owned(),
                doc_uuid: doc_uuid.clone(),
                action: "overwrite".to_owned(),
                size_bytes: 12,
            }],
            assets: Vec::new(),
            conflicts: Vec::new(),
            total_bytes: 12,
        };
        let document = Document {
            doc_uuid,
            space_id: space_id.clone(),
            folder_id: None,
            title: "标题：中文 🀄".to_owned(),
            aliases: vec!["别名一".to_owned()],
            head: "head-一".to_owned(),
            revision: 3,
            deleted_at: None,
            sort_order: 0,
        };
        let asset = Asset {
            asset_hash: "sha256-甲".to_owned(),
            space_id,
            mime_type: "image/png".to_owned(),
            size_bytes: 4096,
            ref_count: 1,
        };
        let result = ImportResult {
            plan,
            documents: vec![document],
            assets: vec![asset],
            skipped: vec!["跳过/文档.md".to_owned()],
        };
        assert_roundtrip(&result);
    }

    #[test]
    fn space_manifest_roundtrip_preserves_uuid_paths_and_sizes() {
        let (space_id, doc_uuid) = ids();
        let manifest = SpaceManifest {
            version: MANIFEST_VERSION,
            space_id,
            documents: vec![ManifestDocument {
                path: "子目录/文档-甲.md".to_owned(),
                doc_uuid,
                title: "标题-中文".to_owned(),
                folder_path: "子目录".to_owned(),
            }],
            assets: vec![ManifestAsset {
                asset_hash: "00ff-中文哈希".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 8 * 1024,
            }],
        };
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("\"version\":1"));
        assert!(json.contains("子目录/文档-甲.md"));
        assert_roundtrip(&manifest);
    }
}
