//! 云端正文的本地 CRDT 缓存与离线编辑暂存。
//!
//! 缓存保存"云端基线"：拉取或推送成功后才更新；`stage_local_edit` 只基于基线算出
//! 差量帧，**绝不改缓存**，避免推送失败时把未确认编辑误当成云端真相。
//! 坏帧一律在暂存副本上试算，任何一帧失败都整批拒绝，缓存与文件零改动。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use mazha_cloud_api::{DocBody, DocUuid};
use mazha_crdt::CrdtDoc;
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;
use crate::error::CloudLocalError;

/// 当前缓存文件格式版本。
pub const CLOUD_CACHE_VERSION: u32 = 1;

/// 单篇文档的本地缓存：全量帧可重建 CRDT，文本用于计算最小替换区间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedDoc {
    /// 云文档稳定 ID。
    pub doc_uuid: DocUuid,
    /// 服务端当前状态向量（Yjs v1），作为下次编辑帧的基准。
    pub state_vector: Vec<u8>,
    /// 服务端返回的实体标签，推送时用于乐观并发比对。
    pub etag: String,
    /// 可重建完整 CRDT 状态的 Yjs v1 全量帧。
    pub full_frame: Vec<u8>,
    /// 当前云端正文，保留 CJK 与 CRLF 原样。
    pub text: String,
}

/// 一次拉取的结果，供 UI 决定是否需要刷新编辑器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullOutcome {
    /// 合并后的正文（保留 CJK/CRLF）。
    pub text: String,
    /// 缓存内容是否真的发生变化；重复拉取同一版本为 `false`。
    pub changed: bool,
}

/// 一次离线编辑的暂存结果，交给 outbox 排队，不写入缓存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedEdit {
    /// 相对 `base_state_vector` 的 Yjs v1 增量帧；无变化为空。
    pub frame: Vec<u8>,
    /// 编辑所基于的云端状态向量，随帧一起提交给服务端。
    pub base_state_vector: Vec<u8>,
    /// 应用该帧后应得到的正文。
    pub text: String,
}

/// 缓存的磁盘结构；`version` 不匹配时拒绝读取，不回退空缓存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheFile {
    /// 文件格式版本。
    version: u32,
    /// 文档 ID → 缓存条目。
    docs: BTreeMap<DocUuid, CachedDoc>,
}

impl Default for CacheFile {
    /// 新缓存：版本 1、空文档表。
    fn default() -> Self {
        Self {
            version: CLOUD_CACHE_VERSION,
            docs: BTreeMap::new(),
        }
    }
}

/// 本地 CRDT 缓存；所有变更先落在临时副本上，验证通过才提交到内存。
#[derive(Debug, Clone)]
pub struct LocalCache {
    /// 缓存文件路径。
    path: PathBuf,
    /// 文档表。
    file: CacheFile,
}

impl LocalCache {
    /// 打开 `root` 下的 `cloud-cache.bin`；不存在时为空缓存，损坏时报错而非清空。
    ///
    /// # Errors
    /// 非"文件不存在"的 IO 错误、bincode 解码失败或版本不符时返回错误。
    pub fn open(root: &Path) -> Result<Self, CloudLocalError> {
        let path = root.join("cloud-cache.bin");
        let file: CacheFile = match fs::read(&path) {
            Ok(bytes) => {
                let decoded: CacheFile = bincode::deserialize(&bytes)?;
                if decoded.version != CLOUD_CACHE_VERSION {
                    return Err(CloudLocalError::Decode(format!(
                        "缓存文件版本不兼容：{}",
                        decoded.version
                    )));
                }
                decoded
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => CacheFile::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, file })
    }

