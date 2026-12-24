//! Markdown as models write it → the HTML subset of Telegram.
//!
//! Not a Markdown parser: code, bold and headings are converted, the rest
//! stays as text. Every tag is closed in the line that opens it, so the result
//! is always valid.

/// Telegram accepts 4096 UTF-16 units per message. The rest is room for the
/// fences that [`split`] adds.
const PART: usize = 3_900;

fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Three backticks open or close a block, unless more backticks follow in the
/// same line: "```ls```" is code within a line.
fn is_fence(line: &str) -> bool {
    let rest = line.trim_start().strip_prefix("```");
    rest.is_some_and(|rest| !rest.trim_start_matches('`').contains('`'))
}

/// Splits a text into messages, at line ends where possible. A code block cut
/// in two is closed in the first message and opened again in the next.
pub(super) fn split(text: &str) -> Vec<String> {
    split_at(text, true)
}

/// Like [`split`], for text that is shown as it is: nothing is added.
pub(super) fn split_plain(text: &str) -> Vec<String> {
    split_at(text, false)
}

fn split_at(text: &str, fences: bool) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut in_code = false;
    let as_block = if fences {
        long_code_as_block(text)
    } else {
        None
    };
    for line in as_block.as_deref().unwrap_or(text).split_inclusive('\n') {
        let mut rest = line;
        while units(&part) + units(rest) > PART {
            let opened = if in_code { "```\n" } else { "" };
            if part.len() > opened.len() {
                if in_code {
                    part.push_str("```");
                }
                parts.push(std::mem::take(&mut part));
                part.push_str(opened);
                continue;
            }
            // A single line longer than a message.
            let mut room = PART - units(&part);
            let cut = rest
                .char_indices()
                .find(|(_, c)| {
                    let fits = c.len_utf16() <= room;
                    room = room.saturating_sub(c.len_utf16());
                    !fits
                })
                .map_or(rest.len(), |(i, _)| i);
            part.push_str(&rest[..cut]);
            rest = &rest[cut..];
        }
        part.push_str(rest);
        if fences && is_fence(line) {
            in_code = !in_code;
        }
    }
    // Telegram refuses a message of white space alone.
    parts.push(part);
    parts.retain(|p| !p.trim().is_empty());
    parts
}

/// Code in one line that is longer than a message becomes a block, which can be
/// cut in two. `None` if there is no such line.
fn long_code_as_block(text: &str) -> Option<String> {
    let code = |line: &str| -> Option<String> {
        let code = line.trim().strip_prefix("```")?.strip_suffix("```")?;
        (units(line) > PART && !code.contains("```")).then(|| format!("```\n{code}\n```\n"))
    };
    let mut in_code = false;
    let mut found = false;
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        match code(line).filter(|_| !in_code) {
            Some(block) => {
                found = true;
                out += &block;
            }
            None => out += line,
        }
        in_code ^= is_fence(line);
    }
    found.then_some(out)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(super) fn to_html(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut code: Option<Vec<&str>> = None;
    let block = |lines: Vec<&str>| format!("<pre>{}</pre>", escape(&lines.join("\n")));
    for line in text.lines() {
        match (&mut code, is_fence(line)) {
            (None, true) => code = Some(Vec::new()),
            (Some(_), true) => out.extend(code.take().map(block)),
            (Some(lines), false) => lines.push(line),
            (None, false) => out.push(line_to_html(line)),
        }
    }
    out.extend(code.map(block));
    out.join("\n")
}

fn line_to_html(line: &str) -> String {
    let heading = line.trim_start_matches('#');
    let level = line.len() - heading.len();
    if (1..=6).contains(&level) && heading.starts_with(' ') {
        return format!("<b>{}</b>", escape(&heading.trim().replace("**", "")));
    }
    let (mut html, mut text, mut rest) = (String::new(), 0, 0);
    while let Some(start) = line[rest..].find('`').map(|i| rest + i) {
        let after = &line[start..];
        let ticks = after.len() - after.trim_start_matches('`').len();
        rest = start + ticks;
        // Only as many backticks as at the start close the code. Without them
        // the backticks are text.
        if let Some(end) = closing(&line[rest..], ticks).map(|i| rest + i) {
            html += &bold(&line[text..start]);
            html += &format!("<code>{}</code>", escape(code_text(&line[rest..end])));
            rest = end + ticks;
            text = rest;
        }
    }
    html + &bold(&line[text..])
}

