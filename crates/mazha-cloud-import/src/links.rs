//! Markdown 资源链接改写（C3）。
//!
//! 扫描器只在行内 `![alt](dest)` / `[text](dest)` 的目标区间调用回调，
//! 并把回调返回值逐字节拼回原文。YAML front-matter、围栏代码块、行内代码、
//! wiki-link、转义括号与链接标题都不参与改写，CJK 与 CRLF 原样保留；
//! 外部协议、绝对地址与锚点连回调都不会进入。

use crate::path::is_local_link_target;

/// 改写 Markdown 链接目标；`resolve` 返回 `Some` 时才替换对应 dest。
///
/// `resolve` 收到的 dest 已去掉 `<` / `>` 包裹，但仍保留查询串，便于调用方
/// 自行决定是否按路径查找附件。外部协议、绝对地址与 `#` 锚点在扫描阶段即跳过。
pub fn rewrite_asset_links(source: &str, resolve: impl Fn(&str) -> Option<String>) -> String {
    let (rewritten, _) = rewrite_links(source, |dest| resolve(dest).map(|value| (value, ())));
    rewritten
}

/// 内部通用改写器：除改写后的文本外，还按出现顺序返回每次命中的附带值。
///
/// 导入计划用它收集「文档引用了哪些附件」，同时仍然复用同一套边界判定逻辑，
/// 避免链接扫描与引用统计对同一段文本得出不同结论。
pub(crate) fn rewrite_links<T>(
    source: &str,
    resolve: impl Fn(&str) -> Option<(String, T)>,
) -> (String, Vec<T>) {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut hits = Vec::new();
    let front_end = front_matter_end(bytes);
    let mut copied_until = front_end;
    out.push_str(&source[..front_end]);
    let mut index = front_end;

    while index < bytes.len() {
        // 代码块不是 Markdown 链接，整段跳过，避免把示例代码里的括号误判为链接。
        if is_line_start(bytes, index) && fence_info(bytes, index).is_some() {
            index = fence_end(bytes, index);
            continue;
        }
        if bytes[index] == b'`'
            && let Some(end) = inline_code_end(bytes, index)
        {
            index = end;
            continue;
        }

        let bracket = if bytes[index] == b'[' {
            index
        } else if bytes[index] == b'!' && bytes.get(index + 1) == Some(&b'[') {
            index + 1
        } else {
            index += 1;
            continue;
        };
        if is_escaped(bytes, bracket) {
            index += 1;
            continue;
        }
        let Some(close_bracket) = matching_bracket(bytes, bracket) else {
            index += 1;
            continue;
        };
        if bytes.get(close_bracket + 1) != Some(&b'(') {
            index += 1;
            continue;
        }
        let Some((replace_start, dest_start, dest_end, replace_end, close_paren)) =
            parse_destination(bytes, close_bracket + 1)
        else {
            index += 1;
            continue;
        };

        let dest = &source[dest_start..dest_end];
        // 外部协议、绝对地址与锚点即使回调愿意改写也必须保持原文，避免误伤。
        if !is_local_link_target(dest) {
            index = close_paren + 1;
            continue;
        }
        let Some((replacement, hit)) = resolve(dest) else {
            index = close_paren + 1;
            continue;
        };
        // 仅替换 dest（尖括号写法连 `<` / `>` 一起替换）；标题、右括号、空白与
        // 后续正文都留在原文里，替换值直接成为新的链接目标。
        out.push_str(&source[copied_until..replace_start]);
        out.push_str(&replacement);
        copied_until = replace_end;
        hits.push(hit);
        index = close_paren + 1;
    }
    out.push_str(&source[copied_until..]);
    (out, hits)
}

/// 判断字节位置是否处于行首（CRLF 以 `\n` 为准）。
fn is_line_start(bytes: &[u8], index: usize) -> bool {
    index == 0 || bytes[index - 1] == b'\n'
}

/// 返回包含末尾换行的整行区间终点。
fn line_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

