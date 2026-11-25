//! 分享页的纯 HTML 渲染与净化（D134 / `docs/CLOUD-SPEC.md` §6.1）。
//!
//! 这里是服务端只读页的安全边界：`mazha-export::to_html` 会把 Markdown 里的原始
//! HTML 块原样透传，D56 的标签白名单只是基础，最终片段必须先经 [`sanitize_share_html`]
//! 的严格白名单净化，再由本模块拼装成无脚本的完整 HTML5 文档。响应头由 HTTP 层
//! 统一设置（严格 CSP / noindex / no-store），本模块的 `<meta http-equiv>` 只是纵深防御。

use ammonia::Builder as SanitizerBuilder;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// 分享页的严格内容安全策略（响应头主防线，页面内 `<meta>` 为补充）。
///
/// 禁止脚本、外链样式、iframe/object、表单外提交与任意网络连接；只允许内联样式
/// （`mazha-export::DEFAULT_CSS`）和同源或 data: 图片（数学公式 SVG）。
pub const SHARE_CSP: &str = "default-src 'none'; base-uri 'none'; form-action 'self'; \
                            frame-ancestors 'none'; object-src 'none'; script-src 'none'; \
                            style-src 'unsafe-inline'; img-src 'self' data:; font-src 'none'; \
                            connect-src 'none'";

/// 二次收紧：剥掉净化结果里的 `data:` 链接，只保留图片的 `data:` 来源。
///
/// ammonia 的 `url_schemes` 对 `href`/`src` 一视同仁，但本页只有数学公式的
/// `<img src="data:image/svg+xml;base64,…">` 需要 `data:`；链接若导航到 `data:`
/// 文档会脱离本页 CSP，属于潜在脚本入口。`builder.clean` 的输出由 ammonia 规范化为
/// `href="…"`（引号成对且内部引号已转义），因此这里按该形状扫描并移除整个属性；
/// 遇到未闭合属性则保守保留原文，不猜修改造 HTML。
fn strip_data_hrefs(html: &str) -> String {
    const NEEDLE: &str = "href=\"";
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;

    while let Some(relative) = html[cursor..].find(NEEDLE) {
        let attr_start = cursor + relative;
        let value_start = attr_start + NEEDLE.len();
        let Some(value_end_relative) = html[value_start..].find('"') else {
            // 净化器不应产生未闭合属性；保守保留剩余内容，避免在安全边界上做猜测性重写。
            out.push_str(&html[cursor..]);
            return out;
        };
        let value_end = value_start + value_end_relative;
        out.push_str(&html[cursor..attr_start]);
        if !html[value_start..value_end]
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("data:")
        {
            // 非 data: 链接原样保留（ammonia 已确保 href 与 rel 安全）。
            out.push_str(&html[attr_start..=value_end]);
        }
        cursor = value_end + 1;
    }

    out.push_str(&html[cursor..]);
    out
}

