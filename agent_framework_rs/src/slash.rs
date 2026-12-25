//! The slash commands that REPL and TUI share: each function decides and acts,
//! the frontend only shows the returned lines in its own colors. What only one
//! frontend has (a busy check, an open plan, the session file) stays there.

use crate::app::context_report;
use crate::{
    Agent, CodingTools, InitOutcome, ModelEntry, RewindOutcome, SessionMode, ShortTermMemory,
    SwitchLlm,
};

/// What a line says, for the frontend to pick its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Heading,
    Info,
    Muted,
    Success,
    Warning,
    Error,
}

pub type SlashLine = (Tone, String);

fn line(tone: Tone, text: impl Into<String>) -> SlashLine {
    (tone, text.into())
}

/// `/undo [all|list]` takes back the changes of the file tools, newest first.
/// Side effects of a shell command are not tracked and not claimed.
pub fn undo(coding: Option<&CodingTools>, rest: &[&str]) -> Vec<SlashLine> {
    let Some(coding) = coding else {
        return vec![line(
            Tone::Muted,
            "No file tools in this session — nothing to undo.",
        )];
    };
    let done = |msg: String| line(Tone::Success, format!("✓ {msg}"));
    match rest {
        [] | ["all" | "alle" | "list" | "liste"] if coding.checkpoint_count() == 0 => {
            vec![line(Tone::Muted, "No file change to undo.")]
        }
        ["all" | "alle"] => coding.undo_all().into_iter().map(done).collect(),
        ["list" | "liste"] => {
            let mut lines = vec![line(Tone::Heading, "Can be undone (newest first):")];
            let paths = coding.checkpoint_paths().into_iter();
            lines.extend(paths.map(|p| line(Tone::Info, format!("  {p}"))));
            lines
        }
        [] => {
            let mut lines: Vec<_> = coding.undo_last().into_iter().map(done).collect();
            let left = coding.checkpoint_count();
            if left > 0 {
                lines.push(line(
                    Tone::Muted,
                    format!("{left} more change(s) can be undone (/undo all)"),
                ));
            }
            lines
        }
        _ => vec![line(Tone::Warning, "Usage: /undo [all|list]")],
    }
}

/// Result of [`rewind`].
#[derive(Debug, PartialEq)]
pub enum Rewind {
    /// No turn was named: the user messages of all turns, oldest first.
    Turns(Vec<String>),
    /// Nothing changed; the line says why.
    Refused(SlashLine),
    /// The history was cut. A session file must be written again now, else the
    /// next start would load the old history.
    Done(Vec<SlashLine>),
}

/// `/rewind [n]` and `/fork [n] [file]` (`head` names which): drop turn `n` and
/// everything after it. `/fork` saves the old history to a file first.
pub fn rewind(agent: &mut Agent, head: &str, rest: &[&str]) -> Rewind {
    let refused = |text: String| Rewind::Refused(line(Tone::Warning, text));
    let fork = head == "fork";
    let starts = agent.memory.turn_starts();
    let Some(arg) = rest.first() else {
        if starts.is_empty() {
            return Rewind::Refused(line(Tone::Muted, "(no turns in the history yet)"));
        }
        let text = |i: &usize| crate::memory::content(&agent.memory.messages[*i]).to_string();
        return Rewind::Turns(starts.iter().map(text).collect());
    };
    let turn = match arg.parse::<usize>() {
        Ok(turn) if fork || rest.len() == 1 => turn,
        _ => {
            let file = if fork { " [file]" } else { "" };
            return refused(format!("Usage: /{head} [<turn-number>]{file}"));
        }
    };
    // Check first, write second: the branch file is only written when the cut
    // will succeed, else a file would stay behind for a rewind that never
    // happened.
    if turn == 0 || turn > starts.len() {
        return refused(format!(
            "Turn {turn} does not exist — /{head} lists the turns."
        ));
    }
    let mut lines = Vec::new();
    if fork {
        let path = match &rest[1..] {
            [] => crate::free_fork_path(turn),
            // Joined again: a path may contain spaces.
            words => words.join(" "),
        };
        if std::path::Path::new(&path).exists() {
            return refused(format!(
                "{path} already exists — not overwriting an earlier branch, nothing changed."
            ));
        }
        if let Err(e) = agent.memory.save(&path) {
            return refused(format!("Saving the branch failed, nothing changed: {e}"));
        }
        lines.push(line(
            Tone::Success,
            format!("✓ Previous branch saved: {path}"),
        ));
    }
    let before = agent.memory.messages.len();
    let outcome = agent.rewind_to_turn(turn);
    if matches!(outcome, RewindOutcome::NoSuchTurn) {
        return refused("Rewind not executed.".to_string());
    }
    let left = agent.memory.messages.len();
    lines.push(line(
        Tone::Success,
        format!(
            "✓ Back before turn {turn} ({} messages dropped, {left} left)",
            before - left
        ),
    ));
    if matches!(outcome, RewindOutcome::ContextManaged) {
        lines.push(line(
            Tone::Warning,
            "The history is cut, but the managed context could not be rebuilt. \
             /fork saved the old branch; otherwise restart with --no-ctx.",
        ));
    }
    Rewind::Done(lines)
}

