//! 码札云空间本地状态层（C2 / D132）。
//!
//! 负责工作区相对路径与稳定 `DocUuid` 的绑定、离线 outbox 与本地 CRDT 缓存映射。
//! 纯 Rust、无 GUI/async/网络/线程/环境变量依赖；Local-only 模式不构造本 crate，
//! 也不会产生任何云状态文件。只管理三个固定文件：`cloud-map.bin`、
//! `cloud-outbox.bin`、`cloud-cache.bin`；**不读写** `*.ws` 与旧同步状态文件。
//!
//! 所有状态文件都用同目录临时文件 + 原子改名落盘；坏文件返回错误而不是清空，
//! 首次绑定的覆盖行为只生成计划，由调用方在显式确认后执行。

pub mod atomic;
pub mod binding;
pub mod cache;
pub mod error;
pub mod map;
pub mod outbox;

pub use atomic::write_atomic;
pub use binding::{BindingDecision, BindingPlan, binding_plan};
pub use cache::{CLOUD_CACHE_VERSION, CachedDoc, LocalCache, PullOutcome, StagedEdit};
pub use error::CloudLocalError;
pub use map::{CLOUD_MAP_VERSION, CloudMap};
pub use outbox::{CLOUD_OUTBOX_VERSION, Outbox, OutboxEntry};

use std::fs;
use std::path::{Path, PathBuf};

/// 路径 ↔ `DocUuid` 映射的固定文件名。
pub const CLOUD_MAP_FILE: &str = "cloud-map.bin";
/// 离线待推送队列的固定文件名。
pub const CLOUD_OUTBOX_FILE: &str = "cloud-outbox.bin";
/// 本地 CRDT 缓存的固定文件名。
pub const CLOUD_CACHE_FILE: &str = "cloud-cache.bin";

/// 三个状态文件的统一门面。
///
/// 仅 Cloud 模式下构造。构造时创建（若不存在）配置根目录，并加载固定三个状态文件；
/// 不扫描工作区、不读写 Markdown 正文，也不触碰任何旧同步状态文件。
#[derive(Debug, Clone)]
pub struct CloudLocal {
    /// 状态文件所在目录。
    root: PathBuf,
    /// 路径 ↔ `DocUuid` 映射。
    map: CloudMap,
    /// 离线编辑队列。
    outbox: Outbox,
    /// 云端正文本地缓存。
    cache: LocalCache,
}

