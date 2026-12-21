//! On-demand outlines. Only compiled patterns survive a call, so external edits
//! and changes to the set of visible files need no cache invalidation.

use super::{
    anzeige_pfad, glob_match, read_searchable, rel_str, stopped, CodingTools, CANCELLED_RESULT,
    GREP_MAX_FILE_BYTES,
};
use regex::Regex;
use serde::Deserialize;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MapArgs {
    path: Option<String>,
    glob: Option<String>,
    query: String,
    include_ignored: bool,
    max_chars: Option<usize>,
}

// Capture the name separately so queries don't match modifiers or initializers.
fn pattern(path: &Path) -> Option<&'static Regex> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    static PATTERNS: OnceLock<Vec<(&[&str], Regex)>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        let compile = |s| Regex::new(s).expect("valid declaration pattern");
        vec![
            (
                &["rs"],
                compile(
                    r#"(?x) ^(?:pub(?:\([^)]*\))?\s+)?
                    (?:(?:async|unsafe|const|extern(?:\s+"[^"]*")?)\s+)*
                    (?:(?:fn|struct|enum|trait|mod|const|static(?:\s+mut)?|type|union)\s+
                      | impl(?:<[^>]*>)?(?:\s+[\w:]+(?:<[^>]*>)?\s+for)?\s+
                        (?:::)?(?:(?:r\#)?\w+::)*)
                    ((?:r\#)?\w+)"#,
                ),
            ),
            (
                &["py", "pyi"],
                compile(r"^(?:async\s+)?(?:def|class)\s+(\w+)"),
            ),
            (
                &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"],
                compile(
                    r"(?x) ^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:async\s+|abstract\s+)?
                    (?:function(?:\s*\*)?|class|interface|type|enum|const(?:\s+enum)?)\s+([\w$]+)",
                ),
            ),
            (
                &["go"],
                compile(r"^(?:func(?:\s*\([^)]*\))?|type|const|var)\s+(\w+)"),
            ),
            (
                &["cs", "java"],
                compile(
                    r"(?x) ^(?:
                        (?:(?:public|private|internal|protected|static|abstract|sealed|final|partial)\s+)*
                        (?:class|interface|record(?:\s+(?:class|struct))?|struct|enum)\s+(\w+)
                      | (?:(?:public|private|internal|protected|static|abstract|final|async|virtual|override)\s+)+
                        [\w.<>?\[\]]+\s+(\w+)\s*\()",
                ),
            ),
            (&["md", "markdown"], compile(r"^#{1,6}\s+(.+)")),
        ]
    });
    patterns
        .iter()
        .find(|(exts, _)| exts.contains(&ext.as_str()))
        .map(|(_, rx)| rx)
}

const TRUNCATED: &str = "(Map truncated. Narrow path, glob or query.)";
const PER_FILE: usize = 8;

fn declarations<'a>(
    rx: &'a Regex,
    text: &'a str,
    query: &'a str,
) -> impl Iterator<Item = String> + 'a {
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .filter_map(move |(i, line)| {
            let line = line.trim();
            let caps = rx.captures(line)?;
            // The second alternative captures a method name in Java or C#.
            let name = caps.get(1).or_else(|| caps.get(2))?;
            if !query.is_empty() && !name.as_str().to_lowercase().contains(query) {
                return None;
            }
            let mut chars = line[..name.end()].chars();
            let mut label: String = chars.by_ref().take(120).collect();
            if chars.next().is_some() {
                label.push('…');
            }
            Some(format!("  {}: {label}\n", i + 1))
        })
}

impl CodingTools {
    pub(super) fn repo_map(&self, args: serde_json::Value) -> Result<String, String> {
        let args: MapArgs = match serde_json::from_value(args) {
            Ok(args) => args,
            Err(e) => return Ok(format!("ERROR: Invalid repo_map arguments: {e}")),
        };
        let budget = args.max_chars.unwrap_or(8000);
        if !(256..=15000).contains(&budget) {
            return Ok("ERROR: max_chars must be between 256 and 15000.".into());
        }
        let root = self.safe_read(args.path.as_deref().unwrap_or("."))?;
        let single = root.is_file();
        if !single && !root.is_dir() {
            return Ok("ERROR: Expected an existing file or directory.".into());
        }
        let base = if single {
            root.parent().unwrap_or(&root)
        } else {
            &root
        };
        let query = args.query.to_lowercase();
        let overview = !single && query.is_empty();
        let cancel = self.run.cancel();
        let mut files = self.search_files(&root, args.include_ignored);
        if stopped(cancel.as_ref()) {
            return Ok(CANCELLED_RESULT.into());
        }
        // Give shallow entry points priority over deeply nested files.
        files.sort();
        files.sort_by_cached_key(|file| file.components().count());
        let mut out = String::new();
        // Leave room for both the size warning and the truncation notice.
        let mut remaining = budget - 100;
        let mut oversized = 0;
        'files: for file in files {
            if stopped(cancel.as_ref()) {
                return Ok(CANCELLED_RESULT.into());
            }
            let Some(rx) = pattern(&file) else { continue };
            if args
                .glob
                .as_ref()
                .is_some_and(|glob| !glob_match(glob, &rel_str(&file, base)))
            {
                continue;
            }
            let Some(bytes) = read_searchable(&file, &mut oversized) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (shown, mut entry) in declarations(rx, text, &query).enumerate() {
                if shown == 0 {
                    entry = format!("{}\n{entry}", anzeige_pfad(&file, self.workspace()));
                }
                let more = overview && shown == PER_FILE;
                if more {
                    entry = "  … (more in this file)\n".into();
                }
                let len = entry.chars().count();
                if len > remaining {
                    out.push_str(TRUNCATED);
                    break 'files;
                }
                remaining -= len;
                out.push_str(&entry);
                if more {
                    break;
                }
            }
        }
        if stopped(cancel.as_ref()) {
            return Ok(CANCELLED_RESULT.into());
        }
        if oversized > 0 {
            let mib = GREP_MAX_FILE_BYTES / (1024 * 1024);
            out.insert_str(0, &format!("(Skipped files over {mib} MiB: {oversized})\n"));
        }
        if out.is_empty() {
            return Ok("(No matching declarations or headings.)".into());
        }
        out.truncate(out.trim_end().len());
        Ok(out)
    }
}

#[test]
fn rust_impl_queries_match_the_target_name() {
    let rx = pattern(Path::new("lib.rs")).unwrap();
    let source = "impl Display for crate::Router {}\nimpl<T> self::api::Router<T> {}";
    assert_eq!(
        declarations(rx, source, "router").collect::<String>(),
        "  1: impl Display for crate::Router\n  2: impl<T> self::api::Router\n"
    );
    assert!(declarations(rx, source, "crate").next().is_none());
}

#[test]
fn typescript_const_enums_match_the_enum_name() {
    let rx = pattern(Path::new("api.ts")).unwrap();
    let source = "export const enum Status { Ready }\ndeclare const enum StatusCode {}";
    assert_eq!(
        declarations(rx, source, "status").collect::<String>(),
        "  1: export const enum Status\n  2: declare const enum StatusCode\n"
    );
    assert!(declarations(rx, source, "enum").next().is_none());
}

#[test]
fn declarations_distinguish_type_and_method_names_from_calls() {
    for (file, source, expected) in [
        ("a.rs", "impl<T> Reader for Archive<T> {\n    pub const fn open() {}", "  1: impl<T> Reader for Archive\n  2: pub const fn open\n"),
        ("a.cs", "public sealed record Entry(string Value);\nprivate async Task<int> Count() {\nreturn Sum();", "  1: public sealed record Entry\n  2: private async Task<int> Count\n"),
        ("a.java", "public final class App {\npublic static void main(String[] args) {\nnew App();", "  1: public final class App\n  2: public static void main\n"),
    ] {
        let rx = pattern(Path::new(file)).unwrap();
        assert_eq!(declarations(rx, source, "").collect::<String>(), expected);
    }
}
