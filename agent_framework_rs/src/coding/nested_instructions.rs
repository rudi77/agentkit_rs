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
//! A directory counts as seen from the next model step on, once the result with
//! its note was part of a request: every write of the same response is refused
//! too (issue #421). Per directory and user turn, writes are refused in at most
//! one model step. If the note is needed again later in the turn, the write
//! runs and the note comes with its result. Otherwise a context too small to
//! keep the note would block every write forever.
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
//! from the context then. When ctxman drops single results on its own, the
//! directories whose note came with them no longer count, except while the
//! agent has to ask with its full history, which still shows them. They are
//! found by the identity of the call that showed the note
//! ([`crate::tools::carrier_id`]), never by its text, which any file or tool can
//! contain. A note that shortening cut out of its result was never shown.

use super::{is_ignored, kanonisch, read_utf8, CodingTools};
use crate::memory::TRUNCATE_LIMIT;
use crate::tools::{carrier_id, carry_text, carry_whole_result, CarrierChange, CarrierId, ToolFn};
use serde_json::Value;
use std::collections::HashMap;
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

/// Which `AGENTS.md` this agent has already seen. One state per registry
/// (`CodingTools::register`): a sub-agent has its own context and gets the
/// note again, while the clones of one registry (MCP rewire) share it.
pub(super) type Seen = Arc<Mutex<SeenDirs>>;

#[derive(Default)]
pub(super) struct SeenDirs {
    /// Directories whose instructions were shown, or that have none to show.
    dirs: HashMap<PathBuf, Shown>,
    /// Directories that refused a write in this user turn -> the step.
    refused: HashMap<PathBuf, u64>,
    /// Counts the model steps.
    step: u64,
    /// The request of this step was the full history, not the managed context.
    full_history: bool,
}

struct Shown {
    /// The call whose result shows the instructions. `None`: there is nothing
    /// to show, or the call was not one of an agent.
    carrier: Option<CarrierId>,
    /// The result was part of a request. Without a carrier nobody can tell:
    /// true at once.
    visible: bool,
    /// The managed context dropped the result; only the full history has it.
    dropped: bool,
}

impl SeenDirs {
    /// The conversation was reset, rewound or compacted.
    pub(super) fn clear(&mut self) {
        self.dirs.clear();
    }

    pub(super) fn carrier_changed(&mut self, change: CarrierChange) {
        match change {
            CarrierChange::UserTurn => self.refused.clear(),
            CarrierChange::Step { left, full_history } => {
                self.step += 1;
                self.full_history = full_history;
                for shown in self.dirs.values_mut() {
                    shown.visible = true;
                    shown.dropped |= shown.carrier.is_some_and(|c| left.contains(&c));
                }
            }
            CarrierChange::Cut { carrier } => {
                self.dirs.retain(|_, shown| shown.carrier != Some(carrier));
            }
        }
    }

    /// [`Shown::visible`] of `dir`; `None` if the present context does not show
    /// its instructions.
    fn visible(&self, dir: &Path) -> Option<bool> {
        let shown = self.dirs.get(dir)?;
        (self.full_history || !shown.dropped).then_some(shown.visible)
    }

    /// The running call shows the instructions of `dir`.
    fn show(&mut self, dir: &Path) {
        let carrier = carrier_id();
        // A newer carrier does not hide what an older one already showed.
        let visible = carrier.is_none() || self.visible(dir) == Some(true);
        self.dirs.insert(
            dir.to_path_buf(),
            Shown {
                carrier,
                visible,
                dropped: false,
            },
        );
    }
}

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
            return write_with_note(&inner, args.clone(), path, &tools, &seen);
        }
        let mut result = inner(args.clone())?;
        let ranged = args.get("von").is_some() || args.get("bis").is_some();
        // A soft error does not show the file.
        let whole = full_read && !ranged && !result.starts_with("ERROR");
        let budget = budget(result.chars().count());
        if let Some(note) = tools.nested_instructions_after_read(path, whole, budget, &seen) {
            result.push_str(&note);
        }
        Ok(result)
    })
}

