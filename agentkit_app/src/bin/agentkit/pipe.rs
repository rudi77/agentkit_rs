//! Der Unix-Werkzeug-Rahmen: One-shot, `--each`, `--patch`, die Ausgabeformate,
//! `-o`, `--timeout` und `--usage-file`.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::coding::ApproveFn;
use agentkit::strategy::TurnSource;
use agentkit::{
    build_task, classify_outcome, count_tokens_text, extract_json, new_cancel, Agent, ExitCode,
    McpHub, Usage, JSON_SYSTEM,
};

use super::args::Args;
use super::aufbau::{build_agent, build_mcp_hub, graph_session_end};
use super::ausfuehren::{run_task, TokenBudget, TraceSink};
use super::freigabe::policy_ohne_rueckfrage;
use super::render::Renderer;
use super::sitzung::{load_session, save_session};
use super::terminal::{self, eprintln};
use super::{Pal, BUILT_MODEL, CURRENT_CANCEL, OUTPUT, RUN_USAGE, TIMED_OUT, USAGE_FILE};

// ------------------------------------------------------- Unix-Werkzeug-Rahmen

/// Kombinationen der Pipe-Optionen, die sich widersprechen — lieber eine klare
/// Absage (Exit 3) als ein still ignoriertes Flag.
pub(super) fn check_pipe_flags(args: &Args) -> Result<(), String> {
    if args.check && args.schema.is_some() {
        return Err(
            "--check und --schema schließen sich aus (--check hat sein eigenes Schema).".into(),
        );
    }
    if args.patch && args.each {
        return Err("--patch und --each schließen sich aus.".into());
    }
    if args.patch && args.stream_json {
        return Err(
            "--patch und --format stream-json schließen sich aus (stdout trägt den Diff).".into(),
        );
    }
    if args.jobs > 1 && !args.each {
        eprintln!("[WARN] -j wirkt nur zusammen mit --each — hier ignoriert.");
    }
    Ok(())
}

/// The options in use that only a one-shot run carries out and that promise
/// something: `--patch` to leave the user's files alone, the others a certain
/// output. A session or a server cannot keep that, so neither starts with them.
pub(super) fn one_shot_promises(args: &Args) -> Vec<&'static str> {
    [
        ("--patch", args.patch),
        ("--check", args.check),
        ("--schema", args.schema.is_some()),
        ("--each", args.each),
        ("-o", args.output.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect()
}

/// For the start of an interactive session (exit 3 on an error). The options
/// that a profile can set for both kinds of run only get a warning.
pub(super) fn check_interactive_flags(args: &Args) -> Result<(), String> {
    // Nothing in a session reads them, so the task would never start.
    if !args.prompt.trim().is_empty() || !args.files.is_empty() {
        return Err(
            "a task on the command line (text or -f) does not go into an interactive session. \
             Leave out --repl or --tui, or type the task in the session."
                .to_string(),
        );
    }
    let refused = one_shot_promises(args);
    if !refused.is_empty() {
        return Err(format!(
            "{} works only in a one-shot run, not in an interactive session. Give a task on \
             the command line or through a pipe, without --repl and --tui.",
            refused.join(", ")
        ));
    }
    for (name, set) in [
        ("--timeout", args.timeout.is_some()),
        ("--cache", args.cache.is_some()),
        (
            "--format",
            args.stream_json || args.format != agentkit::cli::OutputFormat::Text,
        ),
        ("--print", args.print_mode),
    ] {
        if set {
            eprintln!("[WARN] {name} works only in a one-shot run and is ignored here.");
        }
    }
    Ok(())
}

/// Wie lange ein abgelaufenes `--timeout` auf den kooperativen Abbruch wartet,
/// bevor der Prozess hart endet.
const TIMEOUT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// `--timeout`: ein Wächter-Thread drückt nach Ablauf den Stop-Knopf. Reagiert
/// der Lauf nicht (ein Tool, das den Knopf nie prüft), endet der Prozess nach
/// [`TIMEOUT_GRACE`] hart — mit Exit 124 wie `timeout(1)`.
pub(super) fn start_watchdog(limit: Option<std::time::Duration>) {
    let Some(limit) = limit else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        TIMED_OUT.store(true, Ordering::SeqCst);
        eprintln!(
            "[WARN] --timeout abgelaufen ({:.0} s) — Lauf wird abgebrochen.",
            limit.as_secs_f64()
        );
        if let Some(c) = CURRENT_CANCEL.lock().unwrap().clone() {
            c.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(TIMEOUT_GRACE);
        // Bis hierher verbrauchte Tokens sind bezahlt: auch beim harten Ende melden.
        flush_usage_file();
        eprintln!("[ERROR] Der Lauf reagiert nicht auf den Abbruch — Prozess wird beendet.");
        std::process::exit(ExitCode::Timeout.code());
    });
}

/// Schreibt eine Zeile Resultat: nach `-o DATEI`, sonst auf stdout. Eine
/// Stelle für alles, was stdout trägt (Antwort, JSONL, Ereignisstrom, Diff).
pub(super) fn out_line(s: &str) -> std::io::Result<()> {
    let mut ziel = OUTPUT.lock().unwrap();
    match ziel.as_mut() {
        None => {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{s}")?;
            out.flush()
        }
        Some(of) => {
            if of.file.is_none() {
                of.file = Some(std::fs::File::create(&of.path)?);
            }
            let f = of.file.as_mut().expect("eben angelegt");
            writeln!(f, "{s}")?;
            f.flush()
        }
    }
}

// ------------------------------------------------------------ One-shot / Pipe

/// Was One-shot und `--each` einmal vorab vorbereiten: das Antwort-Schema
/// und die `-f`-Dateien. Fehler hier sind Eingabefehler (Exit 3).
struct PipeSetup {
    /// `--schema FILE` bzw. das eingebaute Schema von `--check`.
    schema: Option<serde_json::Value>,
    /// `-f`-Dateien als `(Name, Inhalt)`.
    files: Vec<(String, String)>,
    images: agentkit::PromptImages,
}

/// Das Antwort-Schema des Laufs: `--check` bringt sein eigenes mit.
pub(super) fn load_schema(args: &Args) -> Result<Option<serde_json::Value>, String> {
    if args.check {
        return Ok(Some(agentkit::check_schema()));
    }
    let Some(path) = args.schema.as_deref() else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(path).map_err(|e| format!("--schema {path}: {e}"))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("--schema {path}: kein gültiges JSON: {e}"))
}