impl CloudLocal {
    /// 打开 `root` 下的三个固定状态文件；缺失时按空状态创建，损坏时返回错误。
    ///
    /// 只创建目录本身，不预建空文件：未发生写入时目录里没有任何云状态文件。
    ///
    /// # Errors
    /// 目录创建失败，或任一状态文件损坏/版本不兼容时返回错误。
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CloudLocalError> {
        let root = root.as_ref();
        fs::create_dir_all(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            map: CloudMap::open(root)?,
            outbox: Outbox::open(root)?,
            cache: LocalCache::open(root)?,
        })
    }

    /// 状态文件所在目录。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 只读访问路径映射。
    #[must_use]
    pub fn map(&self) -> &CloudMap {
        &self.map
    }

    /// 可变访问路径映射；修改后需调用 [`CloudLocal::save_all`] 或 `map.save()`。
    pub fn map_mut(&mut self) -> &mut CloudMap {
        &mut self.map
    }

    /// 只读访问离线队列。
    #[must_use]
    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// 可变访问离线队列；`enqueue`/`ack` 本身已原子落盘。
    pub fn outbox_mut(&mut self) -> &mut Outbox {
        &mut self.outbox
    }

    /// 只读访问本地 CRDT 缓存。
    #[must_use]
    pub fn cache(&self) -> &LocalCache {
        &self.cache
    }

    /// 可变访问本地 CRDT 缓存；修改后需调用 [`CloudLocal::save_all`] 或 `cache.save()`。
    pub fn cache_mut(&mut self) -> &mut LocalCache {
        &mut self.cache
    }

    /// 一次性原子保存三个状态文件；任何一个失败都立即返回错误。
    ///
    /// 三个文件各自独立写盘，不存在跨文件事务；调用方应在关键步骤后重复调用。
    ///
    /// # Errors
    /// 任一状态文件编码或原子写盘失败时返回错误。
    pub fn save_all(&self) -> Result<(), CloudLocalError> {
        self.map.save()?;
        self.outbox.save()?;
        self.cache.save()?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 测试专用临时目录：每个用例独立路径，`Drop` 时递归清理。
    pub(crate) struct TestDir {
        /// 唯一目录路径。
        path: PathBuf,
    }

    impl TestDir {
        /// 在系统临时目录下创建带标签的唯一目录。
        pub(crate) fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "mazha-cloud-local-{tag}-{nanos}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        /// 返回测试目录路径。
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }

        /// 返回目录内文件名（排序后），用于断言落盘清单。
        pub(crate) fn names(root: &Path) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(root)
                .expect("读取测试目录")
                .map(|entry| {
                    entry
                        .expect("目录项")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use mazha_cloud_api::{DocBody, DocUuid};
    use mazha_crdt::CrdtDoc;

    use super::{CLOUD_CACHE_FILE, CLOUD_MAP_FILE, CLOUD_OUTBOX_FILE, CloudLocal, CloudLocalError};
    use crate::test_support::TestDir;

    #[test]
    fn open_saves_only_three_new_state_files_and_reloads() {
        let dir = TestDir::new("facade-files");
        // 新建门面时不预建空文件：Local-only 用户目录里不会出现云状态文件。
        let mut local = CloudLocal::open(dir.path()).unwrap();
        assert!(TestDir::names(dir.path()).is_empty());

        let doc = DocUuid::new("doc-文档").unwrap();
        local.map_mut().bind("笔记/甲.md", doc.clone()).unwrap();
        let staged_frame = {
            let cache = local.cache_mut();
            let server = CrdtDoc::from_text("原文\r\n你好");
            let body = DocBody {
                doc_uuid: doc.clone(),
                state_vector: server.state_vector(),
                update_frames: vec![server.encode_update()],
                etag: "W/1".to_owned(),
            };
            cache.apply_pull(&body).unwrap();
            cache
                .stage_local_edit(&doc, "原文\r\n你好世界")
                .unwrap()
                .frame
        };
        local
            .outbox_mut()
            .enqueue(&doc, vec![staged_frame], vec![0])
            .unwrap();
        local.save_all().unwrap();

        // 落盘清单严格只有三个新文件，任何旧同步状态文件都不参与。
        assert_eq!(
            TestDir::names(dir.path()),
            vec![
                CLOUD_CACHE_FILE.to_owned(),
                CLOUD_MAP_FILE.to_owned(),
                CLOUD_OUTBOX_FILE.to_owned(),
            ]
        );

        let reopened = CloudLocal::open(dir.path()).unwrap();
        assert_eq!(reopened.root(), dir.path());
        assert_eq!(reopened.map().doc_uuid_for("笔记/甲.md"), Some(doc.clone()));
        assert_eq!(reopened.outbox().len(), 1);
        assert_eq!(reopened.cache().get(&doc).unwrap().text, "原文\r\n你好");
    }

    #[test]
    fn corrupt_one_file_prevents_facade_open_without_mutating_files() {
        let dir = TestDir::new("facade-corrupt");
        let local = CloudLocal::open(dir.path()).unwrap();
        local.save_all().unwrap();
        let before: Vec<_> = [CLOUD_MAP_FILE, CLOUD_OUTBOX_FILE, CLOUD_CACHE_FILE]
            .iter()
            .map(|name| fs::read(dir.path().join(name)).unwrap())
            .collect();

        fs::write(dir.path().join(CLOUD_MAP_FILE), b"broken").unwrap();
        assert!(matches!(
            CloudLocal::open(dir.path()),
            Err(CloudLocalError::Decode(_) | CloudLocalError::Io(_))
        ));
        assert_eq!(
            fs::read(dir.path().join(CLOUD_MAP_FILE)).unwrap(),
            b"broken"
        );
        let after: Vec<_> = [CLOUD_MAP_FILE, CLOUD_OUTBOX_FILE, CLOUD_CACHE_FILE]
            .iter()
            .map(|name| fs::read(dir.path().join(name)).unwrap())
            .collect();
        assert_eq!(after[1], before[1]);
        assert_eq!(after[2], before[2]);
    }

    #[test]
    fn accessors_expose_mutable_state() {
        let dir = TestDir::new("facade-accessors");
        let mut local = CloudLocal::open(dir.path()).unwrap();
        let doc = DocUuid::new("doc-1").unwrap();
        local.map_mut().bind("a.md", doc.clone()).unwrap();
        assert!(local.map().doc_uuid_for("a.md").is_some());
        local.save_all().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}
