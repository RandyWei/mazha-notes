//! 云内容协议的 wire 层约束与辅助函数（CLOUD-SPEC §5.1 / §5.2，D132 冻结）。
//!
//! 本模块只做纯计算：状态向量的 URL 安全编码、帧批次的结构校验与实体标签计算。
//! 不解释 Yjs 帧（由 `mazha-crdt` 负责），不访问网络、磁盘或 async runtime。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};

use crate::error::CloudApiError;

/// 单次内容提交允许的最大帧数。
pub const MAX_CONTENT_FRAMES: usize = 64;

/// 单帧允许的最大字节数（1 MiB）。
pub const MAX_CONTENT_FRAME_BYTES: usize = 1024 * 1024;

/// `since` 状态向量允许的最大字节数（1 MiB）。
pub const MAX_STATE_VECTOR_BYTES: usize = 1024 * 1024;

/// 1 MiB 状态向量编码成 base64url 无填充字符串后的最大长度。
///
/// 用于在解码前挡住超长输入，避免为明显超限的请求分配大块内存。
const MAX_STATE_VECTOR_PARAM_LEN: usize = MAX_STATE_VECTOR_BYTES / 3 * 4 + 4;

/// 小写十六进制字符表，用于 etag 的定长编码。
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 把状态向量字节编码为 base64url **无填充**字符串，供 `?since=` 查询参数使用。
///
/// 空切片返回空串（协议中空串等价于全量拉取）。
#[must_use]
pub fn encode_state_vector_param(sv: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(sv)
}

/// 解码 `?since=` 查询参数中的 base64url 无填充字符串。
///
/// 空串返回空 vec（全量拉取）；非法 base64 或解码后超过
/// [`MAX_STATE_VECTOR_BYTES`] 均返回 [`CloudApiError::BadRequest`]。
///
/// # Errors
/// 输入不是合法的 base64url 无填充字符串，或状态向量超过 1 MiB 时返回 400。
pub fn decode_state_vector_param(raw: &str) -> Result<Vec<u8>, CloudApiError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    // base64 解码会先分配结果缓冲区，因此先在编码长度上做一次廉价拦截。
    if raw.len() > MAX_STATE_VECTOR_PARAM_LEN {
        return Err(CloudApiError::BadRequest(format!(
            "since 状态向量超过 {MAX_STATE_VECTOR_BYTES} 字节上限"
        )));
    }
    let sv = URL_SAFE_NO_PAD.decode(raw).map_err(|_| {
        CloudApiError::BadRequest("since 状态向量不是合法的 base64url 无填充字符串".to_owned())
    })?;
    validate_state_vector(&sv).map_err(|_| {
        CloudApiError::BadRequest(format!(
            "since 状态向量超过 {MAX_STATE_VECTOR_BYTES} 字节上限"
        ))
    })?;
    Ok(sv)
}

/// 校验一次内容提交的帧批次结构。
///
/// 批次必须非空且不超过 [`MAX_CONTENT_FRAMES`] 帧；每帧必须非空且不超过
/// [`MAX_CONTENT_FRAME_BYTES`]。这里是第一阶段结构校验，Yjs 解码属于服务端职责。
///
/// # Errors
/// 空批次、空帧、帧数超限返回 400；单帧大小超限返回 413。
pub fn validate_content_frames(frames: &[Vec<u8>]) -> Result<(), CloudApiError> {
    if frames.is_empty() {
        return Err(CloudApiError::BadRequest("内容批次不能为空".to_owned()));
    }
    if frames.len() > MAX_CONTENT_FRAMES {
        return Err(CloudApiError::BadRequest(format!(
            "内容批次不能超过 {MAX_CONTENT_FRAMES} 帧，当前 {} 帧",
            frames.len()
        )));
    }
    for (index, frame) in frames.iter().enumerate() {
        if frame.is_empty() {
            return Err(CloudApiError::BadRequest(format!(
                "第 {} 帧为空，内容帧不能为空",
                index + 1
            )));
        }
        if frame.len() > MAX_CONTENT_FRAME_BYTES {
            return Err(CloudApiError::PayloadTooLarge(format!(
                "第 {} 帧 {} 字节，超过单帧 {MAX_CONTENT_FRAME_BYTES} 字节上限",
                index + 1,
                frame.len()
            )));
        }
    }
    Ok(())
}