/// Does the run load an earlier conversation and extend it?
fn continues_history(args: &Args) -> bool {
    args.session.is_some() || args.ctx.is_some()
}

fn prepare_pipe(args: &Args) -> Result<PipeSetup, String> {
    let schema = load_schema(args)?;
    if let Some(s) = &schema {
        if args.schema.is_some() && !agentkit::schema::native_compatible(s) {
            eprintln!(
                "[INFO] --schema: der Anbieter kann dieses Schema nicht selbst erzwingen \
                 (Objekte brauchen additionalProperties: false und alle Felder in required, \
                 keine Zahlen-/Längengrenzen) — agentkit prüft die Antwort und wiederholt."
            );
        }
    }
    let mut files = Vec::new();
    for f in &args.files {
        let content = std::fs::read_to_string(f).map_err(|e| format!("-f {f}: {e}"))?;
        files.push((f.clone(), content));
    }
    let mut images = agentkit::PromptImages::default();
    for path in &args.images {
        images
            .add_file(Path::new(path))
            .map_err(|e| format!("--image {path}: {e}"))?;
    }
    if args.cache.is_some() && !images.is_empty() {
        eprintln!("[INFO] Skipping --cache for image prompts.");
    } else if args.cache.is_some() && continues_history(args) {
        eprintln!(
            "[INFO] Skipping --cache for a run with --session or --ctx: the answer depends on \
             the history."
        );
    } else if args.cache.is_some() && !args.tools_none() {
        eprintln!(
            "[INFO] --cache mit Werkzeugen: der Cache kennt nur den Auftrag, nicht den \
             Stand des Workspaces. Für reine Filter --tools none verwenden."
        );
    }
    Ok(PipeSetup {
        schema,
        files,
        images,
    })
}

/// Das Ergebnis EINES Auftrags — ob One-shot oder eine Zeile von `--each`.
/// Ausgegeben wird vom Aufrufer, weil One-shot, `--each` und `--patch` es
/// verschieden darstellen.
struct JobResult {
    code: ExitCode,
    /// Das bereinigte Resultat (Text bzw. kompaktes JSON); leer bei Fehlern.
    output: String,
    /// `--check`: `(ja?, Begründung)`.
    verdict: Option<(bool, String)>,
    usage: Usage,
    /// Aus dem `--cache` statt vom Modell.
    cached: bool,
    /// Die Antwort stand schon live im Terminal (kein zweites Drucken).
    streamed: bool,
}

impl JobResult {
    fn failed(code: ExitCode, usage: Usage) -> Self {
        JobResult {
            code,
            output: String::new(),
            verdict: None,
            usage,
            cached: false,
            streamed: false,
        }
    }

    /// Das Resultat als JSON-Wert: bei strukturierter Ausgabe das Objekt
    /// selbst, sonst der Text — `null` bei einem Fehlschlag.
    fn value(&self, structured: bool) -> serde_json::Value {
        if self.code != ExitCode::Success && self.verdict.is_none() {
            return serde_json::Value::Null;
        }
        if structured {
            serde_json::from_str(&self.output).unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::String(self.output.clone())
        }
    }
}

/// Wie ein Auftrag läuft: was One-shot und `--each` unterscheidet.
struct JobEnv<'a> {
    pipe: &'a PipeSetup,
    hub: &'a Arc<McpHub>,
    trace: Option<&'a TraceSink>,
    budget: &'a TokenBudget,
    /// Gemeinsamer Stop-Knopf aller Aufträge (`--each`).
    cancel: Option<&'a agentkit::Cancel>,
    /// Freigabe ohne Rückfrage (`-q`, `--each`); `None` = fragen.
    approve: Option<ApproveFn>,
    /// Spur, Spinner und Token-Zeile zeigen? Aus bei `--each`.
    interactive: bool,
}

/// One-shot mit Exit-Code-Vertrag und strikter Stream-Trennung.
pub(super) fn run_oneshot(
    args: &Args,
    pal: Pal,
    stdin_ctx: Option<String>,
    trace: Option<&TraceSink>,
) -> ExitCode {
    let r = match oneshot_result(args, pal, stdin_ctx, trace) {
        Ok(r) => r,
        Err(code) => return code,
    };
    emit_single(args, &r)
}

/// Baut den Auftrag aus Prompt, stdin und `-f`-Dateien und führt ihn aus.
fn oneshot_result(
    args: &Args,
    pal: Pal,
    stdin_ctx: Option<String>,
    trace: Option<&TraceSink>,
) -> Result<JobResult, ExitCode> {
    let pipe = prepare_pipe(args).map_err(|e| {
        eprintln!("[ERROR] {e}");
        ExitCode::ContextError
    })?;
    let task = agentkit::attach_files(
        &build_task(args.prompt.trim(), stdin_ctx.as_deref()),
        &pipe.files,
    );
    // MCP-Hub EINMAL bauen (One-shot: nur aktive Server verbinden) und über alle
    // JSON-Retries hinweg wiederverwenden — kein Reconnect je Versuch.
    let hub = build_mcp_hub(args, false);
    let budget = TokenBudget::new(args.token_limit);
    let env = JobEnv {
        pipe: &pipe,
        hub: &hub,
        trace,
        budget: &budget,
        cancel: None,
        approve: args.quiet.then(|| policy_ohne_rueckfrage(args.yes)),
        interactive: true,
    };
    Ok(run_job(args, pal, &task, &env))
}

/// Gibt das Ergebnis eines einzelnen Auftrags aus und liefert den Exit-Code.
fn emit_single(args: &Args, r: &JobResult) -> ExitCode {
    if args.stream_json {
        let line = serde_json::json!({
            "type": "result",
            "exit": r.code.code(),
            "result": r.value(args.structured()),
            "usage": r.usage,
            "cached": r.cached,
        });
        return match out_line(&line.to_string()) {
            Ok(()) => r.code,
            Err(e) => {
                eprintln!("[ERROR] Schreiben fehlgeschlagen: {e}");
                ExitCode::GeneralError
            }
        };
    }
    // `--check`: stdout bleibt leer wie bei `grep -q`, das Urteil ist der
    // Exit-Code, die Begründung steht auf stderr.
    if let Some((ja, warum)) = &r.verdict {
        eprintln!("{} {warum}", if *ja { "✓ Ja:" } else { "✗ Nein:" });
        return r.code;
    }
    if r.code != ExitCode::Success || r.streamed {
        return r.code;
    }
    if args.structured() {
        return write_result(&r.output);
    }
    print_result_stdout(&r.output)
}

