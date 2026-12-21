//! HTML to plain text for `web_fetch`, without an HTML parser.
//!
//! Not a parser: it strips tags, drops the bodies of elements that never hold
//! readable text, turns block elements into line breaks, keeps link targets and
//! decodes the common character references. Malformed HTML only makes the text
//! noisier; the output is text for the model, so there is no security impact.
//! A real parser (`html2text`) would add 15 crates to the lock file.

/// Elements whose whole body is dropped: code, styling and markup that is not
/// text for a reader.
const SKIPPED: &[&str] = &[
    "script", "style", "noscript", "svg", "template", "iframe", "object", "canvas",
];

/// Elements that start and end on their own line.
const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "title",
    "tr",
    "ul",
];

/// The readable text of an HTML document.
pub(crate) fn html_to_text(html: &str) -> String {
    // ASCII lowercasing keeps every byte offset, so positions found in `lower`
    // are valid in `html`.
    let lower = html.to_ascii_lowercase();
    let mut out = Text::default();
    let mut href: Option<String> = None;
    let mut link_start = 0;
    let mut pos = 0;
    while pos < html.len() {
        let Some(lt) = html[pos..].find('<').map(|i| pos + i) else {
            out.push_text(&html[pos..]);
            break;
        };
        out.push_text(&html[pos..lt]);
        let rest = &lower[lt..];
        if rest.starts_with("<!--") {
            pos = lower[lt + 4..]
                .find("-->")
                .map_or(html.len(), |i| lt + 4 + i + 3);
            continue;
        }
        let Some(tag) = parse_tag(&html[lt..]) else {
            // A `<` that opens no tag (`a < b`) is text.
            out.push_text("<");
            pos = lt + 1;
            continue;
        };
        pos = lt + tag.len;
        if tag.closing {
            if tag.name == "pre" {
                out.pre = out.pre.saturating_sub(1);
            }
            if tag.name == "a" {
                if let Some(target) = href.take() {
                    out.push_link_target(&target, link_start);
                }
            }
        } else if SKIPPED.contains(&tag.name.as_str()) && !tag.self_closing {
            let end = format!("</{}", tag.name);
            pos = match lower[pos..].find(&end) {
                Some(i) => {
                    let close = pos + i;
                    lower[close..]
                        .find('>')
                        .map_or(html.len(), |j| close + j + 1)
                }
                None => html.len(),
            };
            continue;
        } else if tag.name == "pre" {
            out.pre += 1;
        } else if tag.name == "a" {
            href = tag.href.map(|h| decode_entities(&h));
            link_start = out.buf.len();
        } else if tag.name == "li" {
            out.newline();
            out.buf.push_str("- ");
            continue;
        } else if tag.name == "td" || tag.name == "th" {
            out.space();
        }
        if BLOCKS.contains(&tag.name.as_str()) {
            out.newline();
        }
    }
    out.finish()
}

/// A tag found at a `<`.
struct Tag {
    name: String,
    closing: bool,
    /// `href` of an `<a>`, still with its character references.
    href: Option<String>,
    /// Bytes from `<` to the closing `>` inclusive.
    len: usize,
    /// Ends with `/>` (`<svg/>`): it has no body to skip.
    self_closing: bool,
}

/// Reads the tag at the start of `s` (which begins with `<`). `None` if no tag
/// starts there. Quoted attribute values may contain `>`.
fn parse_tag(s: &str) -> Option<Tag> {
    let bytes = s.as_bytes();
    let mut i = 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let first = *bytes.get(i)?;
    if first == b'!' || first == b'?' {
        // Doctype, CDATA, processing instruction: dropped whole.
        let end = s.find('>').map_or(s.len(), |e| e + 1);
        return Some(Tag {
            name: String::new(),
            closing: false,
            href: None,
            len: end,
            self_closing: false,
        });
    }
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let name_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
        i += 1;
    }
    let name = s[name_start..i].to_ascii_lowercase();
    let mut href = None;
    let mut quote: Option<u8> = None;
    let attrs_start = i;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => break,
            None => {}
        }
        i += 1;
    }
    if name == "a" && !closing {
        href = attribute(&s[attrs_start..i], "href");
    }
    Some(Tag {
        name,
        closing,
        href,
        len: (i + 1).min(s.len()),
        self_closing: i < bytes.len() && i > 0 && bytes[i - 1] == b'/',
    })
}

