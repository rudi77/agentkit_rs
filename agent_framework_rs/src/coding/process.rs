//! Runs a command in the foreground: shell, environment, output and the end by
//! time limit or stop.

use super::*;

/// All model-directed shells use this builder, including background commands.
pub(crate) fn shell_command(command: &str) -> Command {
    let mut cmd = user_shell_command(command);
    scrub_provider_keys(&mut cmd);
    cmd
}

/// User-authored hooks and TUI commands keep the original environment.
/// Use PowerShell on Windows (prefer `pwsh`), otherwise bash.
pub(crate) fn user_shell_command(command: &str) -> Command {
    if cfg!(windows) {
        // `-NonInteractive`: nie auf eine Eingabe warten, die niemand tätigt.
        let mut c = Command::new(if pwsh_available() {
            "pwsh"
        } else {
            "powershell"
        });
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-c", command]);
        c
    }
}

/// Environment variables that carry a provider credential. Only these are
/// scrubbed: the list is what agentkit itself reads (`config.rs` `MAPPING`).
pub(super) const PROVIDER_KEY_VARS: [&str; 3] = [
    "AZURE_OPENAI_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
];

/// Opt-in: with `AGENTKIT_SCRUB_ENV=1` (or `true`) a child process that the
/// model can steer (`run_shell`, MCP servers) does not inherit the provider
/// keys. Without it, `run_shell("env")` hands the keys to the model, the trace
/// and the session, and every MCP server inherits them. Off by default because
/// a project's own tests may need the same keys. Hooks and the TUI `!` command
/// run user-written commands and are not scrubbed.
pub(crate) fn scrub_provider_keys(cmd: &mut Command) {
    scrub_provider_keys_if(cmd, std::env::var("AGENTKIT_SCRUB_ENV").ok().as_deref());
}

/// The decision of [`scrub_provider_keys`] with the switch value passed in, so
/// it is testable without `set_var` (the environment is process-global).
pub(super) fn scrub_provider_keys_if(cmd: &mut Command, switch: Option<&str>) {
    let on = switch.is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
    if on {
        for var in PROVIDER_KEY_VARS {
            cmd.env_remove(var);
        }
    }
}

/// Liegt `pwsh` (PowerShell 7) auf dem PATH? Einmal per PATH-Suche ermittelt
/// statt per Probe-Start je Aufruf; PowerShell 7 versteht `&&`/`||`, Windows
/// PowerShell 5.1 nicht.
pub(super) fn pwsh_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        // Nur absolute Einträge: ein leerer Eintrag (`a;;b`, abschließendes `;`)
        // würde `pwsh.exe` im Arbeitsverzeichnis prüfen. Ein fremdes Repo mit
        // `pwsh.exe` im Wurzelverzeichnis erzwänge so `pwsh`, das `Command::new`
        // dann nicht findet (std überspringt leere Einträge) — jeder Shell-Aufruf
        // schlüge fehl.
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .any(|dir| dir.join("pwsh.exe").is_file())
        })
    })
}

/// Result of [`run_with_timeout`]: finished regularly, timed out, or cancelled
/// from outside (stop button). In the last two cases the process tree was
/// killed; if that failed, `run_with_timeout` returns an `Err` instead.
pub(crate) enum RunOutcome {
    Done(std::process::Output),
    Timeout,
    Cancelled,
}

/// Weiches Tool-Ergebnis nach einem Abbruch (ein Sentinel für alle Stellen —
/// nicht zu verwechseln mit dem Lauf-Sentinel `"(abgebrochen)"` des Loops).
pub(super) const CANCELLED_RESULT: &str = "ERROR: abgebrochen.";

/// So viel Ausgabe je Strom (STDOUT bzw. STDERR) bleibt im Speicher: der
/// Anfang und das Ende, die Mitte fällt weg. Ohne Deckel wuchs der Puffer mit
/// der Ausgabe — ein `yes` oder `cat /dev/urandom` füllte bis zum Timeout
/// Gigabytes, von denen das Modell am Ende ~16.000 Zeichen sieht. Die Grenzen
/// liegen weit über dem, was [`teile_ausgabe`] durchlässt; für gewöhnliche
/// Ausgaben ändert sich nichts.
pub(super) const AUSGABE_KOPF_BYTES: usize = 1024 * 1024;

