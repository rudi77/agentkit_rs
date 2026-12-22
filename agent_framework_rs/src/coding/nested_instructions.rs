//! Nested `AGENTS.md`: instructions of a subdirectory reach the agent when it
//! first touches a path in that directory.
//!
//! The workspace `AGENTS.md` goes into the system prompt at start (see
//! [`crate::load_project_instructions`]). A subdirectory's file is not read at
//! start: a monorepo can carry dozens of them, and most never matter for the
//! task. Instead the tools that name one path load it the first time the agent
//! reaches a path below it:
//!
//! - The reading tools ([`READ_TOOLS`]) append it to their result.
//! - The writing tools ([`WRITE_TOOLS`]) check BEFORE they run: with an unseen
//!   file on the way, the call is not executed and fails with the instructions
//!   as its message. The model sees the rules before its first change in that
//!   directory and repeats the call if they allow it.
//!
//! Only `AGENTS.md` counts, never `CLAUDE.md` (issue #89: one instruction
//! source).
//!
//! Same trust as the workspace file: the body is shown as project
//! instructions. Its front matter is NOT applied: guardrails come from the
//! files loaded at start, and a file found halfway through a run must not
//! change the shell policy (a nested `allow` would also skip the confirmation
//! the workspace file needs, #57).
//!
//! "Seen" lasts as long as the conversation: the set is cleared when the
//! agent resets, rewinds or compacts its history (see
//! [`crate::ToolRegistry::on_context_reset`]), because the note may be gone
//! from the context then. When ctxman drops single results on its own, only
//! the directories whose note went with them are cleared ([`forget`]).

use super::{is_ignored, kanonisch, read_utf8, CodingTools};
use crate::memory::TRUNCATE_LIMIT;
use crate::tools::{SeenResult, ToolFn};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Reading tools that get the note appended: each names exactly one path in
/// `path`. The search tools (`grep`, `glob_files`) are left out on purpose:
/// one call covers a whole tree, and loading every file below it is the
/// start-time cost this design avoids.
pub(super) const READ_TOOLS: &[&str] = &["read_file", "list_files", "read_pdf", "doc_ingest"];

/// Writing tools: checked before they run (see the module doc).
pub(super) const WRITE_TOOLS: &[&str] = &["write_file", "edit_file"];

/// Start of every section of a note. [`without_nested_instructions`] cuts a
/// result there.
const MARKER: &str = "\n\n[Project instructions from ";

/// Characters of one file's body that are shown.
const FILE_LIMIT: usize = 4_000;

/// Characters of the whole note of one call. Tool results are cut in the
/// middle at [`TRUNCATE_LIMIT`] (16,000) and the tail keeps two thirds; with
/// this limit the note stays inside that tail. A result that is not cut gets
/// at most what keeps it uncut (see [`budget`]). A file that does not fit
/// stays unseen and comes with the next call that reaches it.
pub(super) const NOTE_LIMIT: usize = 8_000;

/// Fewest body characters worth showing. With less room the file waits for
/// the next call instead of arriving as a stub.
const MIN_SHOWN: usize = 500;

/// Directories whose `AGENTS.md` this agent has already seen. One set per
/// registry (`CodingTools::register`): a sub-agent has its own context and
/// gets the note again, while the clones of one registry (MCP rewire) share
/// it.
pub(super) type Seen = Arc<Mutex<HashSet<PathBuf>>>;

/// The file content of a reading tool's result, without the nested
/// instructions appended to it. Used where a result is attributed to the
/// file it was read from (graph evidence): a quote from a nested `AGENTS.md`
/// is not a quote from that file. Cuts at the first marker, so a file that
/// itself contains the marker loses its tail, never gains foreign text.
pub fn without_nested_instructions(result: &str) -> &str {
    result.find(MARKER).map_or(result, |i| &result[..i])
}