/// 把文本按 HTML 文本/属性上下文转义（仅处理 `& < > "`，顺序保证 `&` 先转义）。
fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 用严格白名单净化 HTML 片段，返回可安全嵌入分享页 `<body>` 的 HTML 字符串。
///
/// 参数 `html` 可以是 `mazha-export::to_html` 的结果，也可以直接来自用户的原始
/// HTML 块；返回值只含排版标签及极少量安全属性。
///
/// # 安全边界
/// - 标签只允许段落/标题/强调/列表/表格/链接/图片/数学与脚注容器等排版标签；
///   `script`/`style`/`iframe`/`form` 及一切未知标签一律剥离，事件处理器（`on*`）
///   因不在属性白名单内被丢弃。
/// - 仅 `div`/`section`/`span`/`code` 可带 `class`（保留数学/脚注/提示块 CSS），
///   `a` 仅可带 `href`，`img` 仅可带 `src`/`alt`；主动清空 ammonia 的其它默认属性。
/// - URL scheme 恰好限定为 `http`/`https`/`mailto`/`data`（相对路径由 ammonia 原生
///   支持，不依赖 scheme）；`javascript:` 等危险链接属性会被剥离。
/// - 所有链接强制 `rel="noopener noreferrer"`，避免反向标签与窗口引用泄露。
pub fn sanitize_share_html(html: &str) -> String {
    let mut builder = SanitizerBuilder::empty();
    builder
        .add_tags([
            "p",
            "br",
            "hr",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "strong",
            "em",
            "del",
            "code",
            "pre",
            "blockquote",
            "ul",
            "ol",
            "li",
            "a",
            "img",
            "table",
            "thead",
            "tbody",
            "tr",
            "th",
            "td",
            "section",
            "div",
            "span",
            "sup",
            "sub",
        ])
        // 从空白名单起步：清掉 ammonia 默认的 lang/title 与表格对齐等属性，
        // 避免白名单之外还有隐式放行通道。
        .generic_attributes(HashSet::new())
        .tag_attributes(HashMap::new())
        .add_tag_attributes("div", ["class"])
        .add_tag_attributes("section", ["class"])
        .add_tag_attributes("span", ["class"])
        .add_tag_attributes("code", ["class"])
        .add_tag_attributes("a", ["href"])
        .add_tag_attributes("img", ["src", "alt"])
        .url_schemes(HashSet::from(["http", "https", "mailto", "data"]))
        .link_rel(Some("noopener noreferrer"));
    // 先走 ammonia 白名单，再剥掉链接上的 data:（图片来源保留）。
    strip_data_hrefs(&builder.clean(html).to_string())
}

/// 把 Markdown 当前正文渲染为完整的只读分享页 HTML5 文档。
///
/// 参数 `title` 为文档标题（会转义后放进 `<title>`），`markdown` 为服务端每次请求
/// 从 CRDT 合并结果重建的最新源文本；返回完整文档字符串。
///
/// # 安全边界
/// 正文先经 `mazha_export::to_html`，再经 [`sanitize_share_html`] 严格净化，页面
/// 自身的模板不插入任何 `<script>`；标题经 HTML 转义；`<meta name="robots">` 与
/// CSP `<meta>` 与响应头的 `noindex, nofollow` / [`SHARE_CSP`] 保持一致（响应头才是
/// 主防线）。
pub fn render_share_page(title: &str, markdown: &str) -> String {
    // 每次渲染都用调用方传入的最新正文，不在本模块缓存、也不绑定 revision。
    let body = sanitize_share_html(&mazha_export::to_html(markdown));
    let safe_title = escape_html(title);
    let mut out = String::with_capacity(body.len() + mazha_export::DEFAULT_CSS.len() + 512);
    let _ = write!(
        out,
        "<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex,nofollow\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{SHARE_CSP}\">\n\
         <title>{safe_title}</title>\n\
         <style>\n{css}\n</style>\n\
         </head>\n<body>\n{body}\n</body>\n</html>\n",
        css = mazha_export::DEFAULT_CSS
    );
    out
}

/// 判断分享 token 是否只含 URL 安全字符（且非空），可安全拼进表单 `action`。
fn is_safe_share_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 渲染无脚本的密码输入表单（分享 token 无效时返回空字符串，拒绝渲染）。
///
/// 参数 `token` 是 URL 路径里的明文分享 token，`bad_password` 表示本次 POST 密码
/// 校验失败；返回完整 HTML5 文档，失败时页面显示中文提示。
///
/// # 安全边界
/// `token` 仅在逐字符校验为 `[A-Za-z0-9_-]` 后才拼入 `action="/s/{token}"`，否则
/// 直接返回空文档（防止路径穿越/属性注入）；表单没有脚本，CSP 与分享页一致，
/// 提交由浏览器原生 `application/x-www-form-urlencoded` 完成。
pub fn render_password_form(token: &str, bad_password: bool) -> String {
    if !is_safe_share_token(token) {
        return String::new();
    }
    let notice = if bad_password {
        "\n<p class=\"error\">密码错误，请重试</p>"
    } else {
        ""
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex,nofollow\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{SHARE_CSP}\">\n\
         <title>输入分享密码</title>\n\
         <style>\nbody{{max-width:24em;margin:3em auto;padding:0 1em;font-family:sans-serif;line-height:1.6}}\n\
         .error{{color:#b00}}\n</style>\n\
         </head>\n<body>\n<form method=\"post\" action=\"/s/{token}\">\n\
         <label for=\"password\">密码</label>\n\
         <input id=\"password\" type=\"password\" name=\"password\" autocomplete=\"current-password\" required>\n\
         <button type=\"submit\">提交</button>\n</form>{notice}\n</body>\n</html>\n"
    )
}