pub(super) const AUSGABE_ENDE_BYTES: usize = 3 * 1024 * 1024;

/// Wie lange nach dem Ende des Befehls noch auf seine Ausgabe gewartet wird.
/// Im Normalfall gar nicht (die Pipe ist zu, der Leser fertig). Die Frist
/// greift nur, wenn ein Hintergrundprozess des Befehls die Pipe offen hält.
pub(super) const LESER_FRIST: std::time::Duration = std::time::Duration::from_millis(300);

/// Gedeckelter Ausgabe-Puffer: Anfang und Ende, siehe [`AUSGABE_KOPF_BYTES`].
#[derive(Default)]
pub(super) struct Ausgabe {
    /// How much longer than [`AUSGABE_KOPF_BYTES`] the head may get.
    extra: usize,
    kopf: Vec<u8>,
    ende: std::collections::VecDeque<u8>,
    verworfen: usize,
}

impl Ausgabe {
    pub(super) fn push(&mut self, mut bytes: &[u8]) {
        let n = (AUSGABE_KOPF_BYTES + self.extra - self.kopf.len()).min(bytes.len());
        self.kopf.extend_from_slice(&bytes[..n]);
        bytes = &bytes[n..];
        self.ende.extend(bytes);
        let zuviel = self.ende.len().saturating_sub(AUSGABE_ENDE_BYTES);
        self.ende.drain(..zuviel);
        self.verworfen += zuviel;
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        // `output_was_cut` relies on this layout: the marker only follows a
        // full head and comes before a full tail.
        let mut out = self.kopf;
        if self.verworfen > 0 {
            out.extend_from_slice(
                format!("\n…[{} Bytes nicht gepuffert]…\n", self.verworfen).as_bytes(),
            );
        }
        out.extend(self.ende);
        out
    }
}

/// Did [`Ausgabe`] drop the middle of this output? Only then is it longer
/// than head and tail together (head, marker, tail). For callers that parse the
/// whole output, such as a file listing, where a missing middle would mean
/// missing entries.
pub(super) fn output_was_cut(bytes: &[u8]) -> bool {
    bytes.len() > AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES
}

/// Liest eine Pipe des Kindprozesses in einen geteilten, gedeckelten Puffer.
///
/// Geteilt statt als Rückgabewert des Threads: hält ein Hintergrundprozess
/// (`server &`) die Pipe offen, endet der Leser nie — der Aufrufer muss das
/// bisher Gelesene trotzdem abholen können, ohne auf ihn zu warten.
pub(super) fn drain<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> (std::thread::JoinHandle<()>, Arc<Mutex<Ausgabe>>) {
    drain_into(pipe, Ausgabe::default())
}

pub(super) fn drain_into<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
    ausgabe: Ausgabe,
) -> (std::thread::JoinHandle<()>, Arc<Mutex<Ausgabe>>) {
    let puffer = Arc::new(Mutex::new(ausgabe));
    let ziel = puffer.clone();
    let leser = std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut block = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut block) {
            if n == 0 {
                break;
            }
            ziel.lock().unwrap().push(&block[..n]);
        }
    });
    (leser, puffer)
}

/// Starts a foreground command. On Windows it runs in a Job Object like a
/// background shell, because `taskkill /T` can be denied and misses orphaned
/// grandchildren. Without a job (`None`) [`kill_tree`] has to do; a command
/// must not fail because the job cannot be set up. Unix needs no lifeline
/// here: the process group is enough.
pub(super) fn spawn_foreground(
    cmd: &mut Command,
) -> Result<(std::process::Child, Option<Lifeline>), String> {
    piped(cmd);
    start_foreground(cmd)
}