/// Wraps tool `name` (see [`READ_TOOLS`], [`WRITE_TOOLS`]).
pub(super) fn wrap(name: &str, inner: ToolFn, tools: CodingTools, seen: Seen) -> ToolFn {
    let write = WRITE_TOOLS.contains(&name);
    // Reading an `AGENTS.md` itself, in full, shows its content already.
    let full_read = name == "read_file";
    Arc::new(move |args: Value| {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        if write {
            if let Some(note) = tools.nested_instructions_before_write(path, &seen) {
                return Err(format!(
                    "{path} was not changed: its directory has project instructions you \
                     have not seen yet. Read them and repeat the call only if they allow it.\
                     {note}"
                ));
            }
            return inner(args);
        }
        let mut result = inner(args.clone())?;
        let ranged = args.get("von").is_some() || args.get("bis").is_some();
        let budget = budget(result.chars().count());
        if let Some(note) =
            tools.nested_instructions_after_read(path, full_read && !ranged, budget, &seen)
        {
            result.push_str(&note);
        }
        Ok(result)
    })
}

/// Room for the note behind a result of `len` characters: a result that is
/// not cut in the middle stays uncut, a longer one is cut anyway and its tail
/// holds [`NOTE_LIMIT`].
fn budget(len: usize) -> usize {
    if len > TRUNCATE_LIMIT {
        NOTE_LIMIT
    } else {
        NOTE_LIMIT.min(TRUNCATE_LIMIT - len)
    }
}

/// The directory a write to `target` (absolute, maybe not existing yet) lands
/// in, canonical: the nearest existing ancestor; for an existing file its
/// directory.
pub(super) fn existing_dir(target: &Path) -> Option<PathBuf> {
    let mut current = target;
    loop {
        if let Some(real) = kanonisch(current) {
            return if real.is_dir() {
                Some(real)
            } else {
                real.parent().map(Path::to_path_buf)
            };
        }
        current = current.parent()?;
    }
}

/// The note for `dir` (canonical, existing): every not yet seen `AGENTS.md`
/// in the directories below `workspace` down to `dir`, outermost first, in at
/// most `budget` characters. The workspace's own file is in the system prompt
/// already. `own` is a file whose full content the tool result already shows:
/// it counts as seen without being repeated. `None` when there is nothing
/// new, and for a `dir` outside the workspace (`--add-dir`, `--allow-read`):
/// those roots have no place in the workspace's instruction tree.
///
/// The search stops at an ignored directory (`node_modules`, `target`, …,
/// see [`is_ignored`]): an `AGENTS.md` shipped inside a dependency or a build
/// output is not this project's instruction. A file that is a symlink to a
/// place outside the workspace, or not a regular file, or over the read limit
/// of `read_file`, is never shown.
pub(super) fn note(
    workspace: &Path,
    dir: &Path,
    own: Option<&Path>,
    budget: usize,
    seen: &Mutex<HashSet<PathBuf>>,
) -> Option<String> {
    let rel = dir.strip_prefix(workspace).ok()?;
    let mut seen = seen.lock().ok()?;
    let mut note = String::new();
    let mut current = workspace.to_path_buf();
    for part in rel.components() {
        current.push(part);
        if is_ignored(&current) {
            break;
        }
        if seen.contains(&current) {
            continue;
        }
        // Not there (yet): it may be created later, so nothing is marked.
        let Some(file) = kanonisch(&current.join(crate::PROJECT_INSTRUCTIONS)) else {
            continue;
        };
        if own == Some(file.as_path()) {
            seen.insert(current.clone());
            continue;
        }
        // Same checks as `read_file`: inside the workspace (a symlink must not
        // lead out), a regular file (a FIFO would block), bounded size.
        let body = if file.starts_with(workspace) {
            read_utf8(&file).ok().flatten()
        } else {
            None
        };
        let Some(raw) = body else {
            seen.insert(current.clone());
            continue;
        };
        let body = crate::skills::body_after_frontmatter(&raw).trim();
        if body.is_empty() {
            seen.insert(current.clone());
            continue;
        }
        let room = budget.saturating_sub(note.chars().count());
        let Some(piece) = section(&current, workspace, body, room) else {
            break;
        };
        seen.insert(current.clone());
        note.push_str(&piece);
    }
    (!note.is_empty()).then_some(note)
}

