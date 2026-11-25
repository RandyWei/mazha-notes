//! 中文搜索的文本匹配与 snippet 生成（D135）。
//!
//! 约定是 Unicode 标量小写后的**子串**匹配，不承诺中文分词；英文字母也按
//! `char::to_lowercase` 折叠（可处理 expansion，如带点大写 I）。所有切片都按
//! `char` 索引进行，绝不在 UTF-8 字节中间截断汉字。

use mazha_cloud_api::SearchScope;

/// 把字符串按 Unicode 标量逐个转小写，供子串匹配使用。
fn folded_string(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// 折叠大小写后判断 `haystack` 是否包含 `query`。
///
/// 空 query 视为命中，用于上层已经过滤空 query 后的内部调用；对外入口负责拒绝空 query。
fn contains_folded(haystack: &str, query: &str) -> bool {
    let needle = folded_string(query);
    if needle.is_empty() {
        return true;
    }
    folded_string(haystack).contains(&needle)
}

/// 在原文 `char` 序列中查找 query 首次出现的位置，返回半开区间 `[start, end)`。
///
/// 折叠后的每个字符都记录其来源字符下标，这样即使某个字符小写后展开成多个标量，
/// 也能把折叠空间里的命中位置安全映射回原文的 char 边界。
fn find_folded_range(chars: &[char], query: &str) -> Option<(usize, usize)> {
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() || chars.len() < needle.len() {
        return None;
    }

    let mut folded = Vec::with_capacity(chars.len());
    let mut origin = Vec::with_capacity(chars.len());
    for (index, ch) in chars.iter().enumerate() {
        for lower in ch.to_lowercase() {
            folded.push(lower);
            origin.push(index);
        }
    }
    if folded.len() < needle.len() {
        return None;
    }

    let pos = folded
        .windows(needle.len())
        .position(|window| window == needle.as_slice())?;
    let last = pos + needle.len() - 1;
    Some((origin[pos], origin[last] + 1))
}

/// 按 char 边界拼装 snippet；省略号也按字符计数，保证总长不超过预算。
fn build_snippet(
    chars: &[char],
    start: usize,
    end: usize,
    prefix_ellipsis: bool,
    suffix_ellipsis: bool,
) -> String {
    let mut out = String::new();
    if prefix_ellipsis {
        out.push('…');
    }
    for ch in &chars[start..end] {
        out.push(*ch);
    }
    if suffix_ellipsis {
        out.push('…');
    }
    out
}

/// 按搜索范围判断一条文档是否命中 query。
///
/// 调用方应已 trim query；这里再次防御空串/纯空白，避免空查询枚举全部文档。
/// `Title` 匹配标题与别名，`Content` 匹配正文，`All` 两者任一命中即可。
pub fn search_text_matches(
    query: &str,
    title: &str,
    aliases: &[String],
    body: &str,
    scope: SearchScope,
) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return false;
    }

    let title_hit =
        contains_folded(title, query) || aliases.iter().any(|alias| contains_folded(alias, query));
    match scope {
        SearchScope::All => title_hit || contains_folded(body, query),
        SearchScope::Title => title_hit,
        SearchScope::Content => contains_folded(body, query),
    }
}

/// 生成命中点附近的字符安全摘要，总字符数（含省略号）不超过 `max_chars`。
///
/// 优先展示首次大小写不敏感命中的上下文，并尽量把剩余预算平均分到命中前后；
/// 找不到命中时取文本开头。原文不超过 `max_chars` 时原样返回。`max_chars == 0`
/// 返回空串。省略号 `…` 占一个字符预算，因此截断时正文最多占 `max_chars - 1`。
pub fn make_snippet(text: &str, query: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }

    let (start, end) = match find_folded_range(&chars, query.trim()) {
        Some((hit_start, hit_end)) => {
            // 两端各预留一个省略号位置；实际若没有截断，预留会自动归还给正文。
            let reserve = usize::from(hit_start > 0) + usize::from(hit_end < chars.len());
            if max_chars <= reserve {
                // 预算只够省略号时，优先标记「前面还有内容」，否则标记尾部截断。
                let prefix = hit_start > 0;
                return build_snippet(&chars, 0, 0, prefix, !prefix);
            }
            let budget = max_chars - reserve;
            if hit_end - hit_start >= budget {
                // 命中本身已经占满预算：从命中起点开始截取，确保摘要仍含关键词。
                (hit_start, hit_start + budget)
            } else {
                // 剩余预算优先平分给前后文；某侧原文不够时不强行填充。
                let remain = budget - (hit_end - hit_start);
                let before = (remain / 2).min(hit_start);
                let after = (remain - before).min(chars.len() - hit_end);
                (hit_start - before, hit_end + after)
            }
        }
        None => (0, max_chars - 1),
    };

    build_snippet(&chars, start, end, start > 0, end < chars.len())
}