/// [`spawn_foreground`] with the stdio the caller has set up.
pub(super) fn start_foreground(
    cmd: &mut Command,
) -> Result<(std::process::Child, Option<Lifeline>), String> {
    #[cfg(windows)]
    return crate::child_process::spawn_tied_if_possible(cmd);
    #[cfg(not(windows))]
    Ok((cmd.spawn().map_err(|e| e.to_string())?, None))
}

/// Ends a foreground command with its whole tree. `Err` if a part of the tree
/// may have survived.
pub(super) fn end_foreground(
    child: &mut std::process::Child,
    lifeline: Option<Lifeline>,
) -> Result<(), String> {
    match lifeline {
        Some(lifeline) => end_with_lifeline(child, lifeline),
        None => kill_tree(child),
    }
}

/// The outcome of a command that was ended early: the plain one, or an error
/// that names the failed tree kill, so the caller's result shows it.
pub(super) fn ended_early(
    outcome: RunOutcome,
    killed: Result<(), String>,
) -> Result<RunOutcome, String> {
    let Err(why) = killed else {
        return Ok(outcome);
    };
    let what = match outcome {
        RunOutcome::Cancelled => "cancelled",
        _ => "timed out",
    };
    let text = format!(
        "{what}, but the process tree could not be ended ({why}); \
         processes started by the command may still be running"
    );
    // The user too: a cancelled run drops the results, and the Git filter of
    // the search tools has none to show it in.
    warn_user(&text);
    Err(text)
}

/// The stdio and process group setup of every agent-run command: no inherited
/// stdin, piped stdout/stderr, its own process group on Unix (a background
/// shell then joins its guard's group instead).
pub(super) fn piped(cmd: &mut Command) {
    // No inherited stdin: in ACP/MCP server mode that is the protocol pipe, so
    // the child could steal JSON-RPC bytes from it, and PowerShell with
    // redirected stdin waits after `-Command` for an EOF that never comes.
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    // Own process group so `kill_tree` hits the whole tree. Consequence: a
    // Ctrl-C in the terminal no longer reaches the child directly; it ends via
    // the stop button (`cancel`) that the Ctrl-C handler sets.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
}

/// Runs a command with a timeout and cooperative cancellation.
///
/// That is why the `Child` stays here instead of moving into a waiting thread:
/// only so can it be ended. Before, an expired command kept running in the
/// background, and over a long session the agent collected hanging builds that
/// held CPU and locks. On timeout and cancellation the whole process tree ends
/// ([`end_foreground`]); if that fails, the result is an `Err` that says so.
///
/// The pipes are drained concurrently. Otherwise a command with much output
/// could block on a full pipe and always run into the timeout.
///
/// If the command ends regularly, background processes it started
/// (`npm start &`) stay alive; that is intended. They keep the pipes open
/// though, so the readers are awaited only for [`LESER_FRIST`] and not until
/// the EOF that would come with the end of the background process.
pub(crate) fn run_with_timeout(
    mut cmd: Command,
    timeout_secs: u64,
    cancel: Option<&Cancel>,
) -> Result<RunOutcome, String> {
    let (child, lifeline) = spawn_foreground(&mut cmd)?;
    supervise(child, lifeline, timeout_secs, cancel, end_foreground)
}

/// [`run_with_timeout`] with `input` on the command's stdin, then EOF.
pub(crate) fn run_with_input(
    mut cmd: Command,
    input: &str,
    timeout_secs: u64,
    cancel: Option<&Cancel>,
) -> Result<RunOutcome, String> {
    let stdin = input_file(input).map_err(|e| format!("no file for its input: {e}"))?;
    piped(&mut cmd);
    cmd.stdin(stdin);
    let (child, lifeline) = start_foreground(&mut cmd)?;
    supervise(child, lifeline, timeout_secs, cancel, end_foreground)
}

