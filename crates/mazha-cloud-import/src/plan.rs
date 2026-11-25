//! 导入计划、冲突策略与附件引用收集（C3）。
//!
//! 计划只做确定性的纯计算：先把所有路径归一化并排序，再按策略为冲突分配最终
//! 路径，最后仅对文档正文改写相对资源链接。附件按 SHA-256 内容哈希去重，
//! 计划中的字节与动作可直接映射到服务端的 dry-run / commit。

use std::collections::{BTreeMap, BTreeSet};

use mazha_cloud_api::{ConflictPolicy, DocUuid};

use crate::error::ImportError;
use crate::links::rewrite_links;
use crate::path::{
    guess_mime, is_document_path, is_local_link_target, normalize_path, parent_dir,
    resolve_relative, sha256_hex,
};

/// 一个待导入的输入文件：路径已由调用方从 ZIP / 请求中获得，字节保持原样。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFile {
    /// 工作区相对路径（可以是反斜杠形式，计划阶段会归一化）。
    pub path: String,
    /// 文件原始字节；文档按 UTF-8 解释，附件按二进制保留。
    pub bytes: Vec<u8>,
    /// 整库 roundtrip 携带的稳定文档 ID；普通导入为 `None`。
    pub doc_uuid: Option<DocUuid>,
}

/// 计划中的单条处置动作，与 `ImportAction::as_str` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportAction {
    /// 目标路径空闲，直接创建。
    Create,
    /// 目标路径冲突，改名后保留双方内容。
    Rename,
    /// 目标路径冲突，保留目标端内容且不产出写入。
    Skip,
    /// 目标路径冲突，显式用导入内容覆盖。
    Overwrite,
}

impl ImportAction {
    /// 返回冻结的小写 wire 值：`create` / `rename` / `skip` / `overwrite`。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Rename => "rename",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }
}

/// 文档实际引用到的一个去重附件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRef {
    /// SHA-256 小写十六进制内容哈希。
    pub asset_hash: String,
    /// 按附件路径推断出的 MIME 类型。
    pub mime_type: String,
    /// 附件原始字节。
    pub bytes: Vec<u8>,
    /// 引用该附件的文档最终路径。
    pub referenced_by: String,
}

/// 一条已决策的写入 / 跳过动作。
///
/// `input_path` 是排序用的归一化输入路径，`final_path` 是冲突决策后的目标路径；
/// `rewritten_bytes` 对文档是改写后的正文，对附件是原始字节，`Skip` 动作为空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAction {
    /// 归一化后的输入路径。
    pub input_path: String,
    /// 冲突决策后的最终路径。
    pub final_path: String,
    /// 文档稳定 ID；附件使用由路径派生的确定性占位 ID。
    pub doc_uuid: DocUuid,
    /// 本次动作类型，也是冲突 resolution 的记录位置。
    pub action: ImportAction,
    /// 实际要写入的字节（跳过时为空）。
    pub rewritten_bytes: Vec<u8>,
    /// 该文档改写后实际引用的去重附件；附件动作为空列表。
    pub asset_refs: Vec<AssetRef>,
}

/// 一次导入的完整计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportPlanData {
    /// 按归一化输入路径字典序排列的动作列表。
    pub actions: Vec<PlannedAction>,
}

impl ImportPlanData {
    /// 统计配额预检用的总字节数。
    ///
    /// 文档按改写后的正文字节计；附件按 SHA-256 内容哈希去重后计一次，
    /// `Skip` 动作完全不计入。仅统计动作本身，不重复累加 `asset_refs`。
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        let mut seen_assets: BTreeSet<String> = BTreeSet::new();
        let mut total = 0u64;
        for action in &self.actions {
            if action.action == ImportAction::Skip {
                continue;
            }
            let size = u64::try_from(action.rewritten_bytes.len()).unwrap_or(u64::MAX);
            let is_counted = if is_document_path(&action.input_path) {
                true
            } else {
                seen_assets.insert(sha256_hex(&action.rewritten_bytes))
            };
            if is_counted {
                total = total.saturating_add(size);
            }
        }
        total
    }
}