/// Führt EINEN Auftrag aus: Cache, Agent bauen, Lauf, Format prüfen (mit
/// Wiederholungen). Im JSON-/Schema-Modus wird die Antwort validiert und bei
/// Bedarf neu erzeugt — mit den Verstößen als Rückmeldung; gelingt das
/// nicht, ist der Exit-Code 4.
fn run_job(args: &Args, pal: Pal, task: &str, env: &JobEnv) -> JobResult {
    if TIMED_OUT.load(Ordering::SeqCst) {
        return JobResult::failed(ExitCode::Timeout, Usage::default());
    }
    if task.is_empty() && env.pipe.images.is_empty() {
        eprintln!("Keine Aufgabe übergeben.");
        return JobResult::failed(ExitCode::ContextError, Usage::default());
    }
    // Validierung: passt der (geschätzte) Kontext ins Fenster? -> sonst Exit 3.
    let tokens = count_tokens_text(task);
    if tokens > args.max_context {
        eprintln!(
            "[ERROR] Kontext zu groß: ~{tokens} Tokens > Limit {}. \
             (Anpassbar via --max-context.)",
            args.max_context
        );
        return JobResult::failed(ExitCode::ContextError, Usage::default());
    }

    let structured = args.structured();
    let schema = env.pipe.schema.as_ref();
    // Sobald die Ausgabe gepipt wird, im JSON- oder --print-Modus läuft: stdout
    // bleibt dem reinen Resultat vorbehalten, die Spur geht auf stderr.
    let clean_stdout = !env.interactive
        || structured
        || args.stream_json
        || args.print_mode
        || args.patch
        || args.output.is_some()
        || !std::io::stdout().is_terminal();
    let attempts = if structured {
        args.json_retries.max(1)
    } else {
        1
    };
    let mut last_final = String::new();
    let mut feedback: Option<String> = None;
    let mut total = Usage::default();
    let mut cache_key: Option<String> = None;

    for attempt in 1..=attempts {
        if attempt > 1 {
            eprintln!("[INFO] Antwort ungültig — neuer Versuch {attempt}/{attempts} …");
        }
        // Frischer Agent pro Versuch (sauberes Gedächtnis bei JSON-Retry).
        let built = build_agent(args, pal, env.hub.clone(), env.approve.clone());
        if !env.pipe.images.is_empty() && built.model_label.starts_with("demo") {
            eprintln!(
                "[ERROR] --image requires a vision-capable model. Demo mode only accepts text."
            );
            return JobResult::failed(ExitCode::ContextError, total);
        }
        let mut agent = built.agent;

        let mut renderer = Renderer {
            show_steps: args.steps,
            quiet: args.print_mode || !env.interactive,
            streaming: false,
            pal,
            to_stderr: clean_stdout,
            // Preserve the original answer on stdout in filter mode.
            md: None,
            spinner: env.interactive,
            stream_json: env.interactive && args.stream_json,
        };

        // Cache: erst jetzt steht das Modell fest — es gehört zum Schlüssel.
        // The key does not know the image payloads or the history of a session.
        // A hit would not extend the session either.
        if attempt == 1 && env.pipe.images.is_empty() && !continues_history(args) {
            if let Some(dir) = args.cache.as_deref() {
                let identity = agentkit::Llm::cache_identity(&*built.model);
                let key =
                    job_cache_key(args, &built.model_label, identity.as_deref(), schema, task);
                if let Some(hit) = agentkit::cache_load(Path::new(dir), &key) {
                    if env.interactive {
                        eprintln!("{}» Cache-Treffer ({dir}){}", pal.gray, pal.reset);
                    }
                    if agent.hooks.is_none() {
                        return finish_job(args, hit, total, true, false);
                    }
                    // emit_single owns cached output even on a terminal.
                    renderer.quiet = true;
                    let (agent, result, _, _, _) = run_task(
                        agent,
                        (task, Default::default(), Box::new(|| {})),
                        &mut renderer,
                        env.trace,
                        TurnSource::Cached(hit),
                        env.budget,
                        env.cancel,
                    );
                    return match result {
                        // Crashed: the text is not the cached answer.
                        Ok(_) if agent.is_none() => {
                            JobResult::failed(ExitCode::GeneralError, total)
                        }
                        Ok(answer) => finish_job(args, answer, total, true, false),
                        Err(reason) => rejected_job(args, &reason, total, renderer.quiet),
                    };
                }
                cache_key = Some(key);
            }
        }
        // Resume: load the saved history. Every JSON retry loads it again; the
        // file still holds the original state then, because an attempt that
        // is going to be retried does not save (see `will_retry` below).
        if let Some(path) = args.session.as_deref() {
            load_session(&mut agent, path);
        }
        // Die Sperre selbst setzt `build_coding_agent` (für Haupt-Agent, Sub-Agenten
        // und Schwarm-Mitglieder gleichermaßen) — hier bleibt nur die Meldung.
        if args.dry_run && env.interactive {
            eprintln!("[INFO] Dry-Run aktiv — zerstörerische Schreibvorgänge werden blockiert.");
        }
        match schema {
            Some(s) => {
                inject_system(&mut agent, &agentkit::schema_system(s));
                if args.check {
                    inject_system(&mut agent, agentkit::CHECK_SYSTEM);
                }
            }
            None if structured => inject_system(&mut agent, JSON_SYSTEM),
            None => {}
        }

        let prompt = match &feedback {
            Some(f) => format!("{task}\n\n{f}"),
            None => task.to_string(),
        };
        // drive() normally saves ctxman after each run. A retry would then
        // resume the rejected turn even though the session JSON is unchanged.
        #[cfg(feature = "ctxman")]
        let save_snapshot = agent
            .context
            .as_mut()
            .filter(|_| attempt < attempts)
            .map(agentkit::ManagedContext::defer_snapshot);
        let (agent, final_, hard_error, usage, used_fallback) = run_task(
            agent,
            (&prompt, env.pipe.images.clone(), Box::new(|| {})),
            &mut renderer,
            env.trace,
            TurnSource::Model(args.run_strategy),
            env.budget,
            env.cancel,
        );
        let final_ = match final_ {
            Ok(answer) => answer,
            Err(reason) => {
                return rejected_job(args, &reason, total, renderer.quiet);
            }
        };
        total.add(&usage);
        // A later step or JSON retry can depend on a fallback's answer.
        // Such a job has no single model identity for the result cache.
        if used_fallback {
            cache_key = None;
        }
        // Verbrauch auf stderr — stdout bleibt dem Resultat. `-p` schweigt
        // auch hier, wie beim übrigen Trace.
        if usage.total() > 0 && !args.print_mode && env.interactive {
            eprintln!(
                "{}  ↳ Tokens {}{}",
                pal.gray,
                agentkit::fmt_usage(&usage),
                pal.reset
            );
        }
        let timed_out = TIMED_OUT.load(Ordering::SeqCst);
        // Hard errors (model unreachable) / sentinels -> direct exit code.
        let outcome = classify_outcome(&final_, hard_error);
        // A stage that answers in a structured format is a filter in a
        // pipeline: valid JSON (matching the schema) ends the job, anything
        // else is retried, this time with the reason.
        let validated = (structured && !timed_out && outcome.is_none())
            .then(|| validate_structured(schema, &final_));
        // Save the history BEFORE the exit code falls: a failed run is history
        // too. Not when this attempt is retried: the retry starts from the
        // original session state and must not see this attempt's history.
        let will_retry = attempt < attempts && matches!(validated, Some(Err(_)));
        if !will_retry && agent.is_some() {
            #[cfg(feature = "ctxman")]
            if let Some(save) = save_snapshot {
                if let Err(e) = save() {
                    eprintln!("[WARN] Could not save the context snapshot: {e}");
                }
            }
            if let (Some(agent), Some(path)) = (&agent, args.session.as_deref()) {
                save_session(agent, path);
            }
        }
        // A stage that answers in a structured format may be asked the same
        // task several times: no consolidation there.
        if let Some(agent) = agent.as_ref().filter(|_| !structured) {
            graph_session_end(args, pal, agent);
        }
        if timed_out {
            return JobResult::failed(ExitCode::Timeout, total);
        }
        if let Some(code) = outcome {
            eprintln!("{}", fehlschlag_meldung(&final_, hard_error, args.check));
            return JobResult::failed(code, total);
        }

        let output = match validated {
            Some(Ok(clean)) => clean,
            Some(Err(rueckmeldung)) => {
                feedback = Some(rueckmeldung);
                last_final = final_;
                continue;
            }
            None => final_.trim_end().to_string(),
        };

        if let (Some(dir), Some(key)) = (args.cache.as_deref(), cache_key.as_deref()) {
            if let Err(e) = agentkit::cache_store(Path::new(dir), key, &output, &built.model_label)
            {
                eprintln!("[WARN] --cache nicht schreibbar ({dir}): {e}");
            }
        }
        // Text-Modus am Terminal: der Renderer hat die Antwort schon live gezeigt.
        return finish_job(args, output, total, false, !clean_stdout);
    }

    eprintln!(
        "[ERROR] Konnte trotz {attempts} Versuchen kein gültiges JSON erzeugen. \
         Letzte Antwort (gekürzt): {}",
        last_final.chars().take(200).collect::<String>()
    );
    JobResult::failed(ExitCode::FormatError, total)
}