/// 校验状态向量字节长度不超过 [`MAX_STATE_VECTOR_BYTES`]。
///
/// # Errors
/// 超过 1 MiB 时返回 413。
pub fn validate_state_vector(sv: &[u8]) -> Result<(), CloudApiError> {
    if sv.len() > MAX_STATE_VECTOR_BYTES {
        return Err(CloudApiError::PayloadTooLarge(format!(
            "状态向量 {} 字节，超过 {MAX_STATE_VECTOR_BYTES} 字节上限",
            sv.len()
        )));
    }
    Ok(())
}

/// 把长度以 8 字节大端写入哈希器。
///
/// 用固定宽度前缀划界，避免「短帧+长帧」与「长帧+短帧」拼成同一字节流；
/// `usize` 超过 `u64` 的平台上钳到 `u64::MAX`（实际上不可达，但避免截断）。
fn feed_len(hasher: &mut Sha256, len: usize) {
    let len = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(len.to_be_bytes());
}

/// 依次喂入一个带长度前缀的字节块。
fn feed_chunk(hasher: &mut Sha256, bytes: &[u8]) {
    feed_len(hasher, bytes.len());
    hasher.update(bytes);
}

/// 计算正文的 SHA-256 弱标签，格式为 `W/"<64 位小写 hex>"`。
///
/// 输入顺序固定为：状态向量、帧数、按提交顺序排列的每帧字节；每段都带长度前缀，
/// 因此状态向量或帧序列（含顺序）任一变化都会得到不同的 etag，同输入则确定一致。
#[must_use]
pub fn content_etag(state_vector: &[u8], all_frames: &[Vec<u8>]) -> String {
    let mut hasher = Sha256::new();
    feed_chunk(&mut hasher, state_vector);
    feed_len(&mut hasher, all_frames.len());
    for frame in all_frames {
        feed_chunk(&mut hasher, frame);
    }
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(64);
    for byte in &digest {
        // 高/低 4 位分别查表，避免额外依赖 hex crate，也保证输出恒为小写。
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    format!("W/\"{hex}\"")
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_CONTENT_FRAME_BYTES, MAX_CONTENT_FRAMES, MAX_STATE_VECTOR_BYTES, content_etag,
        decode_state_vector_param, encode_state_vector_param, validate_content_frames,
        validate_state_vector,
    };
    use crate::error::CloudApiError;

    fn frames(values: &[&[u8]]) -> Vec<Vec<u8>> {
        values.iter().map(|v| v.to_vec()).collect()
    }

    fn assert_bad_request(err: &CloudApiError, keyword: &str) {
        assert_eq!(err.status_code(), 400, "应返回 400：{err}");
        assert!(
            err.to_string().contains(keyword),
            "错误文案缺少 {keyword}：{err}"
        );
    }

    #[test]
    fn state_vector_param_roundtrip_covers_binary_cjk_and_empty() {
        assert_eq!(encode_state_vector_param(&[]), "");
        assert_eq!(decode_state_vector_param("").unwrap(), Vec::<u8>::new());

        let cjk = "状态向量-中文-Yjs🀄".as_bytes().to_vec();
        let encoded = encode_state_vector_param(&cjk);
        assert!(!encoded.contains('='), "base64url 必须无填充");
        assert!(!encoded.contains('+'));
        assert!(!encoded.contains('/'));
        assert_eq!(decode_state_vector_param(&encoded).unwrap(), cjk);

        let binary = vec![0, 1, 2, 0x7f, 0x80, 0xff, 0xfe];
        let encoded = encode_state_vector_param(&binary);
        assert_eq!(decode_state_vector_param(&encoded).unwrap(), binary);
    }

    #[test]
    fn decode_state_vector_param_rejects_invalid_and_oversize_inputs() {
        for raw in ["@@@", "AA=", "a b", "===="] {
            let err = decode_state_vector_param(raw).unwrap_err();
            assert_bad_request(&err, "since 状态向量");
        }

        let too_long = vec![0x5a; MAX_STATE_VECTOR_BYTES + 1];
        let err = decode_state_vector_param(&encode_state_vector_param(&too_long)).unwrap_err();
        assert_bad_request(&err, "since 状态向量");

        // 远超过 1 MiB 的编码串应在解码前就被拦截。
        let huge_raw = "A".repeat(MAX_STATE_VECTOR_BYTES * 2);
        assert_bad_request(
            &decode_state_vector_param(&huge_raw).unwrap_err(),
            "since 状态向量",
        );
    }

    #[test]
    fn validate_content_frames_accepts_legal_and_boundary_batches() {
        validate_content_frames(&frames(&[b"frame-a", "帧-b".as_bytes()])).unwrap();

        let max_count = vec![vec![1]; MAX_CONTENT_FRAMES];
        validate_content_frames(&max_count).unwrap();

        let max_size = vec![vec![0xab; MAX_CONTENT_FRAME_BYTES]];
        validate_content_frames(&max_size).unwrap();
    }

    #[test]
    fn validate_content_frames_rejects_empty_count_empty_frame_and_oversize() {
        assert_eq!(validate_content_frames(&[]).unwrap_err().status_code(), 400);

        let too_many = vec![vec![1]; MAX_CONTENT_FRAMES + 1];
        assert_bad_request(&validate_content_frames(&too_many).unwrap_err(), "帧");

        assert_bad_request(
            &validate_content_frames(&frames(&[b"ok", b""])).unwrap_err(),
            "为空",
        );

        let oversized = vec![vec![1; MAX_CONTENT_FRAME_BYTES + 1]];
        let err = validate_content_frames(&oversized).unwrap_err();
        assert_eq!(err.status_code(), 413, "单帧超限应返回 413：{err}");
    }

    #[test]
    fn validate_state_vector_enforces_size_limit() {
        validate_state_vector(&[]).unwrap();
        validate_state_vector(&vec![7; MAX_STATE_VECTOR_BYTES]).unwrap();

        let err = validate_state_vector(&vec![7; MAX_STATE_VECTOR_BYTES + 1]).unwrap_err();
        assert_eq!(err.status_code(), 413, "状态向量超限应返回 413：{err}");
    }

    fn assert_weak_tag_format(tag: &str) {
        assert!(
            tag.starts_with("W/\"") && tag.ends_with('"'),
            "标签格式错误：{tag}"
        );
        let hex = &tag[3..tag.len() - 1];
        assert_eq!(hex.len(), 64, "SHA-256 十六进制应为 64 位：{tag}");
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "十六进制必须小写：{tag}"
        );
    }

    #[test]
    fn content_etag_is_deterministic_and_sensitive_to_all_inputs() {
        let sv = "状态向量".as_bytes().to_vec();
        let body = frames(&[b"frame-1", "帧-2".as_bytes()]);
        let base = content_etag(&sv, &body);
        assert_weak_tag_format(&base);
        assert_eq!(base, content_etag(&sv, &body), "同输入必须得到同一 etag");

        // 状态向量、帧内容、帧顺序与帧数量任一变化都必须改变 etag。
        assert_ne!(base, content_etag("另一个状态向量".as_bytes(), &body));
        assert_ne!(
            base,
            content_etag(&sv, &frames(&[b"frame-1", "帧-3".as_bytes()]))
        );
        assert_ne!(
            base,
            content_etag(&sv, &frames(&["帧-2".as_bytes(), b"frame-1"]))
        );
        assert_ne!(base, content_etag(&sv, &frames(&[b"frame-1"])));
        assert_ne!(base, content_etag(&sv, &[]));
    }
}