/// 规划一次导入。
///
/// `.md` / `.markdown` 视为文档，其余文件视为附件。文档优先使用输入自带的
/// `doc_uuid`，否则由归一化路径的 SHA-256 生成确定性 ID。冲突时默认改名，
/// 只有显式传入 [`ConflictPolicy::Overwrite`] 才会覆盖。
///
/// # Errors
/// 输入或目标端路径非法、`doc_uuid` 校验失败时返回对应的 [`ImportError`]。
pub fn plan_import(
    files: &[ImportFile],
    existing_paths: &[String],
    policy: ConflictPolicy,
) -> Result<ImportPlanData, ImportError> {
    let mut normalized: Vec<(String, &ImportFile)> = files
        .iter()
        .map(|file| Ok((normalize_path(&file.path)?, file)))
        .collect::<Result<_, ImportError>>()?;
    // 冲突决策依赖输入顺序，先按路径排序才能让同名编号在不同调用间保持一致。
    normalized.sort_by(|left, right| left.0.cmp(&right.0));

    let occupied: BTreeSet<String> = existing_paths
        .iter()
        .map(|path| normalize_path(path))
        .collect::<Result<_, ImportError>>()?;
    let (attachments, attachment_by_path) = build_attachments(&normalized);
    let mut accepted = occupied;
    let mut actions = Vec::with_capacity(normalized.len());

    for (path, file) in normalized {
        let (final_path, action) = resolve_conflict(&path, &accepted, policy);
        // 改名必须产生新身份：若沿用输入路径派生的 UUID，服务端提交时会命中
        // 原文档并原地改写它，两个文件最终只剩一份，等价于静默覆盖。
        // 新身份还要混入输入 UUID：服务端已把 space_id 编入输入 UUID，这样
        // 不同知识库把同名文件改成同一个 `-1.md` 时才不会撞全局唯一键。
        let base_uuid = stable_uuid(&path, file.doc_uuid.as_ref())?;
        let doc_uuid = if action == ImportAction::Rename {
            let seed = format!("{}:{final_path}", base_uuid.as_str());
            stable_uuid(&seed, None)?
        } else {
            base_uuid
        };
        if action == ImportAction::Skip {
            actions.push(PlannedAction {
                input_path: path,
                final_path,
                doc_uuid,
                action,
                rewritten_bytes: Vec::new(),
                asset_refs: Vec::new(),
            });
            continue;
        }
        // 只有真正写入的路径才占用名称，跳过条目不能影响后续改名编号。
        accepted.insert(final_path.clone());
        let (rewritten_bytes, asset_refs) = if is_document_path(&path) {
            rewrite_document(
                &file.bytes,
                parent_dir(&final_path),
                &final_path,
                &attachments,
                &attachment_by_path,
            )
        } else {
            (file.bytes.clone(), Vec::new())
        };
        actions.push(PlannedAction {
            input_path: path,
            final_path,
            doc_uuid,
            action,
            rewritten_bytes,
            asset_refs,
        });
    }
    Ok(ImportPlanData { actions })
}

/// 内部附件表条目；哈希同时作为去重键和 `/assets/{hash}` 链接目标。
#[derive(Debug, Clone)]
struct Attachment {
    hash: String,
    mime_type: String,
    bytes: Vec<u8>,
}

/// 从非文档输入建立 path → 附件索引 的映射。
fn build_attachments(
    normalized: &[(String, &ImportFile)],
) -> (Vec<Attachment>, BTreeMap<String, usize>) {
    let mut attachments = Vec::new();
    let mut by_path = BTreeMap::new();
    for (path, file) in normalized {
        if is_document_path(path) {
            continue;
        }
        let index = attachments.len();
        attachments.push(Attachment {
            hash: sha256_hex(&file.bytes),
            mime_type: guess_mime(path, &file.bytes),
            bytes: file.bytes.clone(),
        });
        // 同名附件取排序最靠前的一份；重复路径由冲突策略另行产出动作。
        by_path.entry(path.clone()).or_insert(index);
    }
    (attachments, by_path)
}

/// 获取或派生文档稳定 ID；路径派生值固定为 64 位小写十六进制。
fn stable_uuid(path: &str, explicit: Option<&DocUuid>) -> Result<DocUuid, ImportError> {
    match explicit {
        Some(uuid) => Ok(uuid.clone()),
        None => DocUuid::new(sha256_hex(path.as_bytes())).map_err(ImportError::from),
    }
}

/// 按策略决定最终路径；任何冲突都会落在 `ImportAction` 上供服务端审计。
fn resolve_conflict(
    path: &str,
    occupied: &BTreeSet<String>,
    policy: ConflictPolicy,
) -> (String, ImportAction) {
    if !occupied.contains(path) {
        return (path.to_owned(), ImportAction::Create);
    }
    match policy {
        ConflictPolicy::Skip => (path.to_owned(), ImportAction::Skip),
        ConflictPolicy::Overwrite => (path.to_owned(), ImportAction::Overwrite),
        ConflictPolicy::Rename => {
            let mut number = 1usize;
            loop {
                let candidate = with_numeric_suffix(path, number);
                if !occupied.contains(&candidate) {
                    return (candidate, ImportAction::Rename);
                }
                number += 1;
            }
        }
    }
}

