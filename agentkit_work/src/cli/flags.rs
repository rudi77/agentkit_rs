//! Argument scan shared by all verbs: which options take a value, which a verb
//! accepts, and the typed readers on top.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use agentkit::{ExitCode, OutputFormat};

use crate::model::{WorkBudget, RETRY_BACKOFF_CAP_SECS};

/// Ergebnis eines handgeschriebenen Flag-Scans: Werte-Flags (`--flag WERT`),
/// Schalter (alles andere, das mit `-` beginnt) und Positionsargumente.
///
/// Eine kleine wiederverwendbare Funktion statt acht fast identischer
/// Kopien derselben Schleife (Guidelines §3/§4) — `value_flags` sagt, welche
/// Flags das nächste Token als Wert konsumieren.
pub(super) struct Flags {
    values: HashMap<String, String>,
    /// Every value of a value flag in argument order, for the one flag that
    /// may repeat (`edit-item --criterion`). `values` keeps the last one.
    all_values: HashMap<String, Vec<String>>,
    switches: HashSet<String>,
    pub(super) positionals: Vec<String>,
}

impl Flags {
    pub(super) fn value(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|n| self.values.get(*n).cloned())
    }

    pub(super) fn has(&self, names: &[&str]) -> bool {
        names.iter().any(|n| self.switches.contains(*n))
    }

    pub(super) fn all(&self, name: &str) -> &[String] {
        self.all_values.get(name).map_or(&[], Vec::as_slice)
    }
}

/// Every option of the work CLI that takes a value, over all subcommands. A
/// name takes a value either everywhere or nowhere.
const VALUE_OPTIONS: &[&str] = &[
    "-p",
    "--project",
    "-w",
    "--workspace",
    "--dir",
    "--format",
    "--title",
    "--objective",
    "--description",
    "--criterion",
    "--items",
    "--verify-command",
    "--reason",
    "--extra-attempts",
    "--interval",
    "--tail",
    "--provider",
    "--strategy",
    "--mode",
    "--parallel",
    "--retry-backoff",
    "--max-wall-time",
    "--max-items",
    "--max-attempts",
    "--max-steps",
    "--max-parallel",
    "--max-tokens",
    "--max-model-calls",
    "--max-tool-calls",
];

/// Value options with free text, where an empty value has a meaning or gets a
/// message of its own.
const MAY_BE_EMPTY: &[&str] = &[
    "--title",
    "--objective",
    "--description",
    "--criterion",
    "--reason",
    "--verify-command",
];

/// Does the work option `name` take a value? For a frontend that removes its
/// own flags from the arguments before [`dispatch`](super::dispatch): it must leave the value
/// of a work option alone, even one that reads like a frontend flag.
pub fn takes_value(name: &str) -> bool {
    VALUE_OPTIONS.contains(&name)
}

