//! 自部署运维的纯逻辑部分（C7）：备份清单、完整性校验与连接串脱敏。
//!
//! 本模块只做文件系统与摘要计算：不连数据库、不访问网络、不启动进程，
//! 因此可以在没有 Postgres 的环境下完整单测。`mzctl` 的可执行流程调用这里
//! 的纯函数后再驱动 `pg_dump` / `pg_restore`，避免把命令拼装散落到 shell 脚本。
//!
//! 备份目录布局（全部相对路径，便于整体 `tar` 打包）：
//! - `backup-manifest.json`：格式版本、创建时间、数据库 dump 摘要、资产摘要表。
//! - `database.dump`：pg_dump 自定义格式（`--format=custom`），二进制。
//! - `assets/<hash[0..2]>/<hash>`：内容寻址资产文件的逐字节副本。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// 备份格式版本；不兼容变更必须递增，旧版本只读取不写入。
pub const BACKUP_FORMAT_VERSION: u32 = 1;
/// 清单固定文件名，校验入口按此名查找。
pub const MANIFEST_NAME: &str = "backup-manifest.json";
/// 数据库 dump 固定文件名。
pub const DUMP_NAME: &str = "database.dump";
/// 资产副本根目录（相对备份目录）。
pub const ASSETS_DIR: &str = "assets";

/// 运维纯逻辑错误；不含任何数据库凭据细节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpsError {
    /// 清单 JSON 无法解析或字段缺失。
    InvalidManifest(String),
    /// 备份格式版本高于本工具支持的范围。
    UnsupportedVersion(u32),
    /// 文件读写入失败（路径已按脱敏规则去掉连接串信息）。
    Io(String),
    /// 摘要不匹配：备份被篡改或拷贝不完整。
    ChecksumMismatch(String),
    /// 备份目录下出现了非规范相对路径（拒绝 `..`/绝对路径/符号链接）。
    UnsafePath(String),
}

impl fmt::Display for OpsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidManifest(detail) => write!(formatter, "备份清单无效：{detail}"),
            Self::UnsupportedVersion(version) => {
                write!(
                    formatter,
                    "备份格式版本 {version} 不受支持（最高 {BACKUP_FORMAT_VERSION}）"
                )
            }
            Self::Io(detail) => write!(formatter, "备份文件操作失败：{detail}"),
            Self::ChecksumMismatch(path) => {
                write!(
                    formatter,
                    "备份摘要不匹配：{path}（可能被篡改或拷贝不完整）"
                )
            }
            Self::UnsafePath(path) => write!(formatter, "备份路径不安全：{path}"),
        }
    }
}

impl std::error::Error for OpsError {}

/// 备份清单：只保存摘要与元信息，绝不写入 token、密码或连接串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// 格式版本，坚决定长于工具能读的上界时拒绝恢复。
    pub format_version: u32,
    /// 创建时间的 Unix 秒，仅用于运维展示，不参与完整性校验。
    pub created_at: i64,
    /// 数据库 dump 文件的 SHA-256（小写十六进制）。
    pub database_dump_sha256: String,
    /// 资产相对路径 → SHA-256，键按字典序排列保证清单字节确定。
    pub assets: BTreeMap<String, String>,
    /// 生成备份的工具版本，便于追溯兼容性。
    pub tool_version: String,
}

impl BackupManifest {
    /// 由原始字节构造清单；资产映射由 [`hash_assets_dir`] 提供。
    ///
    /// `created_at` 由调用方注入，纯函数不读系统时钟，便于确定性单测。
    #[must_use]
    pub fn new(
        created_at: i64,
        dump_bytes: &[u8],
        assets: BTreeMap<String, String>,
        tool_version: impl Into<String>,
    ) -> Self {
        Self {
            format_version: BACKUP_FORMAT_VERSION,
            created_at,
            database_dump_sha256: sha256_hex(dump_bytes),
            assets,
            tool_version: tool_version.into(),
        }
    }