/// 在扩展名前追加 `-n`；无扩展名（含 `.gitignore` 这类前导点文件）直接后缀。
fn with_numeric_suffix(path: &str, number: usize) -> String {
    let suffix = format!("-{number}");
    let (prefix, name) = match path.rfind('/') {
        Some(index) => (&path[..=index], &path[index + 1..]),
        None => ("", path),
    };
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{prefix}{}{suffix}{}", &name[..dot], &name[dot..]),
        _ => format!("{path}{suffix}"),
    }
}

/// 在文档正文中查找本地附件并把命中索引交回调用方。
fn resolve_asset_dest<'a>(
    dest: &str,
    parent: &str,
    attachments: &'a [Attachment],
    by_path: &BTreeMap<String, usize>,
) -> Option<(usize, &'a str)> {
    if !is_local_link_target(dest) {
        return None;
    }
    let resolved = resolve_relative(parent, dest)?;
    let index = *by_path.get(&resolved)?;
    Some((index, attachments[index].hash.as_str()))
}

/// 改写文档正文并收集引用到的附件；非 UTF-8 正文原样保留，不猜测链接。
fn rewrite_document(
    source: &[u8],
    parent: &str,
    final_path: &str,
    attachments: &[Attachment],
    by_path: &BTreeMap<String, usize>,
) -> (Vec<u8>, Vec<AssetRef>) {
    let Ok(text) = std::str::from_utf8(source) else {
        return (source.to_vec(), Vec::new());
    };
    let (rewritten, hits) = rewrite_links(text, |dest| {
        resolve_asset_dest(dest, parent, attachments, by_path)
            .map(|(index, hash)| (format!("/assets/{hash}"), index))
    });
    let mut refs: BTreeMap<String, AssetRef> = BTreeMap::new();
    for index in hits {
        let attachment = &attachments[index];
        refs.entry(attachment.hash.clone())
            .or_insert_with(|| AssetRef {
                asset_hash: attachment.hash.clone(),
                mime_type: attachment.mime_type.clone(),
                bytes: attachment.bytes.clone(),
                referenced_by: final_path.to_owned(),
            });
    }
    (rewritten.into_bytes(), refs.into_values().collect())
}

#[cfg(test)]
mod tests {
    use mazha_cloud_api::{ConflictPolicy, DocUuid};

    use super::{ImportAction, ImportFile, plan_import};
    use crate::path::sha256_hex;

    /// 测试辅助：构造无显式 ID 的输入文件。
    fn file(path: &str, bytes: Vec<u8>) -> ImportFile {
        ImportFile {
            path: path.into(),
            bytes,
            doc_uuid: None,
        }
    }

    #[test]
    fn import_action_wire_names_are_frozen() {
        assert_eq!(ImportAction::Create.as_str(), "create");
        assert_eq!(ImportAction::Rename.as_str(), "rename");
        assert_eq!(ImportAction::Skip.as_str(), "skip");
        assert_eq!(ImportAction::Overwrite.as_str(), "overwrite");
    }

    #[test]
    fn plan_import_renames_by_default_and_generates_deterministic_uuid() {
        let files = vec![
            file("README.md", b"old".to_vec()),
            file("附件/图.png", vec![0x00, 0xff]),
            file(
                "笔记/一.md",
                "![图](../附件/图.png)\r\n".as_bytes().to_vec(),
            ),
        ];
        let plan = plan_import(&files, &["README.md".to_owned()], ConflictPolicy::Rename).unwrap();
        assert_eq!(plan.actions.len(), 3);
        assert_eq!(plan.actions[0].input_path, "README.md");
        assert_eq!(plan.actions[0].final_path, "README-1.md");
        assert_eq!(plan.actions[0].action, ImportAction::Rename);
        assert_eq!(plan.actions[0].rewritten_bytes, b"old");

        let doc = &plan.actions[1];
        assert_eq!(doc.input_path, "笔记/一.md");
        assert_eq!(doc.action, ImportAction::Create);
        assert_eq!(
            doc.doc_uuid.as_str(),
            sha256_hex("笔记/一.md".as_bytes()),
            "无显式 ID 时必须由归一化路径确定性派生"
        );
        let hash = sha256_hex(&[0x00, 0xff]);
        assert_eq!(
            doc.rewritten_bytes,
            format!("![图](/assets/{hash})\r\n").as_bytes()
        );
        assert_eq!(doc.asset_refs.len(), 1);
        assert_eq!(doc.asset_refs[0].asset_hash, hash);
        assert_eq!(doc.asset_refs[0].mime_type, "image/png");
        assert_eq!(doc.asset_refs[0].bytes, vec![0x00, 0xff]);
        assert_eq!(doc.asset_refs[0].referenced_by, "笔记/一.md");

        assert_eq!(plan.actions[2].input_path, "附件/图.png");
        assert_eq!(plan.actions[2].action, ImportAction::Create);
    }