/// Parst `args` gegen die für GENAU DIESES Unterkommando erlaubten Werte-
/// und Schalter-Flags. Jedes Token, das mit `-` beginnt und weder ein
/// bekannter Werte- noch ein bekannter Schalter-Flag ist, ist ein Fehler
/// (Befund 1 des Security-Reviews): vorher wurde ein unbekanntes Flag
/// stillschweigend geschluckt (Exit 0, keine Meldung) — ein Tippfehler in
/// einem Skript sah dann wie ein erfolgreicher Lauf aus. The same holds for an
/// argument too many: no verb acts on more than one. Ein bei einem
/// ANDEREN Unterkommando gültiges Flag zählt hier genauso als unbekannt,
/// deshalb bekommt jeder `cmd_*`-Aufruf seine eigene, engere Flag-Menge statt
/// einer gemeinsamen.
///
/// `--` beendet die Options-Erkennung (GNU/POSIX): alles danach ist
/// Positionsargument, auch wenn es mit `-` beginnt — dieselbe Konvention wie
/// bei `normalize_args` im Haupt-Binary.
///
/// A value is the next token or attached with `=` (long options only). This
/// is the only place that splits a token: a value is never looked at again,
/// or `--dir '--system=--yes'` would switch the approval off (#390).
///
/// The next token must not start with `-`: a forgotten value would swallow the
/// switch behind it, and `run <id> --format --dry-run` would run with writing
/// tools (#394). An attached value may start with `-`. Only free text may be
/// empty ([`MAY_BE_EMPTY`]). A switch takes no value: `--yes=--dry-run` must
/// not run with approval and without the dry run.
fn parse_flags(
    cmd: &str,
    args: &[String],
    value_flags: &[&str],
    switch_flags: &[&str],
) -> Result<Flags, String> {
    debug_assert!(
        value_flags.iter().all(|f| takes_value(f)) && !switch_flags.iter().any(|f| takes_value(f)),
        "VALUE_OPTIONS does not match the options of 'work {cmd}'"
    );
    let mut values = HashMap::new();
    let mut all_values: HashMap<String, Vec<String>> = HashMap::new();
    let mut switches = HashSet::new();
    let mut positionals = Vec::new();
    let mut it = args.iter();
    let mut literal = false;
    while let Some(a) = it.next() {
        if literal {
            positionals.push(a.clone());
            continue;
        }
        if a == "--" {
            literal = true;
            continue;
        }
        let (name, attached) = match a.split_once('=') {
            Some((name, v)) if name.len() > 2 && name.starts_with("--") => (name, Some(v)),
            _ => (a.as_str(), None),
        };
        if value_flags.contains(&name) {
            let value = attached.or_else(|| {
                it.next()
                    .map(String::as_str)
                    .filter(|v| !v.starts_with('-'))
            });
            let may_be_empty = MAY_BE_EMPTY.contains(&name);
            let Some(v) = value.filter(|v| may_be_empty || !v.trim().is_empty()) else {
                let hint = if name.starts_with("--") {
                    format!(" A value that starts with '-' needs the form '{name}=VALUE'.")
                } else {
                    String::new()
                };
                return Err(format!("Missing value for '{name}' in 'work {cmd}'.{hint}"));
            };
            let format = v.trim().to_lowercase();
            if name == "--format" && !matches!(format.as_str(), "json" | "text") {
                return Err(format!(
                    "Expected 'json' or 'text' for 'work {cmd} --format'."
                ));
            }
            values.insert(name.to_string(), v.to_string());
            all_values
                .entry(name.to_string())
                .or_default()
                .push(v.to_string());
        } else if switch_flags.contains(&name) {
            if attached.is_some() {
                return Err(format!("Option '{name}' in 'work {cmd}' takes no value."));
            }
            switches.insert(name.to_string());
        } else if a.starts_with('-') && a.len() > 1 {
            return Err(format!(
                "unbekanntes Flag '{name}' bei 'work {cmd}' — siehe 'agentkit work --help'."
            ));
        } else {
            positionals.push(a.clone());
        }
    }
    // One ID; `create` and `list` have none.
    let expected = usize::from(!matches!(cmd, "create" | "list"));
    if let Some(extra) = positionals.get(expected) {
        return Err(format!(
            "Unexpected argument '{extra}' in 'work {cmd}'. A value with spaces needs quotes."
        ));
    }
    Ok(Flags {
        values,
        all_values,
        switches,
        positionals,
    })
}

/// Wie [`parse_flags`], meldet einen Parse-Fehler aber sofort auf `stderr`
/// und liefert direkt den fertigen `ExitCode` — sonst hätte jede der neun
/// `cmd_*`-Funktionen dieselbe Fehlerbehandlung dupliziert (Guidelines §3/§4,
/// Rule of Three: neun Aufrufer statt zwei rechtfertigen die Abstraktion).
pub(super) fn parse_flags_checked(
    cmd: &str,
    args: &[String],
    value_flags: &[&str],
    switch_flags: &[&str],
    err: &mut dyn Write,
) -> Result<Flags, ExitCode> {
    parse_flags(cmd, args, value_flags, switch_flags).map_err(|msg| {
        let _ = writeln!(err, "[FEHLER] {msg}");
        ExitCode::GeneralError
    })
}

