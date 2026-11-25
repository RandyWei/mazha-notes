//! 附件字节存储抽象与实现（C3）。
//!
//! `CloudStore::assets` 只保存附件的元数据（哈希、空间、MIME、引用计数），
//! 真正的字节放在本模块的 `AssetStore` 后端：生产用内容寻址文件系统，
//! `MAZHA_CLOUD_STORE=memory` 时用纯内存后端便于无数据库自测。
//! 两个后端都按哈希幂等：同一哈希已存在时不再写入，避免重复复制大文件。

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::error::{CloudError, Result};
use crate::model::new_id;

/// 附件字节存储：按内容哈希寻址，与元数据表分离。
///
/// 实现必须保证 `put` 是原子且幂等的：读请求永远只会看到完整文件，
/// 不会出现写到一半的临时内容。`get` 对不存在的哈希返回 `Ok(None)`。
pub trait AssetStore: Send + Sync {
    /// 写入附件字节；同哈希已存在时幂等跳过。
    ///
    /// `hash` 为 SHA-256 小写十六进制串，`bytes` 为原始附件字节。
    fn put(&self, hash: &str, bytes: &[u8]) -> Result<()>;

    /// 读取附件字节；哈希不存在返回 `Ok(None)`。
    fn get(&self, hash: &str) -> Result<Option<Vec<u8>>>;
}

/// 校验哈希只能用于内容寻址路径，杜绝 `..` 或绝对路径逃逸出附件目录。
///
/// 导入 crate 生成的哈希固定为 64 位小写十六进制；这里放宽到至少两位的
/// 十六进制串，既覆盖历史数据又足以构造两级目录前缀。
fn validate_hash(hash: &str) -> Result<()> {
    if hash.len() < 2 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CloudError::BadRequest(
            "附件哈希必须是十六进制字符串".to_owned(),
        ));
    }
    Ok(())
}

/// 内容寻址文件系统附件后端。
///
/// 默认根目录为 `data/assets`，文件落在 `<root>/<hash[0..2]>/<hash>`：
/// 一级目录把海量附件分散开，避免单目录条目过多拖慢文件系统。
#[derive(Debug, Clone)]
pub struct FsAssets {
    /// 附件根目录，可由 `MAZHA_CLOUD_DATA_DIR` 覆盖。
    root: PathBuf,
}

impl Default for FsAssets {
    /// 使用当前工作目录下的 `data/assets` 作为默认根目录。
    fn default() -> Self {
        Self::new(PathBuf::from("data/assets"))
    }
}

impl FsAssets {
    /// 以指定根目录构造文件系统附件后端。
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// 计算哈希对应的落盘路径；调用方必须先通过 [`validate_hash`]。
    fn object_path(&self, hash: &str) -> PathBuf {
        self.root.join(&hash[..2]).join(hash)
    }
}

impl AssetStore for FsAssets {
    fn put(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        validate_hash(hash)?;
        let path = self.object_path(hash);
        if path.exists() {
            return Ok(());
        }
        let parent = path.parent().unwrap_or(&self.root);
        // 先建两级目录再写临时文件：父目录不存在时 rename 会失败。
        fs::create_dir_all(parent).map_err(|error| {
            CloudError::Storage(format!("创建附件目录 {} 失败：{error}", parent.display()))
        })?;
        // 临时文件与目标文件同目录，rename 才能在同一文件系统内原子完成；
        // 随机后缀避免并发写同一哈希时互相覆盖临时文件。
        let temp = parent.join(format!(".{hash}.{}.tmp", new_id()));
        fs::write(&temp, bytes)
            .map_err(|error| CloudError::Storage(format!("写入附件临时文件失败：{error}")))?;
        if let Err(error) = fs::rename(&temp, &path) {
            // 失败时清理残留临时文件，避免磁盘被半写入的垃圾逐步占满。
            let _ = fs::remove_file(&temp);
            return Err(CloudError::Storage(format!("提交附件文件失败：{error}")));
        }
        Ok(())
    }

    fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        validate_hash(hash)?;
        match fs::read(self.object_path(hash)) {
            Ok(bytes) => Ok(Some(bytes)),
            // 只有「文件不存在」是正常的缓存未命中，其它 IO 错误必须上报。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CloudError::Storage(format!("读取附件文件失败：{error}"))),
        }
    }
}

/// 纯内存附件后端，仅供 `MAZHA_CLOUD_STORE=memory` 自测使用。
#[derive(Default)]
pub struct MemoryAssets {
    /// 哈希 → 原始字节；与内存云存储一样用单把锁串行化。
    bytes: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryAssets {
    /// 创建空的内存附件后端。
    pub fn new() -> Self {
        Self::default()
    }
}

impl AssetStore for MemoryAssets {
    fn put(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        validate_hash(hash)?;
        // entry API 保证同哈希的重复提交不会覆盖已有字节（内容地址本应相同）。
        self.bytes
            .lock()
            .map_err(|_| CloudError::Storage("内存附件存储锁已中毒".to_owned()))?
            .entry(hash.to_owned())
            .or_insert_with(|| bytes.to_vec());
        Ok(())
    }

    fn get(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        validate_hash(hash)?;
        Ok(self
            .bytes
            .lock()
            .map_err(|_| CloudError::Storage("内存附件存储锁已中毒".to_owned()))?
            .get(hash)
            .cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::{AssetStore, FsAssets, MemoryAssets};
    use crate::model::new_id;

    /// 内存后端必须按哈希去重且能读回原始二进制。
    #[test]
    fn memory_assets_are_idempotent_and_readable() {
        let assets = MemoryAssets::new();
        let hash = "00ff";
        assets.put(hash, &[0x00, 0xff]).unwrap();
        assets.put(hash, &[0x01]).unwrap();
        assert_eq!(assets.get(hash).unwrap(), Some(vec![0x00, 0xff]));
        assert_eq!(assets.get("ffff").unwrap(), None);
        assert!(assets.get("../etc/passwd").is_err());
    }

    /// 文件系统后端按两级目录落盘，读回与重复写入都保持幂等。
    #[test]
    fn fs_assets_write_read_and_skip_existing() {
        let root = std::env::temp_dir().join(format!("mazha-assets-{}", new_id()));
        let assets = FsAssets::new(root.clone());
        let hash = "abcdef0123";
        let mut expected = "二进制".as_bytes().to_vec();
        expected.extend_from_slice(&[0x00, 0xff]);
        assets.put(hash, &expected).unwrap();
        let object = root.join("ab").join(hash);
        assert!(object.is_file());
        assert_eq!(assets.get(hash).unwrap(), Some(expected.clone()));
        assets.put(hash, b"other").unwrap();
        assert_eq!(assets.get(hash).unwrap(), Some(expected));
        assert_eq!(assets.get("0000").unwrap(), None);
        assert!(object.starts_with(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