/// Where the next run of exactly `ticks` backticks starts.
fn closing(line: &str, ticks: usize) -> Option<usize> {
    let mut at = 0;
    loop {
        let start = at + line[at..].find('`')?;
        let after = &line[start..];
        let run = after.len() - after.trim_start_matches('`').len();
        if run == ticks {
            return Some(start);
        }
        at = start + run;
    }
}

/// "`` `x` ``" is "`x`": the spaces only keep the backticks apart.
fn code_text(code: &str) -> &str {
    let inner = code.strip_prefix(' ').and_then(|c| c.strip_suffix(' '));
    inner.filter(|c| c.contains('`')).unwrap_or(code)
}

fn bold(text: &str) -> String {
    let pieces: Vec<&str> = text.split("**").collect();
    if pieces.len() % 2 == 0 {
        return escape(text);
    }
    let convert = |(i, piece): (usize, &&str)| match i % 2 {
        1 if !piece.is_empty() => format!("<b>{}</b>", escape(piece)),
        _ => escape(piece),
    };
    pieces.iter().enumerate().map(convert).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_bold_and_headings_are_converted_and_the_rest_is_escaped() {
        for (markdown, html) in [
            ("a < b & c", "a &lt; b &amp; c"),
            ("## Result", "<b>Result</b>"),
            ("#tag", "#tag"),
            ("is **very** good", "is <b>very</b> good"),
            (
                "run `a<b> **x**` now",
                "run <code>a&lt;b&gt; **x**</code> now",
            ),
            (
                "```rust\nlet a: Vec<u8>;\n```\nok",
                "<pre>let a: Vec&lt;u8&gt;;</pre>\nok",
            ),
            ("```\nopen", "<pre>open</pre>"),
            // Unpaired marks stay as they are.
            ("2 ** 3", "2 ** 3"),
            ("a ` b", "a ` b"),
            ("**use `x`**", "**use <code>x</code>**"),
        ] {
            assert_eq!(to_html(markdown), html, "{markdown}");
        }
    }

    #[test]
    fn a_block_in_one_line_keeps_its_command() {
        for (markdown, html) in [
            (
                "Run this:\n```cargo test```\nThen **commit**.",
                "Run this:\n<code>cargo test</code>\nThen <b>commit</b>.",
            ),
            ("```a``` or ```b```", "<code>a</code> or <code>b</code>"),
            ("````\n```x```\n````", "<pre>```x```</pre>"),
            // Other backticks in the code belong to it.
            ("```echo `date` ```", "<code>echo `date` </code>"),
            ("`` `x` `` and `y", "<code>`x`</code> and `y"),
        ] {
            assert_eq!(to_html(markdown), html, "{markdown}");
        }
        let text = format!("```ls```\n{}", "word\n".repeat(2000));
        assert_eq!(split(&text).concat(), text, "no part becomes a code block");

        // Longer than one message.
        let text = format!("```{}```\nThen **commit**.", "x".repeat(PART - 3));
        let shown: String = split(&text).iter().map(|part| to_html(part)).collect();
        assert_eq!(shown.matches('x').count(), PART - 3);
        assert!(shown.ends_with("</pre>\nThen <b>commit</b>."), "{shown}");
    }

    #[test]
    fn long_texts_are_split_without_losing_a_character() {
        assert_eq!(split("short"), ["short"]);
        assert!(split(" \n").is_empty());

        let lines: String = (0..2000).map(|n| format!("line {n}\n")).collect();
        let parts = split(&lines);
        assert_eq!(parts.concat(), lines);
        assert!(parts.iter().all(|p| units(p) <= 4096 && p.ends_with('\n')));

        // One line, and characters that count twice.
        let long = "😀".repeat(5000);
        let parts = split(&long);
        assert_eq!(parts.concat(), long);
        assert!(parts.iter().all(|p| units(p) <= 4096));
    }

    #[test]
    fn a_split_code_block_stays_code_in_every_part() {
        let text = format!("```\n{}```\nend", "0123456789\n".repeat(1000));
        let parts = split(&text);
        assert!(parts.len() > 2);
        for part in &parts {
            let fences = part.lines().filter(|l| is_fence(l)).count();
            assert_eq!(fences % 2, 0, "{part}");
            assert!(units(part) <= 4096);
        }
        assert_eq!(parts.concat().matches("0123456789").count(), 1000);
    }

    #[test]
    fn plain_text_is_split_without_additions() {
        let text = format!("```\n{}```\nend\n", "rm -rf build\n".repeat(700));
        let parts = split_plain(&text);
        assert!(parts.len() > 2);
        assert_eq!(parts.concat(), text);
    }
}