/// The value has been checked in [`parse_flags`].
pub(super) fn parse_format(v: Option<String>) -> OutputFormat {
    match v.map(|s| s.trim().to_lowercase()) {
        Some(ref s) if s == "json" => OutputFormat::Json,
        _ => OutputFormat::Text,
    }
}

/// Parst einen optionalen numerischen Flag-Wert. `Ok(None)`, wenn das Flag
/// nicht gesetzt ist; `Err` mit einer deutschen Meldung bei einem
/// unparsbaren Wert (kein `unwrap`/`expect` auf Nutzereingaben).
pub(super) fn parse_opt<T: std::str::FromStr>(
    flags: &Flags,
    name: &str,
) -> Result<Option<T>, String> {
    match flags.values.get(name) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|_| format!("ungültiger Wert für {name}: '{v}'")),
    }
}

pub(super) fn workspace_of(flags: &Flags) -> String {
    flags
        .value(&["-w", "--workspace"])
        .unwrap_or_else(|| ".".to_string())
}

pub(super) fn dir_override_of(flags: &Flags) -> Option<String> {
    flags.value(&["--dir"])
}

/// Parst die Budget-Flags gegen `flags` und wendet nur die GESETZTEN auf
/// `budget` an — unveränderte Felder bleiben stehen. Gemeinsamer Kern von
/// `cmd_create` (Startbudget) und `cmd_budget` (spätere Änderung), vorher an
/// beiden Stellen fast identisch ausgeschrieben (Befund 6 des Code-Reviews,
/// Guidelines §3/§4). Gibt zurück, ob sich mindestens ein Feld geändert hat —
/// `cmd_budget` braucht das, um zu entscheiden, ob überhaupt journalt wird
/// (reines Anzeigen darf `seq` nicht bewegen); `cmd_create` ignoriert es, weil
/// dort ohnehin immer journalt wird.
pub(super) fn apply_budget_flags(flags: &Flags, budget: &mut WorkBudget) -> Result<bool, String> {
    let mut changed = false;
    if let Some(v) = parse_opt::<u64>(flags, "--max-wall-time")? {
        budget.max_wall_time_secs = Some(v);
        changed = true;
    }
    if let Some(v) = parse_opt::<u32>(flags, "--max-items")? {
        budget.max_work_items = Some(v);
        changed = true;
    }
    if let Some(v) = parse_opt::<u32>(flags, "--max-attempts")? {
        budget.max_attempts_per_item = v;
        changed = true;
    }
    if let Some(v) = parse_opt::<u32>(flags, "--max-steps")? {
        budget.max_steps_per_attempt = v;
        changed = true;
    }
    if let Some(v) = parse_parallel(flags, "--max-parallel")? {
        budget.max_parallel_agents = v;
        changed = true;
    }
    if let Some(v) = parse_opt::<u64>(flags, "--retry-backoff")? {
        if v > RETRY_BACKOFF_CAP_SECS {
            return Err(format!(
                "--retry-backoff must be at most {RETRY_BACKOFF_CAP_SECS} seconds."
            ));
        }
        budget.retry_backoff_secs = v;
        changed = true;
    }
    for (name, field) in [
        ("--max-tokens", &mut budget.max_tokens),
        ("--max-model-calls", &mut budget.max_model_calls),
        ("--max-tool-calls", &mut budget.max_tool_calls),
    ] {
        if let Some(v) = parse_opt::<u64>(flags, name)? {
            *field = Some(v);
            changed = true;
        }
    }
    Ok(changed)
}

/// Liest die Zahl gleichzeitiger Worker aus `name` (`--max-parallel` bei
/// `create`/`budget`, `--parallel` bei `run`). Mindestens 1: ein Lauf ohne
/// Worker täte nichts und hinge am ersten bereiten Item.
pub(super) fn parse_parallel(flags: &Flags, name: &str) -> Result<Option<u32>, String> {
    match parse_opt::<u32>(flags, name)? {
        Some(0) => Err(format!("{name} muss mindestens 1 sein.")),
        other => Ok(other),
    }
}