    /// 用清单校验实际文件：dump 与每个资产都逐字节比对 SHA-256。
    ///
    /// 多出来的资产文件不报错（允许备份后追加新写），只校验清单列出的文件；
    /// 这样运行中备份不会因为资产目录新增文件而自证失败。
    ///
    /// # Errors
    /// 版本不受支持、文件缺失或摘要不一致时返回对应 [`OpsError`]。
    pub fn verify(&self, dump_bytes: &[u8], assets_root: &Path) -> Result<(), OpsError> {
        if self.format_version > BACKUP_FORMAT_VERSION {
            return Err(OpsError::UnsupportedVersion(self.format_version));
        }
        if sha256_hex(dump_bytes) != self.database_dump_sha256 {
            return Err(OpsError::ChecksumMismatch(DUMP_NAME.to_owned()));
        }
        for (relative, expected) in &self.assets {
            let path = join_relative(assets_root, relative)?;
            let bytes = fs::read(&path)
                .map_err(|error| OpsError::Io(format!("{}：{error}", path.display())))?;
            if sha256_hex(&bytes) != *expected {
                return Err(OpsError::ChecksumMismatch(relative.clone()));
            }
        }
        Ok(())
    }
}

/// 计算字节序列的 SHA-256，返回定长 64 位小写十六进制字符串。
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(64);
    for byte in digest {
        let _ = fmt::Write::write_fmt(&mut text, format_args!("{byte:02x}"));
    }
    text
}

/// 递归扫描资产目录，返回相对路径 → SHA-256 的有序映射。
///
/// 只接受普通文件；符号链接、目录穿越与非 UTF-8 文件名一律拒绝，避免备份把
/// 宿主系统的任意文件带进归档。空目录不出现在清单中。
///
/// # Errors
/// 目录不可读、条目含不安全路径或遇到符号链接时返回 [`OpsError`]。
pub fn hash_assets_dir(root: &Path) -> Result<BTreeMap<String, String>, OpsError> {
    let mut found = BTreeMap::new();
    if !root.exists() {
        return Ok(found); // 尚无资产的全新实例是合法状态
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|error| OpsError::Io(format!("{}：{error}", directory.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| OpsError::Io(format!("{}：{error}", directory.display())))?;
            let file_type = entry
                .file_type()
                .map_err(|error| OpsError::Io(format!("{}：{error}", entry.path().display())))?;
            if file_type.is_symlink() {
                return Err(OpsError::UnsafePath(entry.path().display().to_string()));
            }
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                return Err(OpsError::UnsafePath(entry.path().display().to_string()));
            }
            let entry_path = entry.path();
            let relative = entry_path
                .strip_prefix(root)
                .map_err(|_| OpsError::UnsafePath(entry_path.display().to_string()))?;
            // 先验证再转字符串：非 UTF-8 名字直接拒绝，不生成含替换字符的路径。
            let relative_text = relative
                .to_str()
                .ok_or_else(|| OpsError::UnsafePath(relative.display().to_string()))?
                .to_owned();
            validate_relative(&relative_text)?;
            let bytes = fs::read(entry.path())
                .map_err(|error| OpsError::Io(format!("{}：{error}", entry.path().display())))?;
            found.insert(relative_text, sha256_hex(&bytes));
        }
    }
    Ok(found)
}

/// 校验清单相对路径：只含常规文件名组件，拒绝绝对/父级/根/前缀组件。
fn validate_relative(relative: &str) -> Result<(), OpsError> {
    let path = Path::new(relative);
    let valid = path
        .components()
        .all(|component| matches!(component, Component::Normal(_)) && !relative.contains('\\'));
    if valid && !relative.is_empty() {
        Ok(())
    } else {
        Err(OpsError::UnsafePath(relative.to_owned()))
    }
}