#[cfg(test)]
mod tests {
    use super::{make_snippet, search_text_matches};
    use mazha_cloud_api::SearchScope;

    /// 辅助构造别名列表。
    fn aliases(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// Title 范围应匹配标题与别名，但不能因为正文命中而返回 true。
    #[test]
    fn 标题范围匹配标题与别名() {
        let aliases = aliases(&["别名 甲"]);
        assert!(search_text_matches(
            "笔记",
            "我的笔记",
            &aliases,
            "无关正文",
            SearchScope::Title
        ));
        assert!(search_text_matches(
            "甲",
            "无关标题",
            &aliases,
            "无关正文",
            SearchScope::Title
        ));
        assert!(!search_text_matches(
            "正文",
            "我的笔记",
            &aliases,
            "正文命中",
            SearchScope::Title
        ));
    }

    /// Content 范围只看正文，标题/别名命中不算。
    #[test]
    fn 正文范围只匹配正文() {
        let aliases = aliases(&["别名 甲"]);
        assert!(search_text_matches(
            "正文",
            "无关标题",
            &aliases,
            "这里是正文",
            SearchScope::Content
        ));
        assert!(!search_text_matches(
            "笔记",
            "我的笔记",
            &aliases,
            "无关正文",
            SearchScope::Content
        ));
    }

    /// All 范围任一字段命中即可，且中文子串无需分词。
    #[test]
    fn 全部范围覆盖标题别名与正文() {
        let aliases = aliases(&["别名 甲"]);
        assert!(search_text_matches(
            "笔记管理",
            "我的笔记管理手册",
            &aliases,
            "无关正文",
            SearchScope::All
        ));
        assert!(search_text_matches(
            "甲",
            "无关标题",
            &aliases,
            "无关正文",
            SearchScope::All
        ));
        assert!(search_text_matches(
            "日本語",
            "无关标题",
            &aliases,
            "正文里有日本語",
            SearchScope::All
        ));
    }

    /// 空 query 或纯空白 query 必须返回 false，避免返回全库文档。
    #[test]
    fn 空查询不命中任何范围() {
        let aliases = aliases(&["别名"]);
        for query in ["", "   ", "\t\n"] {
            for scope in [SearchScope::All, SearchScope::Title, SearchScope::Content] {
                assert!(!search_text_matches(query, "标题", &aliases, "正文", scope));
            }
        }
    }

    /// 大小写折叠应对 ASCII 生效，中文不受影响。
    #[test]
    fn 大小写不敏感匹配() {
        let aliases = aliases(&[]);
        assert!(search_text_matches(
            "RUST",
            "rust 笔记",
            &aliases,
            "无关正文",
            SearchScope::All
        ));
        assert!(search_text_matches(
            "码札",
            "Mazha 笔记",
            &aliases,
            "码札正文",
            SearchScope::All
        ));
    }

    /// snippet 按 char 切片，中文不会被截成半个字，字符数包含省略号。
    #[test]
    fn 摘要不切半个汉字且总长受控() {
        let text = "前缀一二三四五六七八九十后缀";
        let snippet = make_snippet(text, "七八", 6);
        assert!(snippet.contains("七八"), "摘要应包含命中词：{snippet}");
        assert_eq!(snippet.chars().count(), 6, "摘要字符数超限：{snippet}");
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
    }

    /// 未命中时返回开头片段，超长时尾部省略号也占预算。
    #[test]
    fn 未命中时返回开头片段() {
        let text = "甲乙丙丁戊己庚辛壬癸";
        let snippet = make_snippet(text, "不存在", 5);
        assert_eq!(snippet, "甲乙丙丁…");
        assert_eq!(snippet.chars().count(), 5);
    }

    /// 原文不超预算时原样返回；零预算返回空串。
    #[test]
    fn 短文本与零预算摘要() {
        assert_eq!(make_snippet("码札笔记", "笔记", 10), "码札笔记");
        assert_eq!(make_snippet("码札笔记", "笔记", 0), "");
    }

    /// 英文大小写混排时也能找到命中点并受字符预算约束。
    #[test]
    fn 英文大小写命中摘要() {
        let snippet = make_snippet("alpha Bravo charlie delta", "BRAVO", 12);
        assert!(snippet.contains("Bravo"), "摘要应保留原文大小写：{snippet}");
        assert!(snippet.chars().count() <= 12);
    }
}
