//! 离线编辑的 Yjs 帧队列。
//!
//! 每次入队或确认都把整份队列原子写回 `cloud-outbox.bin`；网络层只在推送成功后
//! 调 [`Outbox::ack`]，因此进程重启后未确认的条目仍可重放，不静默丢编辑。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mazha_cloud_api::DocUuid;
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;
use crate::error::CloudLocalError;

/// 当前队列文件格式版本。
pub const CLOUD_OUTBOX_VERSION: u32 = 1;

/// 一条待推送的离线编辑。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEntry {
    /// 队列内唯一 ID，供网络层推送成功后确认。
    pub id: String,
    /// 目标云文档。
    pub doc_uuid: DocUuid,
    /// 一次逻辑编辑对应的 Yjs v1 帧序列。
    pub frames: Vec<Vec<u8>>,
    /// 编辑前看到的云端状态向量，供服务端检测"漏拉远端帧"。
    pub base_state_vector: Vec<u8>,
    /// 入队时刻，Unix 秒；不用于排序，仅作诊断。
    pub created_at: i64,
}

/// 队列的磁盘结构；`next_seq` 保证重启后 ID 仍然单调，不与旧条目撞名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OutboxFile {
    /// 文件格式版本。
    version: u32,
    /// 下一个条目的单调序号。
    next_seq: u64,
    /// 尚未确认的条目，按入队顺序排列。
    entries: Vec<OutboxEntry>,
}

impl Default for OutboxFile {
    /// 新队列：版本 1、序号 0、空条目。
    fn default() -> Self {
        Self {
            version: CLOUD_OUTBOX_VERSION,
            next_seq: 0,
            entries: Vec::new(),
        }
    }
}

/// 持久化 outbox；内存状态与磁盘状态由"先写盘、后提交内存"保持一致。
#[derive(Debug, Clone)]
pub struct Outbox {
    /// 队列文件路径。
    path: PathBuf,
    /// 磁盘结构。
    file: OutboxFile,
}

impl Outbox {
    /// 打开 `root` 下的 `cloud-outbox.bin`；不存在时为空队列，损坏时报错而非清空。
    ///
    /// # Errors
    /// 非"文件不存在"的 IO 错误、bincode 解码失败或版本不符时返回错误。
    pub fn open(root: &Path) -> Result<Self, CloudLocalError> {
        let path = root.join("cloud-outbox.bin");
        let file: OutboxFile = match fs::read(&path) {
            Ok(bytes) => {
                let decoded: OutboxFile = bincode::deserialize(&bytes)?;
                if decoded.version != CLOUD_OUTBOX_VERSION {
                    return Err(CloudLocalError::Decode(format!(
                        "队列文件版本不兼容：{}",
                        decoded.version
                    )));
                }
                decoded
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => OutboxFile::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, file })
    }

    /// 把一帧序列入队并返回新条目 ID。
    ///
    /// ID 由纳秒时间戳与单调序号拼成：无需随机数或外部依赖，重启后靠 `next_seq`
    /// 继续增长，不会复用旧 ID。先原子写盘成功，再改内存；写盘失败时队列不变。
    ///
    /// # Errors
    /// bincode 编码或原子写盘失败时返回错误。
    pub fn enqueue(
        &mut self,
        doc_uuid: &DocUuid,
        frames: Vec<Vec<u8>>,
        base_state_vector: Vec<u8>,
    ) -> Result<String, CloudLocalError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let id = format!("{nanos}-{}", self.file.next_seq);
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let entry = OutboxEntry {
            id: id.clone(),
            doc_uuid: doc_uuid.clone(),
            frames,
            base_state_vector,
            created_at: i64::try_from(seconds).unwrap_or(i64::MAX),
        };