/// 把清单里的相对路径安全地拼到资产根目录上，不跟随符号链接逃逸。
fn join_relative(root: &Path, relative: &str) -> Result<PathBuf, OpsError> {
    validate_relative(relative)?;
    Ok(root.join(relative))
}

/// 连接串脱敏：把 `user:password@host` 的密码段替换为 `***`，供日志与诊断输出。
///
/// 只识别 `://` 之后、第一个 `@` 之前的最后一个冒号；无用户信息或已无密码时
/// 原样返回，避免误伤查询参数里的冒号。
#[must_use]
pub fn redact_database_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let authority_start = scheme_end + 3;
    let Some(at) = url[authority_start..].find('@') else {
        return url.to_owned();
    };
    let at = authority_start + at;
    let userinfo = &url[authority_start..at];
    let Some(colon) = userinfo.rfind(':') else {
        return url.to_owned(); // 只有用户名，没有密码
    };
    let mut redacted = String::with_capacity(url.len() + 3);
    redacted.push_str(&url[..authority_start + colon + 1]);
    redacted.push_str("***");
    redacted.push_str(&url[at..]);
    redacted
}

/// 把连接串拆成「不含密码的 URL」与「可选密码」，供 pg_dump/pg_restore 使用。
///
/// 密码只通过 `PGPASSWORD` 环境变量传递，绝不出现在进程命令行（`/proc` 可见）。
/// 返回值：(可安全打印的 URL, 需要写入环境变量的密码)。
#[must_use]
pub fn split_database_url(url: &str) -> (String, Option<String>) {
    let Some(scheme_end) = url.find("://") else {
        return (url.to_owned(), None);
    };
    let authority_start = scheme_end + 3;
    let Some(at) = url[authority_start..].find('@') else {
        return (url.to_owned(), None);
    };
    let at = authority_start + at;
    let userinfo = &url[authority_start..at];
    let Some(colon) = userinfo.rfind(':') else {
        return (url.to_owned(), None);
    };
    if userinfo[colon + 1..].is_empty() {
        return (url.to_owned(), None);
    }
    let mut clean = String::with_capacity(url.len() - (at - authority_start - colon - 1));
    clean.push_str(&url[..authority_start + colon]);
    clean.push_str(&url[at..]);
    (clean, Some(userinfo[colon + 1..].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::{
        ASSETS_DIR, BACKUP_FORMAT_VERSION, DUMP_NAME, MANIFEST_NAME, OpsError, hash_assets_dir,
        redact_database_url, sha256_hex, split_database_url,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    /// 临时备份目录的公共构造，测试结束由 TempDir 自动清理。
    fn backup_dir() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir()).expect("临时备份目录")
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn redact_never_leaks_password() {
        let full = "postgresql://mazha:s3cr3t@127.0.0.1:5432/mazha?sslmode=require";
        let redacted = redact_database_url(full);
        assert!(!redacted.contains("s3cr3t"));
        assert!(redacted.contains("mazha:***@"));
        assert!(redacted.contains("sslmode=require"));
        assert_eq!(
            redact_database_url("postgresql://localhost/mazha"),
            "postgresql://localhost/mazha"
        );
        assert_eq!(redact_database_url("not a url"), "not a url");
    }

    #[test]
    fn split_url_removes_password_from_process_args() {
        let full = "postgresql://mazha:s3cr3t@db:5432/mazha";
        let (clean, password) = split_database_url(full);
        assert_eq!(clean, "postgresql://mazha@db:5432/mazha");
        assert_eq!(password.as_deref(), Some("s3cr3t"));
        let (clean, password) = split_database_url("postgresql://localhost/mazha");
        assert_eq!(clean, "postgresql://localhost/mazha");
        assert_eq!(password, None);
    }

    #[test]
    fn hash_assets_is_deterministic_and_skips_empty_dirs() {
        let dir = backup_dir();
        let root = assets_dir_for(dir.path());
        fs::create_dir_all(root.join("ab")).expect("创建分片目录");
        fs::create_dir_all(root.join("empty")).expect("创建空目录");
        fs::write(root.join("ab/cd"), b"payload").expect("写入资产");
        let first = hash_assets_dir(&root).expect("扫描成功");
        let second = hash_assets_dir(&root).expect("重复扫描成功");
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        assert_eq!(first["ab/cd"], sha256_hex(b"payload"));
    }

    #[cfg(unix)]
    #[test]
    fn hash_assets_rejects_symlink() {
        let dir = backup_dir();
        let root = assets_dir_for(dir.path());
        fs::create_dir_all(&root).expect("创建目录");
        std::os::unix::fs::symlink("/etc/passwd", root.join("escape")).expect("创建符号链接");
        assert!(matches!(
            hash_assets_dir(&root),
            Err(OpsError::UnsafePath(_))
        ));
    }

    #[test]
    fn manifest_verify_detects_tampering() {
        let dir = backup_dir();
        let root = assets_dir_for(dir.path());
        fs::create_dir_all(root.join("ab")).expect("创建分片目录");
        fs::write(root.join("ab/cd"), b"asset").expect("写入资产");
        let assets = hash_assets_dir(&root).expect("扫描成功");
        let manifest = super::BackupManifest::new(1_700_000_000, b"dump", assets, "test");
        assert!(manifest.verify(b"dump", &root).is_ok());
        assert_eq!(
            manifest.verify(b"tampered", &root),
            Err(OpsError::ChecksumMismatch(DUMP_NAME.to_owned()))
        );
        fs::write(root.join("ab/cd"), b"evil").expect("篡改资产");
        assert_eq!(
            manifest.verify(b"dump", &root),
            Err(OpsError::ChecksumMismatch("ab/cd".to_owned()))
        );
    }

    #[test]
    fn manifest_rejects_future_version_and_unsafe_paths() {
        let dir = backup_dir();
        let root = assets_dir_for(dir.path());
        let manifest = super::BackupManifest {
            format_version: BACKUP_FORMAT_VERSION + 1,
            created_at: 0,
            database_dump_sha256: sha256_hex(b"dump"),
            assets: BTreeMap::new(),
            tool_version: "future".to_owned(),
        };
        assert_eq!(
            manifest.verify(b"dump", &root),
            Err(OpsError::UnsupportedVersion(BACKUP_FORMAT_VERSION + 1))
        );
        let mut unsafe_manifest = manifest;
        unsafe_manifest.format_version = BACKUP_FORMAT_VERSION;
        unsafe_manifest
            .assets
            .insert("../escape".to_owned(), sha256_hex(b"x"));
        assert!(matches!(
            unsafe_manifest.verify(b"dump", &root),
            Err(OpsError::UnsafePath(_))
        ));
    }

    #[test]
    fn manifest_roundtrip_keeps_order_and_fields() {
        let manifest = super::BackupManifest::new(
            42,
            b"dump",
            BTreeMap::from([
                ("b".to_owned(), sha256_hex(b"2")),
                ("a".to_owned(), sha256_hex(b"1")),
            ]),
            "0.1.143",
        );
        let json = serde_json::to_string(&manifest).expect("序列化清单");
        let parsed: super::BackupManifest = serde_json::from_str(&json).expect("反序列化清单");
        assert_eq!(parsed, manifest);
        assert!(json.find("\"a\"").expect("键 a 存在") < json.find("\"b\"").expect("键 b 存在"));
        assert!(!json.contains("password") && !json.contains("postgresql://"));
    }

    /// 复现 mzctl 的目录约定，避免测试与生产布局各自漂移。
    fn assets_dir_for(root: &Path) -> std::path::PathBuf {
        root.join(ASSETS_DIR)
    }

    #[test]
    fn manifest_file_name_is_stable() {
        assert_eq!(MANIFEST_NAME, "backup-manifest.json");
        assert_eq!(DUMP_NAME, "database.dump");
    }
}