fn rejected_job(args: &Args, reason: &str, usage: Usage, quiet: bool) -> JobResult {
    // Keep the diagnostic that distinguishes an aborted check from a negative verdict.
    if args.check {
        eprintln!("{}", fehlschlag_meldung(reason, false, true));
    } else if quiet {
        eprintln!("[ERROR] {reason}");
    }
    JobResult::failed(ExitCode::GeneralError, usage)
}

/// Checks a structured answer: valid JSON that matches the schema (if any).
/// `Ok` carries the cleaned JSON, `Err` the feedback for the next attempt.
fn validate_structured(schema: Option<&serde_json::Value>, final_: &str) -> Result<String, String> {
    let Some(clean) = extract_json(final_) else {
        return Err(
            "Deine letzte Antwort war kein gültiges JSON. Antworte NUR mit dem JSON.".to_string(),
        );
    };
    if let Some(s) = schema {
        let value: serde_json::Value =
            serde_json::from_str(&clean).unwrap_or(serde_json::Value::Null);
        if let Err(fehler) = agentkit::schema::validate(s, &value) {
            eprintln!("[INFO] Antwort verletzt das Schema: {}", fehler.join("; "));
            return Err(format!(
                "Deine letzte Antwort verletzte das JSON-Schema:\n- {}\n\
                 Antworte erneut, diesmal passend zum Schema.",
                fehler.join("\n- ")
            ));
        }
    }
    Ok(clean)
}

/// Die stderr-Zeile zu einem Lauf, der OHNE Ergebnis endete.
///
/// Unter `--check` teilt sich so ein Lauf den Exit-Code 1 mit einem „Nein"
/// (dokumentierter Vertrag, wie `grep -q`). Ein Skript braucht deshalb eine
/// Zeile, an der es beides auseinanderhält: ein Urteil beginnt mit `✓ Ja:`
/// bzw. `✗ Nein:`, ein gescheiterter Lauf mit `[ERROR] Kein Urteil`. Mit `-p`
/// stünde sonst gar nichts auf stderr.
fn fehlschlag_meldung(final_: &str, hard_error: bool, check: bool) -> String {
    let grund = if hard_error {
        "Modell-/API-Fehler"
    } else {
        final_.trim_matches(|c| c == '(' || c == ')')
    };
    if check {
        format!("[ERROR] Kein Urteil — der Lauf endete ohne Antwort ({grund}).")
    } else {
        format!("[ERROR] Lauf ohne Ergebnis beendet ({grund}).")
    }
}

/// Ein fertiges Resultat einordnen: bei `--check` entscheidet das Urteil
/// über den Exit-Code (Ja = 0, Nein = 1).
fn finish_job(
    args: &Args,
    output: String,
    usage: Usage,
    cached: bool,
    streamed: bool,
) -> JobResult {
    let verdict = if args.check {
        serde_json::from_str(&output)
            .ok()
            .and_then(|v| agentkit::check_verdict(&v))
    } else {
        None
    };
    let code = match &verdict {
        Some((false, _)) => ExitCode::GeneralError,
        _ => ExitCode::Success,
    };
    JobResult {
        code,
        output,
        verdict,
        usage,
        cached,
        streamed,
    }
}