/// 渲染分享链接已撤销或过期的静态提示页（无参数，返回完整 HTML5 文档）。
///
/// # 安全边界
/// 内容全部是本模块内固定中文文案，不含用户输入与脚本；带 `noindex` 与 CSP
/// `<meta>`，避免搜索引擎收录，响应头仍由 HTTP 层负责设置。
pub fn render_gone_page() -> String {
    "<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n\
     <meta charset=\"utf-8\">\n\
     <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
     <meta name=\"robots\" content=\"noindex,nofollow\">\n\
     <meta http-equiv=\"Content-Security-Policy\" content=\""
        .to_owned()
        + SHARE_CSP
        + "\">\n<title>分享已失效</title>\n</head>\n\
           <body>\n<p>分享链接已撤销或过期</p>\n</body>\n</html>\n"
}

/// 生成密码校验通过的无状态 cookie 值：`{token_hash}.{mac}`。
///
/// `mac` 为 `SHA256(secret || b":" || token_hash || b":" || password_hash)` 的小写
/// 十六进制，`secret` 是服务端进程内密钥（来自环境变量或进程内随机值）。
///
/// # 安全边界
/// cookie 不携带有效期：服务端每次请求都查库并用当前 `password_hash` 重算，
/// 撤销、过期与改密都立即失效；`token_hash`/`password_hash` 不进 cookie 明文以外
/// 的日志，密钥只留在服务端内存中。
pub fn password_cookie_value(token_hash: &str, password_hash: &str, secret: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret);
    hasher.update(b":");
    hasher.update(token_hash.as_bytes());
    hasher.update(b":");
    hasher.update(password_hash.as_bytes());
    let digest = hasher.finalize();

    // 不用额外 hex crate：手工把 32 字节摘要写成小写十六进制。
    let mut mac = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(mac, "{byte:02x}");
    }
    format!("{token_hash}.{mac}")
}

