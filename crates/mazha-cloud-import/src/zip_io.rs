//! ZIP 容器读写与整库确定性导出（C3）。
//!
//! `decode_zip` 负责把用户导入包解成归一化路径 + 原始字节；`build_space_zip` /
//! `parse_space_zip` 负责整库导出包的字节级可复现序列化与回读。写端固定条目顺序、
//! DOS 时间戳、压缩方法与权限，不写入当前时间、随机数或宿主用户名。

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};

use mazha_cloud_api::{MANIFEST_VERSION, SpaceManifest};
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter, write::FileOptions};

use crate::error::ImportError;
use crate::path::normalize_path;
use crate::plan::ImportFile;

/// 整库导出包中 manifest 的固定文件名。
pub const MANIFEST_FILE_NAME: &str = "manifest.json";

/// 从用户导入 ZIP 中解出普通文件。
///
/// 目录条目、`*.ws` 旧工作区文件与隐藏元数据目录下的私有文件会被跳过；
/// 其它条目名字先经 [`normalize_path`] 校验，字节原样保留（含 CJK 与二进制）。
/// 返回列表按归一化路径字典序排列，便于后续计划稳定排序。
///
/// # Errors
/// ZIP 结构损坏、条目读取失败或路径不安全时返回对应的 [`ImportError`]。
pub fn decode_zip(bytes: &[u8]) -> Result<Vec<ImportFile>, ImportError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(ImportError::from)?;
    let mut files = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(ImportError::from)?;
        let raw_name = entry.name().to_owned();
        if entry.is_dir() || should_skip_entry(&raw_name) {
            continue;
        }
        let path = normalize_path(&raw_name)?;
        let mut content = Vec::new();
        entry.read_to_end(&mut content).map_err(ImportError::from)?;
        files.push(crate::plan::ImportFile {
            path,
            bytes: content,
            doc_uuid: None,
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

/// 判断是否应跳过该 ZIP 条目：旧工作区文件与隐藏元数据目录下的私有文件。
///
/// 隐藏目录是宿主应用的私有状态，不属于用户文档；按目录层级过滤而不是列举
/// 具体文件名，既避免跟着某个历史格式不断打补丁，也不会误伤普通隐藏文件
/// （如 `.gitignore`）本身。
fn should_skip_entry(name: &str) -> bool {
    let unified = name.replace('\\', "/");
    let segments: Vec<&str> = unified.split('/').collect();
    let file_name = segments.last().copied().unwrap_or(unified.as_str());
    // 末段是文件自身；只有父级目录以点开头才算应用私有数据。
    let in_hidden_dir = segments
        .iter()
        .take(segments.len().saturating_sub(1))
        .any(|segment| segment.starts_with('.'));
    file_name.to_ascii_lowercase().ends_with(".ws") || in_hidden_dir
}

/// 构造不随宿主环境变化的 ZIP 条目选项。
fn fixed_file_options() -> FileOptions {
    // zip 0.5.13 没有逐条目 compression_level setter；flate2 rust_backend 的默认
    // 压缩级别与固定时间戳、固定权限一起足以保证同输入得到逐字节相同的归档。
    let timestamp = DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).unwrap_or_default();
    FileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(timestamp)
        .unix_permissions(0o644)
}

/// 构造整库导出的确定性 ZIP。
///
/// `files` 中的路径会先归一化；`manifest.json` 与所有文件一起按路径字典序写入，
/// manifest 本体由 `serde_json` 按结构体字段顺序序列化。重复路径或试图占用
/// `manifest.json` 的输入会被拒绝，绝不静默丢弃其中一份。
///
/// # Errors
/// 路径非法、路径重复、JSON 序列化失败或 ZIP 写入失败时返回对应的 [`ImportError`]。
pub fn build_space_zip(
    manifest: &SpaceManifest,
    files: &[(String, Vec<u8>)],
) -> Result<Vec<u8>, ImportError> {
    let manifest_bytes = serde_json::to_vec(manifest).map_err(ImportError::from)?;
    let mut entries: BTreeMap<String, &[u8]> = BTreeMap::new();
    entries.insert(MANIFEST_FILE_NAME.to_owned(), manifest_bytes.as_slice());
    for (raw_path, bytes) in files {
        let path = normalize_path(raw_path)?;
        if path == MANIFEST_FILE_NAME {
            return Err(ImportError::BadPath("文件不能占用 manifest.json".into()));
        }
        if entries.insert(path.clone(), bytes.as_slice()).is_some() {
            return Err(ImportError::BadPath(format!("导出文件重复：{path}")));
        }
    }

    let options = fixed_file_options();
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, bytes) in entries {
        writer
            .start_file(path, options)
            .map_err(ImportError::from)?;
        writer.write_all(bytes).map_err(ImportError::from)?;
    }
    let cursor = writer.finish().map_err(ImportError::from)?;
    Ok(cursor.into_inner())
}

/// 一个已解析的整库导出 ZIP。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceZip {
    /// 从 `manifest.json` 读回的整库清单。
    pub manifest: SpaceManifest,
    /// 其余文件，按路径字典序排列。
    pub files: Vec<(String, Vec<u8>)>,
}