/// Schlüssel für `--cache`: alles, was die Antwort bestimmt — Modell,
/// Zusatz-Prompt, Werkzeuge, Strategie, Format/Schema und der Auftrag selbst.
fn job_cache_key(
    args: &Args,
    model: &str,
    identity: Option<&str>,
    schema: Option<&serde_json::Value>,
    task: &str,
) -> String {
    let schema = schema.map(|s| s.to_string()).unwrap_or_default();
    let strategy = format!("{:?}", args.strategy);
    let format = format!("{:?}/{}", args.format, args.check);
    let mut parts = vec![
        "agentkit-cache-v1",
        model,
        args.system.as_deref().unwrap_or(""),
        args.tools.as_deref().unwrap_or("*"),
        &strategy,
        &format,
        &schema,
        task,
    ];
    // `args.strategy` is `React` for these too. A plain run keeps its key.
    let driver = match args.run_strategy {
        agentkit::RunStrategy::Direct(_) => None,
        other => Some(format!("{other:?}")),
    };
    parts.extend(driver.as_deref());
    // Das Label verschweigt Zugangsdaten und Query-String der Basis-URL;
    // unterscheiden sich zwei Endpunkte nur darin, trennt sie erst diese
    // Identität. Ohne sie bleiben bestehende Cache-Einträge gültig.
    if let Some(identity) = identity {
        parts.push(identity);
    }
    agentkit::cache_key(&parts)
}

/// The final text result: filtered when a person reads it on the terminal,
/// original in a pipe or in the `-o` file.
fn print_result_stdout(text: &str) -> ExitCode {
    if OUTPUT.lock().unwrap().is_none() && std::io::stdout().is_terminal() {
        return write_result(&terminal::printable(text));
    }
    write_result(text)
}

/// Writes the final result (trimmed, one closing newline) to stdout or to the
/// `-o` file.
fn write_result(text: &str) -> ExitCode {
    match out_line(text.trim_end()) {
        Ok(()) => ExitCode::Success,
        Err(e) => {
            eprintln!("[ERROR] Schreiben des Resultats fehlgeschlagen: {e}");
            ExitCode::GeneralError
        }
    }
}

/// Hängt eine System-Anweisung an die System-Nachricht des Agenten an (bzw.
/// legt eine an), damit auch Modelle ohne nativen JSON-Mode strukturiert
/// antworten.
fn inject_system(agent: &mut Agent, text: &str) {
    let msgs = &mut agent.memory.messages;
    if let Some(sys) = msgs.iter_mut().find(|m| m["role"] == "system") {
        if let Some(c) = sys["content"].as_str() {
            sys["content"] = serde_json::Value::String(format!("{c}\n\n{text}"));
            return;
        }
    }
    msgs.insert(0, serde_json::json!({"role": "system", "content": text}));
}

// ------------------------------------------------------------------- --each

/// `--each`: jede stdin-Zeile wird ein eigener Auftrag (`{}` im Prompt wird
/// durch die Zeile ersetzt, sonst hängt sie als Kontext an). Bis zu `-j N`
/// laufen gleichzeitig; die Ergebnisse gehen als JSONL in EINGABE-Reihenfolge
/// hinaus, jede Zeile sobald sie und alle davor fertig sind.
///
/// Exit-Code: 0, wenn jeder Auftrag gelang, sonst der Code des ersten
/// fehlgeschlagenen (in Eingabe-Reihenfolge). `--token-limit` und `--timeout`
/// gelten für den ganzen Lauf.
pub(super) fn run_each(
    args: &Args,
    pal: Pal,
    stdin_ctx: Option<String>,
    trace: Option<&TraceSink>,
) -> ExitCode {
    let Some(input) = stdin_ctx else {
        eprintln!("[ERROR] --each braucht Datensätze auf stdin (eine Zeile je Auftrag).");
        return ExitCode::ContextError;
    };
    let records: Vec<&str> = input
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut args = args.clone();
    if args.session.take().is_some() {
        eprintln!("[WARN] --session wirkt nicht mit --each — jeder Auftrag beginnt frisch.");
    }
    let args = &args;
    let pipe = match prepare_pipe(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[ERROR] {e}");
            return ExitCode::ContextError;
        }
    };
    let hub = build_mcp_hub(args, false);
    let budget = TokenBudget::new(args.token_limit);
    // EIN Stop-Knopf für alle: Ctrl-C, `--timeout` und das Token-Limit
    // beenden den ganzen Lauf, nicht nur einen Auftrag.
    let cancel = new_cancel();
    *CURRENT_CANCEL.lock().unwrap() = Some(cancel.clone());
    let env = JobEnv {
        pipe: &pipe,
        hub: &hub,
        trace,
        budget: &budget,
        cancel: Some(&cancel),
        // stdin sind die Datensätze, und parallele Rückfragen wären Chaos:
        // es gilt die Freigabe-Policy ohne Rückfrage (-y bzw. allow-Liste).
        approve: Some(policy_ohne_rueckfrage(args.yes)),
        interactive: false,
    };
    let n = records.len();
    let next = AtomicUsize::new(0);
    let fertig = Mutex::new(EachOutput {
        write_failed: false,
        next: 0,
        lines: vec![None; n],
    });
    let workers = args.jobs.max(1).min(n.max(1));
    let structured = args.structured();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n || fertig.lock().unwrap().write_failed {
                    break;
                }
                let record = records[i];
                let r = if TIMED_OUT.load(Ordering::SeqCst) {
                    JobResult::failed(ExitCode::Timeout, Usage::default())
                } else if cancel.load(Ordering::SeqCst) || budget.exhausted() {
                    // Abgebrochen oder Budget erschöpft: nicht mehr anfangen.
                    JobResult::failed(ExitCode::GeneralError, Usage::default())
                } else {
                    let task = agentkit::attach_files(
                        &agentkit::expand_template(&args.prompt, record),
                        &pipe.files,
                    );
                    run_job(args, pal, &task, &env)
                };
                eprintln!(
                    "{}[{}/{n}] {} {}{}",
                    pal.gray,
                    i + 1,
                    if r.code == ExitCode::Success {
                        "✓"
                    } else {
                        "✖"
                    },
                    agentkit::one_line(record, 60),
                    pal.reset
                );
                let mut line = serde_json::json!({
                    "index": i + 1,
                    "input": record,
                    "exit": r.code.code(),
                    "result": r.value(structured),
                    "usage": r.usage,
                });
                if r.cached {
                    line["cached"] = serde_json::Value::Bool(true);
                }
                let mut f = fertig.lock().unwrap();
                f.lines[i] = Some((r.code, line.to_string()));
                // Alles ausgeben, was jetzt lückenlos fertig ist.
                while let Some(Some((_, text))) = f.lines.get(f.next).filter(|_| !f.write_failed) {
                    if let Err(e) = out_line(text) {
                        eprintln!(
                            "[ERROR] Schreiben fehlgeschlagen: {e}. The remaining jobs are stopped."
                        );
                        // Each of them would pay for an answer that is lost.
                        f.write_failed = true;
                        cancel.store(true, Ordering::SeqCst);
                        break;
                    }
                    f.next += 1;
                }
            });
        }
    });
    *CURRENT_CANCEL.lock().unwrap() = None;

    let f = fertig.into_inner().unwrap();
    let total: u64 = budget.used.load(Ordering::SeqCst);
    if total > 0 {
        eprintln!(
            "{}» {n} Aufträge, {} Tokens{}",
            pal.gray,
            agentkit::fmt_tokens(total as usize),
            pal.reset
        );
    }
    if f.write_failed {
        return ExitCode::GeneralError;
    }
    f.lines
        .into_iter()
        .flatten()
        .map(|(code, _)| code)
        .find(|c| *c != ExitCode::Success)
        .unwrap_or(ExitCode::Success)
}

