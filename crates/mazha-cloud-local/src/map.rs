//! 工作区相对路径 ↔ 稳定 `DocUuid` 的持久化映射。
//!
//! 落盘文件只保存"版本 + 绑定列表"，用 bincode 编码并经 [`write_atomic`] 原子覆盖。
//! 反序列化失败宁可报错也不清空：映射丢失会让云端文档与本地文件互换身份，
//! 比启动失败严重得多。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use mazha_cloud_api::DocUuid;
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;
use crate::error::CloudLocalError;

/// 当前映射文件格式版本。
pub const CLOUD_MAP_VERSION: u32 = 1;

/// 绑定映射的磁盘结构；字段顺序即 bincode 编码顺序，改字段必须提升版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CloudMapFile {
    /// 文件格式版本，未知版本一律拒绝读取。
    version: u32,
    /// 工作区相对路径 → 云文档稳定 ID。
    bindings: Vec<(String, DocUuid)>,
}

impl Default for CloudMapFile {
    /// 新映射：版本 1、零绑定。
    fn default() -> Self {
        Self {
            version: CLOUD_MAP_VERSION,
            bindings: Vec::new(),
        }
    }
}

/// 路径 ↔ `DocUuid` 的双向映射，内存中用两张索引保证 O(log n) 查询与唯一性约束。
#[derive(Debug, Clone)]
pub struct CloudMap {
    /// 映射文件绝对路径（由调用方 root 拼接得到）。
    path: PathBuf,
    /// 磁盘结构，序列化时原样写回。
    file: CloudMapFile,
    /// 反向索引，由 `file.bindings` 派生，不单独落盘。
    by_uuid: BTreeMap<DocUuid, String>,
}

impl CloudMap {
    /// 打开 `root` 下的 `cloud-map.bin`；文件不存在时返回空映射，损坏或版本不符时报错。
    ///
    /// 只读取这一个固定文件名；不扫描工作区，也不尝试迁移任何旧格式文件。
    ///
    /// # Errors
    /// 非"文件不存在"的 IO 错误、bincode 解码失败或版本不为 1 时返回错误。
    pub fn open(root: &Path) -> Result<Self, CloudLocalError> {
        let path = root.join("cloud-map.bin");
        let file: CloudMapFile = match fs::read(&path) {
            Ok(bytes) => {
                let decoded: CloudMapFile = bincode::deserialize(&bytes)?;
                if decoded.version != CLOUD_MAP_VERSION {
                    return Err(CloudLocalError::Decode(format!(
                        "映射文件版本不兼容：{}",
                        decoded.version
                    )));
                }
                decoded
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => CloudMapFile::default(),
            Err(error) => return Err(error.into()),
        };
        let mut by_uuid = BTreeMap::new();
        for (path_key, uuid) in &file.bindings {
            // 磁盘文件若存在"同 UUID 多路径"说明被外部改坏，不能静默挑一条。
            if by_uuid.insert(uuid.clone(), path_key.clone()).is_some() {
                return Err(CloudLocalError::Decode("映射文件含重复文档 ID".into()));
            }
        }
        Ok(Self {
            path,
            file,
            by_uuid,
        })
    }

    /// 绑定工作区相对路径与云文档 ID；返回 `Ok` 表示绑定已存在且完全一致。
    ///
    /// 同一路径指向别的 UUID、或同一 UUID 指向别的路径都返回冲突，
    /// **绝不静默改绑**——那会让后续推送写到另一篇云文档上。成功仅改内存，
    /// 需调用 [`CloudMap::save`] 落盘。
    ///
    /// # Errors
    /// 路径不是规范的工作区相对路径，或与既有绑定冲突时返回错误；原子写盘失败
    /// （仅在显式 `save` 时）也返回错误。
    pub fn bind(&mut self, path: &str, doc_uuid: DocUuid) -> Result<(), CloudLocalError> {
        let relative = normalize_relative_path(path)?;
        if let Some(existing) = self.file.bindings.iter().find(|(key, _)| key == &relative) {
            if existing.1 == doc_uuid {
                return Ok(()); // 重复导入是幂等的，不算冲突。
            }
            return Err(CloudLocalError::Conflict("路径已绑定到其它文档".into()));
        }
        // 同一云文档不能同时出现在两个本地路径，否则改名/删除会串文档。
        if self.by_uuid.contains_key(&doc_uuid) {
            return Err(CloudLocalError::Conflict("文档已绑定到其它路径".into()));
        }
        self.by_uuid.insert(doc_uuid.clone(), relative.clone());
        self.file.bindings.push((relative, doc_uuid));
        Ok(())
    }

    /// 按工作区相对路径查云文档 ID；未绑定或路径非法时返回 `None`。
    #[must_use]
    pub fn doc_uuid_for(&self, path: &str) -> Option<DocUuid> {
        let relative = normalize_relative_path(path).ok()?;
        self.file
            .bindings
            .iter()
            .find(|(key, _)| key == &relative)
            .map(|(_, uuid)| uuid.clone())
    }

    /// 按云文档 ID 反查工作区相对路径；未绑定时返回 `None`。
    #[must_use]
    pub fn path_for(&self, uuid: &DocUuid) -> Option<String> {
        self.by_uuid.get(uuid).cloned()
    }

    /// 当前绑定数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.file.bindings.len()
    }