        // 在副本上构造下一次落盘状态，避免写盘失败时留下"内存已入队、磁盘没有"的窗口。
        let mut next = self.file.clone();
        next.next_seq = next.next_seq.saturating_add(1);
        next.entries.push(entry);
        self.persist(next)?;
        Ok(id)
    }

    /// 当前未确认条目，顺序与入队顺序一致。
    #[must_use]
    pub fn entries(&self) -> &[OutboxEntry] {
        &self.file.entries
    }

    /// 确认推送成功并移除条目；语义与 [`Outbox::remove`] 相同，便于网络层表达意图。
    ///
    /// # Errors
    /// ID 不存在时返回 [`CloudLocalError::NotFound`]；写盘失败时条目仍在队列中。
    pub fn ack(&mut self, id: &str) -> Result<(), CloudLocalError> {
        self.remove(id)
    }

    /// 移除一条待推送条目并原子落盘；ID 不存在时返回错误，不改动队列。
    ///
    /// # Errors
    /// ID 不存在、bincode 编码或原子写盘失败时返回错误。
    pub fn remove(&mut self, id: &str) -> Result<(), CloudLocalError> {
        let mut next = self.file.clone();
        let before = next.entries.len();
        next.entries.retain(|entry| entry.id != id);
        if next.entries.len() == before {
            return Err(CloudLocalError::NotFound("队列条目不存在".into()));
        }
        self.persist(next)
    }

    /// 未确认条目数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.file.entries.len()
    }

    /// 队列是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.file.entries.is_empty()
    }

    /// 把当前队列原子写回磁盘。
    ///
    /// # Errors
    /// bincode 编码或原子写盘失败时返回错误。
    pub fn save(&self) -> Result<(), CloudLocalError> {
        let bytes = bincode::serialize(&self.file)?;
        write_atomic(&self.path, &bytes)
    }

    /// 先落盘新状态，成功后再提交到内存。
    fn persist(&mut self, next: OutboxFile) -> Result<(), CloudLocalError> {
        let bytes = bincode::serialize(&next)?;
        write_atomic(&self.path, &bytes)?;
        self.file = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mazha_cloud_api::DocUuid;

    use super::Outbox;
    use crate::error::CloudLocalError;
    use crate::test_support::TestDir;

    #[test]
    fn enqueue_ack_and_persist_across_reopen() {
        let dir = TestDir::new("outbox-flow");
        let doc = DocUuid::new("doc-甲").unwrap();
        let mut outbox = Outbox::open(dir.path()).unwrap();
        assert!(outbox.is_empty());

        let first = outbox
            .enqueue(&doc, vec![vec![1, 2, 3]], vec![0, 0])
            .unwrap();
        let second = outbox.enqueue(&doc, vec![vec![4, 5]], vec![0]).unwrap();
        assert_ne!(first, second);
        assert_eq!(outbox.len(), 2);
        assert_eq!(outbox.entries()[0].doc_uuid, doc);
        assert_eq!(outbox.entries()[0].frames, vec![vec![1, 2, 3]]);
        assert_eq!(outbox.entries()[1].base_state_vector, vec![0]);

        let reopened = Outbox::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.entries()[0].id, first);

        let mut reopened = reopened;
        reopened.ack(&first).unwrap();
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened.entries()[0].id, second);
        let reopened_again = Outbox::open(dir.path()).unwrap();
        assert_eq!(reopened_again.entries()[0].id, second);
        assert_eq!(
            TestDir::names(dir.path()),
            vec!["cloud-outbox.bin".to_owned()]
        );
    }

    #[test]
    fn ack_or_remove_missing_id_is_error_and_keeps_queue() {
        let dir = TestDir::new("outbox-missing");
        let doc = DocUuid::new("doc-1").unwrap();
        let mut outbox = Outbox::open(dir.path()).unwrap();
        outbox.enqueue(&doc, vec![vec![9]], vec![]).unwrap();
        assert!(matches!(
            outbox.ack("never-existed"),
            Err(CloudLocalError::NotFound(_))
        ));
        assert!(matches!(
            outbox.remove("never-existed"),
            Err(CloudLocalError::NotFound(_))
        ));
        assert_eq!(outbox.len(), 1);
    }

    #[test]
    fn ids_keep_growing_after_reopen() {
        let dir = TestDir::new("outbox-seq");
        let doc = DocUuid::new("doc-1").unwrap();
        let first = Outbox::open(dir.path())
            .unwrap()
            .enqueue(&doc, vec![vec![1]], vec![])
            .unwrap();
        let second = {
            let mut reopened = Outbox::open(dir.path()).unwrap();
            reopened.enqueue(&doc, vec![vec![2]], vec![]).unwrap()
        };
        // 序号尾部必须递增，否则重启后可能被服务端幂等键当成重复批次。
        let tail = |id: &str| id.rsplit('-').next().unwrap().parse::<u64>().unwrap();
        assert!(tail(&second) > tail(&first));
    }

    #[test]
    fn corrupt_file_errors_instead_of_resetting() {
        let dir = TestDir::new("outbox-corrupt");
        let path = dir.path().join("cloud-outbox.bin");
        std::fs::write(&path, b"garbage").unwrap();
        assert!(Outbox::open(dir.path()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"garbage");
    }
}