    /// 把服务端返回的正文帧合并进缓存，返回合并后的文本与是否变化。
    ///
    /// 在缓存文档的副本上逐帧应用 `body.update_frames`：任何坏帧都整批拒绝，
    /// 缓存与磁盘零改动。成功后才更新状态向量、etag、全量帧与文本。
    /// 本方法只改内存，持久化由 [`LocalCache::save`] 或门面的 `save_all` 完成。
    ///
    /// # Errors
    /// 缓存文本与全量帧不一致、坏帧或状态向量非法时返回错误。
    pub fn apply_pull(&mut self, body: &DocBody) -> Result<PullOutcome, CloudLocalError> {
        let (updated, changed) = self.merge_body(body)?;
        let text = updated.text.clone();
        self.file.docs.insert(body.doc_uuid.clone(), updated);
        Ok(PullOutcome { text, changed })
    }

    /// 记录推送成功后服务端回传的新状态，更新缓存基线。
    ///
    /// 与 [`LocalCache::apply_pull`] 共用两阶段试算：帧有问题时缓存不变。
    /// 文档尚无缓存时也允许建立缓存，避免网络层因为本端缓存缺失而失败。
    ///
    /// # Errors
    /// 坏帧、缓存不一致或状态向量非法时返回错误。
    pub fn record_push(&mut self, body: &DocBody) -> Result<(), CloudLocalError> {
        let (updated, _) = self.merge_body(body)?;
        self.file.docs.insert(body.doc_uuid.clone(), updated);
        Ok(())
    }

    /// 读取某篇文档的缓存条目。
    #[must_use]
    pub fn get(&self, uuid: &DocUuid) -> Option<&CachedDoc> {
        self.file.docs.get(uuid)
    }

