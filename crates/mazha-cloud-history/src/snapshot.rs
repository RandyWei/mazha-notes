//! 历史快照字节的编解码（D135）。
//!
//! 冻结格式只有两段：4 字节 ASCII magic + 合并后正文的 UTF-8 字节。不存 CRDT 帧，
//! 恢复时由上层用 `CrdtDoc::from_text` 重建正文；本模块不触碰任何存储或网络。

use crate::HistoryError;

/// 快照载荷的 ASCII magic，对应格式版本 1（纯文本快照）。
pub const SNAPSHOT_MAGIC: &[u8; 4] = b"MZR1";

/// 把合并后的正文编码为快照字节：`MZR1` + 正文 UTF-8。
///
/// 即使 `text` 为空也照常编码；解码端会拒绝空载荷，避免把截断快照恢复成空文档。
pub fn encode_snapshot(text: &str) -> Vec<u8> {
    // 预分配精确容量，避免多次扩容；magic 固定 4 字节，正文按 UTF-8 原样写入。
    let mut bytes = Vec::with_capacity(SNAPSHOT_MAGIC.len() + text.len());
    bytes.extend_from_slice(SNAPSHOT_MAGIC);
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// 校验并解码快照字节，返回原始正文。
///
/// 依次拒绝：长度不足 4、magic 不匹配、只有 magic 没有正文、正文不是合法 UTF-8。
/// 长度与 magic 先于 UTF-8 检查，能把错误原因稳定地区分给调用方。
///
/// # Errors
///
/// magic 不匹配、载荷为空或正文不是合法 UTF-8 时返回 [`HistoryError::BadSnapshot`]。
pub fn decode_snapshot(bytes: &[u8]) -> Result<String, HistoryError> {
    if bytes.len() < SNAPSHOT_MAGIC.len() || &bytes[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err(HistoryError::BadSnapshot(
            "magic 不匹配，需要 MZR1 前缀".to_owned(),
        ));
    }

    // 空载荷在服务端通常意味着写入被截断，不能静默恢复成空文档。
    let payload = &bytes[SNAPSHOT_MAGIC.len()..];
    if payload.is_empty() {
        return Err(HistoryError::BadSnapshot("快照载荷为空".to_owned()));
    }

    // 用 UTF-8 校验而不是 String::from_utf8_lossy，损坏字节必须报错而非替换成乱码。
    std::str::from_utf8(payload)
        .map(str::to_owned)
        .map_err(|err| HistoryError::BadSnapshot(format!("正文不是合法 UTF-8：{err}")))
}

#[cfg(test)]
mod tests {
    use super::{SNAPSHOT_MAGIC, decode_snapshot, encode_snapshot};

    /// ASCII 正文往返后应还原原文，且前缀严格等于冻结 magic。
    #[test]
    fn ascii正文往返保持magic() {
        let bytes = encode_snapshot("hello mazha");
        assert_eq!(&bytes[..4], SNAPSHOT_MAGIC);
        assert_eq!(decode_snapshot(&bytes).unwrap(), "hello mazha");
    }

    /// 中文与 CRLF 换行必须按 UTF-8 原样往返，不能把 CRLF 改写为 LF。
    #[test]
    fn 中文与换行往返不丢字节() {
        let text = "标题：码札\r\n正文：第一行\r\n第二行：日本語 ✅\r\n";
        let bytes = encode_snapshot(text);
        assert_eq!(&bytes[4..], text.as_bytes());
        assert_eq!(decode_snapshot(&bytes).unwrap(), text);
    }

    /// magic 错误或长度不足都应报快照格式错误。
    #[test]
    fn 拒绝错误或过短的magic() {
        for bytes in [b"BAD1abc".as_slice(), b"MZR".as_slice(), b"".as_slice()] {
            let err = decode_snapshot(bytes).unwrap_err();
            assert!(err.to_string().contains("magic"), "错误文案：{err}");
        }
    }

    /// 非空 magic 但没有载荷属于截断快照，必须拒绝。
    #[test]
    fn 拒绝空载荷快照() {
        let err = decode_snapshot(SNAPSHOT_MAGIC).unwrap_err();
        assert!(err.to_string().contains("载荷为空"), "错误文案：{err}");
    }

    /// 非法 UTF-8 字节必须报错，不能替换成 U+FFFD 后返回。
    #[test]
    fn 拒绝非法编码正文() {
        let mut bytes = SNAPSHOT_MAGIC.to_vec();
        bytes.extend_from_slice(&[0xE4, 0xBD, 0xA0, 0xFF]);
        let err = decode_snapshot(&bytes).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "错误文案：{err}");
    }
}