/// Die JSONL-Ausgabe von `--each`: fertige Zeilen je Eingabe-Index und die
/// nächste, die hinaus darf — so bleibt die Reihenfolge trotz Parallelität.
struct EachOutput {
    /// Nothing is written after a failed write, and no job starts.
    write_failed: bool,
    next: usize,
    lines: Vec<Option<(ExitCode, String)>>,
}

// ------------------------------------------------------------------ --patch

/// `--patch`: der Agent arbeitet auf einer Kopie des Workspaces; auf stdout
/// kommt der Unified Diff (für `git apply`), seine Antwort geht auf stderr.
/// Das Original bleibt unberührt.
pub(super) fn run_patch(
    args: &Args,
    pal: Pal,
    stdin_ctx: Option<String>,
    trace: Option<&TraceSink>,
) -> ExitCode {
    let wt = match agentkit_app::patch::Worktree::create(Path::new(&args.workspace)) {
        Ok(wt) => wt,
        Err(e) => {
            eprintln!("[ERROR] --patch: Arbeitskopie nicht anlegbar: {e}");
            return ExitCode::GeneralError;
        }
    };
    eprintln!(
        "{}» --patch: Agent arbeitet auf einer Kopie ({}){}",
        pal.gray,
        wt.path().display(),
        pal.reset
    );
    if !wt.left_out().is_empty() {
        const SHOWN: usize = 10;
        let mut names = wt.left_out()[..wt.left_out().len().min(SHOWN)].join(", ");
        if wt.left_out().len() > SHOWN {
            names.push_str(&format!(" and {} more", wt.left_out().len() - SHOWN));
        }
        eprintln!("[WARN] --patch: links and submodules are not in the copy: {names}");
    }
    let mut kopie = args.clone();
    kopie.workspace = wt.path().to_string_lossy().to_string();
    let hooks = match agentkit::WorkspaceHooks::start_session(&kopie.workspace) {
        Ok(hooks) => hooks,
        Err(e) => {
            eprintln!("[ERROR] Could not start hook session: {e}");
            return ExitCode::GeneralError;
        }
    };
    let result = oneshot_result(&kopie, pal, stdin_ctx, trace);
    hooks.session_end();
    let r = match result {
        Ok(r) => r,
        Err(code) => return code,
    };
    if r.code != ExitCode::Success {
        return r.code;
    }
    if !r.output.is_empty() {
        eprintln!("{}", r.output);
    }
    let compared = match wt.compare() {
        Ok(x) => x,
        Err(e) => {
            eprintln!("[ERROR] --patch: Vergleich fehlgeschlagen: {e}");
            return ExitCode::GeneralError;
        }
    };
    for file in &compared.edited_meanwhile {
        eprintln!(
            "[WARN] {file}: also changed in the workspace during the run. The patch starts from \
             the state before it and may not apply."
        );
    }
    finish_patch(&compared.patch, &compared.omitted, pal, print_result_stdout)
}

/// Final `--patch` step: warn about omitted changes, write the patch via
/// `write`, and pick the exit code. Issue #86: an omitted binary or non-UTF-8
/// change makes the patch incomplete, so the run fails with exit 1. A failed
/// write keeps its own code.
fn finish_patch(
    patch: &str,
    omitted: &[String],
    pal: Pal,
    write: impl FnOnce(&str) -> ExitCode,
) -> ExitCode {
    for note in omitted {
        eprintln!("[WARN] {note}");
    }
    let code = if !patch.is_empty() {
        write(patch)
    } else if omitted.is_empty() {
        eprintln!("{}» keine Änderungen{}", pal.gray, pal.reset);
        ExitCode::Success
    } else {
        eprintln!(
            "{}» patch is empty: all changes were omitted{}",
            pal.gray, pal.reset
        );
        ExitCode::Success
    };
    let final_code = patch_exit_code(code, !omitted.is_empty());
    if final_code != code {
        eprintln!("[ERROR] --patch: patch is incomplete (see the omitted changes above)");
    }
    final_code
}

/// Issue #86: an omitted binary change makes the patch incomplete -> exit 1.
/// A run that already failed keeps its code (do not mask other errors).
fn patch_exit_code(code: ExitCode, binary_omitted: bool) -> ExitCode {
    if binary_omitted && code == ExitCode::Success {
        ExitCode::GeneralError
    } else {
        code
    }
}

