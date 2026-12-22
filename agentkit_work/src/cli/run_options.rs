//! The options of `work run` / `work resume`, checked before anything is opened.

use std::io::Write;

use agentkit::{ExitCode, OutputFormat, RunStrategy, SessionMode};

use super::flags::{
    dir_override_of, parse_flags_checked, parse_format, parse_opt, parse_parallel, workspace_of,
    Flags,
};

/// What one call of `work run` asked for.
pub(super) struct RunOptions {
    pub(super) project_id: String,
    /// Only for finding the project root. The run works in the workspace
    /// PERSISTED in the project (`WorkProject::workspace`), wherever
    /// `work run` is called from; if the two differ,
    /// `warn_workspace_mismatch` says so and changes nothing.
    pub(super) locate_workspace: String,
    pub(super) dir_override: Option<String>,
    pub(super) demo: bool,
    pub(super) provider: String,
    pub(super) show_steps: bool,
    /// `-y` or `--mode auto`: every shell command is allowed.
    pub(super) yes: bool,
    /// `--mode plan`: the plan waits for `work approve` before it is carried out.
    pub(super) plan_mode: bool,
    /// Reaches every registry, also those created by `task`/`swarm`:
    /// `CodingAgentExecutor::execute` passes it to `CodingAgentConfig::dry_run`,
    /// and `build_coding_agent` applies the block
    /// (`ToolRegistry::dry_run_blocking(is_likely_destructive)`), see
    /// `agent_framework_rs/CLAUDE.md`, "--dry-run". No copy of the heuristic
    /// is needed here.
    pub(super) dry_run: bool,
    /// A work agent always has its own instructions, so the prose part of the
    /// project instructions never reaches it. The GUARDRAILS do, and the
    /// benchmark pipeline runs SWE-bench over exactly this path, in foreign
    /// repositories. That is why the flag exists here too.
    pub(super) project_instructions: bool,
    pub(super) force: bool,
    pub(super) format: OutputFormat,
    pub(super) max_steps_override: Option<u32>,
    pub(super) parallel_override: Option<u32>,
    pub(super) strategy: RunStrategy,
}

/// Reads the options; the first bad one is reported on `err`. The order of the
/// checks decides which message a call with several mistakes gets.
pub(super) fn parse_run_options(
    args: &[String],
    err: &mut dyn Write,
) -> Result<RunOptions, ExitCode> {
    let flags = parse_flags_checked(
        "run",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--provider",
            "--max-steps",
            "--parallel",
            "--strategy",
            "--format",
            "--mode",
        ],
        &[
            "-y",
            "--yes",
            "--demo",
            "--steps",
            "--dry-run",
            "--force",
            "--no-project-instructions",
        ],
        err,
    )?;
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work run <projekt-id> [optionen]"
        );
        return Err(ExitCode::GeneralError);
    };
    let mut refuse = |e: String| {
        let _ = writeln!(err, "[FEHLER] {e}");
        ExitCode::GeneralError
    };
    let demo = flags.has(&["--demo"]);
    let provider = provider_of(&flags, demo).map_err(&mut refuse)?;
    let mode = session_mode(&flags).map_err(&mut refuse)?;
    let max_steps_override = parse_opt::<u32>(&flags, "--max-steps").map_err(&mut refuse)?;
    let parallel_override = parse_parallel(&flags, "--parallel").map_err(&mut refuse)?;
    let strategy = strategy_of(&flags).map_err(&mut refuse)?;
    Ok(RunOptions {
        project_id,
        locate_workspace: workspace_of(&flags),
        dir_override: dir_override_of(&flags),
        demo,
        provider,
        show_steps: flags.has(&["--steps"]),
        yes: flags.has(&["-y", "--yes"]) || mode == Some(SessionMode::Auto),
        plan_mode: mode == Some(SessionMode::Plan),
        dry_run: flags.has(&["--dry-run"]),
        project_instructions: !flags.has(&["--no-project-instructions"]),
        force: flags.has(&["--force"]),
        format: parse_format(flags.value(&["--format"])),
        max_steps_override,
        parallel_override,
        strategy,
    })
}

/// With `--demo` the provider is irrelevant: a bad flag or env value must
/// not stop the demo run.
fn provider_of(flags: &Flags, demo: bool) -> Result<String, String> {
    if demo {
        return Ok("demo".to_string());
    }
    resolve_provider(
        flags.value(&["--provider"]),
        std::env::var("AGENTKIT_PROVIDER").ok(),
    )
}

/// Provider for `work run/resume`: `--provider`, else `AGENTKIT_PROVIDER` (the
/// main CLI has loaded `.env` and `~/.agentkit/config.json` into the
/// environment before the `work` dispatch), else `auto`; checked like in the
/// main CLI ([`agentkit::demo::parse_provider`]), so project content never
/// silently goes to a provider nobody chose.
fn resolve_provider(flag: Option<String>, env: Option<String>) -> Result<String, String> {
    agentkit::demo::parse_provider(&flag.or(env).unwrap_or_else(|| "auto".to_string()))
}

/// `--mode` wie beim Einzelagenten: `auto` = `-y`, `plan` = die Zerlegung
/// wartet vor der Umsetzung auf `work approve` (siehe
/// `ensure_reviewed_plan_item`). Ein Tippfehler bricht ab, statt still
/// ohne Halt loszuarbeiten.
fn session_mode(flags: &Flags) -> Result<Option<SessionMode>, String> {
    let Some(wert) = flags.value(&["--mode"]) else {
        return Ok(None);
    };
    match SessionMode::parse(&wert) {
        Some(mode) => Ok(Some(mode)),
        None => Err(format!(
            "--mode '{wert}' unbekannt (nachfragen | auto | plan)."
        )),
    }
}

/// Ausführungs-Strategie der Item-Agenten. Dieselbe Abbildung wie beim
/// Einzelagenten (`-s plan_execute`); ein unbekannter Wert fällt dort
/// bewusst auf ReAct zurück, statt den Lauf abzubrechen.
fn strategy_of(flags: &Flags) -> Result<RunStrategy, String> {
    let strategy = flags
        .value(&["--strategy"])
        .map(|s| agentkit::run_strategy_from_str(&s))
        .unwrap_or_default();
    // Nur-Planen setzt nichts um: ein Item-Agent damit käme nie zu
    // 'work_submit', jeder Versuch scheiterte. Das Zerlegen ist hier ohnehin
    // das Planungs-Item.
    if matches!(strategy, RunStrategy::Planning(_)) {
        return Err(
            "--strategy planning setzt nichts um und taugt nicht für Work Items \
             (react | plan | plain | plan_execute)."
                .to_string(),
        );
    }
    Ok(strategy)
}