/// 去掉一行两端的空白与换行，便于比较 front-matter / 围栏标记。
fn trim_line(line: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = line.len();
    while start < end && matches!(line[start], b' ' | b'\t' | b'\r' | b'\n') {
        start += 1;
    }
    while end > start && matches!(line[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
        end -= 1;
    }
    &line[start..end]
}

/// 返回 YAML front-matter 结束后的字节位置；没有闭合标记时返回 0。
fn front_matter_end(bytes: &[u8]) -> usize {
    let delimiter_len = if bytes.starts_with(b"---\r\n") {
        b"---\r\n".len()
    } else if bytes.starts_with(b"---\n") {
        b"---\n".len()
    } else {
        return 0;
    };
    let mut cursor = delimiter_len;
    while cursor < bytes.len() {
        let end = line_end(bytes, cursor);
        let line = trim_line(&bytes[cursor..end]);
        if line == b"---".as_slice() || line == b"...".as_slice() {
            return end;
        }
        cursor = end;
    }
    0
}

/// 解析围栏代码块开头，返回围栏字符与最小长度（至少三个）。
fn fence_info(bytes: &[u8], start: usize) -> Option<(u8, usize)> {
    let marker = *bytes.get(start)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut count = 0;
    while bytes.get(start + count) == Some(&marker) {
        count += 1;
    }
    if count >= 3 {
        Some((marker, count))
    } else {
        None
    }
}

/// 找到与开头匹配的围栏结束行，返回其后的字节位置。
fn fence_end(bytes: &[u8], start: usize) -> usize {
    let Some((marker, min_len)) = fence_info(bytes, start) else {
        return start + 1;
    };
    let mut cursor = line_end(bytes, start);
    while cursor < bytes.len() {
        let line_start = cursor;
        let end = line_end(bytes, line_start);
        let line = &bytes[line_start..end];
        let mut index = 0;
        while index < line.len() && matches!(line[index], b' ' | b'\t') {
            index += 1;
        }
        if index < line.len() && line[index] == marker {
            let mut count = 0;
            while index + count < line.len() && line[index + count] == marker {
                count += 1;
            }
            if count >= min_len {
                let mut tail = index + count;
                while tail < line.len() && matches!(line[tail], b' ' | b'\t' | b'\r') {
                    tail += 1;
                }
                if tail == line.len() {
                    return end;
                }
            }
        }
        cursor = end;
    }
    bytes.len()
}

/// 统计从 `start` 开始的连续反引号数量。
fn backtick_run(bytes: &[u8], start: usize) -> usize {
    let mut count = 0;
    while bytes.get(start + count) == Some(&b'`') {
        count += 1;
    }
    count
}

/// 找到与 opening run 等长的闭合反引号，返回其后的字节位置。
fn inline_code_end(bytes: &[u8], start: usize) -> Option<usize> {
    let run = backtick_run(bytes, start);
    let mut index = start + run;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let closing = backtick_run(bytes, index);
            if closing == run {
                return Some(index + closing);
            }
            index += closing;
        } else if bytes[index] == b'\\' {
            index = (index + 2).min(bytes.len());
        } else {
            index += 1;
        }
    }
    None
}

/// 判断字节位置前的反引号 / 方括号是否被奇数个反斜杠转义。
fn is_escaped(bytes: &[u8], index: usize) -> bool {
    let mut count = 0;
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        count += 1;
        cursor -= 1;
    }
    count % 2 == 1
}

/// 找到与 `open` 配对的 `]`，支持嵌套方括号与反斜杠转义。
fn matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = (index + 2).min(bytes.len()),
            b'[' => {
                depth += 1;
                index += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// 是否为 Markdown 目标与标题之间的空白字符。
fn is_ascii_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
}

/// 解析 `(` 之后的目标区间与右括号位置，保留标题原文。
///
/// 返回 `(替换起点, 回调可见的 dest 起点, dest 终点, 替换终点, 右括号位置)`；
/// 尖括号写法把 `<` / `>` 一并纳入替换区间，回调仍只看到去掉括号的目标。
fn parse_destination(bytes: &[u8], open: usize) -> Option<(usize, usize, usize, usize, usize)> {
    let mut index = open + 1;
    let (replace_start, start, end, replace_end);
    if bytes.get(index) == Some(&b'<') {
        replace_start = index;
        index += 1;
        start = index;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                index = (index + 2).min(bytes.len());
            } else if bytes[index] == b'>' {
                break;
            } else {
                index += 1;
            }
        }
        if bytes.get(index) != Some(&b'>') {
            return None;
        }
        end = index;
        index += 1;
        replace_end = index;
    } else {
        replace_start = index;
        start = index;
        while index < bytes.len() && !is_ascii_space(bytes[index]) && bytes[index] != b')' {
            if bytes[index] == b'\\' {
                index = (index + 2).min(bytes.len());
            } else {
                index += 1;
            }
        }
        end = index;
        replace_end = index;
    }
    let close = find_close_paren(bytes, index)?;
    Some((replace_start, start, end, replace_end, close))
}