/// The usage of the process: the total and its split by model name, in the
/// order of the first call. One value under one lock: the `--timeout` watchdog
/// writes the report from another thread, and the split must add up to the total.
#[derive(Clone)]
pub(super) struct RunUsage {
    total: Usage,
    by_model: Vec<(Option<String>, Usage)>,
}

impl RunUsage {
    pub(super) const fn new() -> Self {
        RunUsage {
            total: Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_input_tokens: 0,
            },
            by_model: Vec::new(),
        }
    }

    fn add(&mut self, model: Option<String>, usage: &Usage) {
        self.total.add(usage);
        match self.by_model.iter_mut().find(|(m, _)| *m == model) {
            Some((_, sum)) => sum.add(usage),
            None => self.by_model.push((model, *usage)),
        }
    }
}

/// A total without a split.
impl From<&Usage> for RunUsage {
    fn from(total: &Usage) -> Self {
        RunUsage {
            total: *total,
            by_model: Vec::new(),
        }
    }
}

/// A poisoned mutex (panic in another thread) must not prevent the accounting.
fn run_usage() -> std::sync::MutexGuard<'static, RunUsage> {
    RUN_USAGE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Adds the usage of one model call to the process totals. `label` is the
/// label on the event; a model without one counts as the built model.
pub(super) fn book_run_usage(label: Option<&str>, usage: &Usage) {
    let model = label
        .map(model_from_label)
        .or_else(|| BUILT_MODEL.get().cloned());
    run_usage().add(model, usage);
}

/// Schreibt `--usage-file`, falls verlangt. Mehrfacher Aufruf überschreibt.
pub(super) fn flush_usage_file() {
    if let Some(path) = USAGE_FILE.get() {
        let usage = run_usage().clone();
        write_usage_file(path, BUILT_MODEL.get().map(String::as_str), usage);
    }
}

/// `--usage-file`: the measured usage of the process as JSON, only numbers and
/// model names, never content. First to a neighbour file, then renamed: an
/// abort while writing leaves no half JSON. A write error does not end the run
/// (like `--trace`); the file is missing then.
fn write_usage_file(path: &str, model: Option<&str>, usage: impl Into<RunUsage>) {
    let json = usage_report(model, &usage.into());
    let tmp = format!("{path}.tmp");
    let r = std::fs::write(&tmp, json + "\n").and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        eprintln!("[WARN] --usage-file nicht schreibbar ({path}): {e}");
    }
}

/// Modellname aus der Meldung „anbieter:modell @ endpunkt“ (Endpunkt optional).
pub(super) fn model_from_label(label: &str) -> String {
    let ohne_endpunkt = label.split(" @ ").next().unwrap_or(label);
    match ohne_endpunkt.split_once(':') {
        Some((_, modell)) => modell.trim().to_string(),
        None => ohne_endpunkt.trim().to_string(),
    }
}

/// The totals under the built model, plus `models` with one entry per model.
fn usage_report(model: Option<&str>, usage: &RunUsage) -> String {
    let models: Vec<String> = usage
        .by_model
        .iter()
        .map(|(model, usage)| usage_json(model.as_deref(), usage))
        .collect();
    let total = usage_json(model, &usage.total);
    let fields = total.strip_suffix('}').unwrap_or(&total);
    format!("{fields},\"models\":[{}]}}", models.join(","))
}

