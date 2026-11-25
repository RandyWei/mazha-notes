//! 本地状态文件的原子写入原语。
//!
//! 三个状态文件共享同一套 temp + rename 流程：先把完整字节写进同目录临时文件并
//! `sync_all`，再 `rename` 覆盖目标。这样读方永远只看到"旧完整文件"或"新完整文件"，
//! 不会读到半截内容；进程崩溃最多留下一个可丢弃的临时文件，目标文件保持原样。

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::CloudLocalError;

/// 单个纳秒时间戳下允许重试的临时文件名次数，防止极端碰撞时无限循环。
const TEMP_NAME_ATTEMPTS: u32 = 64;

/// 把 `bytes` 原子覆盖写入 `path`；返回前目标必定是旧内容或完整的新内容。
///
/// 实现顺序：在同目录创建唯一的临时文件 → 写满字节 → `sync_all` → `rename` 覆盖目标。
/// 任一步失败都会删除临时文件并返回错误，目标文件不被触碰。
///
/// # Errors
/// 目录不存在、权限不足、临时文件反复重名、写入/同步/改名失败时返回
/// [`CloudLocalError::Io`]；失败文案不含路径。
///
/// # 边界
/// 临时文件必须与目标**同一文件系统**，否则 `rename` 退化为跨设备复制，失去原子性；
/// 标准库没有暴露目录 `fsync`，因此断电时仍可能丢失目录项更新（文件数据已 `sync_all`）。
/// 这比"半截目标文件"可接受：重启后要么读到旧文件，要么读到新文件。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CloudLocalError> {
    // 裸文件名没有 parent 的有效字符串；用当前目录作为同目录 tmp 的落点。
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("cloud-state"));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());

    // create_new 把"取名字"和"占用名字"合成一步：即使两个进程拿到同一纳秒，
    // 后到的也只会拿到 AlreadyExists，换后缀重试即可，绝不覆盖别人的临时文件。
    let mut opened: Option<(PathBuf, File)> = None;
    let mut last_collision = false;
    for attempt in 0..TEMP_NAME_ATTEMPTS {
        let mut name = OsString::from(".");
        name.push(base);
        name.push(format!(".{nanos}.{attempt}.tmp"));
        let candidate = parent.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => last_collision = true,
            Err(error) => return Err(error.into()),
        }
    }

    let Some((temp_path, mut file)) = opened else {
        let kind = if last_collision {
            ErrorKind::AlreadyExists
        } else {
            ErrorKind::InvalidInput
        };
        return Err(io::Error::new(kind, "无法创建唯一临时文件").into());
    };

    let result = (|| -> Result<(), CloudLocalError> {
        file.write_all(bytes)?;
        // 先落盘数据再改名：否则崩溃后 rename 生效但数据仍在页缓存里。
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if result.is_err() {
        // 清理尽力而为：临时文件残留不影响目标文件正确性，也不应覆盖原始错误。
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::write_atomic;
    use crate::test_support::TestDir;

    #[test]
    fn overwrite_succeeds_and_leaves_no_temp_file() {
        let dir = TestDir::new("atomic-overwrite");
        let target = dir.path().join("cloud-map.bin");
        write_atomic(&target, b"old").unwrap();
        write_atomic(&target, b"new-content").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new-content");
        // 目录里只有目标文件：任何 `.tmp` 残留都是清理逻辑的回归。
        assert_eq!(TestDir::names(dir.path()), vec!["cloud-map.bin".to_owned()]);
    }

    #[test]
    fn failed_rename_keeps_original_target_and_removes_temp() {
        let dir = TestDir::new("atomic-failure");
        let target = dir.path().join("cloud-map.bin");
        write_atomic(&target, b"keep-me").unwrap();
        // 目标路径是目录时 rename 必然失败，但旧文件内容与目录结构都要原样保留。
        let blocker = dir.path().join("blocker");
        fs::create_dir(&blocker).unwrap();
        assert!(write_atomic(&blocker, b"bad").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep-me");
        assert_eq!(
            TestDir::names(dir.path()),
            vec!["blocker".to_owned(), "cloud-map.bin".to_owned()]
        );
    }

    #[test]
    fn missing_parent_does_not_create_any_file() {
        let dir = TestDir::new("atomic-missing-parent");
        let target = dir.path().join("absent").join("cloud-cache.bin");
        assert!(write_atomic(&target, b"x").is_err());
        assert!(!target.exists());
        assert!(TestDir::names(dir.path()).is_empty());
    }
}