    /// 缓存文档数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.file.docs.len()
    }

    /// 缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.file.docs.is_empty()
    }

    /// 把当前缓存原子写入 `cloud-cache.bin`。
    ///
    /// # Errors
    /// bincode 编码或原子写盘失败时返回错误。
    pub fn save(&self) -> Result<(), CloudLocalError> {
        let bytes = bincode::serialize(&self.file)?;
        write_atomic(&self.path, &bytes)
    }

    /// 基于缓存基线计算本地编辑差量；**不修改缓存**。
    ///
    /// 先用全量帧重建 CRDT 副本，再按字符级公共前缀/后缀求最小替换区间并调用
    /// `CrdtDoc::replace`。中文按 `char` 切分，绝不在 UTF-8 字节中间截断。
    /// 正文无变化时返回空的 `frame`，调用方可直接跳过入队。
    ///
    /// # Errors
    /// 文档未缓存、缓存文本与帧不一致、替换区间越界或状态向量非法时返回错误。
    pub fn stage_local_edit(
        &mut self,
        doc_uuid: &DocUuid,
        replacement_text: &str,
    ) -> Result<StagedEdit, CloudLocalError> {
        let cached = self
            .get(doc_uuid)
            .cloned()
            .ok_or_else(|| CloudLocalError::NotFound("缓存文档不存在".into()))?;
        let mut doc = rebuild_doc(&cached)?;

        // 逐字符（而非逐字节）求公共前后缀：CJK 与 emoji 都占多个 UTF-8 字节，
        // 按字节切会把一个汉字劈成两半，生成无法应用的坏帧。
        let old: Vec<char> = cached.text.chars().collect();
        let new: Vec<char> = replacement_text.chars().collect();
        let mut prefix = 0;
        while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < old.len() - prefix
            && suffix < new.len() - prefix
            && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let remove_len = old.len() - prefix - suffix;
        let insert: String = new[prefix..new.len() - suffix].iter().collect();

        if remove_len == 0 && insert.is_empty() {
            // 没有实际改动：空帧不入 outbox，避免服务端把空更新当成一次写。
            return Ok(StagedEdit {
                frame: Vec::new(),
                base_state_vector: cached.state_vector.clone(),
                text: replacement_text.to_owned(),
            });
        }

        doc.replace(prefix, remove_len, &insert)?;
        let frame = doc.encode_diff(&cached.state_vector)?;
        let text = doc.text();
        if text != replacement_text {
            // 差量帧与预期文本不符属于内部一致性错误，宁可拒绝也不静默入队。
            return Err(CloudLocalError::Conflict(
                "暂存编辑结果与目标文本不一致".into(),
            ));
        }
        Ok(StagedEdit {
            frame,
            base_state_vector: cached.state_vector.clone(),
            text,
        })
    }

    /// 将旧基线上的本地差量帧重放到当前缓存基线上，生成可用于重试推送的暂存结果。
    ///
    /// 用于 409 冲突恢复：先把远端最新正文 `apply_pull` 进缓存，再把本地未确认帧
    /// 应用到最新基线，得到 CRDT 合并后的文本与新差量帧。该方法**不修改缓存**。
    ///
    /// # Errors
    /// 文档未缓存、缓存不一致或帧非法时返回错误。
    pub fn rebase_local_frame(
        &self,
        doc_uuid: &DocUuid,
        local_frame: &[u8],
    ) -> Result<StagedEdit, CloudLocalError> {
        let cached = self
            .get(doc_uuid)
            .cloned()
            .ok_or_else(|| CloudLocalError::NotFound("缓存文档不存在".into()))?;
        if local_frame.is_empty() {
            return Ok(StagedEdit {
                frame: Vec::new(),
                base_state_vector: cached.state_vector.clone(),
                text: cached.text.clone(),
            });
        }
        let mut doc = rebuild_doc(&cached)?;
        doc.apply_update(local_frame)?;
        let text = doc.text();
        let frame = doc.encode_diff(&cached.state_vector)?;
        Ok(StagedEdit {
            frame,
            base_state_vector: cached.state_vector.clone(),
            text,
        })
    }

    /// 在临时副本上合并服务端帧，返回"候选缓存条目 + 是否变化"。
    ///
    /// 只有调用方拿到 OK 并把条目写回 `self.file.docs` 后，内存才发生变化；
    /// 因此坏帧路径天然满足"缓存与文件零改动"。
    fn merge_body(&self, body: &DocBody) -> Result<(CachedDoc, bool), CloudLocalError> {
        let cached = self
            .get(&body.doc_uuid)
            .cloned()
            .unwrap_or_else(|| CachedDoc {
                doc_uuid: body.doc_uuid.clone(),
                state_vector: Vec::new(),
                etag: String::new(),
                full_frame: Vec::new(),
                text: String::new(),
            });
        let mut doc = rebuild_doc(&cached)?;
        for frame in &body.update_frames {
            // 暂存副本上的失败不会影响 self；坏帧整批拒绝，绝不部分应用。
            doc.apply_update(frame)?;
        }
        let updated = CachedDoc {
            doc_uuid: body.doc_uuid.clone(),
            // 服务端给的状态向量是合并后的权威版本，作为下次差量的基准。
            state_vector: body.state_vector.clone(),
            etag: body.etag.clone(),
            full_frame: doc.encode_update(),
            text: doc.text(),
        };
        let changed = self.get(&body.doc_uuid) != Some(&updated);
        Ok((updated, changed))
    }
}