fn usage_json(model: Option<&str>, usage: &Usage) -> String {
    serde_json::json!({
        "model": model,
        "input_tokens": usage.input_tokens,
        "cached_input_tokens": usage.cached_input_tokens,
        "output_tokens": usage.output_tokens,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::v;

    #[test]
    fn patch_exit_code_without_omissions_is_unchanged() {
        assert_eq!(patch_exit_code(ExitCode::Success, false), ExitCode::Success);
        assert_eq!(
            patch_exit_code(ExitCode::ApiError, false),
            ExitCode::ApiError
        );
    }

    #[test]
    fn patch_exit_code_with_binary_omitted_is_1() {
        assert_eq!(
            patch_exit_code(ExitCode::Success, true),
            ExitCode::GeneralError
        );
    }

    #[test]
    fn patch_exit_code_does_not_mask_error_codes() {
        assert_eq!(
            patch_exit_code(ExitCode::ApiError, true),
            ExitCode::ApiError
        );
        assert_eq!(
            patch_exit_code(ExitCode::ContextError, true),
            ExitCode::ContextError
        );
    }

    #[test]
    fn finish_patch_writes_patch_and_maps_exit_code() {
        let omitted = vec!["image.bin: changed binary file omitted from patch".to_string()];
        let mut written = Vec::new();

        // Clean patch: written, exit 0.
        let code = finish_patch("+a\n", &[], Pal::plain(), |p| {
            written.push(p.to_string());
            ExitCode::Success
        });
        assert_eq!(code, ExitCode::Success);
        // Partial patch: still written, but exit 1.
        let code = finish_patch("+b\n", &omitted, Pal::plain(), |p| {
            written.push(p.to_string());
            ExitCode::Success
        });
        assert_eq!(code, ExitCode::GeneralError);
        assert_eq!(written, ["+a\n", "+b\n"]);
    }

    #[test]
    fn finish_patch_empty_patch_exit_code_depends_on_omissions() {
        let omitted = vec!["image.bin: changed binary file omitted from patch".to_string()];
        let no_write = |_: &str| -> ExitCode { panic!("empty patch must not be written") };
        assert_eq!(
            finish_patch("", &[], Pal::plain(), no_write),
            ExitCode::Success
        );
        // Binary-only edit: nothing to write, but the patch is incomplete.
        assert_eq!(
            finish_patch("", &omitted, Pal::plain(), no_write),
            ExitCode::GeneralError
        );
    }

    #[test]
    fn finish_patch_keeps_write_error() {
        let omitted = vec!["x.bin: changed binary file omitted from patch".to_string()];
        assert_eq!(
            finish_patch("+a\n", &omitted, Pal::plain(), |_| ExitCode::ApiError),
            ExitCode::ApiError
        );
    }

    #[test]
    fn usage_json_traegt_nur_zahlen_und_modell() {
        let u = Usage {
            input_tokens: 130,
            output_tokens: 5,
            cached_input_tokens: 100,
        };
        let v: serde_json::Value =
            serde_json::from_str(&usage_json(Some("gpt-6-luna"), &u)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "model": "gpt-6-luna",
                "input_tokens": 130,
                "cached_input_tokens": 100,
                "output_tokens": 5
            })
        );
    }

    #[test]
    fn modellname_aus_der_meldung() {
        assert_eq!(
            model_from_label("openai:gpt-6-luna @ https://x.example/openai/v1"),
            "gpt-6-luna"
        );
        assert_eq!(model_from_label("azure:mein-deployment"), "mein-deployment");
        assert_eq!(model_from_label("demo"), "demo");
    }

    #[test]
    fn usage_file_schreibt_die_datei() {
        let dir = std::env::temp_dir().join(format!("agentkit-usage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        let u = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cached_input_tokens: 0,
        };
        write_usage_file(path.to_str().unwrap(), None, &u);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["output_tokens"], 2);
        assert!(v["model"].is_null());
        assert!(
            !dir.join("usage.json.tmp").exists(),
            "keine Zwischendatei bleibt liegen"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn widerspruechliche_pipe_flags_werden_abgelehnt() {
        assert!(
            check_pipe_flags(&Args::parse(&v(&["--check", "--schema", "s.json", "x"]))).is_err()
        );
        assert!(check_pipe_flags(&Args::parse(&v(&["--patch", "--each", "x"]))).is_err());
        assert!(
            check_pipe_flags(&Args::parse(&v(&["--patch", "--format", "stream-json"]))).is_err()
        );
        assert!(check_pipe_flags(&Args::parse(&v(&["--each", "-j", "3", "x"]))).is_ok());
    }

    #[test]
    fn job_result_als_json_wert() {
        let mut r = finish_job(
            &Args::parse(&v(&["x"])),
            "Antwort".into(),
            Usage::default(),
            false,
            false,
        );
        assert_eq!(r.value(false), serde_json::json!("Antwort"));
        r.output = r#"{"a":1}"#.into();
        assert_eq!(r.value(true), serde_json::json!({"a": 1}));
        assert!(JobResult::failed(ExitCode::ApiError, Usage::default())
            .value(false)
            .is_null());
    }

    /// `--check`: das Urteil bestimmt den Exit-Code, auch bei einem Cache-Treffer.
    #[test]
    fn check_urteil_wird_exit_code() {
        let a = Args::parse(&v(&["--check", "x"]));
        let ja = finish_job(
            &a,
            r#"{"ergebnis":true,"begruendung":"passt"}"#.into(),
            Usage::default(),
            true,
            false,
        );
        assert_eq!(ja.code, ExitCode::Success);
        assert_eq!(ja.verdict, Some((true, "passt".to_string())));
        let nein = finish_job(
            &a,
            r#"{"ergebnis":false,"begruendung":"nein"}"#.into(),
            Usage::default(),
            false,
            false,
        );
        assert_eq!(nein.code, ExitCode::GeneralError);
        assert!(
            nein.value(true).is_object(),
            "auch ein Nein hat ein Resultat"
        );
    }

    /// `--check` teilt Exit 1 zwischen „Nein" und einem gescheiterten Lauf —
    /// die stderr-Zeile muss beides unterscheidbar machen.
    #[test]
    fn fehlschlag_meldung_ist_von_einem_urteil_unterscheidbar() {
        let m = fehlschlag_meldung("(max_steps erreicht)", false, true);
        assert_eq!(
            m,
            "[ERROR] Kein Urteil — der Lauf endete ohne Antwort (max_steps erreicht)."
        );
        assert!(!m.contains("Nein") && !m.contains("Ja:"));
        assert!(fehlschlag_meldung("egal", true, true).contains("Modell-/API-Fehler"));
        assert_eq!(
            fehlschlag_meldung("(abgebrochen)", false, false),
            "[ERROR] Lauf ohne Ergebnis beendet (abgebrochen)."
        );
    }

    /// Eine Endpunkt-Identität (Zugangsdaten/Query-String) trennt den
    /// Cache-Schlüssel; ohne sie bleibt er wie bisher.
    #[test]
    fn cache_key_changes_only_with_identity() {
        let args = Args::parse(&[]);
        let plain = job_cache_key(&args, "openai:m @ http://h/v1", None, None, "t");
        let a = job_cache_key(
            &args,
            "openai:m @ http://h/v1",
            Some("http://h/v1?k=a"),
            None,
            "t",
        );
        let b = job_cache_key(
            &args,
            "openai:m @ http://h/v1",
            Some("http://h/v1?k=b"),
            None,
            "t",
        );
        assert_ne!(plain, a);
        assert_ne!(a, b);
        let previous = agentkit::cache_key(&[
            "agentkit-cache-v1",
            "openai:m @ http://h/v1",
            args.system.as_deref().unwrap_or(""),
            args.tools.as_deref().unwrap_or("*"),
            &format!("{:?}", args.strategy),
            &format!("{:?}/{}", args.format, args.check),
            "",
            "t",
        ]);
        assert_eq!(plain, previous);
    }

    #[test]
    fn each_strategy_has_its_own_cache_key() {
        let key = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            job_cache_key(&Args::parse(&args), "m", None, None, "t")
        };
        let keys = ["react", "plan", "plain", "plan_execute", "planning"].map(|s| key(&["-s", s]));
        for (i, one) in keys.iter().enumerate() {
            assert!(!keys[i + 1..].contains(one), "{keys:?}");
        }
        assert_eq!(keys[0], key(&[]));
        // Without tools each strategy is a plain run.
        let without_tools = |s: &str| key(&["--tools", "none", "-s", s]);
        assert_eq!(without_tools("planning"), without_tools("react"));
    }

    #[test]
    fn image_flags_accept_repeated_paths_and_load_before_the_job() {
        use std::io::Write;

        let path = std::env::temp_dir().join(format!("agentkit image {}.jpg", std::process::id()));
        std::fs::File::create_new(&path)
            .unwrap()
            .write_all(&[0xff, 0xd8, 0xff])
            .unwrap();
        let name = path.to_str().unwrap();
        let args = Args::parse(&v(&[
            "--image",
            name,
            &format!("--image={name}"),
            "compare",
        ]));
        assert_eq!(args.images, [name, name]);
        assert_eq!(args.prompt, "compare");
        assert_eq!(prepare_pipe(&args).unwrap().images.len(), 2);
        std::fs::remove_file(path).unwrap();
        assert!(prepare_pipe(&args).is_err());
    }
}