/// 跳过可选标题并定位右括号；标题中的括号按引号 / 嵌套深度处理。
fn find_close_paren(bytes: &[u8], mut index: usize) -> Option<usize> {
    while index < bytes.len() && is_ascii_space(bytes[index]) {
        index += 1;
    }
    match bytes.get(index).copied() {
        Some(b')') => return Some(index),
        Some(quote @ (b'"' | b'\'')) => {
            index += 1;
            while index < bytes.len() {
                if bytes[index] == b'\\' {
                    index = (index + 2).min(bytes.len());
                    continue;
                }
                if bytes[index] == quote {
                    index += 1;
                    break;
                }
                index += 1;
            }
        }
        Some(b'(') => {
            let mut depth = 1usize;
            index += 1;
            while index < bytes.len() && depth > 0 {
                if bytes[index] == b'\\' {
                    index = (index + 2).min(bytes.len());
                    continue;
                }
                if bytes[index] == b'(' {
                    depth += 1;
                } else if bytes[index] == b')' {
                    depth -= 1;
                }
                index += 1;
            }
            if depth != 0 {
                return None;
            }
        }
        _ => return None,
    }
    while index < bytes.len() && is_ascii_space(bytes[index]) {
        index += 1;
    }
    if bytes.get(index) == Some(&b')') {
        Some(index)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::rewrite_asset_links;

    /// 非引用部分（含 CJK、CRLF、front-matter、wiki-link、代码）必须逐字节不变。
    #[test]
    fn rewrite_asset_links_preserves_unrelated_bytes_and_nonlocal_targets() {
        let source = concat!(
            "---\r\n",
            "title: \"中文标题\"\r\n",
            "links: \"[front](图片.png)\"\r\n",
            "---\r\n",
            "# 标题 🀄\r\n",
            "\r\n",
            "![图片](图片/一.png)\r\n",
            "[文档](子目录/二.md)\r\n",
            "[外部](https://example.com/x.png)\r\n",
            "![数据](data:image/png;base64,AAAA)\r\n",
            "[锚点](#章节)\r\n",
            "wiki: [[另一篇]]\r\n",
            "code: `![不改写](图片.png)`\r\n",
        );
        let seen = RefCell::new(Vec::new());
        let rewritten = rewrite_asset_links(source, |dest| {
            seen.borrow_mut().push(dest.to_owned());
            match dest {
                "图片/一.png" => Some("/assets/hash-one".into()),
                "子目录/二.md" => Some("/assets/hash-two".into()),
                _ => None,
            }
        });
        assert_eq!(
            seen.borrow().as_slice(),
            ["图片/一.png", "子目录/二.md"],
            "front-matter、行内代码、外部协议与锚点都不得进入回调"
        );
        assert!(rewritten.contains("![图片](/assets/hash-one)\r\n"));
        assert!(rewritten.contains("[文档](/assets/hash-two)\r\n"));
        assert!(rewritten.contains("[外部](https://example.com/x.png)\r\n"));
        assert!(rewritten.contains("![数据](data:image/png;base64,AAAA)\r\n"));
        assert!(rewritten.contains("[锚点](#章节)\r\n"));
        assert!(rewritten.contains("wiki: [[另一篇]]\r\n"));
        assert!(rewritten.contains("code: `![不改写](图片.png)`\r\n"));
        assert!(rewritten.starts_with(&source[..source.find("# 标题").unwrap()]));
        assert_eq!(
            rewritten.matches("\r\n").count(),
            source.matches("\r\n").count()
        );
    }

    /// 尖括号目标整体替换为新 dest，链接标题与尾随正文原文保留。
    #[test]
    fn rewrite_asset_links_keeps_angle_and_title_suffix() {
        let source = "![图](<图片 一.png> \"标题 (一)\") 尾";
        let rewritten = rewrite_asset_links(source, |dest| {
            assert_eq!(dest, "图片 一.png");
            Some("/assets/hash".into())
        });
        assert_eq!(rewritten, "![图](/assets/hash \"标题 (一)\") 尾");
    }
}