/// Clears the directories whose instructions `gone` results carried and no
/// `present` one still does: the next call below them shows the note again.
pub(super) fn forget(
    tools: &CodingTools,
    seen: &Mutex<HashSet<PathBuf>>,
    gone: &[SeenResult],
    present: &[SeenResult],
) {
    let Ok(mut seen) = seen.lock() else { return };
    if seen.is_empty() {
        return;
    }
    // A full read of an `AGENTS.md` shows it without a note (see `note`).
    let full_read = |r: &SeenResult| {
        let whole = r.args.get("von").is_none() && r.args.get("bis").is_none();
        if r.tool != "read_file" || !whole {
            return None;
        }
        kanonisch(&tools.safe_read(r.args.get("path")?.as_str()?).ok()?)
    };
    let gone_reads: Vec<PathBuf> = gone.iter().filter_map(full_read).collect();
    let present_reads: Vec<PathBuf> = present.iter().filter_map(full_read).collect();
    seen.retain(|dir| {
        let title = title(dir, &tools.inner.workspace);
        let file = kanonisch(&dir.join(crate::PROJECT_INSTRUCTIONS));
        let shown = |results: &[SeenResult], reads: &[PathBuf]| {
            results.iter().any(|r| r.content.contains(&title))
                || file.as_ref().is_some_and(|f| reads.contains(f))
        };
        !shown(gone, &gone_reads) || shown(present, &present_reads)
    });
}