/// 从缓存的全量帧重建 CRDT 文档，并校验文本一致。
fn rebuild_doc(cached: &CachedDoc) -> Result<CrdtDoc, CloudLocalError> {
    let mut doc = CrdtDoc::new();
    if !cached.full_frame.is_empty() {
        doc.apply_update(&cached.full_frame)?;
    }
    if doc.text() != cached.text {
        // 文本与帧不一致时按文本算出的区间会落到错误的 CRDT 位置上，必须拒绝。
        return Err(CloudLocalError::Conflict("缓存文本与全量帧不一致".into()));
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use mazha_cloud_api::{DocBody, DocUuid};
    use mazha_crdt::CrdtDoc;

    use super::LocalCache;
    use crate::error::CloudLocalError;
    use crate::test_support::TestDir;

    fn doc_id() -> DocUuid {
        DocUuid::new("doc-缓存").unwrap()
    }

    /// 用初始正文模拟服务端：返回全量帧 + 合并后状态向量 + 弱标签。
    fn server_body(uuid: &DocUuid, text: &str, etag: &str) -> DocBody {
        let doc = CrdtDoc::from_text(text);
        DocBody {
            doc_uuid: uuid.clone(),
            state_vector: doc.state_vector(),
            update_frames: vec![doc.encode_update()],
            etag: etag.to_owned(),
        }
    }

    #[test]
    fn apply_pull_keeps_cjk_and_crlf_and_repeat_is_unchanged() {
        let dir = TestDir::new("cache-pull");
        let mut cache = LocalCache::open(dir.path()).unwrap();
        let text = "标题\r\n你好，世界！\r\n第二行 😀\r\n";
        // 服务端身份必须稳定：真实服务端每次都从已存帧重建同一个文档，
        // 若每次新建 CrdtDoc 会生成新 client id，重复拉取会被当成新插入。
        let server = CrdtDoc::from_text(text);
        let full = DocBody {
            doc_uuid: doc_id(),
            state_vector: server.state_vector(),
            update_frames: vec![server.encode_update()],
            etag: "W/1".to_owned(),
        };
        let outcome = cache.apply_pull(&full).unwrap();
        assert_eq!(outcome.text, text);
        assert!(outcome.changed);
        assert_eq!(cache.get(&doc_id()).unwrap().text, text);
        assert_eq!(cache.get(&doc_id()).unwrap().etag, "W/1");

        let again = cache.apply_pull(&full).unwrap();
        assert_eq!(again.text, text);
        assert!(!again.changed, "重复拉取同一版本不应触发刷新");
    }

    #[test]
    fn apply_pull_incremental_frames_merge_on_cached_baseline() {
        let dir = TestDir::new("cache-incremental");
        let uuid = doc_id();
        let mut cache = LocalCache::open(dir.path()).unwrap();
        let server = CrdtDoc::from_text("第一章\r\n你好");
        let initial = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: server.state_vector(),
            update_frames: vec![server.encode_update()],
            etag: "W/1".to_owned(),
        };
        cache.apply_pull(&initial).unwrap();

        // 服务端只回传增量帧：客户端必须基于缓存全量帧重建后才能正确合并。
        let mut server = server;
        let base = cache.get(&uuid).unwrap().state_vector.clone();
        server
            .insert(server.text().chars().count(), "，世界")
            .unwrap();
        let body = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: server.state_vector(),
            update_frames: vec![server.encode_diff(&base).unwrap()],
            etag: "W/2".to_owned(),
        };
        let outcome = cache.apply_pull(&body).unwrap();
        assert_eq!(outcome.text, "第一章\r\n你好，世界");
        assert_eq!(cache.get(&uuid).unwrap().etag, "W/2");
    }

    #[test]
    fn bad_frame_rejects_whole_batch_without_any_change() {
        let dir = TestDir::new("cache-bad-frame");
        let uuid = doc_id();
        let mut cache = LocalCache::open(dir.path()).unwrap();
        cache
            .apply_pull(&server_body(&uuid, "原文", "W/1"))
            .unwrap();
        cache.save().unwrap();
        let before = std::fs::read(dir.path().join("cloud-cache.bin")).unwrap();
        let baseline = cache.get(&uuid).unwrap().clone();

        let bad = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: vec![0],
            update_frames: vec![vec![1, 2, 3], vec![0xff, 0xff]],
            etag: "W/bad".to_owned(),
        };
        assert!(matches!(
            cache.apply_pull(&bad),
            Err(CloudLocalError::Crdt(_))
        ));
        assert!(matches!(
            cache.record_push(&bad),
            Err(CloudLocalError::Crdt(_))
        ));
        assert_eq!(cache.get(&uuid), Some(&baseline));
        assert_eq!(cache.len(), 1);
        // 方法本身不写盘；即使调用方曾 save 过，坏帧也不能改变文件字节。
        assert_eq!(
            std::fs::read(dir.path().join("cloud-cache.bin")).unwrap(),
            before
        );

        // 没缓存过的新文档遇到坏帧也不能凭空建立条目。
        let other = DocUuid::new("doc-其它").unwrap();
        let bad_other = DocBody {
            doc_uuid: other.clone(),
            state_vector: vec![0],
            update_frames: vec![vec![0xff]],
            etag: "W/bad".to_owned(),
        };
        assert!(cache.apply_pull(&bad_other).is_err());
        assert!(cache.get(&other).is_none());
    }

    #[test]
    fn stage_local_edit_uses_char_prefix_suffix_and_applies_elsewhere() {
        let dir = TestDir::new("cache-stage");
        let uuid = doc_id();
        let mut cache = LocalCache::open(dir.path()).unwrap();
        let original = "前言\r\n你好世界，再见。";
        let target = "前言\r\n你好宇宙，再见。";
        cache
            .apply_pull(&server_body(&uuid, original, "W/1"))
            .unwrap();
        let baseline = cache.get(&uuid).unwrap().clone();

        let staged = cache.stage_local_edit(&uuid, target).unwrap();
        assert!(!staged.frame.is_empty());
        assert_eq!(staged.text, target);
        assert_eq!(staged.base_state_vector, baseline.state_vector);
        // 暂存不得改缓存：推送成功前仍是云端基线。
        assert_eq!(cache.get(&uuid), Some(&baseline));

        // 另一副本持有同样的基线帧，应用差量后必须得到目标文本（CJK 未切坏）。
        let mut other = CrdtDoc::new();
        other.apply_update(&baseline.full_frame).unwrap();
        other.apply_update(&staged.frame).unwrap();
        assert_eq!(other.text(), target);

        // 再从完全空的新副本按"全量帧 + 差量帧"回放，得到同样结果。
        let mut fresh = CrdtDoc::new();
        fresh.apply_update(&baseline.full_frame).unwrap();
        fresh.apply_update(&staged.frame).unwrap();
        assert_eq!(fresh.text(), target);
    }

    #[test]
    fn stage_local_edit_no_change_returns_empty_frame() {
        let dir = TestDir::new("cache-nochange");
        let uuid = doc_id();
        let mut cache = LocalCache::open(dir.path()).unwrap();
        let text = "中文😀\r\n内容";
        cache.apply_pull(&server_body(&uuid, text, "W/1")).unwrap();
        let staged = cache.stage_local_edit(&uuid, text).unwrap();
        assert!(staged.frame.is_empty());
        assert_eq!(staged.text, text);
    }

    #[test]
    fn stage_local_edit_requires_cached_doc() {
        let dir = TestDir::new("cache-notfound");
        let mut cache = LocalCache::open(dir.path()).unwrap();
        assert!(matches!(
            cache.stage_local_edit(&doc_id(), "x"),
            Err(CloudLocalError::NotFound(_))
        ));
    }

    #[test]
    fn record_push_updates_baseline_and_persists() {
        let dir = TestDir::new("cache-push");
        let uuid = doc_id();
        let mut cache = LocalCache::open(dir.path()).unwrap();
        cache
            .apply_pull(&server_body(&uuid, "原文\r\n第一行", "W/1"))
            .unwrap();
        let staged = cache
            .stage_local_edit(&uuid, "原文\r\n第一行后新增")
            .unwrap();

        // 服务端回传"客户端推送的那一帧"作为新状态。
        let mut server = CrdtDoc::new();
        server
            .apply_update(&cache.get(&uuid).unwrap().full_frame)
            .unwrap();
        server.apply_update(&staged.frame).unwrap();
        let response = DocBody {
            doc_uuid: uuid.clone(),
            state_vector: server.state_vector(),
            update_frames: vec![staged.frame.clone()],
            etag: "W/2".to_owned(),
        };
        cache.record_push(&response).unwrap();
        let cached = cache.get(&uuid).unwrap();
        assert_eq!(cached.text, "原文\r\n第一行后新增");
        assert_eq!(cached.etag, "W/2");
        assert_eq!(cached.state_vector, response.state_vector);
        cache.save().unwrap();

        let reopened = LocalCache::open(dir.path()).unwrap();
        assert_eq!(reopened.get(&uuid), Some(cached));
        assert_eq!(
            TestDir::names(dir.path()),
            vec!["cloud-cache.bin".to_owned()]
        );
    }
}