/// Runs a writing tool, or refuses while the model has not seen the
/// instructions on the way (see the module doc). The target may not
/// exist yet: its nearest existing directory counts.
fn write_with_note(
    inner: &ToolFn,
    args: Value,
    path: &str,
    tools: &CodingTools,
    seen: &Seen,
) -> Result<String, String> {
    let workspace = &tools.inner.workspace;
    let dir = tools
        .safe_write(path)
        .ok()
        .and_then(|target| existing_dir(&target));
    let Some(dir) = dir else { return inner(args) };
    let refusal = seen
        .lock()
        .ok()
        .and_then(|mut s| s.refusal(workspace, &dir));
    if let Some(note) = refusal {
        return Err(format!(
            "{path} was not changed: its directory has project instructions you \
             have not seen yet. Read them and repeat the call only if they allow it.\
             {note}"
        ));
    }
    let result = inner(args);
    let len = match &result {
        Ok(text) | Err(text) => text.chars().count(),
    };
    let note = seen
        .lock()
        .ok()
        .and_then(|mut s| s.note(workspace, &dir, None, budget(len)));
    let note = note.unwrap_or_default();
    result.map(|r| r + &note).map_err(|e| e + &note)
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

impl SeenDirs {
    /// The note for `dir` (canonical, existing): every not yet seen `AGENTS.md`
    /// in the directories below `workspace` down to `dir`, outermost first, in
    /// at most `budget` characters. The workspace's own file is in the system
    /// prompt already. `own` is a file whose full content the tool result
    /// already shows: it counts as seen without being repeated. `None` when
    /// there is nothing new, and for a `dir` outside the workspace
    /// (`--add-dir`, `--allow-read`): those roots have no place in the
    /// workspace's instruction tree.
    ///
    /// The search stops at an ignored directory (`node_modules`, `target`, …,
    /// see [`is_ignored`]): an `AGENTS.md` shipped inside a dependency or a
    /// build output is not this project's instruction. A file that is a symlink
    /// to a place outside the workspace, or not a regular file, or over the
    /// read limit of `read_file`, is never shown.
    pub(super) fn note(
        &mut self,
        workspace: &Path,
        dir: &Path,
        own: Option<&Path>,
        budget: usize,
    ) -> Option<String> {
        self.unseen(workspace, dir, own, budget, false)
    }

    /// The note a write below `dir` is refused with. Directories that refused
    /// in an earlier step of this user turn do not count. `None`: the write may
    /// run.
    fn refusal(&mut self, workspace: &Path, dir: &Path) -> Option<String> {
        self.unseen(workspace, dir, None, NOTE_LIMIT, true)
    }

    /// See [`SeenDirs::note`] and, with `refuse`, [`SeenDirs::refusal`].
    fn unseen(
        &mut self,
        workspace: &Path,
        dir: &Path,
        own: Option<&Path>,
        budget: usize,
        refuse: bool,
    ) -> Option<String> {
        let rel = dir.strip_prefix(workspace).ok()?;
        let mut note = String::new();
        // Shown by another call of this step, which the model has not read yet.
        let mut waiting = String::new();
        let mut current = workspace.to_path_buf();
        for part in rel.components() {
            current.push(part);
            if is_ignored(&current) {
                break;
            }
            if refuse && self.refused.get(&current).is_some_and(|s| *s != self.step) {
                continue;
            }
            let visible = self.visible(&current);
            if refuse && visible == Some(false) {
                self.refused.insert(current.clone(), self.step);
                waiting.push_str(&format!(
                    " Those of {}/ come with another result of this step.",
                    relative(&current, workspace)
                ));
                continue;
            }
            // Only `own` can be a second, newer carrier of a shown directory.
            if visible.is_some() && own.is_none() {
                continue;
            }
            // Not there (yet): it may be created later, so nothing is marked.
            let Some(file) = kanonisch(&current.join(crate::PROJECT_INSTRUCTIONS)) else {
                continue;
            };
            if own == Some(file.as_path()) {
                self.show(&current);
                carry_whole_result();
                continue;
            }
            if visible.is_some() {
                continue;
            }
            // Same checks as `read_file`: inside the workspace (a symlink must
            // not lead out), a regular file (a FIFO would block), bounded size.
            let raw = if file.starts_with(workspace) {
                read_utf8(&file).ok().flatten().unwrap_or_default()
            } else {
                String::new()
            };
            let body = crate::skills::body_after_frontmatter(&raw).trim();
            if body.is_empty() {
                let nothing = Shown {
                    carrier: None,
                    visible: true,
                    dropped: false,
                };
                self.dirs.insert(current.clone(), nothing);
                continue;
            }
            let room = budget.saturating_sub(note.chars().count());
            let Some(piece) = section(&current, workspace, body, room) else {
                break;
            };
            self.show(&current);
            if refuse {
                self.refused.insert(current.clone(), self.step);
            }
            carry_text(&piece);
            note.push_str(&piece);
        }
        let text = waiting + &note;
        (!text.is_empty()).then_some(text)
    }
}

/// `dir` below `workspace`, with `/`.
fn relative(dir: &Path, workspace: &Path) -> String {
    dir.strip_prefix(workspace)
        .unwrap_or(dir)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// One file's part of the note in at most `room` characters: where it comes
/// from, what it covers, the body (cut at [`FILE_LIMIT`] or to fit). `None`
/// when less than [`MIN_SHOWN`] characters of the body would fit.
fn section(dir: &Path, workspace: &Path, body: &str, room: usize) -> Option<String> {
    let rel = relative(dir, workspace);
    let file = crate::PROJECT_INSTRUCTIONS;
    let header = format!(
        "{MARKER}{rel}/{file}, shown once. They apply to everything below {rel}/ and take \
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

    /// Calls `read_file` like the agent does and returns its carrier id too.
    fn tracked_read(reg: &ToolRegistry, path: &str) -> (String, Option<CarrierId>) {
        crate::tools::track_carrier(|| read(reg, path))
    }

    /// A note is tied to the call that showed it, not to its text.
    #[test]
    fn only_the_directory_whose_carrier_left_is_shown_again() {
        let ws = workspace(
            "carrier",
            &[
                ("a/AGENTS.md", "RULE A"),
                ("a/x.txt", "x"),
                ("b/AGENTS.md", "RULE B"),
                ("b/y.txt", "y"),
            ],
        );
        let reg = registry(&ws, true);
        let (first, a) = tracked_read(&reg, "a/x.txt");
        assert!(first.contains("RULE A"));
        let (_, b) = tracked_read(&reg, "b/y.txt");
        assert!(b.is_some() && a != b);
        assert_eq!(tracked_read(&reg, "a/x.txt").1, None, "carries nothing");

        // A file that quotes the note word for word is no carrier.
        std::fs::write(ws.join("quote.txt"), &first).unwrap();
        assert_eq!(tracked_read(&reg, "quote.txt").1, None);

        reg.step_started(&[a.unwrap()]);
        assert!(read(&reg, "a/x.txt").contains("RULE A"));
        assert!(!read(&reg, "b/y.txt").contains("RULE B"), "never left");
    }

    /// The newest full read of the file is what the model still sees; a read
    /// that failed or showed a part only is no carrier.
    #[test]
    fn a_full_read_of_the_file_is_a_carrier_too() {
        let ws = workspace(
            "carrier_own",
            &[("sub/AGENTS.md", "SUB RULE"), ("sub/a.txt", "alpha")],
        );
        let reg = registry(&ws, true);
        let (_, note) = tracked_read(&reg, "sub/a.txt");
        let (part, id) = crate::tools::track_carrier(|| {
            reg.call(
                "read_file",
                json!({"path": "sub/AGENTS.md", "von": 1, "bis": 1}),
            )
        });
        assert!(part.is_ok() && id.is_none());
        let (_, own) = tracked_read(&reg, "sub/AGENTS.md");
        reg.step_started(&[note.unwrap()]);
        assert!(!read(&reg, "sub/a.txt").contains("SUB RULE"), "still seen");
        reg.step_started(&[own.unwrap()]);
        assert!(read(&reg, "sub/a.txt").contains("SUB RULE"));
    }

    /// In one step per directory and user turn writes wait for the
    /// instructions; after that these come with the result of the write.
    #[test]
    fn a_directory_refuses_writes_in_one_step_per_user_turn() {
        let ws = workspace("refuse", &[("sub/AGENTS.md", "SUB RULE")]);
        let reg = registry(&ws, true);
        let write = || {
            crate::tools::track_carrier(|| {
                reg.call("write_file", json!({"path": "sub/new.txt", "content": "x"}))
            })
        };
        reg.user_turn_started();
        let (refused, id) = write();
        assert!(refused.unwrap_err().contains("SUB RULE"));
        // The same response writes again, before the model read the rule.
        let (again, none) = write();
        let again = again.unwrap_err();
        assert!(again.contains("Those of sub/ come with"), "{again}");
        assert_eq!(none, None);
        assert!(!ws.join("sub/new.txt").exists());

        reg.step_started(&[id.unwrap()]);
        let (written, id) = write();
        assert!(
            written.unwrap().contains("SUB RULE"),
            "gone, so shown again"
        );
        assert!(ws.join("sub/new.txt").exists());
        assert!(!write().0.unwrap().contains("SUB RULE"), "still visible");

        reg.user_turn_started();
        reg.step_started(&[id.unwrap()]);
        assert!(write().0.is_err(), "a new turn may refuse again");
    }

    /// Re-reading instructions the model already saw does not hide them.
    #[test]
    fn a_second_read_of_seen_instructions_refuses_no_write() {
        let ws = workspace("reread", &[("sub/AGENTS.md", "SUB RULE")]);
        let reg = registry(&ws, true);
        reg.user_turn_started();
        reg.step_started(&[]);
        tracked_read(&reg, "sub/AGENTS.md");
        reg.step_started(&[]);
        tracked_read(&reg, "sub/AGENTS.md");
        let args = json!({"path": "sub/new.txt", "content": "x"});
        let (written, _) = crate::tools::track_carrier(|| reg.call("write_file", args));
        assert!(written.is_ok(), "{written:?}");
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