/// 回读整库导出 ZIP 的 manifest 与附件 / 正文文件。
///
/// 只接受版本不高于 [`MANIFEST_VERSION`] 的清单：更高版本可能改变字段布局，
/// 导入端必须拒绝而不是猜测。文件条目同样走路径校验并排序。
///
/// # Errors
/// ZIP 损坏、缺少 manifest、manifest 版本过高、路径非法或 JSON 反序列化失败时
/// 返回对应的 [`ImportError`]。
pub fn parse_space_zip(bytes: &[u8]) -> Result<SpaceZip, ImportError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(ImportError::from)?;
    let mut manifest: Option<SpaceManifest> = None;
    let mut files = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(ImportError::from)?;
        let path = normalize_path(entry.name())?;
        let mut content = Vec::new();
        entry.read_to_end(&mut content).map_err(ImportError::from)?;
        if path == MANIFEST_FILE_NAME {
            if manifest.is_some() {
                return Err(ImportError::Decode("ZIP 含多个 manifest.json".into()));
            }
            manifest = Some(serde_json::from_slice(&content).map_err(ImportError::from)?);
        } else {
            files.push((path, content));
        }
    }
    let manifest = manifest.ok_or_else(|| ImportError::Decode("ZIP 缺少 manifest.json".into()))?;
    if manifest.version > MANIFEST_VERSION {
        return Err(ImportError::Decode(format!(
            "manifest 版本 {} 高于支持的 {MANIFEST_VERSION}",
            manifest.version
        )));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(SpaceZip { manifest, files })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use mazha_cloud_api::{
        MANIFEST_VERSION, ManifestAsset, ManifestDocument, SpaceId, SpaceManifest,
    };
    use zip::{DateTime, ZipArchive, ZipWriter, write::FileOptions};

    use super::{MANIFEST_FILE_NAME, build_space_zip, decode_zip, parse_space_zip};
    use crate::error::ImportError;
    use crate::path::sha256_hex;

    /// 测试辅助：构造一个仅用于断言解码行为的 ZIP。
    fn make_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (path, bytes) in entries {
            writer
                .start_file(
                    *path,
                    FileOptions::default().last_modified_time(DateTime::default()),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// 测试辅助：构造含 CJK 路径与二进制附件的最小 manifest。
    fn sample_manifest() -> SpaceManifest {
        SpaceManifest {
            version: MANIFEST_VERSION,
            space_id: SpaceId::new("知识库-甲").unwrap(),
            documents: vec![ManifestDocument {
                path: "笔记/一.md".into(),
                doc_uuid: mazha_cloud_api::DocUuid::new("文档-甲").unwrap(),
                title: "标题-甲".into(),
                folder_path: "笔记".into(),
            }],
            assets: vec![ManifestAsset {
                asset_hash: sha256_hex(&[0x00, 0xff]),
                mime_type: "image/png".into(),
                size_bytes: 2,
            }],
        }
    }

    #[test]
    fn decode_zip_reads_cjk_binary_and_skips_private_decoys() {
        let zip_bytes = make_zip(&[
            ("笔记/一.md", "中文正文\r\n".as_bytes().to_vec()),
            ("附件/图.bin", vec![0x00, 0xff, 0x80]),
            ("旧工作区.ws", b"decoy".to_vec()),
            (".app-private/state.bin", b"decoy".to_vec()),
            (".gitignore", b"*.log\n".to_vec()),
            ("目录/", Vec::new()),
        ]);
        let files = decode_zip(&zip_bytes).unwrap();
        assert_eq!(
            files.len(),
            3,
            "旧工作区/私有目录诱饵与目录必须跳过，普通隐藏文件保留"
        );
        assert_eq!(files[0].path, ".gitignore");
        assert_eq!(files[1].path, "笔记/一.md");
        assert_eq!(files[1].bytes, "中文正文\r\n".as_bytes());
        assert_eq!(files[2].path, "附件/图.bin");
        assert_eq!(files[2].bytes, vec![0x00, 0xff, 0x80]);
        assert!(files.iter().all(|file| file.doc_uuid.is_none()));
    }

    #[test]
    fn build_space_zip_is_byte_identical_and_roundtrips() {
        let manifest = sample_manifest();
        let files = vec![
            ("笔记/一.md".to_owned(), "中文\r\n".as_bytes().to_vec()),
            ("附件/图.bin".to_owned(), vec![0x00, 0xff, 0x80]),
        ];
        let first = build_space_zip(&manifest, &files).unwrap();
        let second = build_space_zip(&manifest, &files).unwrap();
        assert_eq!(first, second, "同输入必须逐字节一致");

        let roundtrip = parse_space_zip(&first).unwrap();
        assert_eq!(roundtrip.manifest, manifest);
        assert_eq!(roundtrip.files, files);

        let mut archive = ZipArchive::new(Cursor::new(&first)).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|index| archive.by_index(index).unwrap().name().to_owned())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "所有条目按路径字典序写入");
        assert!(names.contains(&MANIFEST_FILE_NAME.to_owned()));
        for index in 0..archive.len() {
            let entry = archive.by_index(index).unwrap();
            let time = entry.last_modified();
            assert_eq!(
                (
                    time.year(),
                    time.month(),
                    time.day(),
                    time.hour(),
                    time.minute(),
                    time.second()
                ),
                (1980, 1, 1, 0, 0, 0),
                "时间戳必须固定"
            );
        }
    }

    #[test]
    fn parse_space_zip_rejects_future_manifest_and_build_rejects_collisions() {
        let mut manifest = sample_manifest();
        manifest.version = MANIFEST_VERSION + 1;
        let bytes = build_space_zip(&manifest, &[]).unwrap();
        assert!(matches!(
            parse_space_zip(&bytes),
            Err(ImportError::Decode(_))
        ));

        let manifest = sample_manifest();
        let collision = vec![(MANIFEST_FILE_NAME.to_owned(), b"x".to_vec())];
        assert!(matches!(
            build_space_zip(&manifest, &collision),
            Err(ImportError::BadPath(_))
        ));
        let duplicated = vec![
            ("笔记/一.md".to_owned(), b"a".to_vec()),
            ("笔记\\一.md".to_owned(), b"b".to_vec()),
        ];
        assert!(matches!(
            build_space_zip(&manifest, &duplicated),
            Err(ImportError::BadPath(_))
        ));
    }
}