/// `dir` relative to `workspace`, with `/`.
fn relative(dir: &Path, workspace: &Path) -> String {
    dir.strip_prefix(workspace)
        .unwrap_or(dir)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// How the note of `dir` starts. [`forget`] finds it by this text.
fn title(dir: &Path, workspace: &Path) -> String {
    let (rel, file) = (relative(dir, workspace), crate::PROJECT_INSTRUCTIONS);
    format!("{MARKER}{rel}/{file}, shown once.")
}

/// One file's part of the note in at most `room` characters: where it comes
/// from, what it covers, the body (cut at [`FILE_LIMIT`] or to fit). `None`
/// when less than [`MIN_SHOWN`] characters of the body would fit.
fn section(dir: &Path, workspace: &Path, body: &str, room: usize) -> Option<String> {
    let rel = relative(dir, workspace);
    let file = crate::PROJECT_INSTRUCTIONS;
    let title = title(dir, workspace);
    let header = format!(
        "{title} They apply to everything below {rel}/ and take \
         precedence over the {file} of any enclosing directory, the workspace one included, \
         where they conflict.]\n"
    );
    let total = body.chars().count();
    let pointer = |shown: usize| {
        format!("\n…[{shown} of {total} characters shown; read {rel}/{file} for the rest]")
    };
    let fixed = header.chars().count();
    let shown = if fixed + total <= room && total <= FILE_LIMIT {
        total
    } else {
        // Size the pointer for the widest number it can carry.
        let overhead = fixed + pointer(total).chars().count();
        FILE_LIMIT.min(room.saturating_sub(overhead))
    };
    if shown < MIN_SHOWN.min(total) {
        return None;
    }
    let text: String = body.chars().take(shown).collect();
    let cut = if shown < total {
        pointer(shown)
    } else {
        String::new()
    };
    Some(format!("{header}{text}{cut}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;
    use serde_json::json;

    /// A fresh workspace with `files` (relative path, content).
    fn workspace(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentkit_nested_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        for (rel, content) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn registry(ws: &Path, on: bool) -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        CodingTools::new(ws.to_str().unwrap(), false)
            .with_nested_instructions(on)
            .register(&mut reg, None);
        reg
    }

    fn read(reg: &ToolRegistry, path: &str) -> String {
        reg.call("read_file", json!({ "path": path })).unwrap()
    }

    #[test]
    fn first_read_below_a_subdirectory_appends_its_agents_md_once() {
        let ws = workspace(
            "once",
            &[
                ("AGENTS.md", "ROOT RULE"),
                ("sub/AGENTS.md", "SUB RULE"),
                ("sub/a.txt", "alpha"),
                ("sub/b.txt", "beta"),
            ],
        );
        let reg = registry(&ws, true);

        let first = read(&reg, "sub/a.txt");
        assert!(first.contains("alpha"), "{first}");
        assert!(first.contains("SUB RULE"), "{first}");
        assert!(first.contains("sub/AGENTS.md"), "{first}");
        // The workspace file is in the system prompt already.
        assert!(!first.contains("ROOT RULE"), "{first}");

        let second = read(&reg, "sub/b.txt");
        assert!(!second.contains("SUB RULE"), "{second}");
    }

    #[test]
    fn nested_levels_come_outermost_first_and_only_up_to_the_file() {
        let ws = workspace(
            "levels",
            &[
                ("a/AGENTS.md", "OUTER"),
                ("a/b/AGENTS.md", "INNER"),
                ("a/b/c/AGENTS.md", "BELOW"),
                ("a/b/x.txt", "x"),
            ],
        );
        let reg = registry(&ws, true);
        let out = read(&reg, "a/b/x.txt");
        let (outer, inner) = (out.find("OUTER").unwrap(), out.find("INNER").unwrap());
        assert!(outer < inner, "{out}");
        assert!(
            !out.contains("BELOW"),
            "a deeper directory was not touched: {out}"
        );
    }

    /// Only the directory whose note is gone is shown again, and only if no
    /// result the model still sees carries it (an expanded reference does).
    #[test]
    fn a_note_that_left_the_context_is_shown_again() {
        let ws = workspace(
            "forget",
            &[
                ("a/AGENTS.md", "RULE A"),
                ("a/x.txt", "x"),
                ("b/AGENTS.md", "RULE B"),
                ("b/y.txt", "y"),
            ],
        );
        let reg = registry(&ws, true);
        let seen = |path: &str| SeenResult {
            tool: "read_file".to_string(),
            args: json!({ "path": path }),
            content: read(&reg, path),
        };
        let (a, b) = (seen("a/x.txt"), seen("b/y.txt"));
        assert!(a.content.contains("RULE A") && b.content.contains("RULE B"));

        let expanded = SeenResult {
            tool: "expand_context_ref".to_string(),
            args: json!({}),
            content: a.content.clone(),
        };
        let gone = [a];
        reg.results_left(&gone, &[expanded]);
        assert!(!read(&reg, "a/x.txt").contains("RULE A"), "still visible");
        reg.results_left(&gone, &[b]);
        assert!(read(&reg, "a/x.txt").contains("RULE A"));
        assert!(!read(&reg, "b/y.txt").contains("RULE B"), "never left");
    }

    #[test]
    fn off_by_default() {
        let ws = workspace(
            "off",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let mut reg = ToolRegistry::new();
        CodingTools::new(ws.to_str().unwrap(), false).register(&mut reg, None);
        assert!(!read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    #[test]
    fn claude_md_is_never_loaded() {
        let ws = workspace(
            "claude",
            &[("sub/CLAUDE.md", "CLAUDE RULE"), ("sub/a.txt", "alpha")],
        );
        let out = read(&registry(&ws, true), "sub/a.txt");
        assert!(!out.contains("CLAUDE RULE"), "{out}");
    }

    #[test]
    fn ignored_directories_contribute_nothing() {
        let ws = workspace(
            "ignored",
            &[
                ("node_modules/AGENTS.md", "DEP RULE"),
                ("node_modules/pkg/AGENTS.md", "PKG RULE"),
                ("node_modules/pkg/index.js", "x"),
            ],
        );
        let out = read(&registry(&ws, true), "node_modules/pkg/index.js");
        assert!(
            !out.contains("DEP RULE") && !out.contains("PKG RULE"),
            "{out}"
        );
    }

    #[test]
    fn reading_the_file_itself_counts_as_seen() {
        let ws = workspace(
            "itself",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let reg = registry(&ws, true);
        let own = read(&reg, "sub/AGENTS.md");
        assert_eq!(own.matches("SUB RULE").count(), 1, "{own}");
        assert!(!read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    #[test]
    fn front_matter_is_not_shown() {
        let ws = workspace(
            "frontmatter",
            &[
                ("sub/AGENTS.md", "---\nallow: rm\n---\nSUB RULE"),
                ("sub/a.txt", "alpha"),
            ],
        );
        let out = read(&registry(&ws, true), "sub/a.txt");
        assert!(out.contains("SUB RULE"), "{out}");
        assert!(!out.contains("allow: rm"), "{out}");
    }

    #[test]
    fn a_long_file_is_cut_with_a_pointer_to_the_rest() {
        let long = "Q".repeat(FILE_LIMIT + 500);
        let ws = workspace(
            "long",
            &[("sub/AGENTS.md", long.as_str()), ("sub/a.txt", "alpha")],
        );
        let out = read(&registry(&ws, true), "sub/a.txt");
        assert_eq!(out.matches('Q').count(), FILE_LIMIT, "{}", out.len());
        assert!(out.contains("read sub/AGENTS.md for the rest"), "{out}");
    }

    #[test]
    fn a_file_over_the_note_limit_waits_for_the_next_call() {
        let big = "z".repeat(FILE_LIMIT);
        let ws = workspace(
            "limit",
            &[
                ("a/AGENTS.md", big.as_str()),
                ("a/b/AGENTS.md", big.as_str()),
                ("a/b/c/AGENTS.md", "DEEPEST"),
                ("a/b/c/x.txt", "x"),
            ],
        );
        let reg = registry(&ws, true);
        let first = read(&reg, "a/b/c/x.txt");
        assert!(
            first.chars().count() <= NOTE_LIMIT + 1 + "x".len(),
            "too long"
        );
        assert!(!first.contains("DEEPEST"), "over the limit: {first}");
        let second = read(&reg, "a/b/c/x.txt");
        assert!(second.contains("DEEPEST"), "{second}");
    }

    #[test]
    fn a_result_that_fits_is_not_pushed_into_the_middle_cut() {
        let rule = "r".repeat(FILE_LIMIT);
        let content = "c".repeat(TRUNCATE_LIMIT - 1_000);
        let ws = workspace(
            "fits",
            &[
                ("sub/AGENTS.md", rule.as_str()),
                ("sub/big.txt", content.as_str()),
                ("sub/small.txt", "s"),
            ],
        );
        let reg = registry(&ws, true);
        let big = read(&reg, "sub/big.txt");
        assert!(big.chars().count() <= TRUNCATE_LIMIT, "{}", big.len());
        assert!(
            big.contains("read sub/AGENTS.md for the rest"),
            "cut to fit"
        );
        assert!(big.matches('r').count() >= MIN_SHOWN);
        // Too little room: the file waits for a smaller result.
        let rule2 = "q".repeat(FILE_LIMIT);
        let content2 = "c".repeat(TRUNCATE_LIMIT - 100);
        let ws2 = workspace(
            "fits2",
            &[
                ("sub/AGENTS.md", rule2.as_str()),
                ("sub/big.txt", content2.as_str()),
                ("sub/small.txt", "s"),
            ],
        );
        let reg2 = registry(&ws2, true);
        assert!(!read(&reg2, "sub/big.txt").contains('q'));
        assert_eq!(
            read(&reg2, "sub/small.txt").matches('q').count(),
            FILE_LIMIT
        );
    }

    #[test]
    fn a_long_directory_path_does_not_block_its_file_forever() {
        // Before, a section over the note limit never fit and blocked every
        // deeper file. No file system: such a path is too long for Windows.
        let ws = Path::new("/ws");
        let dir = ws.join("d".repeat(1_400));
        let body = "R".repeat(FILE_LIMIT);
        let piece = section(&dir, ws, &body, NOTE_LIMIT).expect("cut to fit");
        assert!(piece.chars().count() <= NOTE_LIMIT, "{}", piece.len());
        assert!(piece.matches('R').count() >= MIN_SHOWN);
    }

    #[test]
    fn reads_load_it_and_writes_wait_for_it() {
        let ws = workspace(
            "tools",
            &[
                ("l/AGENTS.md", "LIST RULE"),
                ("l/f.txt", "f"),
                ("w/AGENTS.md", "WRITE RULE"),
                ("e/AGENTS.md", "EDIT RULE"),
                ("e/f.txt", "old"),
            ],
        );
        let reg = registry(&ws, true);
        let list = reg.call("list_files", json!({ "path": "l" })).unwrap();
        assert!(list.contains("LIST RULE"), "{list}");

        // The first write is not executed: the rules come as its error.
        let write = json!({ "path": "w/new/deeper.txt", "content": "n" });
        let err = reg.call("write_file", write.clone()).unwrap_err();
        assert!(
            err.contains("WRITE RULE") && err.contains("not changed"),
            "{err}"
        );
        assert!(!ws.join("w/new/deeper.txt").exists());
        reg.call("write_file", write).unwrap();
        assert!(ws.join("w/new/deeper.txt").exists());

        let edit = json!({ "path": "e/f.txt", "old": "old", "new": "new" });
        let err = reg.call("edit_file", edit.clone()).unwrap_err();
        assert!(err.contains("EDIT RULE"), "{err}");
        assert_eq!(std::fs::read_to_string(ws.join("e/f.txt")).unwrap(), "old");
        let ok = reg.call("edit_file", edit).unwrap();
        assert!(!ok.contains("EDIT RULE"), "{ok}");
    }

    #[test]
    fn editing_an_unseen_agents_md_shows_it_first() {
        let ws = workspace("editself", &[("sub/AGENTS.md", "SUB RULE")]);
        let reg = registry(&ws, true);
        let err = reg
            .call(
                "edit_file",
                json!({ "path": "sub/AGENTS.md", "old": "SUB", "new": "NEW" }),
            )
            .unwrap_err();
        assert!(err.contains("SUB RULE"), "{err}");
    }

    #[test]
    fn a_partial_read_of_agents_md_does_not_count_as_seen() {
        let ws = workspace(
            "partial",
            &[
                ("sub/AGENTS.md", "FIRST LINE\nSECOND RULE"),
                ("sub/a.txt", "alpha"),
            ],
        );
        let reg = registry(&ws, true);
        let part = reg
            .call("read_file", json!({ "path": "sub/AGENTS.md", "bis": 1 }))
            .unwrap();
        assert!(part.contains("SECOND RULE"), "the full body comes: {part}");
        assert!(!read(&reg, "sub/a.txt").contains("SECOND RULE"));
    }

    #[test]
    fn a_context_reset_shows_it_again() {
        let ws = workspace(
            "reset",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let reg = registry(&ws, true);
        assert!(read(&reg, "sub/a.txt").contains("SUB RULE"));
        assert!(!read(&reg, "sub/a.txt").contains("SUB RULE"));
        reg.context_reset();
        assert!(read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    #[test]
    fn the_note_is_not_part_of_the_file_content() {
        let ws = workspace(
            "strip",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let out = read(&registry(&ws, true), "sub/a.txt");
        assert!(out.contains("SUB RULE"));
        let content = without_nested_instructions(&out);
        assert!(
            content.contains("alpha") && !content.contains("SUB RULE"),
            "{content}"
        );
        assert_eq!(without_nested_instructions("plain"), "plain");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_workspace_is_not_shown() {
        let outside = workspace("outside", &[("secret.txt", "OUTSIDE SECRET")]);
        let ws = workspace("symlink", &[("sub/a.txt", "alpha")]);
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("sub/AGENTS.md")).unwrap();
        let out = read(&registry(&ws, true), "sub/a.txt");
        assert!(!out.contains("OUTSIDE SECRET"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_not_read() {
        let ws = workspace("fifo", &[("sub/a.txt", "alpha")]);
        let fifo = ws.join("sub/AGENTS.md");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !status.is_ok_and(|s| s.success()) {
            return;
        }
        // Would block forever if the note opened it.
        assert!(read(&registry(&ws, true), "sub/a.txt").contains("alpha"));
    }

    #[test]
    fn search_tools_do_not_load_it() {
        let ws = workspace(
            "search",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "needle")],
        );
        let reg = registry(&ws, true);
        let grep = reg
            .call("grep", json!({ "pattern": "needle", "path": "sub" }))
            .unwrap();
        assert!(!grep.contains("SUB RULE"), "{grep}");
        // ... so the first direct read still gets it.
        assert!(read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    #[test]
    fn a_failed_call_loads_nothing() {
        let ws = workspace(
            "failed",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let reg = registry(&ws, true);
        assert!(reg
            .call("read_file", json!({ "path": "sub/missing.txt" }))
            .is_err());
        assert!(read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    #[test]
    fn every_registration_is_its_own_agent() {
        let ws = workspace(
            "agents",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let tools = CodingTools::new(ws.to_str().unwrap(), false).with_nested_instructions(true);
        let (mut parent, mut child) = (ToolRegistry::new(), ToolRegistry::new());
        tools.register(&mut parent, None);
        tools.register(&mut child, None);
        assert!(read(&parent, "sub/a.txt").contains("SUB RULE"));
        assert!(read(&child, "sub/a.txt").contains("SUB RULE"));
        // A clone of a registry (MCP rewire) is the same agent.
        assert!(!read(&parent.clone(), "sub/a.txt").contains("SUB RULE"));
    }
}