    #[test]
    fn plan_import_rename_uses_fresh_uuid_so_both_documents_survive() {
        let files = vec![file("README.md", b"new".to_vec())];
        let plan = plan_import(&files, &["README.md".to_owned()], ConflictPolicy::Rename).unwrap();
        let renamed = &plan.actions[0];
        assert_eq!(renamed.action, ImportAction::Rename);
        assert_eq!(renamed.final_path, "README-1.md");
        let base = sha256_hex("README.md".as_bytes());
        let seed = format!("{base}:README-1.md");
        assert_eq!(
            renamed.doc_uuid.as_str(),
            sha256_hex(seed.as_bytes()),
            "改名后的文档必须有独立 UUID，否则服务端会覆盖原文档"
        );
    }

    #[test]
    fn plan_import_skip_emits_no_writes_and_excludes_bytes() {
        let files = vec![
            file("README.md", b"new".to_vec()),
            file("新.md", b"abc".to_vec()),
        ];
        let plan = plan_import(&files, &["README.md".to_owned()], ConflictPolicy::Skip).unwrap();
        let skipped = &plan.actions[0];
        assert_eq!(skipped.action, ImportAction::Skip);
        assert_eq!(skipped.final_path, "README.md");
        assert!(skipped.rewritten_bytes.is_empty());
        assert!(skipped.asset_refs.is_empty());
        assert_eq!(plan.actions[1].action, ImportAction::Create);
        assert_eq!(plan.total_bytes(), 3, "跳过条目的字节不计入配额");
    }

    #[test]
    fn plan_import_overwrite_keeps_original_path() {
        let files = vec![file("README.md", b"new".to_vec())];
        let plan =
            plan_import(&files, &["README.md".to_owned()], ConflictPolicy::Overwrite).unwrap();
        assert_eq!(plan.actions[0].action, ImportAction::Overwrite);
        assert_eq!(plan.actions[0].final_path, "README.md");
        assert_eq!(plan.actions[0].rewritten_bytes, b"new");
        assert_eq!(plan.total_bytes(), 3);
    }

    #[test]
    fn plan_import_normalizes_existing_paths_before_conflict_check() {
        let files = vec![file("笔记/一.md", b"x".to_vec())];
        let plan =
            plan_import(&files, &["笔记\\一.md".to_owned()], ConflictPolicy::Rename).unwrap();
        assert_eq!(plan.actions[0].final_path, "笔记/一-1.md");
    }

    #[test]
    fn plan_import_preserves_explicit_uuid_and_counts_unique_asset_bytes() {
        let uuid = DocUuid::new("稳定-甲").unwrap();
        let attachments = vec![
            file("图.png", vec![0x01, 0x02, 0x03]),
            file("图2.png", vec![0x01, 0x02, 0x03]),
        ];
        let mut doc = file("一篇.md", "![一](图.png)![二](图2.png)".as_bytes().to_vec());
        doc.doc_uuid = Some(uuid.clone());
        let mut files = attachments;
        files.push(doc);
        let plan = plan_import(&files, &[], ConflictPolicy::Rename).unwrap();
        let doc_action = plan
            .actions
            .iter()
            .find(|action| action.input_path == "一篇.md")
            .unwrap();
        assert_eq!(doc_action.doc_uuid, uuid, "整库 roundtrip 的 ID 必须保留");
        assert_eq!(doc_action.asset_refs.len(), 1, "同哈希附件只收集一次");
        let hash = sha256_hex(&[0x01, 0x02, 0x03]);
        assert_eq!(
            doc_action.rewritten_bytes,
            format!("![一](/assets/{hash})![二](/assets/{hash})").as_bytes()
        );
        assert_eq!(
            plan.total_bytes(),
            u64::try_from(doc_action.rewritten_bytes.len()).unwrap() + 3,
            "相同内容的两个附件按哈希去重只计一次"
        );
    }
}