/// The value of attribute `name` in the attribute part of a tag.
fn attribute(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = &attrs[start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            if key.is_empty() {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = match bytes.get(i) {
            Some(&q) if q == b'"' || q == b'\'' => {
                let end = attrs[i + 1..]
                    .find(q as char)
                    .map_or(attrs.len(), |e| i + 1 + e);
                let v = &attrs[i + 1..end];
                i = end + 1;
                v
            }
            _ => {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &attrs[start..i]
            }
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(value.to_string());
        }
    }
    None
}

/// The text being built, with whitespace collapsed outside `<pre>`.
#[derive(Default)]
struct Text {
    buf: String,
    /// Depth of open `<pre>` elements.
    pre: usize,
}

impl Text {
    fn push_text(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let text = decode_entities(raw);
        if self.pre > 0 {
            self.buf.push_str(&text);
            return;
        }
        for c in text.chars() {
            if c.is_whitespace() {
                self.space();
            } else {
                self.buf.push(c);
            }
        }
    }

    /// One space, unless the text is at the start of a line already.
    fn space(&mut self) {
        if !(self.buf.is_empty() || self.buf.ends_with(' ') || self.buf.ends_with('\n')) {
            self.buf.push(' ');
        }
    }

    /// Ends the current line; an empty line stays empty.
    fn newline(&mut self) {
        let trimmed = self.buf.trim_end_matches(' ').len();
        self.buf.truncate(trimmed);
        if !(self.buf.is_empty() || self.buf.ends_with('\n')) {
            self.buf.push('\n');
        }
    }

    /// Appends ` (target)` after a link's text. Skipped for in-page anchors,
    /// `javascript:` links and links whose text already is the target.
    fn push_link_target(&mut self, target: &str, start: usize) {
        let target = target.trim();
        let label = self.buf.get(start..).unwrap_or("").trim();
        if target.is_empty()
            || target.starts_with('#')
            || target.to_ascii_lowercase().starts_with("javascript:")
            || label == target
        {
            return;
        }
        let trimmed = self.buf.trim_end_matches(' ').len();
        self.buf.truncate(trimmed);
        self.buf.push_str(" (");
        self.buf.push_str(target);
        self.buf.push(')');
    }

    /// Trims every line's end and keeps at most one empty line in a row.
    fn finish(self) -> String {
        let mut out = String::with_capacity(self.buf.len());
        let mut empty = 0;
        for line in self.buf.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                empty += 1;
                if empty > 1 || out.is_empty() {
                    continue;
                }
            } else {
                empty = 0;
            }
            out.push_str(line);
            out.push('\n');
        }
        out.trim_end().to_string()
    }
}

/// Decodes `&amp; &lt; &gt; &quot; &#39; &apos; &nbsp;` and numeric character
/// references. Anything else stays as written. The `;` is looked for only in
/// the next [`MAX_REFERENCE`] bytes: searching the whole rest made a page full
/// of `&` quadratic.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        // `;` is ASCII, so its byte position is a char boundary.
        let decoded = rest.as_bytes()[1..]
            .iter()
            .take(MAX_REFERENCE + 1)
            .position(|&b| b == b';')
            .and_then(|semi| entity(&rest[1..1 + semi]).map(|c| (c, semi + 2)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Longest reference name between `&` and `;` that is decoded (`#x10FFFF`).
const MAX_REFERENCE: usize = 10;

/// The character a reference name (between `&` and `;`) stands for.
fn entity(name: &str) -> Option<char> {
    let named = match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let number = name.strip_prefix('#')?;
    let code = match number.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => number.parse().ok()?,
    };
    char::from_u32(code).filter(|c| *c != '\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_and_styles_are_dropped_with_their_content() {
        let html = "<html><head><title>T</title><style>p { color: red }</style>\
                    <script>alert('<p>x</p>')</script></head>\
                    <body><p>Hello</p><SCRIPT type=x>evil()</SCRIPT><noscript>no</noscript>\
                    <p>World</p></body></html>";
        assert_eq!(html_to_text(html), "T\nHello\nWorld");
    }

    #[test]
    fn blocks_become_lines_and_whitespace_collapses() {
        let html = "<h1>Title</h1>\n  <p>one\n   two</p><div>three<br>four</div>";
        assert_eq!(html_to_text(html), "Title\none two\nthree\nfour");
    }

    #[test]
    fn links_keep_their_target() {
        let html = r#"<p>See <a href="https://example.org/a?x=1&amp;y=2">the docs</a>.
                      <a href='#top'>top</a> <a href="https://e.org">https://e.org</a></p>"#;
        assert_eq!(
            html_to_text(html),
            "See the docs (https://example.org/a?x=1&y=2). top https://e.org"
        );
    }

    #[test]
    fn list_items_get_a_marker() {
        assert_eq!(html_to_text("<ul><li>a</li><li>b</li></ul>"), "- a\n- b");
    }

    #[test]
    fn pre_keeps_its_whitespace() {
        let html = "<p>x</p><pre>fn main() {\n    run();\n}</pre><p>y   z</p>";
        assert_eq!(html_to_text(html), "x\nfn main() {\n    run();\n}\ny z");
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(
            html_to_text(
                "<p>a &lt;b&gt; &amp; &quot;c&quot; &#39;d&#39; &#x41;&#66; &unknown; &</p>"
            ),
            "a <b> & \"c\" 'd' AB &unknown; &"
        );
    }

    #[test]
    fn comments_doctype_and_quoted_brackets_are_no_text() {
        let html = "<!DOCTYPE html><!-- <p>hidden</p> --><p title=\"a > b\">shown</p>";
        assert_eq!(html_to_text(html), "shown");
    }

    #[test]
    fn a_self_closing_skipped_element_keeps_the_text_after_it() {
        assert_eq!(
            html_to_text("<svg/><p>Article</p><svg><path/></svg><p>more</p>"),
            "Article\nmore"
        );
    }

    /// Linear in the input: 2 MB of `&` without any `;` took minutes before.
    #[test]
    fn many_ampersands_are_fast() {
        let html = "&".repeat(2 * 1024 * 1024);
        let start = std::time::Instant::now();
        assert_eq!(decode_entities(&html).len(), html.len());
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_lone_less_than_sign_is_text() {
        assert_eq!(html_to_text("<p>1 < 2 and 3 <4</p>"), "1 < 2 and 3 <4");
    }

    #[test]
    fn malformed_html_does_not_panic() {
        for html in [
            "<",
            "<p",
            "<a href=\"x",
            "<script>never closed",
            "<!-- open",
            "</",
            "&#xFFFFFFFF; &#0; &#",
            "<p>ü<b>ä</b>&nbsp;€</p>",
        ] {
            let _ = html_to_text(html);
        }
        assert_eq!(html_to_text("<p>ü<b>ä</b>&nbsp;€</p>"), "üä €");
    }
}
