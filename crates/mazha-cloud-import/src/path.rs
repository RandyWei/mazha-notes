//! 工作区路径归一化、内容哈希与附件 MIME 推断（C3）。
//!
//! 导入路径一律转换为「工作区相对、使用 `/` 分隔」的规范形式；CJK 原样保留，
//! 不做大小写折叠或百分号编码。所有拒绝条件都在入口处判定，后续模块只处理
//! 已经归一化的路径，避免 `..` 逃逸与绝对路径混入写计划。

use sha2::{Digest, Sha256};

use crate::error::ImportError;

/// 把外部输入路径归一化为工作区相对路径。
///
/// `raw` 可以来自 ZIP 条目名、请求 JSON 或目标端已有路径。`\` 统一视为 `/`，
/// 连续的 `/` 与孤立的 `.` 折叠；`..`、绝对路径、Windows 盘符与控制字符一律拒绝。
/// 返回值只含 CJK / ASCII 可见字符与 `/`，可直接用作冲突检测键。
///
/// # Errors
/// 空路径、绝对路径（含 Windows 盘符）、控制字符或含 `..` 段时返回
/// [`ImportError::BadPath`]。
pub fn normalize_path(raw: &str) -> Result<String, ImportError> {
    if raw.is_empty() {
        return Err(ImportError::BadPath("路径不能为空".into()));
    }
    if raw.chars().any(char::is_control) {
        return Err(ImportError::BadPath("路径含控制字符".into()));
    }
    let bytes = raw.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return Err(ImportError::BadPath("路径必须是相对路径".into()));
    }
    // Windows 盘符（含 `C:foo` 这种盘符相对写法）同样视为绝对路径，避免跨盘逃逸。
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ImportError::BadPath("路径不能包含盘符".into()));
    }

    let unified = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in unified.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ImportError::BadPath("路径不能包含 ..".into()));
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Err(ImportError::BadPath("路径没有有效组成部分".into()));
    }
    Ok(parts.join("/"))
}

/// 计算字节内容的 SHA-256 小写十六进制摘要。
///
/// 同时用于附件去重键与无显式 ID 文档的确定性 `doc_uuid`；同样输入必然得到
/// 同样输出，不读取系统时间或随机数。
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for &byte in &digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 根据路径扩展名推断附件 MIME 类型。
///
/// 扩展名不区分大小写；未知扩展名回退到 `application/octet-stream`。`bytes`
/// 仅保留在签名中供调用方复用，不参与嗅探，以保证同一路径的 MIME 恒定。
#[must_use]
pub fn guess_mime(path: &str, bytes: &[u8]) -> String {
    let _ = bytes;
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let mime = match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("css") => "text/css",
        Some("js") => "text/javascript",
        Some("html" | "htm") => "text/html",
        Some("xml") => "application/xml",
        Some("wasm") => "application/wasm",
        Some("zip") => "application/zip",
        Some("mp3") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

/// 判断归一化路径是否按 Markdown 文档处理。
pub(crate) fn is_document_path(path: &str) -> bool {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    matches!(extension.as_deref(), Some("md" | "markdown"))
}

/// 返回归一化路径的父目录；根目录文档返回空串。
pub(crate) fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(index) => &path[..index],
        None => "",
    }
}

/// 判断 Markdown 链接目标是否值得尝试解析为本地附件。
///
/// 协议头（含 `http(s):` / `data:`）、绝对地址、锚点与纯查询串都不参与改写；
/// 控制字符也直接拒绝，避免把异常字节塞进resolve 回调。
pub(crate) fn is_local_link_target(dest: &str) -> bool {
    if dest.is_empty()
        || dest.starts_with('#')
        || dest.starts_with('?')
        || dest.starts_with('/')
        || dest.starts_with('\\')
        || dest.chars().any(char::is_control)
    {
        return false;
    }
    let bytes = dest.as_bytes();
    if bytes[0].is_ascii_alphabetic() {
        let mut index = 1;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric()
                || bytes[index] == b'+'
                || bytes[index] == b'-'
                || bytes[index] == b'.')
        {
            index += 1;
        }
        // 形如 `scheme:...` 的目标一律视作外部链接。
        if index < bytes.len() && bytes[index] == b':' {
            return false;
        }
    }
    true
}

/// 把文档父目录与链接目标拼接为工作区相对路径。
///
/// `target` 中的 `#fragment` 与 `?query` 不参与路径拼接；`..` 按常规回退一段，
/// 但不能越过工作区根目录，否则返回 `None`。返回值已是可直接查附件表的规范路径。
pub(crate) fn resolve_relative(base: &str, target: &str) -> Option<String> {
    let target_path = target.split(['#', '?']).next().unwrap_or(target);
    let mut parts: Vec<&str> = Vec::new();
    if !base.is_empty() {
        parts.extend(
            base.split('/')
                .filter(|part| !part.is_empty() && *part != "."),
        );
    }
    let unified_target = target_path.replace('\\', "/");
    for part in unified_target.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop()?;
        } else {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::{guess_mime, is_document_path, normalize_path, resolve_relative, sha256_hex};

    #[test]
    fn normalize_path_rejects_unsafe_inputs_and_preserves_cjk() {
        assert_eq!(normalize_path("笔记/一 文.md").unwrap(), "笔记/一 文.md");
        assert_eq!(
            normalize_path("a\\b//c/./d.md").unwrap(),
            "a/b/c/d.md",
            "分隔符必须统一为 / 并折叠冗余段"
        );
        for bad in [
            "",
            "../x.md",
            "a/../b.md",
            "/etc/passwd",
            "C:\\tmp\\x.md",
            "a\u{0000}b",
            "a\nb",
            "./",
        ] {
            assert!(normalize_path(bad).is_err(), "{bad:?} 必须被拒绝");
        }
        assert!(is_document_path("笔记/一.MARKDOWN"));
        assert!(!is_document_path("附件/pic.png"));
    }

    #[test]
    fn sha256_hex_is_lowercase_and_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(
            sha256_hex("中文".as_bytes())
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
    }

    #[test]
    fn guess_mime_uses_extension_and_defaults_to_octet_stream() {
        assert_eq!(guess_mime("a/图.PNG", b"ignored"), "image/png");
        assert_eq!(guess_mime("doc.md", b""), "text/markdown");
        assert_eq!(
            guess_mime("unknown.xyz", b"\x00\xff"),
            "application/octet-stream"
        );
        assert_eq!(guess_mime("no-extension", b""), "application/octet-stream");
    }

    #[test]
    fn resolve_relative_handles_parent_segments_without_escaping_root() {
        assert_eq!(
            resolve_relative("笔记/子", "../图.png").as_deref(),
            Some("笔记/图.png")
        );
        assert_eq!(
            resolve_relative("", "图.png#frag").as_deref(),
            Some("图.png")
        );
        assert_eq!(resolve_relative("子", "../../图.png"), None);
    }
}