/// An open file with `text`, readable from the start and already deleted. Not
/// a pipe: the executable restores the default SIGPIPE action on Unix, so a
/// command that ends without reading its stdin would end agentkit too.
pub(super) fn input_file(text: &str) -> std::io::Result<std::fs::File> {
    use std::io::{Seek, Write};
    let (path, mut file) = crate::config::private_temp_file("agentkit-input-", "")?;
    // Windows removes it once the last handle is closed. Before the text is
    // written: a file that cannot be removed stays behind empty.
    std::fs::remove_file(&path)?;
    file.write_all(text.as_bytes())?;
    file.rewind()?;
    Ok(file)
}

/// Waits for `child` as described at [`run_with_timeout`]. `end` ends the tree
/// ([`end_foreground`]); tests pass one that fails, which no real process does
/// on demand.
pub(super) fn supervise(
    child: std::process::Child,
    lifeline: Option<Lifeline>,
    timeout_secs: u64,
    cancel: Option<&Cancel>,
    end: EndTree,
) -> Result<RunOutcome, String> {
    let usual = AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES;
    supervise_up_to(child, lifeline, timeout_secs, cancel, end, usual)
}

pub(super) type EndTree = fn(&mut std::process::Child, Option<Lifeline>) -> Result<(), String>;

/// [`supervise`] that keeps `stdout_bytes` of stdout, at least the usual
/// amount. What is longer comes back with a gap and is longer than that too.
/// With more than the usual amount, an output that does not end is an error.
pub(super) fn supervise_up_to(
    mut child: std::process::Child,
    lifeline: Option<Lifeline>,
    timeout_secs: u64,
    cancel: Option<&Cancel>,
    end: EndTree,
    stdout_bytes: usize,
) -> Result<RunOutcome, String> {
    use std::time::{Duration, Instant};

    let output = Ausgabe {
        extra: stdout_bytes.saturating_sub(AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES),
        ..Ausgabe::default()
    };
    let (out_reader, out_buf) = drain_into(child.stdout.take(), output);
    let (err_reader, err_buf) = drain(child.stderr.take());

    // Wartezeit von 1 ms auf 20 ms hochlaufen lassen: die git-Tools sind meist nach
    // wenigen Millisekunden fertig und sollen nicht auf einen festen Takt warten,
    // ein langer Build soll den Prozess nicht mit Aufwachen beschäftigen.
    // `None`: so far away that the clock cannot express it, so no limit.
    let deadline = Instant::now().checked_add(Duration::from_secs(timeout_secs));
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None => {
                let cancelled = stopped(cancel);
                if cancelled || deadline.is_some_and(|d| Instant::now() >= d) {
                    let outcome = if cancelled {
                        RunOutcome::Cancelled
                    } else {
                        RunOutcome::Timeout
                    };
                    let ended = end(&mut child, lifeline);
                    if ended.is_err() {
                        reap_later(child);
                    }
                    return ended_early(outcome, ended);
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
        }
    };
    #[cfg(windows)]
    if let Some(lifeline) = lifeline {
        // Ctrl-C may end the command itself just before the poll sees the
        // stop: then its descendants must end too (dropping cuts the job).
        if !stopped(cancel) && !lifeline.release() {
            warn_user(
                "processes the command left running could not be detached; \
                 they end together with agentkit",
            );
        }
    }
    // A program cannot tell half of an output from all of it, so it gets none.
    let whole = stdout_bytes > AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES;
    let frist = Instant::now() + LESER_FRIST * if whole { 40 } else { 1 };
    while !(out_reader.is_finished() && err_reader.is_finished()) && Instant::now() < frist {
        std::thread::sleep(Duration::from_millis(2));
    }
    if whole && !out_reader.is_finished() {
        return Err("the output of the command did not end".to_string());
    }
    let nimm = |puffer: &Mutex<Ausgabe>| std::mem::take(&mut *puffer.lock().unwrap()).into_bytes();
    Ok(RunOutcome::Done(std::process::Output {
        status,
        stdout: nimm(&out_buf),
        stderr: nimm(&err_buf),
    }))
}