    /// 是否没有任何绑定。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.file.bindings.is_empty()
    }

    /// 遍历全部绑定（工作区相对路径, 云文档 ID）。
    pub fn bindings(&self) -> impl Iterator<Item = (&str, &DocUuid)> {
        self.file
            .bindings
            .iter()
            .map(|(path, uuid)| (path.as_str(), uuid))
    }

    /// 按云文档 ID 解除绑定；不存在时返回 `false`。
    ///
    /// 仅修改内存映射，需调用 [`CloudMap::save`] 落盘。
    pub fn unbind(&mut self, uuid: &DocUuid) -> bool {
        let Some(path) = self.by_uuid.remove(uuid) else {
            return false;
        };
        self.file
            .bindings
            .retain(|(p, u)| !(u == uuid && p == &path));
        true
    }

    /// 把当前映射原子写入 `cloud-map.bin`。
    ///
    /// # Errors
    /// bincode 编码或原子写盘失败时返回 [`CloudLocalError::Io`]。
    pub fn save(&self) -> Result<(), CloudLocalError> {
        let bytes = bincode::serialize(&self.file)?;
        write_atomic(&self.path, &bytes)
    }
}

/// 把外部路径收敛成规范的工作区相对路径。
///
/// 统一 `/` 与 `\`、丢弃空段和 `.` 段，拒绝绝对路径、`..` 与盘符前缀；
/// 这样同一个文件不会因为写法不同被绑定两次。
fn normalize_relative_path(raw: &str) -> Result<String, CloudLocalError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(CloudLocalError::Conflict(
            "路径必须是非空的工作区相对路径".into(),
        ));
    }
    let unified = raw.replace('\\', "/");
    if unified.starts_with('/') || Path::new(&unified).is_absolute() {
        return Err(CloudLocalError::Conflict("路径必须是工作区相对路径".into()));
    }
    let parts: Vec<&str> = unified
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") || parts[0].contains(':') {
        return Err(CloudLocalError::Conflict("路径必须位于工作区内部".into()));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use mazha_cloud_api::DocUuid;

    use super::{CLOUD_MAP_VERSION, CloudMap};
    use crate::test_support::TestDir;

    fn uuid(raw: &str) -> DocUuid {
        DocUuid::new(raw).unwrap()
    }

    #[test]
    fn bind_and_lookup_in_both_directions() {
        let dir = TestDir::new("map-bind");
        let mut map = CloudMap::open(dir.path()).unwrap();
        assert!(map.is_empty());
        map.bind("笔记/一.md", uuid("doc-甲")).unwrap();
        map.bind("notes/two.md", uuid("doc-乙")).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.doc_uuid_for("笔记/一.md"), Some(uuid("doc-甲")));
        assert_eq!(map.doc_uuid_for("笔记//./一.md"), Some(uuid("doc-甲")));
        assert_eq!(
            map.path_for(&uuid("doc-乙")).as_deref(),
            Some("notes/two.md")
        );
        assert_eq!(map.doc_uuid_for("notes/missing.md"), None);
        assert_eq!(map.path_for(&uuid("doc-missing")), None);
    }

    #[test]
    fn duplicate_bindings_never_silently_rebind() {
        let dir = TestDir::new("map-conflict");
        let mut map = CloudMap::open(dir.path()).unwrap();
        map.bind("a.md", uuid("doc-1")).unwrap();
        assert!(map.bind("a.md", uuid("doc-1")).is_ok(), "同对绑定应幂等");
        assert!(matches!(
            map.bind("a.md", uuid("doc-2")),
            Err(crate::error::CloudLocalError::Conflict(_))
        ));
        assert!(matches!(
            map.bind("b.md", uuid("doc-1")),
            Err(crate::error::CloudLocalError::Conflict(_))
        ));
        assert_eq!(map.doc_uuid_for("a.md"), Some(uuid("doc-1")));
        assert_eq!(map.path_for(&uuid("doc-1")).as_deref(), Some("a.md"));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn rejects_paths_outside_workspace() {
        let dir = TestDir::new("map-paths");
        let mut map = CloudMap::open(dir.path()).unwrap();
        for bad in [
            "",
            "/tmp/a.md",
            "../a.md",
            "a/../../b.md",
            "C:/a.md",
            "a\0b",
        ] {
            assert!(
                map.bind(bad, uuid("doc-x")).is_err(),
                "{bad:?} 不应成为工作区相对路径"
            );
        }
        assert!(map.is_empty());
        assert_eq!(map.doc_uuid_for("../a.md"), None);
    }

    #[test]
    fn persists_across_reopen() {
        let dir = TestDir::new("map-reopen");
        let mut map = CloudMap::open(dir.path()).unwrap();
        map.bind("中文/文件.md", uuid("doc-稳定")).unwrap();
        map.save().unwrap();

        let reopened = CloudMap::open(dir.path()).unwrap();
        assert_eq!(
            reopened.doc_uuid_for("中文/文件.md"),
            Some(uuid("doc-稳定"))
        );
        assert_eq!(
            reopened.path_for(&uuid("doc-稳定")).as_deref(),
            Some("中文/文件.md")
        );
        assert_eq!(TestDir::names(dir.path()), vec!["cloud-map.bin".to_owned()]);
    }

    #[test]
    fn corrupt_file_errors_instead_of_resetting() {
        let dir = TestDir::new("map-corrupt");
        let path = dir.path().join("cloud-map.bin");
        std::fs::write(&path, b"not-a-bincode-map").unwrap();
        assert!(CloudMap::open(dir.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"not-a-bincode-map");

        // 版本不兼容同样拒绝，绝不把新格式当作空映射覆盖。
        let wrong_version =
            bincode::serialize(&(CLOUD_MAP_VERSION + 1, Vec::<(String, DocUuid)>::new())).unwrap();
        std::fs::write(&path, wrong_version).unwrap();
        assert!(CloudMap::open(dir.path()).is_err());
    }
}
