//! Nested `AGENTS.md`: instructions of a subdirectory reach the agent when it
//! first touches a path in that directory.
//!
//! The workspace `AGENTS.md` goes into the system prompt at start (see
//! [`crate::load_project_instructions`]). A subdirectory's file is not read at
//! start: a monorepo can carry dozens of them, and most never matter for the
//! task. Instead the tools that name one path (`read_file`, `list_files`,
//! `write_file`, `edit_file`) append it to their result the first time the
//! agent reaches a path below it. Only `AGENTS.md` counts, never `CLAUDE.md`
//! (issue #89: one instruction source).
//!
//! Same trust as the workspace file: the body is shown as project
//! instructions. Its front matter is NOT applied: guardrails come from the
//! files loaded at start, and a file found halfway through a run must not
//! change the shell policy (a nested `allow` would also skip the confirmation
//! the workspace file needs, #57).

use super::{is_ignored, CodingTools};
use crate::tools::ToolFn;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The tools that get the note: each names exactly one path in `path`. The
/// search tools (`grep`, `glob_files`) are left out on purpose: one call
/// covers a whole tree, and loading every file below it is the start-time
/// cost this design avoids.
pub(super) const TOOLS: &[&str] = &["read_file", "list_files", "write_file", "edit_file"];

/// Characters of one file's body that are shown. Tool results are cut in the
/// middle at [`crate::memory::TRUNCATE_LIMIT`] (16,000) and the tail keeps two
/// thirds; with [`NOTE_LIMIT`] the note stays inside that tail.
const FILE_LIMIT: usize = 4_000;

/// Characters of the whole note of one call. A file that no longer fits stays
/// unloaded and comes with the next call that reaches it.
const NOTE_LIMIT: usize = 8_000;

/// Directories whose `AGENTS.md` this agent has already seen. One set per
/// registry (`CodingTools::register`): a sub-agent has its own context and
/// gets the note again, while the clones of one registry (MCP rewire) share
/// it.
pub(super) type Seen = Arc<Mutex<HashSet<PathBuf>>>;

/// Wraps `inner` so that a successful call appends the note for its `path`.
/// An `Err` passes through unchanged and loads nothing.
pub(super) fn wrap(inner: ToolFn, tools: CodingTools, seen: Seen) -> ToolFn {
    Arc::new(move |args: Value| {
        let mut result = inner(args.clone())?;
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        if let Some(note) = tools.nested_instructions_note(path, &seen) {
            result.push_str(&note);
        }
        Ok(result)
    })
}

/// The note for `target` (canonical, existing): every not yet seen
/// `AGENTS.md` in the directories below `workspace` down to the one that
/// holds `target` (or `target` itself, if it is a directory), outermost
/// first. The workspace's own file is in the system prompt already.
/// `None` when there is nothing new, and for a target outside the workspace
/// (`--add-dir`, `--allow-read`): those roots have no place in the workspace's
/// instruction tree.
///
/// The search stops at an ignored directory (`node_modules`, `target`, …,
/// see [`is_ignored`]): an `AGENTS.md` shipped inside a dependency or a build
/// output is not this project's instruction.
pub(super) fn note(
    workspace: &Path,
    target: &Path,
    seen: &Mutex<HashSet<PathBuf>>,
) -> Option<String> {
    let dir = if target.is_dir() {
        target
    } else {
        target.parent()?
    };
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
        let file = current.join(crate::PROJECT_INSTRUCTIONS);
        // The agent reads the file itself: its content is already the result.
        if file == target {
            seen.insert(current.clone());
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        let body = crate::skills::body_after_frontmatter(&raw).trim();
        if body.is_empty() {
            seen.insert(current.clone());
            continue;
        }
        let piece = section(&current, workspace, body);
        if note.chars().count() + piece.chars().count() > NOTE_LIMIT {
            break;
        }
        seen.insert(current.clone());
        note.push_str(&piece);
    }
    (!note.is_empty()).then_some(note)
}

/// One file's part of the note: where it comes from, what it covers, the body
/// (cut at [`FILE_LIMIT`]).
fn section(dir: &Path, workspace: &Path, body: &str) -> String {
    let rel = dir
        .strip_prefix(workspace)
        .unwrap_or(dir)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let total = body.chars().count();
    let shown: String = body.chars().take(FILE_LIMIT).collect();
    let cut = if total > FILE_LIMIT {
        format!(
            "\n…[{} of {total} characters shown; read {rel}/{} for the rest]",
            FILE_LIMIT,
            crate::PROJECT_INSTRUCTIONS
        )
    } else {
        String::new()
    };
    format!(
        "\n\n[Project instructions from {rel}/{file}, shown once. They apply to \
         everything below {rel}/ and take precedence over the workspace {file} \
         where they conflict.]\n{shown}{cut}",
        file = crate::PROJECT_INSTRUCTIONS
    )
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
    fn list_write_and_edit_load_it_too() {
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
        let write = reg
            .call("write_file", json!({ "path": "w/new.txt", "content": "n" }))
            .unwrap();
        assert!(write.contains("WRITE RULE"), "{write}");
        let edit = reg
            .call(
                "edit_file",
                json!({ "path": "e/f.txt", "old": "old", "new": "new" }),
            )
            .unwrap();
        assert!(edit.contains("EDIT RULE"), "{edit}");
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