/// `/compact [hint]` condenses the context now instead of at the token budget
/// (or the watermark of ctxman). The hint steers the summary.
pub fn compact(agent: &mut Agent, rest: &[&str]) -> Vec<SlashLine> {
    let hint = rest.join(" ");
    let mut lines = Vec::new();
    if !hint.is_empty() && agent.context_managed() {
        lines.push(line(
            Tone::Warning,
            "The hint has no effect: with --ctx, ctxman condenses the context and takes no hint.",
        ));
    }
    // From the report, not `memory.tokens()`: with ctxman `memory` is only the
    // mirror and would show the same number before and after.
    let before = context_report(agent).total;
    let compacted = agent.compact_now(Some(hint.as_str()));
    #[cfg(feature = "ctxman")]
    let error = agent.context.as_ref().and_then(|c| c.compaction_error());
    #[cfg(not(feature = "ctxman"))]
    let error: Option<String> = None;
    if let Some(error) = &error {
        lines.push(line(
            Tone::Warning,
            format!("The compaction failed: {error}"),
        ));
    }
    if !compacted && error.is_some() {
        return lines;
    }
    let failed = error.is_some();
    lines.push(if compacted {
        let after = context_report(agent).total;
        line(
            Tone::Success,
            match failed {
                true => {
                    format!("✓ Compacted only as far as possible without the model (~{before} → ~{after} tokens)")
                }
                false => format!("✓ Context compacted (~{before} → ~{after} tokens)"),
            },
        )
    } else {
        line(
            Tone::Muted,
            "Nothing to compact — the history is still short.",
        )
    });
    lines
}

/// `/export [file] [--json]`. Without a file the first part of the result is a
/// shortened Markdown view for the frontend to show; tool results would
/// otherwise flood the screen.
pub fn export(memory: &ShortTermMemory, rest: &[&str]) -> (Option<String>, SlashLine) {
    let as_json = rest.contains(&"--json");
    let Some(path) = rest.iter().find(|a| !a.starts_with("--")) else {
        if as_json {
            let usage = "JSON needs a file: /export <file> --json";
            return (None, line(Tone::Warning, usage));
        }
        let note = "Shortened view — /export <file> writes the full history.";
        return (Some(memory.to_markdown(false)), line(Tone::Muted, note));
    };
    let written = if as_json {
        memory.save(path)
    } else {
        std::fs::write(path, memory.to_markdown(true)).map_err(|e| e.to_string())
    };
    let result = match written {
        Ok(()) => line(
            Tone::Success,
            format!(
                "✓ History written: {path} ({} messages)",
                memory.messages.len()
            ),
        ),
        Err(e) => line(Tone::Error, format!("Export failed: {e}")),
    };
    (None, result)
}

/// `/init` creates a skeleton for the project instructions; an existing file is
/// never overwritten (see [`crate::init_project_instructions`]).
pub fn init(workspace: &str) -> SlashLine {
    match crate::init_project_instructions(workspace) {
        Ok(InitOutcome::Created(path)) => line(
            Tone::Success,
            format!("✓ {} created — fill it in and restart.", path.display()),
        ),
        Ok(InitOutcome::Exists(path)) => line(
            Tone::Warning,
            format!("{} already exists — nothing changed.", path.display()),
        ),
        Err(e) => line(Tone::Error, format!("Creating the file failed: {e}")),
    }
}

/// `/mode [ask|auto|plan]`. With `Some(mode)` the frontend switches to it.
pub fn mode(current: SessionMode, rest: &[&str]) -> (Option<SessionMode>, SlashLine) {
    match rest {
        [] => (
            None,
            line(
                Tone::Info,
                format!("{} (/mode ask | auto | plan)", current.describe()),
            ),
        ),
        [name] => match SessionMode::parse(name) {
            Some(mode) => (
                Some(mode),
                line(Tone::Success, format!("✓ {}", mode.describe())),
            ),
            None => (
                None,
                line(
                    Tone::Warning,
                    format!("Unknown mode '{name}' (ask | auto | plan)"),
                ),
            ),
        },
        _ => (None, line(Tone::Warning, "Usage: /mode [ask|auto|plan]")),
    }
}

/// `/model [name]` shows the active model and the `models` of `config.json`, or
/// switches to one of them. `Some(label)` = the new model.
///
/// The switch happens inside [`SwitchLlm`], which sub-agents and swarm hold
/// too: they follow, and the history stays.
pub fn model(
    switch: &SwitchLlm,
    models: &[ModelEntry],
    rest: &[&str],
    reasoning_effort: Option<&str>,
) -> (Option<String>, Vec<SlashLine>) {
    if let Some(name) = rest.first() {
        return match crate::demo::switch_model(switch, models, name, reasoning_effort) {
            Ok(label) => {
                let text = format!("✓ Model: {label}");
                (Some(label), vec![line(Tone::Success, text)])
            }
            Err(e) => (None, vec![line(Tone::Warning, e)]),
        };
    }
    let mut lines = vec![line(Tone::Heading, format!("Model: {}", switch.label()))];
    lines.extend(models.iter().map(|m| {
        line(
            Tone::Info,
            format!("  {:<16} {}:{}", m.name, m.provider, m.model),
        )
    }));
    lines.push(line(
        Tone::Muted,
        if models.is_empty() {
            "No choice: config.json lists no \"models\"."
        } else {
            "Switch: /model <name>"
        },
    ));
    (None, lines)
}