/// 恒定时间校验 cookie 值是否与当前库中分享的 token/密码哈希匹配。
///
/// 参数与 [`password_cookie_value`] 一致，另加浏览器回传的 `value`；匹配返回
/// `true`，任何字段不符、篡改或长度不同均返回 `false`。
///
/// # 安全边界
/// 先重算期望 MAC，再对期望值与回传值逐字节做 XOR 累加（对长度差也按字节累加），
/// 全程不提前返回、不逐字符短路，尽量不泄露匹配前缀长度；不引入 `subtle` 依赖。
pub fn password_cookie_matches(
    token_hash: &str,
    password_hash: &str,
    secret: &[u8],
    value: &str,
) -> bool {
    let expected = password_cookie_value(token_hash, password_hash, secret);
    let expected_bytes = expected.as_bytes();
    let actual_bytes = value.as_bytes();

    // 长度差按 usize 的每个字节累加，避免直接截断成 u8 后被 256 的倍数抵消。
    let mut diff = 0u8;
    for byte in (expected_bytes.len() ^ actual_bytes.len()).to_be_bytes() {
        diff |= byte;
    }
    // 用 get 补齐较短一侧的 0 字节，保证比较次数只取决于较长一侧。
    #[allow(clippy::needless_range_loop)]
    for i in 0..expected_bytes.len().max(actual_bytes.len()) {
        let left = expected_bytes.get(i).copied().unwrap_or(0);
        let right = actual_bytes.get(i).copied().unwrap_or(0);
        diff |= left ^ right;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 净化器剥离脚本与危险链接和框架() {
        let input = concat!(
            "<h1>标题</h1><script>alert(1)</script>",
            "<a href=\"javascript:alert(1)\" onclick=\"steal()\">坏链接</a>",
            "<iframe src=\"https://evil.example\"></iframe>",
            "<img src=\"x.png\" onerror=\"alert(1)\" alt=\"图\">",
            "<form action=\"/evil\"><input name=\"x\"></form>",
            "<style>body{display:none}</style>"
        );
        let clean = sanitize_share_html(input);
        assert!(!clean.contains("<script"), "脚本标签必须被剥离：{clean}");
        assert!(!clean.contains("alert(1)"), "脚本正文不得保留：{clean}");
        assert!(
            !clean.contains("onclick"),
            "on* 事件属性必须被剥离：{clean}"
        );
        assert!(
            !clean.contains("onerror"),
            "on* 事件属性必须被剥离：{clean}"
        );
        assert!(
            !clean.contains("javascript:"),
            "危险 scheme 必须被剥离：{clean}"
        );
        assert!(!clean.contains("<iframe"), "iframe 必须被剥离：{clean}");
        assert!(!clean.contains("<form"), "form 必须被剥离：{clean}");
        assert!(!clean.contains("<style"), "style 标签必须被剥离：{clean}");
    }

    #[test]
    fn 净化器保留标题表格链接并强制安全属性() {
        let input = concat!(
            "<h2>小标题</h2>",
            "<table><thead><tr><th>表头</th></tr></thead>",
            "<tbody><tr><td>单元格</td></tr></tbody></table>",
            "<a href=\"https://example.com/path\">安全链接</a>",
            "<div class=\"math\"><span class=\"math\">x</span></div>",
            "<code class=\"language-rust\">fn</code>",
            "<img src=\"data:image/svg+xml;base64,PHN2Zz4=\" alt=\"公式\">"
        );
        let clean = sanitize_share_html(input);
        assert!(clean.contains("<h2>小标题</h2>"), "标题应保留：{clean}");
        assert!(clean.contains("<td>单元格</td>"), "表格内容应保留：{clean}");
        assert!(clean.contains(">安全链接</a>"), "链接文本应保留：{clean}");
        assert!(
            clean.contains("href=\"https://example.com/path\""),
            "https 链接应保留：{clean}"
        );
        assert!(
            clean.contains("rel=\"noopener noreferrer\""),
            "链接必须带安全 rel：{clean}"
        );
        assert!(
            clean.contains("class=\"math\""),
            "数学块的 class 应保留：{clean}"
        );
        assert!(
            clean.contains("class=\"language-rust\""),
            "代码块的 class 应保留：{clean}"
        );
        assert!(
            clean.contains("src=\"data:image/svg+xml;base64,PHN2Zz4=\""),
            "数学 SVG 的 data: 图片应保留：{clean}"
        );
    }

    #[test]
    fn data协议只留图片不留链接() {
        // ammonia 对 href/src 共用 scheme 白名单；链接上的 data: 必须二次剥离，
        // 否则可能导航到脱离本页 CSP 的 data: 文档。图片来源则必须保留。
        let clean = sanitize_share_html(concat!(
            "<a href=\"data:text/html;base64,PHNjcmlwdD4=\">危险链接</a>",
            "<img src=\"data:image/svg+xml;base64,PHN2Zz4=\" alt=\"公式\">",
            "<a href=\"https://example.com\">安全链接</a>"
        ));
        assert!(
            !clean.to_ascii_lowercase().contains("href=\"data:"),
            "链接不得保留 data: 协议：{clean}"
        );
        assert!(
            clean.contains("src=\"data:image/svg+xml;base64,PHN2Zz4=\""),
            "数学公式的 data: 图片必须保留：{clean}"
        );
        assert!(
            clean.contains("href=\"https://example.com\""),
            "普通 https 链接不得被误删：{clean}"
        );
    }

    #[test]
    fn 分享页含防收录标记且绝不输出脚本() {
        let page = render_share_page(
            "<script>bad()</script>&\"标题\"",
            "# 正文\n\n<script>alert(1)</script>\n\n| 列 |\n| --- |\n| 值 |\n",
        );
        assert!(page.starts_with("<!DOCTYPE html>"), "必须是 HTML5 文档");
        assert!(
            page.contains("<meta name=\"robots\" content=\"noindex,nofollow\">"),
            "必须禁止收录：{page}"
        );
        assert!(
            page.contains("<title>&lt;script&gt;bad()&lt;/script&gt;&amp;&quot;标题&quot;</title>"),
            "标题必须转义：{page}"
        );
        assert!(!page.contains("<script"), "页面不得出现脚本标签：{page}");
        assert!(!page.contains("alert(1)"), "正文脚本必须被净化：{page}");
        assert!(page.contains("<td>值</td>"), "正文表格应保留：{page}");
    }

    #[test]
    fn 密码表单动作正确且拒绝非法令牌() {
        let form = render_password_form("abc123_XYZ-", false);
        assert!(
            form.contains("action=\"/s/abc123_XYZ-\""),
            "表单 action 应指向该 token：{form}"
        );
        assert!(
            form.contains("name=\"password\""),
            "必须有密码输入项：{form}"
        );
        assert!(form.contains("method=\"post\""), "必须以 POST 提交：{form}");
        assert!(!form.contains("<script"), "表单不得含脚本：{form}");
        assert!(!form.contains("密码错误"), "首次表单不应报错：{form}");

        let failed = render_password_form("abc123_XYZ-", true);
        assert!(
            failed.contains("密码错误，请重试"),
            "错误提示应为中文：{failed}"
        );

        for bad in ["bad/token", "a?b=c", "a#b", "空格 令牌", ""] {
            assert!(
                render_password_form(bad, false).is_empty(),
                "非法 token 必须拒绝渲染：{bad}"
            );
        }
    }

    #[test]
    fn 失效页为中文静态页且无脚本() {
        let page = render_gone_page();
        assert!(
            page.contains("分享链接已撤销或过期"),
            "必须给出中文失效提示：{page}"
        );
        assert!(page.contains("noindex,nofollow"), "必须禁止收录：{page}");
        assert!(!page.contains("<script"), "失效页不得含脚本：{page}");
    }

    #[test]
    fn 密码cookie值确定且恒定时间校验拒绝篡改() {
        let token_hash = "aabb";
        let password_hash = "ccdd";
        let secret = b"share-secret";
        let value = password_cookie_value(token_hash, password_hash, secret);
        assert_eq!(
            value, "aabb.b57a96c529198a4fdd441092b5d388e18ea8aa9d4b6f43ad621891406530dec7",
            "cookie 值必须是 token_hash 加小写 hex MAC"
        );
        assert!(value.starts_with("aabb."), "前缀应为 token 哈希");
        assert!(
            password_cookie_matches(token_hash, password_hash, secret, &value),
            "正确值应校验通过"
        );

        let mut tampered = value.clone();
        tampered.replace_range(6..7, "0");
        assert!(
            !password_cookie_matches(token_hash, password_hash, secret, &tampered),
            "篡改 MAC 后必须不匹配"
        );
        assert!(
            !password_cookie_matches(token_hash, password_hash, secret, "aabb"),
            "缺少 MAC 必须不匹配"
        );
        assert!(
            !password_cookie_matches(token_hash, password_hash, b"other-secret", &value),
            "不同密钥必须不匹配"
        );
        assert!(
            !password_cookie_matches(token_hash, "other-hash", secret, &value),
            "改密后必须不匹配"
        );
        assert!(
            !password_cookie_matches("other-token", password_hash, secret, &value),
            "token 不匹配必须拒绝"
        );
    }
}