/// `/add-dir` and `/workspace` (`head` names which), see [`crate::workspaces`].
/// `name` is the named workspace of the session.
pub fn workspace(
    head: &str,
    rest: &[&str],
    coding: Option<&CodingTools>,
    name: &mut Option<String>,
) -> Vec<SlashLine> {
    let Some(coding) = coding else {
        return vec![line(
            Tone::Muted,
            "No file tools in this session — no workspace to manage.",
        )];
    };
    let config_dir = crate::config::config_dir();
    let result = if head == "add-dir" {
        crate::workspaces::add_dir_command(rest, coding, name.as_deref(), config_dir.as_deref())
    } else {
        crate::workspaces::workspace_command(rest, coding, name, config_dir.as_deref())
    };
    match result {
        Ok(lines) => lines
            .into_iter()
            .map(|l| {
                let done = l.starts_with('✓');
                line(if done { Tone::Success } else { Tone::Info }, l)
            })
            .collect(),
        Err(e) => vec![line(Tone::Warning, e)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeLlm;
    use std::sync::Arc;

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentkit_slash_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn agent_with_turns(turns: usize) -> Agent {
        let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![]))).build();
        for n in 1..=turns {
            agent.memory.add_user(&format!("question {n}"));
            agent
                .memory
                .add(serde_json::json!({"role": "assistant", "content": "answer"}));
        }
        agent
    }

    /// A typo must not take back a change.
    #[test]
    fn undo_with_an_unknown_argument_changes_nothing() {
        let ws = tmp_dir("undo");
        let coding = CodingTools::new(ws.to_str().unwrap(), false);
        coding.write_file("a.txt", "x").unwrap();
        assert_eq!(undo(Some(&coding), &["lsit"])[0].0, Tone::Warning);
        assert_eq!(coding.checkpoint_count(), 1);
        assert_eq!(undo(Some(&coding), &[])[0].0, Tone::Success);
        assert!(!ws.join("a.txt").exists());
        assert_eq!(undo(Some(&coding), &["list"])[0].0, Tone::Muted);
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn rewind_refuses_extra_words_and_unknown_turns() {
        let mut agent = agent_with_turns(3);
        for rest in [&["2", "extra"][..], &["0"], &["4"], &["x"]] {
            assert!(matches!(
                rewind(&mut agent, "rewind", rest),
                Rewind::Refused(_)
            ));
        }
        assert_eq!(agent.memory.turn_starts().len(), 3);
        assert!(matches!(rewind(&mut agent, "rewind", &[]), Rewind::Turns(t) if t.len() == 3));
        assert!(matches!(
            rewind(&mut agent, "rewind", &["2"]),
            Rewind::Done(_)
        ));
        assert_eq!(agent.memory.turn_starts().len(), 1);
    }

    /// Spaces belong to the path, and an existing file is never overwritten.
    #[test]
    fn fork_saves_to_the_whole_path_once() {
        let dir = tmp_dir("fork");
        let file = dir.join("my file.json");
        let path = file.to_str().unwrap().to_string();
        let words: Vec<&str> = std::iter::once("2").chain(path.split(' ')).collect();
        let mut agent = agent_with_turns(3);
        assert!(matches!(
            rewind(&mut agent, "fork", &words),
            Rewind::Done(_)
        ));
        let saved = ShortTermMemory::load(&path).unwrap();
        assert_eq!(saved.turn_starts().len(), 3);

        let mut agent = agent_with_turns(2);
        assert!(matches!(
            rewind(&mut agent, "fork", &words),
            Rewind::Refused(_)
        ));
        assert_eq!(agent.memory.turn_starts().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mode_switches_only_for_a_known_name() {
        let ask = SessionMode::Ask;
        assert_eq!(mode(ask, &["plan"]).0, Some(SessionMode::Plan));
        for rest in [&[][..], &["nope"], &["plan", "extra"]] {
            assert_eq!(mode(ask, rest).0, None);
        }
    }

    #[test]
    fn export_shows_shortened_and_writes_in_full() {
        let dir = tmp_dir("export");
        let memory = agent_with_turns(1).memory;
        assert!(export(&memory, &[]).0.unwrap().contains("question 1"));
        assert_eq!(export(&memory, &["--json"]).1 .0, Tone::Warning);
        let file = dir.join("h.json");
        let result = export(&memory, &[file.to_str().unwrap(), "--json"]);
        assert_eq!((result.0, result.1 .0), (None, Tone::Success));
        let saved = ShortTermMemory::load(file.to_str().unwrap()).unwrap();
        assert_eq!(saved.messages, memory.messages);
        std::fs::remove_dir_all(&dir).ok();
    }
}
