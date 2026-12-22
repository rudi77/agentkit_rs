//! `agentkit work <unterkommando>` — die gesamte CLI-Logik für agentkit-work.
//!
//! Analog zu `agentkit::cli` fürs Haupt-CLI: die Logik liegt komplett hier,
//! damit `agentkit_app` (Schritt 7) nur noch Argumente durchreicht und ein
//! dünnes Wiring-Crate bleibt. Argument parsing is written by hand, in the
//! style of `Args::parse` in `agentkit_app/src/bin/agentkit/args.rs`: one scan
//! per subcommand over values, switches and positionals (`parse_flags`).
//!
//! Stream-Kontrakt (bindend, siehe `agent_framework_rs/CLAUDE.md` §„The
//! executable as a Unix filter"): **stdout** trägt bei `--format json` GENAU
//! EIN JSON-Dokument, sonst die Text-Zusammenfassung — nie Fortschritt oder
//! Fehler. **stderr** trägt Fortschritt, Hinweise und Fehlermeldungen.
//!
//! Die Naht `dispatch` → `dispatch_with_io`: `dispatch` ist das, was
//! `agentkit_app` aufruft (füllt `stdout`/`stderr` echt), `dispatch_with_io`
//! nimmt `out`/`err` als `&mut dyn Write` entgegen — das macht den
//! stdout-Kontrakt (genau ein JSON-Dokument, keine Vermischung mit stderr)
//! ohne Prozess-Fork oder Capture-Hacks testbar: Tests übergeben `Vec<u8>`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::{
    one_line, AgentEvent, ApproveFn, Cancel, EventData, ExitCode, ExtraTools, Llm, OutputFormat,
    TraceWriter,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::control::{self, ControlRequest, RequestFile, CONTROL_FILE};
use crate::error::WorkError;
use crate::event::{WorkEvent, HUMAN_BY};
use crate::executor::{
    AgentExecutor, AgentWorkPackage, AttemptEvents, CodingAgentExecutor, PeerReviewRequest,
};
use crate::graph::GraphGateway;
use crate::model::{
    id_order, is_item_branch_of, item_branch_name, now_ms, slug, ArtifactKind, CompletionReason,
    ExecutorKind, ProjectStatus, RunStatus, VerificationPolicy, WorkBudget, WorkItem, WorkItemId,
    WorkItemKind, WorkItemStatus, WorkProject, WorkRun, RETRY_BACKOFF_CAP_SECS,
};
use crate::recovery;
use crate::runner::{run_to_completion, RunOutcome, RunnerConfig, WorkProgress};
use crate::scheduler::{self, Decision};
use crate::state::{UsageTotals, WorkState};
use crate::store::{WorkStore, JOURNAL_FILE, LOCK_FILE, MIGRATION_BACKUP_PATTERN};
use crate::tools::WorkToolCtx;

/// Baut den tatsächlich verwendeten Executor aus dem Einzelagenten-Executor
/// (siehe [`WorkCliDeps::build_executor`]) — eigener Alias, weil der volle
/// `Box<dyn Fn(...) -> Box<dyn ...>>`-Typ sonst clippys `type_complexity`-Lint
/// auslöst.
pub type ExecutorBuilder = Box<dyn Fn(CodingAgentExecutor) -> Box<dyn AgentExecutor>>;

/// Builds the LLM for `work run`/`resume` from provider name and demo switch;
/// `Err` carries a user-facing message (see [`WorkCliDeps::llm`]).
pub type LlmBuilder<'a> = dyn Fn(&str, bool) -> Result<Arc<dyn Llm>, String> + 'a;

/// Was das Frontend beisteuern muss, damit die Work-CLI arbeiten kann. Das
/// Crate baut selbst kein LLM und kennt keine Provider-Flags — dieselbe
/// Trennung wie beim Executor-Port in `executor.rs`.
pub struct WorkCliDeps<'a> {
    /// Builds the LLM from provider name and demo switch — in the binary this
    /// wraps `build_llm`. `Err(message)` (e.g. no provider set up, wire-api
    /// conflict) makes `work run`/`resume` print `[ERROR] {message}` (the
    /// binary's wording, unchanged for the user) and
    /// return `ExitCode::ContextError`, before anything is locked.
    pub llm: &'a LlmBuilder<'a>,
    /// Approval callback for `run_shell` (in the binary: `-y` or the prompt).
    /// `work run -y` replaces it with "always allow". While it waits for an
    /// answer it must watch `cancel` and refuse once that is set; otherwise a
    /// stop waits for the answer.
    pub approve: ApproveFn,
    /// Zusätzliche Tools des Frontends (swarm/Graph) — wird unverändert an
    /// den Work-Agenten durchgereicht (`CodingAgentExecutor::extra_tools`).
    pub extra_tools: Option<ExtraTools>,
    /// Stop-Knopf des Prozesses (Ctrl-C).
    pub cancel: Cancel,
    /// Zugang zum Wissensgraphen (Feature `graph`, `--graph DIR`) — `None`
    /// ohne beides. Wandert unverändert in `RunnerConfig::graph`; ohne
    /// Gateway gibt es weder `work_claim` noch Recall, und ein Lauf verhält
    /// sich exakt wie vor Phase 4.
    pub graph: Option<Arc<dyn GraphGateway>>,
    /// Baut den tatsächlich an `run_to_completion` gereichten Executor aus
    /// dem Einzelagenten-Executor, den `cmd_run` sonst unverändert benutzt
    /// (Phase 6, §13 des Konzepts). `None` (z. B. in den Tests dieses Crates)
    /// läuft exakt wie vor Phase 6 — der Einzelagenten-Executor wird direkt
    /// verwendet. `agentkit_app` reicht hier eine Closure, die den
    /// `DispatchingExecutor` baut: er kennt sowohl `ExecutorKind::Swarm` als
    /// auch `agentkit_swarm` — beides darf dieses Crate nicht kennen
    /// (CLAUDE.md, Einbahnrichtung). Der Runner selbst ändert sich dadurch
    /// nicht: `run_to_completion` nimmt weiterhin nur `&dyn AgentExecutor`.
    pub build_executor: Option<ExecutorBuilder>,
    /// Zusätzlicher System-Prompt für die Item-Agenten (`--system-file`/
    /// `--system` des Frontends), angehängt hinter Work-Hinweise und
    /// Rollen-Prompt (siehe `CodingAgentExecutor::system_extra`).
    ///
    /// Ohne ihn arbeitet ein Item-Agent nur nach den eingebauten Regeln — für
    /// einen Benchmark-Lauf zu wenig, dessen Vorgaben („keine Testdateien
    /// ändern") ausgerechnet die scoring-relevanten sind.
    pub system_extra: Option<String>,
    /// Naht für einen frisch gebauten Item-Agenten (siehe
    /// [`crate::executor::AgentSetup`]) — heute das Kontext-Management.
    pub agent_setup: Option<crate::executor::AgentSetup>,
    /// Schreibgeschützte Pfadmuster für jeden Item-Agenten (`--protect-paths`).
    /// Das Flag fängt das Frontend ab und reicht es hier herein — `work run`
    /// selbst kennt es nicht (siehe `parse_flags`).
    pub protect_paths: Vec<String>,
    /// Wie `protect_paths`, aber für NUR-LESBARE Sandbox-Wurzeln
    /// (`--allow-read`, siehe [`agentkit::CodingTools::with_read_roots`]).
    /// Vom Frontend derzeit nicht gesetzt — existiert nur, damit die Kette zu
    /// `CodingAgentExecutor`/`CodingAgentConfig` durchreicht.
    pub allow_read: Vec<String>,
    /// Optional NDJSON sink. Only traced attempts request agent manifests.
    pub trace: Option<Arc<TraceWriter>>,
}

/// Führt `agentkit work <unterkommando> …` aus. `argv` sind die Argumente
/// NACH dem Verb `work`. Öffentlicher Einstieg für `agentkit_app` — füllt
/// `stdout`/`stderr` echt, siehe Moduldoku für die Testbarkeits-Naht.
pub fn dispatch(argv: &[String], deps: WorkCliDeps<'_>) -> ExitCode {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    dispatch_with_io(argv, deps, &mut out, &mut err)
}

/// Wie [`dispatch`], aber mit injizierten Streams — die testbare Variante
/// (siehe Moduldoku).
pub fn dispatch_with_io(
    argv: &[String],
    deps: WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    if argv.is_empty() {
        let _ = writeln!(err, "[FEHLER] Kein Unterkommando angegeben.\n{HELP_TEXT}");
        return ExitCode::GeneralError;
    }
    if argv[0] == "-h" || argv[0] == "--help" {
        let _ = write!(out, "{HELP_TEXT}");
        return ExitCode::Success;
    }
    let rest = &argv[1..];
    match argv[0].as_str() {
        "create" => cmd_create(rest, out, err),
        "list" => cmd_list(rest, out, err),
        // 'resume' ist ein Alias von 'run' — 'run' erholt sich ohnehin immer
        // zuerst über `recovery::recover_all` (siehe `cmd_run`-Doku), es gibt
        // fachlich keinen Unterschied.
        "run" | "resume" => cmd_run(rest, &deps, out, err),
        "status" => cmd_status(rest, out, err),
        "items" => cmd_items(rest, out, err),
        "events" => cmd_events(rest, out, err),
        "watch" => cmd_watch(rest, &deps, out, err),
        "pause" => cmd_pause(rest, out, err),
        "cancel" => cmd_cancel(rest, out, err),
        "cleanup" => cmd_cleanup(rest, out, err),
        "add-items" => cmd_add_items(rest, out, err),
        "edit-item" => cmd_edit_item(rest, out, err),
        "delete-item" => cmd_delete_item(rest, out, err),
        "retry" => cmd_retry(rest, out, err),
        "budget" => cmd_budget(rest, out, err),
        "approve" => cmd_approve(rest, &deps, out, err),
        "reject" => cmd_reject(rest, out, err),
        "migrate" => cmd_migrate(rest, out, err),
        other => {
            let _ = writeln!(err, "[FEHLER] Unbekanntes Unterkommando 'work {other}'.");
            let _ = writeln!(err, "{HELP_TEXT}");
            ExitCode::GeneralError
        }
    }
}

const HELP_TEXT: &str = "\
agentkit work <unterkommando> [optionen]

Persistente Arbeits-Runtime: zerlegt ein Vorhaben in Work Items und arbeitet
sie ab. Der Zustand überlebt den Prozess (Journal unter
<workspace>/.agentkit/work/<projekt-id>/work.jsonl).

A value that starts with '-' needs the form '--option=VALUE', e.g.
'--reason=-1 is wrong'. As a separate token it counts as a missing value.
A switch such as '--dry-run' takes no value.

Unterkommandos:
  create --title T --objective O [-w DIR] [--dir DIR]
         [--max-wall-time SECONDS] [--max-items N] [--max-attempts N]
         [--max-steps N] [--max-parallel N] [--max-tokens N]
         [--max-model-calls N] [--max-tool-calls N] [--retry-backoff SECONDS]
         [--items FILE] [--verify-command \"<command>\"] [--git-isolation]
         [--format json]
      Creates a new project and starts run 'R-1'. Prints the project ID
      (kebab slug of the title; on a collision with '-2', '-3', … appended).
      --verify-command sets the policy 'automated_tests' with this command
      for every item from '--items' that carries no 'verification' of its
      own.
      See 'budget' for project usage limits and retry delays.
      --git-isolation gives every writing item (neither 'review' nor the
      automatically created planning item) its own Git branch
      ('work/<projekt-id>/<item-id>') and its own worktree, in which its
      agent works; a successful attempt commits, a failed one discards its
      changes. Your own working tree stays untouched until integration.
      Once all items are terminal, an automatic integration item merges the
      successful branches back; on a conflict it stops and the run stays
      blocked (see the README section 'Git-Isolation'). Requires a Git
      repository under the workspace; otherwise it is rejected.

  list [-w DIR] [--dir DIR] [--format json]
      Listet alle Vorhaben unter der Work-Wurzel.

  run <projekt-id> [-w DIR] [--dir DIR] [-y] [--provider P] [--demo]
      [--max-steps N] [--parallel N] [--strategy S] [--mode M] [--steps]
      [--dry-run] [--force] [--format json] [--trace DIR]
      Arbeitet den Lauf ab — erholt sich zuerst automatisch von einem
      abgebrochenen vorherigen Versuch (abgelaufene Leases). Fortschritt auf
      stderr, Ergebnis auf stdout. Exit 0 nur, wenn alle Items fertig sind.
      --parallel N lässt bis zu N Items gleichzeitig laufen (Default 1; der
      Wert wird im Budget gespeichert und gilt auch für spätere Läufe). Es
      ist eine Obergrenze: gestartet wird nur, was laut Abhängigkeiten bereit
      ist. Mit --git-isolation arbeitet jedes schreibende Item in seinem
      eigenen Worktree; ohne läuft höchstens ein schreibendes Item zur selben
      Zeit, lesende (review) daneben.
      --strategy wählt, wie ein Item-Agent seinen Versuch ausführt (react |
      plan | plain | plan_execute; Default: react). 'plan_execute' plant je
      Item erst, arbeitet dann Schritt für Schritt mit Reflexion und passt
      den Plan an, wenn er sich als nicht zielführend erweist —
      Planungs-Items (Zerlegen) laufen immer direkt.
      --mode plan hält nach der Zerlegung an und zeigt den Plan (die
      angelegten Items); 'work approve <W-ID>' gibt ihn frei, 'work reject
      <W-ID> --reason TEXT' verwirft die Items und lässt mit der Begründung
      neu zerlegen — danach jeweils 'work run' erneut. Wirkt nur beim ersten
      Lauf eines Projekts. --mode auto entspricht -y.
      --provider selects the provider (auto | azure | openai |
      openai/responses | anthropic | demo), for 'run' and 'resume'. Without
      --provider, AGENTKIT_PROVIDER applies (also from .env or 'provider' in
      ~/.agentkit/config.json), else 'auto'. A provider that is not set up,
      or 'auto' without any, ends with exit 3; only --demo, or 'demo'
      as the provider, runs without a model.
      --dry-run blockiert JEDE schreibende Aktion des Work-Agenten (u. a.
      'write_file', 'edit_file', 'run_shell' sowie dieselben Tools in
      Sub-Agenten/Schwarm) — die Tool-Schemas bleiben sichtbar, nur die
      Ausführung wird zu einem Hinweistext (\"[dry-run] … blockiert\").
      --force übernimmt eine vorhandene Sperrdatei ('work.lock') gewaltsam —
      nur sicher, wenn wirklich kein anderer 'agentkit work'-Prozess mehr auf
      diesem Projekt läuft (z. B. nach einem harten Absturz/SIGKILL).
      --trace DIR schreibt den kompletten Ereignisstrom des Laufs als NDJSON
      mit — die Datengrundlage für 'agentkit viz'. ACHTUNG: die Datei enthält
      Dateiinhalte, Shell-Ausgaben und Modellantworten unredigiert.
      --system TEXT / --system-file DATEI hängt jedem Item-Agenten einen
      zusätzlichen System-Prompt an (hinter Work-Hinweise und Rollen-Prompt).
      Dort stehen die Vorgaben, die für ALLE Items gelten — bei einem
      Benchmark-Lauf etwa 'keine Testdateien ändern'.

  resume <projekt-id> …
      Alias von 'run' — 'run' erholt sich ohnehin immer zuerst.

  status <projekt-id> [--format json]
      Project, run, counts per item status, budget, blocked/waiting items,
      number of attempts/artifacts, and tokens, model calls and tool calls
      of the project against their limits.

  items <projekt-id> [--format json]
      Alle Work Items des aktiven Laufs: ID, Status, Priorität, Titel,
      Abhängigkeiten, Versuche; endgültig blockierte Items sind markiert.

  events <projekt-id> [--tail N] [--format json]
      Journal-Zeilen als Zeitleiste (Standard: die letzten 50).

  watch <projekt-id> [--interval SECONDS] [--tail N] [--format json]
      Live view for a SECOND terminal next to a running 'work run' (hence
      lock-free): header (project/run/status), the work item board
      (status/priority/attempts/executor/verification policy), the item
      running right now (agent, attempt, remaining lease time), budget usage
      (wall time, items, tokens, model and tool calls against the limits,
      attempts, artifacts), the latest timeline entries and, explicitly,
      what the run is waiting for (approval, blockade, budget).
      --interval SECONDS (default 2) sets the time between two refreshes;
      --tail N (default 10) the number of timeline entries. Ends cleanly on
      Ctrl-C (restores the cursor).
      --format json prints NO endless loop but EXACTLY ONE JSON document
      with the same content and returns — the stdout contract (see the
      module docs) holds here too. If stdout is not a terminal (e.g. a
      pipe), 'watch' also behaves like a one-off 'status': no ANSI redraw
      into a pipe.

  cancel <projekt-id> [-w DIR] [--dir DIR]
      Cancels the latest run: every open item (pending, running, failed,
      awaiting_verification) becomes 'canceled' for good, the run ends as
      'canceled'. A canceled run cannot be resumed; 'run', 'retry' and
      'approve' refuse it. While a 'work run' is alive on the project, it
      leaves a request for that run instead (file 'work.control' next to the
      journal; the lock is never broken): the run stops its attempts at
      their next step, like Ctrl-C, and then cancels itself. It works on a
      crashed run once its stale 'work.lock' is gone. Exit 1 for a run that
      is already completed or canceled. Git worktrees of items that were
      running stay as they are (see README).

  cleanup <project-id> [-w DIR] [--dir DIR] [--dry-run] [--format json]
      After successful Git integration, delete merged local item branches
      for the latest run. Run from the project workspace with the recorded
      base branch checked out. --dry-run lists candidates without deleting
      them. Cleanup keeps branches without a matching project directory,
      branches in use, upstream-tracking branches, unmerged work and the
      branch of an item whose earlier attempt left a commit that is not in
      the base branch. A missing commit of an item's last attempt stops
      cleanup before any deletion. The recorded commit IDs of a deleted
      branch remain available in Git history.

  add-items <projekt-id> --items DATEI [--verify-command \"<befehl>\"]
         [-w DIR] [--dir DIR]
      Appends the items of an '--items' file (format below) to the latest
      run of an existing project. 'depends_on' may name any item of the
      project, existing ones or earlier entries of the same file. Refuses a
      completed or canceled run. The whole file is validated before the
      first item is created (same as 'create --items'): a file with an
      invalid entry, or one that would push the run past max_work_items,
      adds nothing. The message names the position of the invalid entry; a
      file that is not valid JSON or misses a required field is reported by
      line and column. 'edit-item' and 'delete-item' change items that
      already exist.

  edit-item <work-item-id> -p <project-id> [--title T] [--description D]
         [--criterion TEXT]... [--clear-criteria] [-w DIR] [--dir DIR]
      Changes the text of a pending or failed item (journals
      'WorkItemEdited'); its next attempt works from the new text. Each
      given field replaces the old value. --criterion may repeat and
      replaces the whole list of acceptance criteria; --clear-criteria
      empties it. Running, awaiting_verification, completed and canceled
      items are refused. Needs the project lock, like every writer.

  delete-item <work-item-id> -p <project-id> [-w DIR] [--dir DIR]
      Deletes a pending, failed or canceled item (journals
      'WorkItemDeleted'). The item disappears from scheduling, 'items',
      'status' and 'watch'; its attempts and artifacts stay as history,
      its earlier journal events until a compaction folds them into the
      snapshot. Refused while another item depends on it (delete that one
      first) or an open review item still checks it, and for planning,
      review and integration items. Needs the project lock.

  pause <project-id> [-w DIR] [--dir DIR]
      Pauses the latest run. While a 'work run' is alive on the project, it
      leaves a request for that run (file 'work.control' next to the
      journal; the lock is never broken): the run stops its attempts at
      their next step, like Ctrl-C, and pauses itself; interrupted attempts
      do not count. 'work resume' continues it. A run that is not alive is
      marked paused directly. Exit 1 for a completed or canceled run, and
      for a run marked running with no process on it, i.e. never started
      or crashed ('work run'/'work resume' starts or continues that one).

  retry <work-item-id> -p <projekt-id> [--extra-attempts N]
      Resets a failed item with attempts left to 'pending'. A failed item whose
      attempts are used up is refused, unless --extra-attempts N (N >= 1)
      raises its attempt limit by N first (journals
      'WorkItemAttemptsExtended'). That is the way out of a run that ended
      'blocked' because of such an item: retry it with --extra-attempts, then
      call 'agentkit work run <projekt-id>' again. The project budget
      (--max-attempts) only applies to items created later. Once Git
      integration has started, retries are refused: resolve conflicts
      manually instead.

  budget <projekt-id> [-w DIR] [--dir DIR] [--max-wall-time SECONDS]
         [--max-items N] [--max-attempts N] [--max-steps N]
         [--max-parallel N] [--max-tokens N] [--max-model-calls N]
         [--max-tool-calls N] [--retry-backoff SECONDS] [--format json]
      Shows the current budget, or overwrites the given fields (only those,
      all others stay) and journals 'BudgetUpdated'. Without any flag it only
      shows, nothing is journaled. This is the way out of a run paused with
      'budget_exceeded' (wall time, tokens, model or tool calls used up):
      raise the budget here, then call 'agentkit work run <projekt-id>'
      again. --max-items limits only the CREATION of planned items
      (work_add_item, '--items' files); the planning item and the review and
      integration items do not count. A run whose item count has reached it
      still executes its items.
      --max-tokens (input plus output tokens), --max-model-calls and
      --max-tool-calls count over all attempts of the project, helper
      agents included, from the usage the model reports (a step counts as
      at least one model call, also without reported usage). They are
      checked before each attempt starts, so an attempt already running may
      end above the limit. There is no cost limit: agentkit has no price
      source.
      --retry-backoff SECONDS (default 0, at most 3600) delays the automatic
      retry of a failed attempt: the item waits SECONDS after its first
      failed attempt, twice as long after the second, and so on, never more
      than 3600 seconds. Other items run in the meantime; 'work run' waits
      only when nothing else can run, and pauses instead when an item awaits
      'approve'/'reject'. The wait counts from the end of the failed attempt:
      a retry released by 'work retry' or 'work reject' waits only what is
      left of it, and starts at once when the wait is already over.

  approve <work-item-id> -p <projekt-id> [--reason TEXT] [-w DIR] [--dir DIR]
      Gibt ein Item frei, das in 'awaiting_verification' auf eine manuelle
      Freigabe wartet (Policy 'human_approval'): schließt es als 'completed'
      ab. Nur auf Items mit genau diesem Status/dieser Policy — sonst Exit 1.

  reject <work-item-id> -p <projekt-id> --reason TEXT [-w DIR] [--dir DIR]
      Lehnt ein wartendes Item ab: derselbe Mechanismus wie ein fachlicher
      Fehlschlag — 'attempt_count' steigt, bei verbleibenden Versuchen zurück
      auf 'pending' (der Grund erscheint im nächsten Arbeitspaket), sonst
      bleibt es 'failed'. '--reason' ist Pflicht. Nur auf Items in
      'awaiting_verification' mit Policy 'human_approval' — sonst Exit 1.

  migrate <project-id> [-w DIR] [--dir DIR] [--format json]
      Upgrades the project's journal from an older journal format
      ('schema_version') to the one this build writes. Commands that load
      the project state refuse an older journal and point here ('work list'
      names it); an unknown (newer) version is refused, by this command
      too. 'work events' prints the raw lines unchecked. Before it replaces
      'work.jsonl', it checks that the converted journal replays and keeps
      the old file as 'work.jsonl.pre-migrate-<unix-ms>.bak' next to it. A
      current journal is left alone (exit 0, no backup). Needs the project
      lock, so it never rewrites the journal of a live run.

--items file format (JSON list, items are created in file order):
  [
    {\"title\": \"…\", \"description\": \"…\", \"kind\": \"implementation\",
     \"priority\": 5, \"depends_on\": [\"W-1\"],
     \"acceptance_criteria\": [\"…\"], \"required_role\": null,
     \"verification\": \"none\", \"executor\": \"single_agent\"}
  ]
  'depends_on' may name items that already exist and earlier entries of the
  same file. IDs are assigned in creation order: 'W-1', 'W-2', … in a new
  project; 'add-items' continues after the project's existing items. A
  forward reference is refused.
  'acceptance_criteria' guide the agent. Set 'verification' to require a
  separate check. Only verified items can promote claims automatically.
  'verification' accepts \"none\", {\"automated_tests\": \"<command>\"},
  \"human_approval\", \"independent_agent\", \"peer_review\" or
  {\"composite\": [<check>, ...]}. \"independent_agent\" creates a review item
  with the 'reviewer' role after a successful attempt. \"peer_review\" lets a
  second, read-only agent review the result within the attempt; its answer
  must end with 'VERDICT: APPROVED' or 'VERDICT: REJECTED', anything else
  rejects. A composite runs automated_tests and peer_review checks in order,
  and all must pass, e.g. {\"composite\": [{\"automated_tests\": \"cargo test\"},
  \"peer_review\"]} (see README).
  If omitted, 'verification' uses '--verify-command' when set, otherwise
  \"none\". With \"none\", claims remain in the working graph.
  'executor' ist optional (Default \"single_agent\"): \"single_agent\" |
  {\"swarm\": \"<vorlage>\"} — welche Vorlagen ein Frontend kennt (z. B.
  'discovery', 'review'), steht in dessen eigener Doku, nicht hier; ohne
  Schwarm-Fähigkeit (Feature aus oder '--no-swarm') läuft das Item mit dem
  Einzelagenten, siehe README-Abschnitt 'Schwarm-Anbindung'.
";

// ---------------------------------------------------------------- Parsing

/// Ergebnis eines handgeschriebenen Flag-Scans: Werte-Flags (`--flag WERT`),
/// Schalter (alles andere, das mit `-` beginnt) und Positionsargumente.
///
/// Eine kleine wiederverwendbare Funktion statt acht fast identischer
/// Kopien derselben Schleife (Guidelines §3/§4) — `value_flags` sagt, welche
/// Flags das nächste Token als Wert konsumieren.
struct Flags {
    values: HashMap<String, String>,
    /// Every value of a value flag in argument order, for the one flag that
    /// may repeat (`edit-item --criterion`). `values` keeps the last one.
    all_values: HashMap<String, Vec<String>>,
    switches: HashSet<String>,
    positionals: Vec<String>,
}

impl Flags {
    fn value(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|n| self.values.get(*n).cloned())
    }

    fn has(&self, names: &[&str]) -> bool {
        names.iter().any(|n| self.switches.contains(*n))
    }

    fn all(&self, name: &str) -> &[String] {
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
/// own flags from the arguments before [`dispatch`]: it must leave the value
/// of a work option alone, even one that reads like a frontend flag.
pub fn takes_value(name: &str) -> bool {
    VALUE_OPTIONS.contains(&name)
}

/// Parst `args` gegen die für GENAU DIESES Unterkommando erlaubten Werte-
/// und Schalter-Flags. Jedes Token, das mit `-` beginnt und weder ein
/// bekannter Werte- noch ein bekannter Schalter-Flag ist, ist ein Fehler
/// (Befund 1 des Security-Reviews): vorher wurde ein unbekanntes Flag
/// stillschweigend geschluckt (Exit 0, keine Meldung) — ein Tippfehler in
/// einem Skript sah dann wie ein erfolgreicher Lauf aus. Ein bei einem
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
            if cmd == "cleanup"
                && name == "--format"
                && !v.eq_ignore_ascii_case("json")
                && !v.eq_ignore_ascii_case("text")
            {
                return Err("Expected 'json' or 'text' for 'work cleanup --format'.".into());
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
fn parse_flags_checked(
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

fn parse_format(v: Option<String>) -> OutputFormat {
    match v.map(|s| s.trim().to_lowercase()) {
        Some(ref s) if s == "json" => OutputFormat::Json,
        _ => OutputFormat::Text,
    }
}

/// Parst einen optionalen numerischen Flag-Wert. `Ok(None)`, wenn das Flag
/// nicht gesetzt ist; `Err` mit einer deutschen Meldung bei einem
/// unparsbaren Wert (kein `unwrap`/`expect` auf Nutzereingaben).
fn parse_opt<T: std::str::FromStr>(flags: &Flags, name: &str) -> Result<Option<T>, String> {
    match flags.values.get(name) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|_| format!("ungültiger Wert für {name}: '{v}'")),
    }
}

fn workspace_of(flags: &Flags) -> String {
    flags
        .value(&["-w", "--workspace"])
        .unwrap_or_else(|| ".".to_string())
}

/// Kanonisiert einen Pfad, soweit auflösbar — sonst der rohe String
/// unverändert (kein harter Fehler: `canonicalize` scheitert z. B., wenn das
/// Ziel noch nicht existiert, und nicht jeder Aufrufer kennt hier ein
/// existierendes Verzeichnis). Gemeinsamer Kern von `cmd_create` (Befund 5
/// des Code-Reviews) und `warn_workspace_mismatch`.
fn canonical_or_raw(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|c| c.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn dir_override_of(flags: &Flags) -> Option<String> {
    flags.value(&["--dir"])
}

/// `<workspace>/.agentkit/work`, oder `--dir`, falls gesetzt — `--dir`
/// überschreibt NUR diese Wurzel, die Projekt-ID wird immer noch angehängt
/// (siehe Verzeichnis-Layout in der Moduldoku).
fn work_root(workspace: &str, dir: Option<&str>) -> PathBuf {
    match dir {
        Some(d) => PathBuf::from(d),
        None => Path::new(workspace).join(".agentkit").join("work"),
    }
}

/// Nächste freie Projekt-ID: der Slug des Titels, bei Kollision mit
/// `-2`, `-3`, … versehen (siehe Plan „Datenmodell").
fn unique_project_id(root: &Path, title: &str) -> String {
    let base = slug(title);
    if !root.join(&base).exists() {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !root.join(&candidate).exists() {
            return candidate;
        }
        n += 1;
    }
}

/// `git rev-parse HEAD` im Workspace — `None` bei jedem Fehler (kein Repo,
/// kein `git` installiert, …): nicht jedes Vorhaben liegt in einem
/// Git-Repository, das ist kein Fehler.
fn git_head(workspace: &str) -> Option<String> {
    let output = agentkit::git_command()
        .args(["rev-parse", "HEAD"])
        .current_dir(workspace)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let rev = String::from_utf8(output.stdout).ok()?;
    let rev = rev.trim();
    if rev.is_empty() {
        None
    } else {
        Some(rev.to_string())
    }
}

fn report_work_error(err: &mut dyn Write, e: &WorkError) {
    let _ = writeln!(err, "[FEHLER] {e}");
}

/// Befund 3 des Security-Reviews: `-w`/`--dir` dienen bei `work run` nur zum
/// AUFFINDEN des Projekts, ausgeführt wird immer im PERSISTIERTEN
/// `project.workspace` (siehe Kommentar in `cmd_run`). Das ist gewollt, aber
/// bisher stumm — verschiebt oder kopiert jemand ein Projektverzeichnis (z. B.
/// auf einen anderen Rechner), arbeitet der Agent lautlos in einem anderen
/// Verzeichnis, als der Operator laut Aufruf annimmt. Kein Abbruch, keine
/// Rückfrage — nur eine deutliche Warnung MIT BEIDEN Pfaden, bevor der Lauf
/// beginnt. Kanonisiert beide Seiten, soweit auflösbar (`canonicalize`
/// scheitert z. B., wenn der aufgerufene Pfad gar nicht existiert) — dann
/// zählt der rohe String, damit ein echtes Auseinanderlaufen nicht an einem
/// bloß nicht auflösbaren Pfad vorbeirutscht.
fn warn_workspace_mismatch(
    err: &mut dyn Write,
    invoked_workspace: &str,
    persisted_workspace: &str,
) {
    let invoked = canonical_or_raw(invoked_workspace);
    let persisted = canonical_or_raw(persisted_workspace);
    if invoked != persisted {
        let _ = writeln!(
            err,
            "[WARNUNG] Dieser Aufruf impliziert Workspace '{invoked_workspace}' (aufgelöst: \
             '{invoked}'), der Lauf arbeitet aber im PERSISTIERTEN Workspace \
             '{persisted_workspace}' (aufgelöst: '{persisted}') — das Projektverzeichnis wurde \
             vermutlich verschoben oder kopiert."
        );
    }
}

/// The directory of a project named on the command line. Every subcommand that
/// takes a project ID joins it here and nowhere else: `../x` or an absolute
/// path must not lead out of the work root. The IDs of `create`
/// ([`unique_project_id`]) are slugs, so the check accepts all of them.
fn project_dir(root: &Path, project_id: &str, err: &mut dyn Write) -> Option<PathBuf> {
    if slug(project_id) != project_id {
        let _ = writeln!(err, "[ERROR] Invalid project ID '{project_id}'.");
        return None;
    }
    Some(root.join(project_id))
}

/// Öffnet ein vorhandenes Projekt oder meldet den Fehler — gemeinsamer Kern
/// von `status`/`items`/`pause`/`retry` (nicht `run`, das braucht einen
/// `Arc<WorkStore>`, und nicht `events`, das das Journal ohne Store liest,
/// siehe `cmd_events`-Doku).
fn open_project(root: &Path, project_id: &str, err: &mut dyn Write) -> Option<WorkStore> {
    let dir = project_dir(root, project_id, err)?;
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return None;
    }
    match WorkStore::open(&dir) {
        Ok(s) => Some(s),
        Err(e) => {
            report_work_error(err, &e);
            None
        }
    }
}

/// Wie [`open_project`], aber sperrfrei (Befund 0 der Handprobe) — der Kern
/// von `status`/`items`: beide lesen nur, sie dürfen deshalb funktionieren,
/// während ein `agentkit work run` im selben Verzeichnis die Sperre hält.
/// `pause`/`retry`/`approve`/`reject`/`budget` bleiben bei [`open_project`]:
/// sie schreiben (journalen ein Ereignis) und brauchen dafür weiterhin den
/// exklusiven `WorkStore`.
fn open_project_read_only(root: &Path, project_id: &str, err: &mut dyn Write) -> Option<WorkState> {
    let dir = project_dir(root, project_id, err)?;
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return None;
    }
    match WorkStore::open_read_only(&dir) {
        Ok(state) => Some(state),
        Err(e) => {
            report_work_error(err, &e);
            None
        }
    }
}

/// Der Lauf mit der höchsten `R-<n>`-Nummer — im MVP gibt es je Projekt
/// genau einen Lauf (`R-1`, von `create` gestartet), diese Wahl bleibt aber
/// korrekt, falls das je mehr werden.
fn latest_run_id(state: &WorkState) -> Option<String> {
    state.runs.keys().max_by_key(|id| id_order(id)).cloned()
}

fn project_status_str(s: ProjectStatus) -> &'static str {
    match s {
        ProjectStatus::Active => "active",
        ProjectStatus::Completed => "completed",
        ProjectStatus::Canceled => "canceled",
    }
}

fn run_status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Running => "running",
        RunStatus::Paused => "paused",
        RunStatus::Completed => "completed",
        RunStatus::Canceled => "canceled",
    }
}

fn completion_reason_str(r: CompletionReason) -> &'static str {
    match r {
        CompletionReason::AllItemsDone => "all_items_done",
        CompletionReason::BudgetExceeded => "budget_exceeded",
        CompletionReason::Blocked => "blocked",
        CompletionReason::Canceled => "canceled",
        CompletionReason::AwaitingVerification => "awaiting_verification",
    }
}

/// Anzeige einer [`VerificationPolicy`] für `status`/`items` — knapp und
/// eindeutig, kein Roundtrip zum `--items`-Wire-Format nötig (das ist eine
/// EINGABE-Form, keine Anzeige-Form).
fn verification_policy_str(p: &VerificationPolicy) -> String {
    match p {
        VerificationPolicy::None => "none".to_string(),
        VerificationPolicy::HumanApproval => "human_approval".to_string(),
        VerificationPolicy::IndependentAgent => "independent_agent".to_string(),
        VerificationPolicy::AutomatedTests { command } => format!("automated_tests({command})"),
        VerificationPolicy::PeerReview => "peer_review".to_string(),
        VerificationPolicy::Composite(checks) => {
            let parts: Vec<String> = checks.iter().map(verification_policy_str).collect();
            format!("composite({})", parts.join(", "))
        }
    }
}

/// Anzeige eines [`ExecutorKind`] für `status`/`items` (Phase 6, §13) — knapp,
/// analog zu [`verification_policy_str`].
fn executor_kind_str(e: &ExecutorKind) -> String {
    match e {
        ExecutorKind::SingleAgent => "single_agent".to_string(),
        ExecutorKind::Swarm { template } => format!("swarm:{template}"),
    }
}

/// Branch- und letzter-Commit-Anzeige für ein Item unter Git-Isolation
/// (Phase 7, §19) — `None`, wenn Isolation aus ist oder das Item nicht
/// schreibt (siehe `WorkItemKind::writes_workspace`). Der Branchname selbst
/// ist deterministisch aus Projekt- und Item-ID ableitbar (`runner.rs`
/// benutzt dasselbe Schema), der Commit kommt aus dem letzten journalten
/// `ArtifactKind::GitCommit`-Artefakt dieses Items — `None`, wenn noch keiner
/// existiert (z. B. der Versuch hat nichts geändert).
fn git_item_display(
    snapshot: &WorkState,
    project: &WorkProject,
    item: &WorkItem,
) -> Option<(String, Option<String>)> {
    if !project.git_isolation || !item.kind.writes_workspace() {
        return None;
    }
    let branch = item_branch_name(&project.id, &item.id);
    let commit = snapshot
        .artifacts
        .values()
        .filter(|a| a.work_item_id == item.id && a.kind == ArtifactKind::GitCommit)
        .max_by_key(|a| id_order(&a.id))
        .and_then(|a| a.commit_id.clone());
    Some((branch, commit))
}

/// Hint for `status`/`watch` (finding 1 of the hands-on test): the repository
/// is on an item branch of THIS project although no run is active any more —
/// the footprint of a crashed process. `run`/`resume` clean this up
/// themselves, but only at the next start (see `cmd_run`); in between the
/// user often calls `status`/`watch` (the very reason for the lock-free
/// reading from phase 8) and should not have to wait for the next run to
/// learn the state.
///
/// `None` if git isolation is off, an attempt really is running (lease not
/// expired — then an item branch is the normal, active state and needs no
/// hint), or the current branch is not an item branch of THIS project at all.
/// A FOREIGN branch (not `work/<project-id>/…`) is deliberately NOT a hint:
/// it can be a deliberate choice of the user (see the warning, not
/// correction, in `cmd_run` for exactly this case) — `status` should not
/// flash up on every manual checkout.
///
/// A SIGKILL bypasses `runner::finish_run`, so a crashed run can remain
/// `Running` indefinitely. Check the lease instead of the run status.
fn git_stray_item_branch_note(
    project: &WorkProject,
    running: Option<&RunningItemInfo>,
) -> Option<String> {
    if !project.git_isolation {
        return None;
    }
    if running.is_some_and(|r| r.lease_remaining_secs >= 0) {
        return None;
    }
    let current = crate::git::current_branch(&project.workspace).ok()?;
    if !is_item_branch_of(&project.id, &current) {
        return None;
    }
    Some(format!(
        "Repository steht auf Item-Branch '{current}', obwohl kein Lauf aktiv ist — vermutlich \
         ein abgestürzter Prozess. 'agentkit work run/resume {}' wechselt beim nächsten Start \
         automatisch zurück auf den Ausgangsbranch.",
        project.id
    ))
}

fn budget_json(b: &WorkBudget) -> Value {
    json!({
        "max_wall_time_secs": b.max_wall_time_secs,
        "max_work_items": b.max_work_items,
        "max_attempts_per_item": b.max_attempts_per_item,
        "max_steps_per_attempt": b.max_steps_per_attempt,
        "max_parallel_agents": b.max_parallel_agents,
        "retry_backoff_secs": b.retry_backoff_secs,
        "max_tokens": b.max_tokens,
        "max_model_calls": b.max_model_calls,
        "max_tool_calls": b.max_tool_calls,
    })
}

/// Kompakte einzeilige Anzeige des Budgets — für `status` (dort ist jedes
/// Feld ohnehin nur eine von mehreren Zeilen) und als eine der beiden
/// Text-Formen von `work budget`.
fn budget_text(b: &WorkBudget) -> String {
    let opt = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string());
    format!(
        "max_wall_time_secs={} max_work_items={} max_attempts_per_item={} max_steps_per_attempt={} max_parallel_agents={} retry_backoff_secs={} max_tokens={} max_model_calls={} max_tool_calls={}",
        opt(b.max_wall_time_secs),
        b.max_work_items.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string()),
        b.max_attempts_per_item,
        b.max_steps_per_attempt,
        b.max_parallel_agents,
        b.retry_backoff_secs,
        opt(b.max_tokens),
        opt(b.max_model_calls),
        opt(b.max_tool_calls),
    )
}

/// Budgetverbrauch eines Laufs — gemeinsame Berechnung für `status` (Auftrag
/// B) und `watch` (Auftrag A): beide zeigen denselben Verbrauch, es soll
/// keine zweite, unabhängig gepflegte Kopie derselben Rechnung geben.
struct BudgetUsage {
    /// Wandzeit seit `WorkRun::started_at_ms`, in Sekunden — dieselbe
    /// Rechnung wie `scheduler::decide` für `max_wall_time_secs`, hier aber
    /// nur zur Anzeige (kein Bezug zu `budget.max_wall_time_secs` selbst).
    elapsed_wall_secs: u64,
    /// Anzahl Items im aktiven Lauf.
    item_count: usize,
    attempts_total: usize,
    artifacts_total: usize,
    /// Tokens, model and tool calls of the whole project — the same sums
    /// `scheduler::decide` checks against the budget.
    totals: UsageTotals,
}

fn budget_usage(snapshot: &WorkState, run_id: Option<&str>, run: Option<&WorkRun>) -> BudgetUsage {
    let elapsed_wall_secs = run
        .map(|r| now_ms().saturating_sub(r.started_at_ms) / 1000)
        .unwrap_or(0);
    let item_count = match run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| it.run_id == rid)
            .count(),
        None => 0,
    };
    let attempts_total = match run_id {
        Some(rid) => snapshot
            .attempts
            .values()
            .filter(|a| {
                // Attempts of a deleted item were spent all the same.
                snapshot
                    .items
                    .get(&a.work_item_id)
                    .or_else(|| snapshot.deleted_items.get(&a.work_item_id))
                    .is_some_and(|it| it.run_id == rid)
            })
            .count(),
        None => 0,
    };
    BudgetUsage {
        elapsed_wall_secs,
        item_count,
        attempts_total,
        artifacts_total: snapshot.artifacts.len(),
        totals: snapshot.usage_totals(),
    }
}

/// Label and value of the `status`/`watch` lines for tokens, model and
/// tool calls against their limits (`-` = no limit).
fn usage_lines(totals: &UsageTotals, budget: &WorkBudget) -> [(&'static str, String); 3] {
    let line = |used: u64, limit: Option<u64>| {
        let limit = limit
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string());
        format!("{used} / {limit}")
    };
    [
        ("Tokens", line(totals.tokens, budget.max_tokens)),
        (
            "Model calls",
            line(totals.model_calls, budget.max_model_calls),
        ),
        ("Tool calls", line(totals.tool_calls, budget.max_tool_calls)),
    ]
}

/// Die gerade laufenden Items eines Laufs (Status `Running`) samt Agent,
/// aktuellem Versuch und verbleibender Lease-Zeit, sortiert nach `seq` —
/// leer, wenn gerade nichts läuft. Mit mehreren Workern
/// (`max_parallel_agents > 1`) sind es entsprechend mehrere.
///
/// `lease_remaining_secs` ist bewusst `i64`, nicht `u64`: ein abgelaufenes,
/// aber noch nicht von `recovery::recover_all` aufgeräumtes Lease (z. B.
/// während `watch` gerade zwischen zwei Aufrufen von `agentkit work
/// run`/`resume` liegt) soll als NEGATIVE verbleibende Zeit sichtbar sein,
/// nicht auf 0 zusammenklappen — der Unterschied zwischen "läuft seit 3
/// Minuten ab" und "läuft normal" ist genau die Information, die Auftrag A
/// hier verlangt.
struct RunningItemInfo {
    item_id: WorkItemId,
    title: String,
    agent_id: String,
    attempt_number: u32,
    max_attempts: u32,
    lease_remaining_secs: i64,
}

fn running_items_info(snapshot: &WorkState, run_id: &str, now_ms: u64) -> Vec<RunningItemInfo> {
    let mut running: Vec<&WorkItem> = snapshot
        .items
        .values()
        .filter(|it| it.run_id == run_id && it.status == WorkItemStatus::Running)
        .collect();
    running.sort_by_key(|it| it.seq);
    running
        .into_iter()
        .filter_map(|item| {
            let lease = snapshot.leases.get(&item.id)?;
            Some(RunningItemInfo {
                item_id: item.id.clone(),
                title: item.title.clone(),
                agent_id: lease.agent_id.clone(),
                attempt_number: item.attempt_count + 1,
                max_attempts: item.max_attempts,
                lease_remaining_secs: (lease.expires_at_ms as i64 - now_ms as i64) / 1000,
            })
        })
        .collect()
}

/// JSON-Form eines laufenden Items — gemeinsam für `status` und `watch`.
fn running_item_json(r: &RunningItemInfo) -> Value {
    json!({
        "id": r.item_id,
        "title": r.title,
        "agent_id": r.agent_id,
        "attempt": r.attempt_number,
        "max_attempts": r.max_attempts,
        "lease_remaining_secs": r.lease_remaining_secs,
    })
}

/// Legt Lauf `R-1` an und journalt `RunStarted` — gemeinsamer Kern von
/// `cmd_create` (Erstanlage direkt nach `ProjectCreated`) und `cmd_run`
/// (Nachtrag, wenn Befund 3 zuschlägt: ein Absturz zwischen `ProjectCreated`
/// und `RunStarted` ließ das Projekt ohne Lauf zurück). `workspace` ist dabei
/// bewusst ein Parameter statt aus `store` gelesen: `cmd_create` kennt das
/// PERSISTIERTE `WorkProject` an dieser Stelle noch nicht (es wird gerade
/// erst gebaut), `cmd_run` liest es aus dem schon geladenen Snapshot.
///
/// `git_isolation` bestimmt, ob `WorkRun::base_branch` gesetzt wird (Befund 1
/// der Handprobe): ohne Git-Isolation ist `workspace` u. U. gar kein
/// Git-Repository, `current_branch` würde dort scheitern oder Unsinn liefern
/// — und ohne Item-Branches gibt es sowieso nichts wiederherzustellen. Ein
/// Fehler beim Ermitteln des Branches darf den Lauf nicht verhindern;
/// `base_branch` bleibt dann `None`, `cmd_run` lässt den Git-Zustand dann
/// unangetastet — dieselbe Ausfallsicherheit wie `base_revision`
/// (`git_head(...)` ist schon heute `Option`, kein `Result`).
///
/// Das wörtliche `"HEAD"` (ein losgelöster Arbeitsbaum, siehe
/// `git::current_branch`-Doku) zählt dabei NICHT als brauchbarer Branchname
/// (Befund des Code-Reviews): `git checkout HEAD` von einem Item-Branch aus
/// ist ein No-op, der Arbeitsbaum bliebe auf dem Item-Branch stehen, während
/// `recover_git_branch` fälschlich `Restored` melden würde — genau der
/// Zustand, den diese Korrektur beheben soll. Ein Lauf, der bei `create`
/// bereits losgelöst war, bekommt deshalb `base_branch: None` und damit
/// keinen automatischen Rückwechsel; das ist kein neuer Fehlerfall (ein
/// derart erstelltes Vorhaben hatte auch vorher keinen sinnvollen
/// Ausgangsbranch).
fn start_first_run(
    store: &WorkStore,
    project_id: &str,
    workspace: &str,
    git_isolation: bool,
) -> Result<(), WorkError> {
    let base_branch = if git_isolation {
        crate::git::current_branch(workspace)
            .ok()
            .filter(|b| b != "HEAD")
    } else {
        None
    };
    let run = WorkRun {
        id: "R-1".to_string(),
        project_id: project_id.to_string(),
        status: RunStatus::Running,
        started_at_ms: now_ms(),
        completed_at_ms: None,
        base_revision: git_head(workspace),
        base_branch,
        completion_reason: None,
    };
    store.submit(WorkEvent::RunStarted { run })?;
    Ok(())
}

/// Parst die Budget-Flags gegen `flags` und wendet nur die GESETZTEN auf
/// `budget` an — unveränderte Felder bleiben stehen. Gemeinsamer Kern von
/// `cmd_create` (Startbudget) und `cmd_budget` (spätere Änderung), vorher an
/// beiden Stellen fast identisch ausgeschrieben (Befund 6 des Code-Reviews,
/// Guidelines §3/§4). Gibt zurück, ob sich mindestens ein Feld geändert hat —
/// `cmd_budget` braucht das, um zu entscheiden, ob überhaupt journalt wird
/// (reines Anzeigen darf `seq` nicht bewegen); `cmd_create` ignoriert es, weil
/// dort ohnehin immer journalt wird.
fn apply_budget_flags(flags: &Flags, budget: &mut WorkBudget) -> Result<bool, String> {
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
fn parse_parallel(flags: &Flags, name: &str) -> Result<Option<u32>, String> {
    match parse_opt::<u32>(flags, name)? {
        Some(0) => Err(format!("{name} muss mindestens 1 sein.")),
        other => Ok(other),
    }
}

// ------------------------------------------------------------------ create

const ITEM_KINDS_HELP: &str =
    "discovery, analysis, planning, implementation, test, review, documentation";

fn parse_item_kind(s: &str) -> Option<WorkItemKind> {
    serde_json::from_value(Value::String(s.to_string())).ok()
}

fn cmd_create(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "create",
        args,
        &[
            "--title",
            "--objective",
            "-w",
            "--workspace",
            "--dir",
            "--max-wall-time",
            "--max-items",
            "--max-attempts",
            "--max-steps",
            "--max-parallel",
            "--retry-backoff",
            "--max-tokens",
            "--max-model-calls",
            "--max-tool-calls",
            "--items",
            "--verify-command",
            "--format",
        ],
        &["--git-isolation"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };

    let Some(title) = flags.value(&["--title"]).filter(|t| !t.trim().is_empty()) else {
        let _ = writeln!(err, "[FEHLER] --title ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let Some(objective) = flags
        .value(&["--objective"])
        .filter(|o| !o.trim().is_empty())
    else {
        let _ = writeln!(err, "[FEHLER] --objective ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let invoked_workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));

    let mut budget = WorkBudget::default();
    if let Err(e) = apply_budget_flags(&flags, &mut budget) {
        let _ = writeln!(err, "[FEHLER] {e}");
        return ExitCode::GeneralError;
    }

    // Befund 5 (Handprobe): `project.workspace` speichert immer den
    // KANONISIERTEN, absoluten Pfad — nie den rohen (oft relativen)
    // Aufrufwert. `-w .` speicherte früher wörtlich den String "." und löste
    // sich zur Laufzeit relativ zum JEWEILIGEN Arbeitsverzeichnis auf: wurde
    // das Projektverzeichnis verschoben oder von woanders gestartet, arbeitete
    // der Agent lautlos in einem ANDEREN Verzeichnis — und
    // `warn_workspace_mismatch` konnte nie feuern, weil beide Seiten denselben
    // relativen String identisch auflösten. `work_root` (für die Wahl des
    // Projektverzeichnisses selbst) bleibt bewusst am ROHEN `invoked_workspace`
    // hängen, nicht am kanonisierten: er beschreibt "wo suchen", nicht
    // "wo arbeiten".
    let workspace = canonical_or_raw(&invoked_workspace);

    let git_isolation = flags.has(&["--git-isolation"]);
    // Ablehnen, BEVOR überhaupt ein Projektverzeichnis entsteht (Phase 7,
    // §19): ein Vorhaben außerhalb eines Git-Repos soll eine klare deutsche
    // Meldung bekommen, nicht erst beim ersten 'run' auf einen kryptischen
    // Git-Fehler laufen ("fatal: not a git repository").
    if git_isolation && !crate::git::is_repo(&workspace) {
        let _ = writeln!(
            err,
            "[FEHLER] --git-isolation verlangt ein Git-Repository, aber '{workspace}' liegt in \
             keinem (kein 'git rev-parse --is-inside-work-tree'). Lege das Vorhaben ohne \
             --git-isolation an, oder initialisiere zuerst ein Repository ('git init')."
        );
        return ExitCode::GeneralError;
    }
    // Ebenfalls VOR dem Anlegen: ohne ausgecheckten Branch gibt es keinen
    // Ausgangsbranch, in den die Item-Branches am Ende gemergt würden (siehe
    // `runner::run_to_completion`, das dieselbe Lage beim Start jedes Laufs
    // ablehnt) — besser hier sagen als erst beim ersten 'run'.
    if git_isolation && crate::git::current_branch(&workspace).as_deref() == Ok("HEAD") {
        let _ = writeln!(
            err,
            "[FEHLER] --git-isolation braucht einen ausgecheckten Branch, '{workspace}' steht \
             aber auf einem losgelösten HEAD. Wechsle auf einen Branch ('git switch <branch>' \
             oder 'git switch -c <neuer-branch>') und lege das Vorhaben dann an."
        );
        return ExitCode::GeneralError;
    }

    let root = work_root(&invoked_workspace, dir_override.as_deref());
    let project_id = unique_project_id(&root, &title);
    let dir = root.join(&project_id);

    let store = match WorkStore::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };

    let project = WorkProject {
        id: project_id.clone(),
        title: title.clone(),
        objective: objective.clone(),
        workspace: workspace.clone(),
        status: ProjectStatus::Active,
        created_at_ms: now_ms(),
        budget,
        git_isolation,
    };
    if let Err(e) = store.submit(WorkEvent::ProjectCreated { project }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }

    if let Err(e) = start_first_run(&store, &project_id, &workspace, git_isolation) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }

    // Default-Policy für Items OHNE eigene 'verification'-Angabe: mit
    // '--verify-command' automatisiert geprüft, sonst wie bisher `None`.
    let default_policy = match flags.value(&["--verify-command"]) {
        Some(cmd) if !cmd.trim().is_empty() => VerificationPolicy::AutomatedTests {
            command: cmd.trim().to_string(),
        },
        _ => VerificationPolicy::None,
    };
    if let Some(items_path) = flags.value(&["--items"]) {
        if let Err(msg) = load_items_file(&store, "R-1", &items_path, &default_policy) {
            let _ = writeln!(err, "[FEHLER] {msg}");
            return ExitCode::GeneralError;
        }
    }

    match format {
        OutputFormat::Json => {
            let doc = json!({
                "project_id": project_id,
                "run_id": "R-1",
                "dir": dir.display().to_string(),
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "{project_id}");
        }
    }
    ExitCode::Success
}

#[derive(Deserialize)]
struct ItemFileEntry {
    title: String,
    description: String,
    kind: String,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    required_role: Option<String>,
    #[serde(default)]
    verification: Option<VerificationField>,
    #[serde(default)]
    executor: Option<ExecutorField>,
}

/// Wire form of the `verification` field of the `--items` file: a name
/// (`"none"`, `"human_approval"`, `"independent_agent"`, `"peer_review"`),
/// `{"automated_tests": "<command>"}` or `{"composite": [<check>, …]}`. A
/// hand-written form instead of deserializing against the derived
/// representation of [`VerificationPolicy`] (which nests `AutomatedTests` as
/// `{"automated_tests": {"command": "…"}}`): the items file is a user
/// interface (documented in the help text), the journal format an internal
/// representation; the two may diverge.
///
/// `deny_unknown_fields`: an object that names more than one form, e.g.
/// `{"automated_tests": "…", "composite": […]}`, is an error. Untagged, it
/// would otherwise match the first variant and silently drop the rest.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum VerificationField {
    Simple(String),
    AutomatedTests { automated_tests: String },
    Composite { composite: Vec<VerificationField> },
}

/// Wandelt das optionale `verification`-Feld eines Items in eine
/// [`VerificationPolicy`] — `None` (kein Feld angegeben) übernimmt
/// `fallback` (aus `--verify-command`, sonst `VerificationPolicy::None`):
/// „ohne eigene Angabe" (siehe Hilfetext) heißt wörtlich, dass das Feld ganz
/// fehlt, nicht, dass es explizit `\"none\"` trägt.
fn resolve_verification_policy(
    field: Option<VerificationField>,
    fallback: &VerificationPolicy,
) -> Result<VerificationPolicy, String> {
    match field {
        None => Ok(fallback.clone()),
        Some(VerificationField::Simple(s)) if s == "none" => Ok(VerificationPolicy::None),
        Some(VerificationField::Simple(s)) if s == "human_approval" => {
            Ok(VerificationPolicy::HumanApproval)
        }
        Some(VerificationField::Simple(s)) if s == "independent_agent" => {
            Ok(VerificationPolicy::IndependentAgent)
        }
        Some(VerificationField::Simple(s)) if s == "peer_review" => {
            Ok(VerificationPolicy::PeerReview)
        }
        Some(VerificationField::Simple(s)) => Err(format!(
            "unknown value for 'verification': '{s}'; allowed: \"none\", \
             {{\"automated_tests\": \"<command>\"}}, \"human_approval\", \
             \"independent_agent\", \"peer_review\", {{\"composite\": [<check>, ...]}}"
        )),
        Some(VerificationField::Composite { composite }) => {
            let mut checks = Vec::with_capacity(composite.len());
            for member in composite {
                if matches!(member, VerificationField::Composite { .. }) {
                    return Err("'verification.composite' cannot be nested".to_string());
                }
                checks.push(resolve_verification_policy(Some(member), fallback)?);
            }
            let policy = VerificationPolicy::Composite(checks);
            policy
                .validate()
                .map_err(|e| format!("'verification': {e}"))?;
            Ok(policy)
        }
        Some(VerificationField::AutomatedTests { automated_tests }) => {
            let command = automated_tests.trim();
            if command.is_empty() {
                return Err("'verification.automated_tests' darf nicht leer sein".to_string());
            }
            Ok(VerificationPolicy::AutomatedTests {
                command: command.to_string(),
            })
        }
    }
}

/// Wire-Form des `executor`-Feldes der `--items`-Datei (Phase 6, §13):
/// `"single_agent"` oder `{"swarm": "<vorlage>"}` — bewusst FLACH
/// (`{"swarm": "review"}`, nicht `{"swarm": {"template": "review"}}`), anders
/// als die interne Journal-Repräsentation von [`crate::model::ExecutorKind`]:
/// dieselbe Trennung „Nutzerschnittstelle vs. interne Repräsentation" wie bei
/// [`VerificationField`].
#[derive(Deserialize)]
#[serde(untagged)]
enum ExecutorField {
    Simple(String),
    Swarm { swarm: String },
}

/// Wandelt das optionale `executor`-Feld eines Items in ein [`ExecutorKind`] —
/// `None` (kein Feld angegeben) heißt `ExecutorKind::SingleAgent`, wie schon
/// vor Phase 6. Der Vorlagenname selbst wird hier NICHT geprüft (welche
/// Vorlagen es gibt, weiß nur das Frontend, siehe `ExecutorKind`-Doku) — nur
/// die Wire-Form muss stimmen.
fn resolve_executor_kind(field: Option<ExecutorField>) -> Result<ExecutorKind, String> {
    match field {
        None => Ok(ExecutorKind::SingleAgent),
        Some(ExecutorField::Simple(s)) if s == "single_agent" => Ok(ExecutorKind::SingleAgent),
        Some(ExecutorField::Simple(s)) => Err(format!(
            "unbekannter Wert für 'executor': '{s}' — erlaubt sind: \"single_agent\", \
             {{\"swarm\": \"<vorlage>\"}}"
        )),
        Some(ExecutorField::Swarm { swarm }) => {
            let template = swarm.trim();
            if template.is_empty() {
                return Err("'executor.swarm' darf nicht leer sein".to_string());
            }
            Ok(ExecutorKind::Swarm {
                template: template.to_string(),
            })
        }
    }
}

/// Creates the items of an `--items` file in file order. `depends_on` may name
/// items that already exist in the project and earlier entries of the same
/// file. A forward reference names an ID that does not exist yet, so
/// [`WorkState::validate_dependencies`] refuses it, and a cycle is impossible
/// by construction.
///
/// The whole file is validated before the first item is journaled: every
/// entry is applied to a copy of the state, and an invalid file adds nothing.
/// Otherwise the corrected file would add the entries before the error a
/// second time. The items are then journaled one by one, not as a
/// transaction: a write error in between leaves the items written so far.
fn load_items_file(
    store: &WorkStore,
    run_id: &str,
    path: &str,
    default_policy: &VerificationPolicy,
) -> Result<(), String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("Items-Datei '{path}' nicht lesbar: {e}"))?;
    let entries: Vec<ItemFileEntry> = serde_json::from_str(&text)
        .map_err(|e| format!("Items-Datei '{path}' ist kein gültiges JSON: {e}"))?;

    // Checked for the whole file before the first item: a file that does not
    // fit adds nothing, instead of leaving half of its plan behind.
    let adding = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    if let Some((max, count)) = store.snapshot().item_limit_exceeded(run_id, adding) {
        return Err(format!(
            "Items file '{path}' has {adding} item(s), but max_work_items ({max}) allows only \
             {} more in run '{run_id}' (it has {count} planned items); nothing was added. Raise the limit with \
             'agentkit work budget <project-id> --max-items N'.",
            max.saturating_sub(count)
        ));
    }

    let max_attempts_default = store
        .snapshot()
        .project
        .as_ref()
        .map(|p| p.budget.max_attempts_per_item)
        .unwrap_or_else(|| WorkBudget::default().max_attempts_per_item);

    let mut planned = WorkState::clone(&store.snapshot());
    let mut events = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.into_iter().enumerate() {
        let position = idx + 1;
        let title = entry.title.trim();
        if title.is_empty() {
            return Err(format!(
                "Item Position {position}: title darf nicht leer sein"
            ));
        }
        let title = title.to_string();
        let description = entry.description.trim();
        if description.is_empty() {
            return Err(format!(
                "Item Position {position} ('{title}'): description darf nicht leer sein"
            ));
        }
        let description = description.to_string();
        let Some(kind) = parse_item_kind(&entry.kind) else {
            return Err(format!(
                "Item Position {position} ('{title}'): unbekannte kind '{}' — erlaubt sind: {ITEM_KINDS_HELP}",
                entry.kind
            ));
        };
        // 'integration' ist der Laufzeit vorbehalten (Phase 7, automatisches
        // Merge-Item) — `parse_item_kind` deserialisiert generisch gegen jede
        // `WorkItemKind`-Variante, ITEM_KINDS_HELP listet den Wert deshalb
        // bewusst nicht, aber ohne diese zweite Prüfung könnte eine
        // `--items`-Datei ihn trotzdem angeben.
        if kind == WorkItemKind::Integration {
            return Err(format!(
                "Item Position {position} ('{title}'): kind 'integration' ist der Laufzeit \
                 vorbehalten (siehe README-Abschnitt 'Git-Isolation') und kann nicht manuell \
                 angelegt werden — erlaubt sind: {ITEM_KINDS_HELP}"
            ));
        }
        let priority = entry.priority.unwrap_or(5);
        if priority > 9 {
            return Err(format!(
                "Item Position {position} ('{title}'): priority muss zwischen 0 und 9 liegen, war {priority}"
            ));
        }
        let verification_policy =
            resolve_verification_policy(entry.verification, default_policy)
                .map_err(|e| format!("Item Position {position} ('{title}'): {e}"))?;
        let executor = resolve_executor_kind(entry.executor)
            .map_err(|e| format!("Item Position {position} ('{title}'): {e}"))?;

        let id = planned.next_item_id();
        if let Err(e) = planned.validate_dependencies(&id, &entry.depends_on) {
            return Err(format!("Item Position {position} ('{title}', {id}): {e}"));
        }

        let item = WorkItem {
            id: id.clone(),
            run_id: run_id.to_string(),
            title,
            description,
            kind,
            status: WorkItemStatus::Pending,
            priority,
            seq: id_order(&id),
            required_role: entry.required_role,
            dependencies: entry.depends_on,
            acceptance_criteria: entry.acceptance_criteria,
            verification_policy,
            // Items aus einer '--items'-Datei sind nie Prüf-Items — die legt
            // ausschließlich die Laufzeit selbst an (`runner::spawn_review_item`).
            verifies: None,
            claims_promoted: false,
            executor,
            attempt_count: 0,
            max_attempts: max_attempts_default,
            updated_at_ms: now_ms(),
        };
        let event = WorkEvent::WorkItemCreated { item };
        planned
            .apply(&event)
            .map_err(|e| format!("Item Position {position} ({id}): {e}"))?;
        events.push(event);
    }
    for event in events {
        store.submit(event).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// -------------------------------------------------------------------- list

fn cmd_list(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "list",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());

    // Befund 0 (Handprobe): sperrfrei geöffnet — vorher scheiterte jedes
    // gerade laufende Projekt hier mit `WorkError::Locked` und fehlte in der
    // Liste (mit einem Hinweis auf stderr, "gesperrt, läuft vermutlich
    // gerade"). Ein Leser braucht keine Sperre mehr, also gibt es diesen Fall
    // nicht mehr — nur ein Verzeichnis ohne lesbares Journal (echter
    // Datenmüll) wird weiterhin stillschweigend übersprungen.
    let mut projects: Vec<WorkProject> = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            match WorkStore::open_read_only(entry.path()) {
                Ok(state) => projects.extend(state.project),
                // Hidden, a project would seem lost after an upgrade.
                Err(e @ WorkError::Outdated(_)) => report_work_error(err, &e),
                Err(_) => {}
            }
        }
    }
    projects.sort_by(|a, b| a.id.cmp(&b.id));

    match format {
        OutputFormat::Json => {
            let doc: Vec<Value> = projects
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "title": p.title,
                        "objective": p.objective,
                        "status": project_status_str(p.status),
                    })
                })
                .collect();
            let _ = writeln!(out, "{}", Value::Array(doc));
        }
        OutputFormat::Text => {
            if projects.is_empty() {
                let _ = writeln!(out, "Keine Vorhaben unter '{}'.", root.display());
            }
            for p in &projects {
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}",
                    p.id,
                    project_status_str(p.status),
                    p.title
                );
            }
        }
    }
    ExitCode::Success
}

// -------------------------------------------------------------- run/resume

/// Provider for `work run/resume`: `--provider`, else `AGENTKIT_PROVIDER` (the
/// main CLI has loaded `.env` and `~/.agentkit/config.json` into the
/// environment before the `work` dispatch), else `auto`; checked like in the
/// main CLI ([`agentkit::demo::parse_provider`]), so project content never
/// silently goes to a provider nobody chose.
fn resolve_provider(flag: Option<String>, env: Option<String>) -> Result<String, String> {
    agentkit::demo::parse_provider(&flag.or(env).unwrap_or_else(|| "auto".to_string()))
}

/// Arbeitet einen Lauf ab: Store öffnen, erst `recovery::recover_all` (und
/// dessen Report melden), dann `runner::run_to_completion` mit einem
/// `CodingAgentExecutor`. Gilt für `run` UND `resume` — beide rufen diese
/// Funktion, `resume` ist nur ein anderer Name dafür (siehe `dispatch_with_io`).
fn cmd_run(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let flags = match parse_flags_checked(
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
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work run <projekt-id> [optionen]"
        );
        return ExitCode::GeneralError;
    };
    // Nur zum Auffinden der Projekt-Wurzel — die tatsächliche
    // Ausführungs-Workspace ist die im Projekt PERSISTIERTE (siehe unten,
    // `project.workspace`), nicht dieser Flag-Wert: ein Vorhaben arbeitet
    // immer an dem Code-Workspace, für den es angelegt wurde, unabhängig
    // davon, von wo aus `work run` aufgerufen wird. Weichen beide voneinander
    // ab, warnt `warn_workspace_mismatch` weiter unten (Befund 3) — ehrlich,
    // ohne das Verhalten zu ändern.
    let locate_workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let demo = flags.has(&["--demo"]);
    // With `--demo` the provider is irrelevant: a bad flag or env value must
    // not stop the demo run.
    let provider = if demo {
        "demo".to_string()
    } else {
        match resolve_provider(
            flags.value(&["--provider"]),
            std::env::var("AGENTKIT_PROVIDER").ok(),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(err, "[FEHLER] {e}");
                return ExitCode::GeneralError;
            }
        }
    };
    let show_steps = flags.has(&["--steps"]);
    let mut yes = flags.has(&["-y", "--yes"]);
    // `--mode` wie beim Einzelagenten: `auto` = `-y`, `plan` = die Zerlegung
    // wartet vor der Umsetzung auf `work approve` (siehe
    // `ensure_reviewed_plan_item`). Ein Tippfehler bricht ab, statt still
    // ohne Halt loszuarbeiten.
    let mut plan_mode = false;
    if let Some(wert) = flags.value(&["--mode"]) {
        match agentkit::SessionMode::parse(&wert) {
            Some(agentkit::SessionMode::Plan) => plan_mode = true,
            Some(agentkit::SessionMode::Auto) => yes = true,
            Some(agentkit::SessionMode::Ask) => {}
            None => {
                let _ = writeln!(
                    err,
                    "[FEHLER] --mode '{wert}' unbekannt (nachfragen | auto | plan)."
                );
                return ExitCode::GeneralError;
            }
        }
    }
    // Befund 2 des Security-Reviews: `--dry-run` griff bei `work run` bisher
    // gar nicht — die Konstante `dry_run: false` unten wurde durch dieses
    // Feld ersetzt. `CodingAgentExecutor::execute` reicht den Wert an
    // `CodingAgentConfig::dry_run` durch, und `build_coding_agent` wendet die
    // Sperre (`ToolRegistry::dry_run_blocking(is_likely_destructive)`) auf
    // JEDE Registry an, auch die von `task`/`swarm` erzeugten
    // (`agent_framework_rs/CLAUDE.md` §„--dry-run"). Kein eigener Nachbau der
    // Heuristik hier nötig.
    let dry_run = flags.has(&["--dry-run"]);
    // Ein Work-Agent bekommt immer eine eigene Arbeitsanweisung, der Prosateil
    // der Projekt-Instruktionen erreicht ihn also ohnehin nicht. Die
    // LEITPLANKEN schon — und die Benchmark-Pipeline fährt SWE-bench über
    // genau diesen Pfad, in fremden Repos. Deshalb gibt es das Flag auch hier.
    let project_instructions = !flags.has(&["--no-project-instructions"]);
    let force = flags.has(&["--force"]);
    let format = parse_format(flags.value(&["--format"]));
    let max_steps_override = match parse_opt::<u32>(&flags, "--max-steps") {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let parallel_override = match parse_parallel(&flags, "--parallel") {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    // Ausführungs-Strategie der Item-Agenten. Dieselbe Abbildung wie beim
    // Einzelagenten (`-s plan_execute`); ein unbekannter Wert fällt dort
    // bewusst auf ReAct zurück, statt den Lauf abzubrechen.
    let strategy = flags
        .value(&["--strategy"])
        .map(|s| agentkit::run_strategy_from_str(&s))
        .unwrap_or_default();
    // Nur-Planen setzt nichts um: ein Item-Agent damit käme nie zu
    // 'work_submit', jeder Versuch scheiterte. Das Zerlegen ist hier ohnehin
    // das Planungs-Item.
    if matches!(strategy, agentkit::RunStrategy::Planning(_)) {
        let _ = writeln!(
            err,
            "[FEHLER] --strategy planning setzt nichts um und taugt nicht für Work Items \
             (react | plan | plain | plan_execute)."
        );
        return ExitCode::GeneralError;
    }

    let root = work_root(&locate_workspace, dir_override.as_deref());
    let Some(dir) = project_dir(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }
    // LLM before `WorkStore::open`: a configuration error returns here, before
    // the store (and its `work.lock`) is touched.
    let llm = match (deps.llm)(&provider, demo) {
        Ok(llm) => llm,
        Err(e) => {
            let _ = writeln!(err, "[ERROR] {e}");
            return ExitCode::ContextError;
        }
    };
    // Befund 1 des Code-Reviews: `--force` übernimmt eine zurückgebliebene
    // `work.lock` gewaltsam — der Ausweg, wenn ein früherer Prozess durch
    // `SIGKILL`/Absturz gestorben ist, ohne sie selbst zu entfernen. Kein
    // automatischer Lebendigkeits-Check (siehe `WorkStore::force_unlock`):
    // das bleibt eine bewusste, vom Bediener bestätigte Entscheidung.
    if force {
        if let Err(e) = WorkStore::force_unlock(&dir) {
            let _ = writeln!(err, "[FEHLER] Sperrdatei nicht entfernbar: {e}");
            return ExitCode::GeneralError;
        }
        let _ = writeln!(
            err,
            "[WARNUNG] --force: eine vorhandene Sperrdatei wurde entfernt — nur sicher, wenn \
             kein anderer 'agentkit work'-Prozess mehr auf diesem Projekt läuft."
        );
    }
    let store = match WorkStore::open(&dir) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };

    // Pflicht laut Runner-Doku: der Aufrufer erholt sich, BEVOR er
    // weiterläuft, damit er den Report anzeigen kann. `Recovered` ist
    // dasselbe `WorkProgress`-Vokabular wie der Rest des Fortschritts.
    let report = match recovery::recover_all(&store, now_ms()) {
        Ok(r) => r,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    render_progress(
        err,
        WorkProgress::Recovered {
            released: report.released_items.len(),
        },
        show_steps,
    );
    for note in report.notes {
        render_progress(err, WorkProgress::Note(note), show_steps);
    }
    // Zweite, vom Lease unabhängige Recovery-Lücke (Phase 5b, §11): Items mit
    // bestandener Verifikation, deren Claims noch nicht promotet sind (Absturz
    // zwischen `WorkItemCompleted` und `ClaimsPromoted`, oder ein vorheriger
    // Promotionsversuch, der am Gateway gescheitert ist). Ohne Gateway ein No-Op.
    for msg in recovery::recover_pending_promotions(&store, deps.graph.as_ref(), now_ms()) {
        render_progress(err, WorkProgress::Note(msg), show_steps);
    }

    let snapshot = store.snapshot();
    let Some(project) = snapshot.project.clone() else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let run_id = match latest_run_id(&snapshot) {
        Some(id) => id,
        None => {
            // Befund 3 des Code-Reviews: `cmd_create` journalt
            // `ProjectCreated` und `RunStarted` GETRENNT — stirbt der
            // Prozess dazwischen, bleibt ein Projekt ohne Lauf zurück, und
            // `create` legt beim nächsten Aufruf wegen der Kollisionsprüfung
            // in `unique_project_id` immer ein NEUES Verzeichnis an, statt
            // dieses zu reparieren. `run`/`resume` erkennen das hier und
            // tragen 'R-1' nach demselben Muster wie `ensure_plan_item` nach
            // — mit einem Hinweis auf stderr, dass ihn nachgetragen wurde,
            // statt den Lauf für immer unbenutzbar zu lassen.
            let _ = writeln!(
                err,
                "[work] Hinweis: Projekt '{project_id}' hatte keinen Lauf (vermutlich ein \
                 Absturz zwischen 'ProjectCreated' und 'RunStarted') — Lauf 'R-1' wird nachgetragen."
            );
            if let Err(e) = start_first_run(
                &store,
                &project_id,
                &project.workspace,
                project.git_isolation,
            ) {
                report_work_error(err, &e);
                return ExitCode::GeneralError;
            }
            "R-1".to_string()
        }
    };

    warn_workspace_mismatch(err, &locate_workspace, &project.workspace);

    // A canceled run is final (`work cancel`); running it again would only
    // end in a misleading `blocked`.
    if snapshot.runs.get(&run_id).map(|r| r.status) == Some(RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' of project '{project_id}' was canceled and cannot be resumed."
        );
        return ExitCode::GeneralError;
    }

    if plan_mode {
        match crate::runner::ensure_reviewed_plan_item(&store, &run_id) {
            Ok(Some(_)) => {}
            // Schon zerlegt: die Policy des bestehenden Planungs-Items steht
            // im Journal und lässt sich nicht nachträglich ändern.
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "[work] Hinweis: --mode plan wirkt nur beim ersten Lauf — '{project_id}' \
                     ist schon zerlegt."
                );
            }
            Err(e) => {
                report_work_error(err, &e);
                return ExitCode::GeneralError;
            }
        }
    }

    // Zweite, spätere Absicherung derselben Prüfung wie in `cmd_create`
    // (Phase 7, §19): das Projekt kann angelegt worden sein, während sein
    // Workspace noch ein Git-Repo war, das inzwischen entfernt/verschoben
    // wurde — auch dann eine klare deutsche Meldung statt eines
    // Git-Fehlers mitten im ersten Versuch.
    if project.git_isolation && !crate::git::is_repo(&project.workspace) {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' verlangt Git-Isolation, aber Workspace \
             '{}' liegt in keinem Git-Repository.",
            project.workspace
        );
        return ExitCode::GeneralError;
    }

    // Befund 1 der Handprobe (Ausgangsbranch nach hartem Prozessabbruch):
    // die eigentliche Reparatur läuft über `recovery::recover_git_branch`,
    // GENAU wie bei `recover_all`/`recover_pending_promotions` oben — hier
    // wird nur noch das Ergebnis auf stderr gerendert.
    match recovery::recover_git_branch(&store, &run_id) {
        recovery::GitBranchRecovery::Inactive | recovery::GitBranchRecovery::AlreadyOnBase => {}
        recovery::GitBranchRecovery::Restored { from, to } => {
            let _ = writeln!(
                err,
                "[work] Repository stand auf Item-Branch '{from}' (vermutlich ein abgestürzter \
                 Lauf) — zurück auf Ausgangsbranch '{to}' gewechselt."
            );
        }
        // Befund des Code-Reviews: ein SIGKILL committet nie (das übernimmt
        // erst `record_success`), uncommittete Änderungen auf dem Item-Branch
        // sind also der REGELFALL nach einem Absturz, nicht die Ausnahme.
        // Ein Checkout hätte sie — sofern sie mit dem Ausgangsbranch nicht
        // kollidieren — klaglos MIT auf den Ausgangsbranch genommen: kein
        // Datenverlust, aber eine stille Verschiebung außerhalb des
        // Item-Branches, dem die Provenance sie zuordnet. Deshalb hier ein
        // harter Abbruch statt eines automatischen Wechsels.
        recovery::GitBranchRecovery::DirtyWorkingTree { current, base } => {
            let _ = writeln!(
                err,
                "[FEHLER] Repository steht auf Item-Branch '{current}' mit uncommitteten \
                 Änderungen (vermutlich ein Absturz mitten in einem Versuch) — kein \
                 automatischer Wechsel auf '{base}', das würde die Änderungen sonst \
                 stillschweigend mitnehmen. Prüfe den Stand ('git status' auf '{current}'), \
                 committe oder verwirf ihn manuell, und wechsle danach selbst zurück ('git \
                 checkout {base}')."
            );
            return ExitCode::GeneralError;
        }
        recovery::GitBranchRecovery::ForeignBranch { current, base } => {
            let _ = writeln!(
                err,
                "[WARNUNG] Repository steht auf Branch '{current}', nicht auf dem \
                 Ausgangsbranch '{base}' dieses Laufs — der Lauf wird auf '{current}' \
                 fortgesetzt, statt automatisch zurückzuwechseln."
            );
        }
        recovery::GitBranchRecovery::BranchLookupFailed { base: _, error } => {
            let _ = writeln!(
                err,
                "[WARNUNG] aktueller Branch nicht ermittelbar ({error}) — der Lauf wird \
                 unverändert fortgesetzt."
            );
        }
        recovery::GitBranchRecovery::RestoreFailed { from, to, error } => {
            let _ = writeln!(
                err,
                "[FEHLER] Repository stand auf Item-Branch '{from}', der Zustand des \
                 Arbeitsbaums war nicht sicher feststellbar oder der Wechsel zurück auf \
                 Ausgangsbranch '{to}' ist unerwartet fehlgeschlagen: {error}. Prüfe den Stand \
                 manuell ('git status'), bevor der Lauf fortgesetzt wird."
            );
            return ExitCode::GeneralError;
        }
    }

    // `--max-steps` und `--parallel` überschreiben das PERSISTIERTE Budget für
    // diesen und die folgenden Läufe: `run_to_completion` liest das Budget aus
    // dem Store, nicht aus einem Parameter dieser Funktion. Journalt trotzdem
    // als `BudgetUpdated` statt nur im Speicher zu gelten — damit ein späterer
    // 'status' erklärt, mit welchem Budget der Lauf tatsächlich gearbeitet
    // hat. Ein zweites `ProjectCreated` (wie früher) scheidet aus:
    // `state::apply` lehnt es jetzt ab, das Vorhaben ist schon angelegt.
    let mut budget = project.budget.clone();
    if let Some(v) = max_steps_override {
        budget.max_steps_per_attempt = v;
    }
    if let Some(v) = parallel_override {
        budget.max_parallel_agents = v;
    }
    if budget != project.budget {
        if let Err(e) = store.submit(WorkEvent::BudgetUpdated {
            budget: budget.clone(),
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }

    let approve: ApproveFn = if yes {
        Arc::new(|_: &str| true)
    } else if budget.max_parallel_agents > 1 {
        // Mehrere Agenten fragen gleichzeitig nach einer Freigabe — eine
        // Rückfrage zur Zeit, sonst überlagern sie sich auf dem Terminal und
        // eine Antwort landete bei der falschen Frage.
        let ask = deps.approve.clone();
        let one_at_a_time = std::sync::Mutex::new(());
        Arc::new(move |command: &str| {
            let _turn = one_at_a_time
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ask(command)
        })
    } else {
        deps.approve.clone()
    };
    let single_agent_executor = CodingAgentExecutor {
        llm,
        approve,
        extra_tools: deps.extra_tools.clone(),
        cancel: deps.cancel.clone(),
        dry_run,
        shell_timeout: 120,
        project_instructions,
        system_extra: deps.system_extra.clone(),
        agent_setup: deps.agent_setup.clone(),
        // Journal und Sperre liegen im Workspace des Agenten — ohne diese
        // Sperre könnte ein Item-Agent sie mit `write_file`/`edit_file`
        // überschreiben und so fremde Items, Läufe oder das Budget ändern.
        // Als bloße Dateinamen, damit die Sperre unabhängig davon greift, wie
        // das Modell den Pfad schreibt (`a/../.agentkit/…`).
        protect_paths: deps
            .protect_paths
            .iter()
            .cloned()
            .chain(
                [
                    JOURNAL_FILE,
                    LOCK_FILE,
                    CONTROL_FILE,
                    MIGRATION_BACKUP_PATTERN,
                ]
                .iter()
                .map(|name| name.to_string()),
            )
            .collect(),
        allow_read: deps.allow_read.clone(),
        strategy,
    };
    // Ohne `build_executor` (kein Frontend mit Schwarm-Fähigkeit, z. B. die
    // Tests dieses Crates) läuft der Lauf exakt wie vor Phase 6 — der
    // Einzelagenten-Executor unverändert. Mit `build_executor` entscheidet
    // der von dort gebaute Dispatcher je Versuch anhand von
    // `pkg.item.executor`, ob ein Schwarm oder der Einzelagent läuft.
    let executor: Box<dyn AgentExecutor> = match &deps.build_executor {
        Some(build) => build(single_agent_executor),
        None => Box::new(single_agent_executor),
    };
    let runner_cfg = RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: project.workspace.clone(),
        graph: deps.graph.clone(),
    };

    let executor: Box<dyn AgentExecutor> = match &deps.trace {
        Some(trace) => Box::new(TracingExecutor {
            executor,
            trace: trace.clone(),
        }),
        None => executor,
    };
    let outcome = run_to_completion(
        &store,
        &run_id,
        executor.as_ref(),
        &runner_cfg,
        &deps.cancel,
        &mut |p| {
            // Reviews run after the attempt. Only the runner knows which
            // item and attempt to attach to the reviewer's events.
            if let (
                Some(trace),
                WorkProgress::Agent {
                    item,
                    attempt,
                    event,
                },
            ) = (&deps.trace, &p)
            {
                if event.source.split('/').next() == Some(crate::runner::PEER_REVIEW_SOURCE) {
                    trace.write_event(&mit_item(event, &format!("{item}#{attempt}")));
                }
            }
            render_progress(err, p, show_steps)
        },
    );

    match outcome {
        Ok(res) => {
            let success = res.reason == CompletionReason::AllItemsDone;
            print_run_outcome(out, format, &res);
            if format == OutputFormat::Text {
                print_plan_review(out, &store.snapshot(), &run_id, &project_id);
            }
            if success {
                ExitCode::Success
            } else {
                ExitCode::GeneralError
            }
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

/// Attach the trace to each attempt without changing the executor fields
/// or requiring ordinary progress consumers to handle trace records.
struct TracingExecutor {
    executor: Box<dyn AgentExecutor>,
    trace: Arc<TraceWriter>,
}

impl AgentExecutor for TracingExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        progress: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let tag = format!("{}#{}", pkg.item.id, pkg.item.attempt_count + 1);
        let write = |ev: &AgentEvent| self.trace.write_event(&mit_item(ev, &tag));
        self.executor.execute_with_events(
            pkg,
            ctx,
            store,
            AttemptEvents {
                progress,
                trace: Some(&write),
            },
        )
    }

    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.executor.peer_review(req, on_event)
    }

    fn approve_verify_command(&self, command: &str) -> Result<(), String> {
        self.executor.approve_verify_command(command)
    }
}

/// Beschriftet ein Agent-Ereignis mit dem Work Item, in dem es entstand.
///
/// Ohne das trüge JEDES Ereignis eines Work-Laufs ein leeres `source` und der
/// Betrachter zeigte fünf Items als EINEN Agenten. Das Tag ist `W-1#2` (Item
/// und Versuch); Schwarm-Mitglieder behalten ihre eigene Kennung dahinter
/// (`W-1#2/explorer-a`), sonst wären zwei Mitglieder in zwei Items nicht
/// auseinanderzuhalten. Nur für den TRACE — der Fortschritts-Strom, den ein
/// anderer Aufrufer sieht, bleibt unverändert.
fn mit_item(ev: &AgentEvent, item: &str) -> AgentEvent {
    if item.is_empty() {
        return ev.clone();
    }
    let source = if ev.source.is_empty() {
        item.to_string()
    } else {
        format!("{item}/{}", ev.source)
    };
    AgentEvent {
        source,
        ..ev.clone()
    }
}

/// Fortschritt eines Laufs nach stderr — nur `ItemStarted`/`ItemDone`/
/// `Note`/`Checkpoint`/`Recovered` standardmäßig; einzelne `Agent(..)`-Events
/// nur mit `--steps` (siehe Kontrakt in der Moduldoku).
fn render_progress(err: &mut dyn Write, progress: WorkProgress, show_steps: bool) {
    // Titles, summaries and tool results are untrusted: filter the finished text.
    let mut text = Vec::new();
    write_progress(&mut text, progress, show_steps);
    let text = agentkit::printable_text(&String::from_utf8_lossy(&text));
    let _ = err.write_all(text.as_bytes());
}

fn write_progress(err: &mut dyn Write, progress: WorkProgress, show_steps: bool) {
    match progress {
        WorkProgress::ItemStarted {
            item,
            title,
            attempt,
            max_attempts,
        } => {
            let _ = writeln!(
                err,
                "[work] {item} '{title}' — Versuch {attempt}/{max_attempts} gestartet."
            );
        }
        // Mit der Item-ID vorweg: laufen mehrere Versuche gleichzeitig,
        // mischen sich ihre Zeilen.
        WorkProgress::Agent { item, event, .. } => {
            if show_steps {
                if let Some(line) = format_agent_event(&event) {
                    let _ = writeln!(err, "  [{item}] {line}");
                }
            }
        }
        WorkProgress::ItemDone { item, ok, summary } => {
            let status = if ok { "erledigt" } else { "gescheitert" };
            let _ = writeln!(err, "[work] {item} {status}: {summary}");
        }
        WorkProgress::Recovered { released } => {
            let _ = writeln!(
                err,
                "[work] Wiederaufnahme: {released} Item(s) freigegeben."
            );
        }
        WorkProgress::Checkpoint { seq } => {
            let _ = writeln!(err, "[work] Checkpoint (seq {seq}).");
        }
        WorkProgress::Note(msg) => {
            let _ = writeln!(err, "[work] Hinweis: {msg}");
        }
    }
}

fn format_agent_event(ev: &AgentEvent) -> Option<String> {
    match &ev.data {
        EventData::Step { step } => Some(format!("Schritt {step}")),
        EventData::ToolCall { name, .. } => Some(format!("Tool-Aufruf: {name}")),
        EventData::ToolResult { name, result } => {
            Some(format!("Tool-Ergebnis {name}: {}", one_line(result, 80)))
        }
        EventData::Error { name, error } => Some(format!(
            "Fehler{}: {error}",
            name.as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        )),
        EventData::BackgroundResult { id, kind, result } => Some(format!(
            "Hintergrund-Ergebnis {id} ({kind}): {}",
            one_line(result, 80)
        )),
        EventData::Structured { kind, payload } if kind == agentkit::MODEL_FALLBACK => {
            agentkit::model_fallback_line(payload)
        }
        // Other structured events stay in the trace. Swarm events already
        // have a human-readable tool line.
        EventData::Structured { .. }
        | EventData::TokenUsage(_)
        | EventData::TextDelta(_)
        | EventData::Plan(_)
        | EventData::Planning(_)
        | EventData::Final(_)
        | EventData::Cancelled { .. }
        | EventData::Done
        | EventData::None => None,
    }
}

#[test]
fn work_progress_carries_no_control_characters() {
    let result = AgentEvent::with_meta(
        agentkit::TOOL_RESULT,
        EventData::ToolResult {
            name: "read_file".into(),
            result: "a\u{1b}]0;title\u{7}b".into(),
        },
        0,
        String::new(),
    );
    let mut err = Vec::new();
    for progress in [
        WorkProgress::Agent {
            item: "W-2".into(),
            attempt: 1,
            event: result,
        },
        WorkProgress::Note("c\u{1b}[2Jd".into()),
    ] {
        render_progress(&mut err, progress, true);
    }
    let text = String::from_utf8(err).unwrap();
    assert!(text.contains("a ]0;title b"), "{text:?}");
    assert!(text.contains("c [2Jd"), "{text:?}");
    assert_eq!(text, agentkit::printable_text(&text));
}

#[test]
fn work_steps_show_a_single_safe_line_for_a_model_switch() {
    let switch = || WorkProgress::Agent {
        item: "W-2".into(),
        attempt: 1,
        event: AgentEvent::structured(
            agentkit::MODEL_FALLBACK,
            json!({"model": "backup\u{1b}[2J\r\n\u{9b}"}),
            -1,
            "",
        ),
    };
    let mut err = Vec::new();
    render_progress(&mut err, switch(), false);
    assert!(err.is_empty());
    render_progress(&mut err, switch(), true);
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "  [W-2] Model overloaded, trying backup�[2J���\n"
    );
}

/// Ein Satz dazu, wie viele Agenten der Plan beschäftigen kann — die Grundlage
/// für die Wahl von `--parallel N` (siehe `WorkState::plan_shape`). `None` für
/// einen Lauf ohne geplante Items.
///
/// Ohne Git-Isolation steht der Vorbehalt dabei: der Scheduler lässt dann
/// höchstens ein schreibendes Item zur selben Zeit laufen, die Breite des
/// Plans wird also nur von lesenden Items ausgeschöpft.
fn plan_shape_line(snapshot: &WorkState, run_id: &str) -> Option<String> {
    let shape = snapshot.plan_shape(run_id);
    if shape.stages == 0 {
        return None;
    }
    let items = if shape.parallel == 1 { "Item" } else { "Items" };
    let stages = if shape.stages == 1 { "Stufe" } else { "Stufen" };
    let mut line = format!(
        "Bis zu {} {items} gleichzeitig, {} {stages} nacheinander.",
        shape.parallel, shape.stages
    );
    let isolated = snapshot.project.as_ref().is_some_and(|p| p.git_isolation);
    if shape.parallel > 1 && !isolated {
        line.push_str(
            " Ohne --git-isolation läuft höchstens ein schreibendes Item zur selben Zeit.",
        );
    }
    Some(line)
}

/// Wartet die Zerlegung auf Freigabe (`--mode plan`), zeigt das den Plan — die
/// angelegten Items mit Abhängigkeiten und Akzeptanzkriterien — und wie es
/// weitergeht. Sonst nichts.
fn print_plan_review(out: &mut dyn Write, snapshot: &WorkState, run_id: &str, project_id: &str) {
    let Some(plan) = snapshot.items.values().find(|it| {
        it.run_id == run_id
            && it.kind == WorkItemKind::Planning
            && it.status == WorkItemStatus::AwaitingVerification
    }) else {
        return;
    };
    let mut items: Vec<&WorkItem> = snapshot
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id && it.id != plan.id && it.status == WorkItemStatus::Pending
        })
        .collect();
    items.sort_by_key(|it| id_order(&it.id));
    let _ = writeln!(out, "\nPlan zur Freigabe ({} Items):", items.len());
    for it in &items {
        let deps = if it.dependencies.is_empty() {
            String::new()
        } else {
            format!(" <- {}", it.dependencies.join(", "))
        };
        let kind = crate::executor::kind_label(it.kind);
        let _ = writeln!(out, "  {}{deps}: {} [{kind}]", it.id, it.title);
        for kriterium in &it.acceptance_criteria {
            let _ = writeln!(out, "      - {kriterium}");
        }
    }
    if let Some(line) = plan_shape_line(snapshot, run_id) {
        let _ = writeln!(out, "\n{line}");
    }
    let _ = writeln!(
        out,
        "\nUmsetzen:  agentkit work approve {id} -p {project_id} && agentkit work run {project_id}\n\
         Anpassen:  agentkit work reject {id} -p {project_id} --reason \"<was anders sein soll>\" \
         && agentkit work run {project_id}",
        id = plan.id
    );
}

fn print_run_outcome(out: &mut dyn Write, format: OutputFormat, res: &RunOutcome) {
    match format {
        OutputFormat::Json => {
            let doc = json!({
                "reason": completion_reason_str(res.reason),
                "completed": res.completed,
                "failed": res.failed,
                "attempts": res.attempts,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "Lauf beendet: {}", completion_reason_str(res.reason));
            let _ = writeln!(out, "Versuche: {}", res.attempts);
            let _ = writeln!(out, "Abgeschlossen: {}", res.completed.join(", "));
            if !res.failed.is_empty() {
                let _ = writeln!(out, "Endgültig gescheitert: {}", res.failed.join(", "));
            }
        }
    }
}

// ------------------------------------------------------------------ status

fn cmd_status(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "status",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work status <projekt-id> [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    // Befund 0 (Handprobe): `status` liest nur — sperrfrei geöffnet, damit es
    // funktioniert, während `agentkit work run` im selben Verzeichnis die
    // Sperre hält.
    let Some(snapshot) = open_project_read_only(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let run_id = latest_run_id(&snapshot);
    let run = run_id.as_ref().and_then(|id| snapshot.runs.get(id));
    // Auftrag B: Budgetverbrauch (Wandzeit/Items gegen die Limits, Versuche,
    // Artefakte) und — falls eins läuft — die verbleibende Lease-Zeit.
    let usage = budget_usage(&snapshot, run_id.as_deref(), run);
    let running = run_id
        .as_deref()
        .map(|rid| running_items_info(&snapshot, rid, now_ms()))
        .unwrap_or_default();
    let git_stray_note = git_stray_item_branch_note(project, running.first());

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for kind in [
        "pending",
        "running",
        "awaiting_verification",
        "completed",
        "failed",
        "canceled",
    ] {
        counts.insert(kind.to_string(), 0);
    }
    let mut blocked_items = Vec::new();
    let mut waiting_items = Vec::new();
    // Items in `AwaitingVerification` — je Item, worauf gewartet wird, damit
    // der Nutzer sieht, ob (und wie) er eingreifen muss (Policy
    // `human_approval`) oder ob eine automatisierte Prüfung nur kurz läuft.
    let mut awaiting_verification_items: Vec<Value> = Vec::new();
    // Items mit `ExecutorKind::Swarm` (Phase 6, §13) — nur gesammelt, wenn es
    // welche gibt (siehe Anzeige unten): ein Vorhaben ohne Schwarm-Items soll
    // keine leere Zeile bekommen.
    let mut swarm_items: Vec<(String, String)> = Vec::new();
    // Items unter Git-Isolation (Phase 7, §19) mit Branch/letztem Commit —
    // analog zu `swarm_items`: nur gesammelt (und angezeigt), wenn es welche
    // gibt.
    let mut git_items: Vec<(String, String, Option<String>)> = Vec::new();
    if let Some(rid) = &run_id {
        for item in snapshot.items.values().filter(|it| &it.run_id == rid) {
            *counts.entry(item.status.to_string()).or_insert(0) += 1;
            if !snapshot.blocked_by(&item.id).is_empty() {
                blocked_items.push(item.id.clone());
            } else if !snapshot.waiting_on(&item.id).is_empty() {
                waiting_items.push(item.id.clone());
            }
            if let ExecutorKind::Swarm { template } = &item.executor {
                swarm_items.push((item.id.clone(), template.clone()));
            }
            if let Some((branch, commit)) = git_item_display(&snapshot, project, item) {
                git_items.push((item.id.clone(), branch, commit));
            }
            if item.status == WorkItemStatus::AwaitingVerification {
                let hint = match &item.verification_policy {
                    VerificationPolicy::HumanApproval => {
                        format!("agentkit work approve|reject {} -p {}", item.id, project.id)
                    }
                    VerificationPolicy::AutomatedTests { command } => {
                        // `work.lock` sperrt das ganze Projektverzeichnis
                        // während eines Laufs (auch für `status`) — dieser
                        // Zustand ist hier also NIE "die Prüfung läuft gerade"
                        // (das löst synchron im selben Versuch auf), sondern
                        // immer ein Absturz mitten in der Prüfung (Befund des
                        // Code-Reviews). `work run`/`resume` räumt ihn beim
                        // nächsten Start automatisch auf (`recovery`).
                        format!(
                            "automatisierte Prüfung ('{command}') durch einen Absturz \
                             unterbrochen — 'agentkit work run/resume {}' räumt automatisch auf",
                            project.id
                        )
                    }
                    VerificationPolicy::IndependentAgent => format!(
                        "wartet auf ein automatisch angelegtes Prüf-Item (Kind 'review') — \
                         siehe 'agentkit work items {}'",
                        project.id
                    ),
                    // Synchronous like `AutomatedTests`, but a peer review
                    // can take minutes, and `status` reads the journal
                    // without the run's lock: the check may be running right
                    // now. Without a running `work run` it is the trace of a
                    // crash or a stop during the check.
                    VerificationPolicy::PeerReview | VerificationPolicy::Composite(_) => format!(
                        "verification '{}' runs inside the attempt; if no 'agentkit work run' \
                         is active, it was interrupted and 'agentkit work run/resume {}' \
                         releases the item for a new attempt",
                        verification_policy_str(&item.verification_policy),
                        project.id
                    ),
                    VerificationPolicy::None => "-".to_string(),
                };
                awaiting_verification_items.push(json!({
                    "id": item.id,
                    "policy": verification_policy_str(&item.verification_policy),
                    "hint": hint,
                }));
            }
        }
    }
    swarm_items.sort_by_key(|(id, _)| id_order(id));
    git_items.sort_by_key(|(id, _, _)| id_order(id));

    match format {
        OutputFormat::Json => {
            let doc = json!({
                "project_id": project.id,
                "title": project.title,
                "status": project_status_str(project.status),
                "run_id": run_id,
                "run_status": run.map(|r| run_status_str(r.status)),
                "completion_reason": run.and_then(|r| r.completion_reason).map(completion_reason_str),
                "budget": budget_json(&project.budget),
                "items_by_status": counts,
                "blocked_items": blocked_items,
                "waiting_items": waiting_items,
                "awaiting_verification_items": awaiting_verification_items,
                "swarm_items": swarm_items.iter().map(|(id, template)| json!({
                    "id": id,
                    "template": template,
                })).collect::<Vec<_>>(),
                "git_items": git_items.iter().map(|(id, branch, commit)| json!({
                    "id": id,
                    "branch": branch,
                    "commit": commit,
                })).collect::<Vec<_>>(),
                "git_stray_branch_note": git_stray_note,
                "attempts_total": usage.attempts_total,
                "artifacts_total": usage.artifacts_total,
                "tokens": usage.totals.tokens,
                "model_calls": usage.totals.model_calls,
                "tool_calls": usage.totals.tool_calls,
                "elapsed_wall_secs": usage.elapsed_wall_secs,
                "item_count": usage.item_count,
                // `running_item` ist das erste laufende Item — der Schlüssel
                // aus der Zeit mit einem Worker bleibt für bestehende Leser.
                "running_item": running.first().map(running_item_json),
                "running_items": running.iter().map(running_item_json).collect::<Vec<_>>(),
                // Wie viele Items der Plan gleichzeitig beschäftigen kann und
                // wie viele Stufen er braucht (`WorkState::plan_shape`).
                "plan_shape": run_id.as_deref().map(|rid| {
                    let shape = snapshot.plan_shape(rid);
                    json!({ "parallel": shape.parallel, "stages": shape.stages })
                }),
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "Projekt       : {} ({})", project.title, project.id);
            let _ = writeln!(
                out,
                "Status        : {}",
                project_status_str(project.status)
            );
            if let (Some(rid), Some(r)) = (&run_id, run) {
                let _ = writeln!(out, "Lauf          : {rid} — {}", run_status_str(r.status));
                if let Some(reason) = r.completion_reason {
                    let _ = writeln!(out, "Abschlussgrund: {}", completion_reason_str(reason));
                }
            }
            let _ = writeln!(out, "Budget        : {}", budget_text(&project.budget));
            let counts_line: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let _ = writeln!(out, "Items         : {}", counts_line.join(" "));
            if let Some(line) = run_id
                .as_deref()
                .and_then(|rid| plan_shape_line(&snapshot, rid))
            {
                let _ = writeln!(out, "Plan          : {line}");
            }
            if !blocked_items.is_empty() {
                let _ = writeln!(out, "Blockiert     : {}", blocked_items.join(", "));
            }
            if !waiting_items.is_empty() {
                let _ = writeln!(out, "Wartend       : {}", waiting_items.join(", "));
            }
            if !awaiting_verification_items.is_empty() {
                let lines: Vec<String> = awaiting_verification_items
                    .iter()
                    .map(|v| {
                        format!(
                            "{} ({})",
                            v["id"].as_str().unwrap_or("?"),
                            v["hint"].as_str().unwrap_or("?")
                        )
                    })
                    .collect();
                let _ = writeln!(out, "Wartet auf Freigabe: {}", lines.join("; "));
            }
            // Nur anzeigen, wenn es welche gibt (Phase 6, §13) — dieselbe
            // Zurückhaltung wie bei `Blockiert`/`Wartend` oben.
            if !swarm_items.is_empty() {
                let lines: Vec<String> = swarm_items
                    .iter()
                    .map(|(id, template)| format!("{id} ({template})"))
                    .collect();
                let _ = writeln!(out, "Schwarm-Items : {}", lines.join(", "));
            }
            // Nur anzeigen, wenn es welche gibt (Phase 7, §19) — dieselbe
            // Zurückhaltung wie bei `Schwarm-Items` oben.
            if !git_items.is_empty() {
                let lines: Vec<String> = git_items
                    .iter()
                    .map(|(id, branch, commit)| match commit {
                        Some(c) => format!("{id} ({branch} @ {c})"),
                        None => format!("{id} ({branch}, noch kein Commit)"),
                    })
                    .collect();
                let _ = writeln!(out, "Git-Items     : {}", lines.join(", "));
            }
            if let Some(note) = &git_stray_note {
                let _ = writeln!(out, "Hinweis       : {note}");
            }
            let wall_limit = project
                .budget
                .max_wall_time_secs
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let item_limit = project
                .budget
                .max_work_items
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let _ = writeln!(
                out,
                "Laufzeit      : {}s / {wall_limit}s",
                usage.elapsed_wall_secs
            );
            let _ = writeln!(out, "Items gesamt  : {} / {item_limit}", usage.item_count);
            let _ = writeln!(out, "Versuche      : {}", usage.attempts_total);
            let _ = writeln!(out, "Artefakte     : {}", usage.artifacts_total);
            for (label, value) in usage_lines(&usage.totals, &project.budget) {
                let _ = writeln!(out, "{label:<14}: {value}");
            }
            for r in &running {
                let _ = writeln!(
                    out,
                    "Aktuelles Item: {} '{}' — Agent {}, Versuch {}/{}, Lease {}",
                    r.item_id,
                    r.title,
                    r.agent_id,
                    r.attempt_number,
                    r.max_attempts,
                    format_lease_remaining(r.lease_remaining_secs),
                );
            }
        }
    }
    ExitCode::Success
}

/// Anzeige der verbleibenden Lease-Zeit — negativ heißt "abgelaufen, aber
/// noch nicht von `recovery::recover_all` aufgeräumt" (siehe
/// `RunningItemInfo`-Doku), nicht "0 Sekunden".
fn format_lease_remaining(secs: i64) -> String {
    if secs >= 0 {
        format!("{secs}s verbleibend")
    } else {
        format!("seit {}s abgelaufen", -secs)
    }
}

// ------------------------------------------------------------------- items

fn cmd_items(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "items",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work items <projekt-id> [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    // Befund 0 (Handprobe): `items` liest nur — sperrfrei geöffnet, wie `status`.
    let Some(snapshot) = open_project_read_only(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    // Befund 3 des Code-Reviews: ein Projekt ohne Lauf (Absturz zwischen
    // 'ProjectCreated' und 'RunStarted' in `cmd_create`, bevor 'run' ihn
    // nachträgt) ist eine leere, aber gültige Liste — kein Fehler. `status`
    // behandelt denselben Fall schon so (`run_id: Option`).
    let run_id = latest_run_id(&snapshot);
    let mut items: Vec<_> = match &run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| &it.run_id == rid)
            .collect(),
        None => Vec::new(),
    };
    items.sort_by_key(|it| it.seq);

    // Für Branch/Commit je Item (Phase 7, §19) — `None`, wenn kein Projekt im
    // Journal steht (dann gäbe es auch keine Items, s.o.).
    let project = snapshot.project.clone();

    match format {
        OutputFormat::Json => {
            let doc: Vec<Value> = items
                .iter()
                .map(|it| {
                    let git = project
                        .as_ref()
                        .and_then(|p| git_item_display(&snapshot, p, it));
                    json!({
                        "id": it.id,
                        "status": it.status.to_string(),
                        "priority": it.priority,
                        "title": it.title,
                        "dependencies": it.dependencies,
                        "attempt_count": it.attempt_count,
                        "max_attempts": it.max_attempts,
                        "blocked": !snapshot.blocked_by(&it.id).is_empty(),
                        "verification_policy": verification_policy_str(&it.verification_policy),
                        "executor": executor_kind_str(&it.executor),
                        "branch": git.as_ref().map(|(b, _)| b.clone()),
                        "commit": git.as_ref().and_then(|(_, c)| c.clone()),
                    })
                })
                .collect();
            let _ = writeln!(out, "{}", Value::Array(doc));
        }
        OutputFormat::Text => {
            if items.is_empty() {
                let _ = writeln!(out, "Keine Work Items im aktiven Lauf.");
            }
            for it in &items {
                let blocked = if !snapshot.blocked_by(&it.id).is_empty() {
                    " [BLOCKIERT]"
                } else if it.status == WorkItemStatus::AwaitingVerification {
                    " [WARTET AUF FREIGABE]"
                } else {
                    ""
                };
                // Nur anzeigen, wenn abweichend vom Regelfall (Phase 6, §13) —
                // ein Einzelagent ist keine Information wert, die in jeder
                // Zeile wiederholt wird.
                let executor = match &it.executor {
                    ExecutorKind::SingleAgent => String::new(),
                    ExecutorKind::Swarm { template } => format!(" [SCHWARM: {template}]"),
                };
                // Nur anzeigen, wenn Git-Isolation an ist UND dieses Item
                // einen eigenen Branch bekommt (Phase 7, §19) — dieselbe
                // Zurückhaltung wie beim Schwarm-Marker oben.
                let git = project
                    .as_ref()
                    .and_then(|p| git_item_display(&snapshot, p, it))
                    .map(|(branch, commit)| match commit {
                        Some(c) => format!(" [GIT: {branch} @ {c}]"),
                        None => format!(" [GIT: {branch}]"),
                    })
                    .unwrap_or_default();
                let deps = if it.dependencies.is_empty() {
                    "-".to_string()
                } else {
                    it.dependencies.join(",")
                };
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}\t{}/{}\t{}{blocked}{executor}{git}",
                    it.id,
                    it.status,
                    it.priority,
                    it.title,
                    deps,
                    it.attempt_count,
                    it.max_attempts,
                    verification_policy_str(&it.verification_policy),
                );
            }
        }
    }
    ExitCode::Success
}

// ------------------------------------------------------------------ events

/// Liest `work.jsonl` zeilenweise SELBST, statt über `WorkStore` zu gehen:
/// `WorkStore` materialisiert nur den aktuellen ZUSTAND, keine Zeitleiste
/// vergangener Ereignisse (die werden beim Replay konsumiert und beim
/// Checkpoint sogar überschrieben). Das Journalformat selbst ist Teil des
/// dokumentierten, stabilen Layouts (siehe Plan „Journal-Format") — ein
/// Lesezugriff hier verletzt keine Kapselung von `store/journal.rs`, das für
/// SCHREIBEN und Replay zuständig bleibt; dieser Befehl liest nur an, ohne
/// `state.rs`/`store/mod.rs` anzufassen (die gehören dem parallelen Schritt).
fn cmd_events(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "events",
        args,
        &["-w", "--workspace", "--dir", "--tail", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work events <projekt-id> [--tail N] [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let tail = match parse_opt::<usize>(&flags, "--tail") {
        Ok(v) => v.unwrap_or(50),
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(dir) = project_dir(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }

    let journal_path = dir.join(JOURNAL_FILE);
    let tail_entries = match read_tail_events(&journal_path, tail) {
        Ok(entries) => entries,
        Err(e) => {
            let _ = writeln!(
                err,
                "[FEHLER] Journal '{}' nicht lesbar: {e}",
                journal_path.display()
            );
            return ExitCode::GeneralError;
        }
    };

    match format {
        OutputFormat::Json => {
            let _ = writeln!(out, "{}", Value::Array(tail_entries));
        }
        OutputFormat::Text => {
            if tail_entries.is_empty() {
                let _ = writeln!(out, "Keine Ereignisse.");
            }
            for entry in &tail_entries {
                let at = entry.get("at").and_then(Value::as_u64).unwrap_or(0);
                let _ = writeln!(out, "[{at}] {}", format_event_line(entry));
            }
        }
    }
    ExitCode::Success
}

/// Liest die letzten `tail` Journal-Zeilen als rohe JSON-Werte — gemeinsamer
/// Kern von `cmd_events` und dem Zeitleisten-Abschnitt von `cmd_watch` (siehe
/// Moduldoku dort: reine Anzeige, keine Zustands-Autorität, deshalb dieselbe
/// Toleranz gegenüber kaputten/abgeschnittenen Zeilen — JEDE, nicht nur die
/// letzte). Ein fehlendes Journal (frisches Projekt) ist kein Fehler, nur ein
/// echter I/O-Fehler ist einer.
fn read_tail_events(journal_path: &Path, tail: usize) -> std::io::Result<Vec<Value>> {
    let content = match fs::read_to_string(journal_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let entries: Vec<Value> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let start = entries.len().saturating_sub(tail);
    Ok(entries[start..].to_vec())
}

/// Der Ereignis-Name einer Journal-Zeile für die Anzeige — gemeinsamer Kern
/// von `cmd_events` und `cmd_watch`. Eine Snapshot-Zeile hat kein
/// "event.kind"-Feld (sie trägt den ganzen `WorkState`, kein einzelnes
/// Ereignis), aber ihr einziger Erzeuger ist `WorkStore::checkpoint` —
/// "checkpoint_created" ist hier also keine Erfindung, sondern der Name des
/// Ereignisses, das diese Zeile ausgelöst hat.
fn journal_entry_kind(entry: &Value) -> &str {
    entry
        .get("event")
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .or_else(|| entry.get("snapshot").map(|_| "checkpoint_created"))
        .unwrap_or("?")
}

/// Anzeigezeile für EIN Ereignis in `agentkit work events` (Text-Format).
/// Code-Review-Befund 1: ein `artifact_created` mit `artifact.kind ==
/// "git_commit"` (siehe `runner::record_git_commit`) bekommt hier eine
/// sprechende Zeile mit Commit und Branch, statt der generischen
/// `journal_entry_kind`-Zeile — Anzeigelogik gehört in die Anzeige, nicht in
/// ein eigenes Journal-Ereignis (das frühere `WorkEvent::GitCommitted` war
/// ein No-op in `state::apply` und duplizierte nur das Artefakt). Jedes
/// andere Ereignis bleibt bei `journal_entry_kind` unverändert — insbesondere
/// `cmd_watch`s Zeitleiste, die diese Funktion bewusst NICHT verwendet.
fn format_event_line(entry: &Value) -> String {
    let kind = journal_entry_kind(entry);
    if kind == "artifact_created" {
        if let Some(artifact) = entry.get("event").and_then(|e| e.get("artifact")) {
            if artifact.get("kind").and_then(Value::as_str) == Some("git_commit") {
                let commit = artifact
                    .get("commit_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let branch = artifact
                    .get("rel_path")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                return format!("git_commit: Commit {commit} auf Branch '{branch}'");
            }
        }
    }
    kind.to_string()
}

// -------------------------------------------------------------------- watch

/// Sortierte, komma-getrennte Anzeige einer Item-ID-Liste — gemeinsamer Kern
/// für alle `Decision`-Zweige unten, die eine Liste von IDs tragen
/// (`Blocked`/`AwaitingVerification`): `scheduler::decide` liefert sie in
/// keiner garantierten Reihenfolge, eine Anzeige soll aber stabil sein.
fn sorted_ids(ids: &[WorkItemId]) -> String {
    let mut v = ids.to_vec();
    v.sort_by_key(|id| id_order(id));
    v.join(", ")
}

/// Worauf der Lauf gerade wartet — Auftrag A verlangt das AUSDRÜCKLICH
/// (Freigabe, Blockade, Budget). Baut direkt auf `scheduler::decide` auf,
/// statt die Logik ein zweites Mal nachzubilden: derselbe deterministische
/// Kern, den auch `runner::run_to_completion` je Runde befragt.
///
/// `Decision::AtCapacity` heißt: entweder laufen gerade Versuche (dann zeigt
/// `running` sie), oder — falls
/// `watch` gerade läuft, während KEIN `agentkit work run`/`resume` aktiv ist
/// — alles Offene hängt an einem Item, das laut Zustand `Running` ist, aber
/// dessen Worker nicht mehr lebt (das räumt der nächste `run`/`resume` über
/// `recovery::recover_all` auf). `Decision::Run(id)` heißt: nichts läuft
/// gerade, `id` wäre das nächste, SOBALD ein Worker-Prozess läuft — reine
/// Vorschau, `watch` selbst startet nie etwas.
fn watch_waiting_str(
    decision: Option<&Decision>,
    running: &[RunningItemInfo],
    now_ms: u64,
) -> String {
    match decision {
        None => "-".to_string(),
        Some(Decision::Done) => "abgeschlossen — alle Items fertig".to_string(),
        Some(Decision::BudgetExhausted(msg)) => format!("Budget erschöpft: {msg}"),
        Some(Decision::Blocked(ids)) => format!("blockiert: {}", sorted_ids(ids)),
        Some(Decision::AwaitingVerification(ids)) => {
            format!("wartet auf Freigabe: {}", sorted_ids(ids))
        }
        Some(Decision::AtCapacity) if running.is_empty() => {
            "wartet — kein 'agentkit work run/resume' aktiv?".to_string()
        }
        Some(Decision::AtCapacity) => {
            let list: Vec<String> = running
                .iter()
                .map(|r| format!("{} (Agent {})", r.item_id, r.agent_id))
                .collect();
            format!("läuft: {}", list.join(", "))
        }
        Some(Decision::Run(id)) => {
            format!("bereit: {id} würde starten, sobald 'agentkit work run' läuft")
        }
        Some(Decision::RetryBackoff { items, until_ms }) => format!(
            "retry backoff: {} waiting, next retry due in {}s",
            sorted_ids(items),
            until_ms.saturating_sub(now_ms).div_ceil(1000)
        ),
    }
}

/// Baut GENAU EIN Dokument der Watch-Ansicht und schreibt es nach `out`/`err`
/// — der Kern von `cmd_watch`: sowohl die interaktive Schleife (Neuzeichnen
/// je Intervall) als auch der Einmal-Pfad (`--format json`, oder stdout ist
/// kein Terminal) rufen dieselbe Funktion, damit es nur EINE Stelle gibt, die
/// den Inhalt zusammensetzt.
fn render_watch_once(
    dir: &Path,
    project_id: &str,
    format: OutputFormat,
    tail_n: usize,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let snapshot = match WorkStore::open_read_only(dir) {
        Ok(s) => s,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let run_id = latest_run_id(&snapshot);
    let run = run_id.as_ref().and_then(|id| snapshot.runs.get(id));
    let now = now_ms();
    let usage = budget_usage(&snapshot, run_id.as_deref(), run);
    let running = run_id
        .as_deref()
        .map(|rid| running_items_info(&snapshot, rid, now))
        .unwrap_or_default();
    let decision = match (&run_id, run) {
        (Some(rid), Some(r)) => Some(scheduler::decide(
            &snapshot,
            rid,
            &project.budget,
            r.started_at_ms,
            now,
        )),
        _ => None,
    };
    let waiting = watch_waiting_str(decision.as_ref(), &running, now);
    let tail_entries = read_tail_events(&dir.join(JOURNAL_FILE), tail_n).unwrap_or_default();
    let git_stray_note = git_stray_item_branch_note(project, running.first());

    let mut items: Vec<&WorkItem> = match &run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| &it.run_id == rid)
            .collect(),
        None => Vec::new(),
    };
    items.sort_by_key(|it| it.seq);

    match format {
        OutputFormat::Json => {
            let doc = json!({
                "project_id": project.id,
                "title": project.title,
                "status": project_status_str(project.status),
                "run_id": run_id,
                "run_status": run.map(|r| run_status_str(r.status)),
                "items": items.iter().map(|it| json!({
                    "id": it.id,
                    "title": it.title,
                    "status": it.status.to_string(),
                    "priority": it.priority,
                    "attempt_count": it.attempt_count,
                    "max_attempts": it.max_attempts,
                    "executor": executor_kind_str(&it.executor),
                    "verification_policy": verification_policy_str(&it.verification_policy),
                })).collect::<Vec<_>>(),
                "running_item": running.first().map(running_item_json),
                "running_items": running.iter().map(running_item_json).collect::<Vec<_>>(),
                "budget_usage": {
                    "elapsed_wall_secs": usage.elapsed_wall_secs,
                    "max_wall_time_secs": project.budget.max_wall_time_secs,
                    "item_count": usage.item_count,
                    "max_work_items": project.budget.max_work_items,
                    "attempts_total": usage.attempts_total,
                    "artifacts_total": usage.artifacts_total,
                    "tokens": usage.totals.tokens,
                    "max_tokens": project.budget.max_tokens,
                    "model_calls": usage.totals.model_calls,
                    "max_model_calls": project.budget.max_model_calls,
                    "tool_calls": usage.totals.tool_calls,
                    "max_tool_calls": project.budget.max_tool_calls,
                },
                "waiting": waiting,
                "events_tail": tail_entries,
                "git_stray_branch_note": git_stray_note,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "Projekt : {} ({})", project.title, project.id);
            let _ = writeln!(
                out,
                "Status  : {}{}",
                project_status_str(project.status),
                run.map(|r| format!(
                    " — Lauf {} {}",
                    run_id.as_deref().unwrap_or("?"),
                    run_status_str(r.status)
                ))
                .unwrap_or_default()
            );
            let _ = writeln!(out, "\nWork Items:");
            if items.is_empty() {
                let _ = writeln!(out, "  (keine)");
            }
            for it in &items {
                let _ = writeln!(
                    out,
                    "  {}\t{}\tp{}\t{}/{}\t{}\t{}",
                    it.id,
                    it.status,
                    it.priority,
                    it.attempt_count,
                    it.max_attempts,
                    executor_kind_str(&it.executor),
                    verification_policy_str(&it.verification_policy),
                );
            }
            let _ = writeln!(out, "\nAktuelles Item:");
            for r in &running {
                let _ = writeln!(
                    out,
                    "  {} '{}' — Agent {}, Versuch {}/{}, Lease {}",
                    r.item_id,
                    r.title,
                    r.agent_id,
                    r.attempt_number,
                    r.max_attempts,
                    format_lease_remaining(r.lease_remaining_secs),
                );
            }
            if running.is_empty() {
                let _ = writeln!(out, "  — nichts läuft gerade —");
            }
            let wall_limit = project
                .budget
                .max_wall_time_secs
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let item_limit = project
                .budget
                .max_work_items
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            // Labels padded to the longest one ("Model calls").
            let _ = writeln!(out, "\nBudget:");
            let _ = writeln!(
                out,
                "  Wall time  : {}s / {wall_limit}s",
                usage.elapsed_wall_secs
            );
            let _ = writeln!(out, "  Items      : {} / {item_limit}", usage.item_count);
            let _ = writeln!(out, "  Attempts   : {}", usage.attempts_total);
            let _ = writeln!(out, "  Artifacts  : {}", usage.artifacts_total);
            for (label, value) in usage_lines(&usage.totals, &project.budget) {
                let _ = writeln!(out, "  {label:<11}: {value}");
            }
            let _ = writeln!(out, "\nWartet auf: {waiting}");
            if let Some(note) = &git_stray_note {
                let _ = writeln!(out, "\nHinweis: {note}");
            }
            let _ = writeln!(out, "\nZeitleiste (letzte {tail_n}):");
            if tail_entries.is_empty() {
                let _ = writeln!(out, "  (keine)");
            }
            for entry in &tail_entries {
                let at = entry.get("at").and_then(Value::as_u64).unwrap_or(0);
                let _ = writeln!(out, "  [{at}] {}", journal_entry_kind(entry));
            }
        }
    }
    ExitCode::Success
}

/// `agentkit work watch <projekt-id>` (§22 des Konzepts) — eine schlicht
/// neu gezeichnete Textansicht für ein ZWEITES Terminal neben einem
/// laufenden `agentkit work run`, deshalb sperrfrei (Befund 0 der Handprobe
/// hat genau deshalb Vorrang vor diesem Auftrag).
///
/// KEIN ratatui: das hängt am Feature `tui`, das die schlanke `cli`-
/// Release-Variante bewusst NICHT hat (siehe `.github/workflows/release.yml`)
/// — und gerade dort (Skripte, Server, CI) laufen die langen Vorhaben, die
/// `watch` beobachten soll. Eine simple, bei jedem Intervall komplett neu
/// gezeichnete ANSI-Ansicht (`\x1b[2J\x1b[H` löschen + Cursor Zeile 1) reicht
/// für dieses eine Bild und funktioniert in beiden Release-Varianten, ohne
/// eine neue Dependency einzuführen.
///
/// `--format json` gibt — wie bei jedem anderen `--format json` dieser CLI
/// (Moduldoku, stdout-Kontrakt) — GENAU EIN Dokument aus und kehrt zurück,
/// KEINE Endlosschleife. Ist stdout kein Terminal (z. B. eine Pipe), verhält
/// sich `watch` ebenfalls wie ein einmaliges `status`: ein Prozess, dessen
/// stdout gepiped oder in eine Datei umgeleitet ist, soll nicht endlos
/// ANSI-Escape-Sequenzen in diese Senke schreiben — das wäre reiner Müll für
/// jeden nachgeschalteten Konsumenten (`cat`, ein Logfile, …).
fn cmd_watch(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let flags = match parse_flags_checked(
        "watch",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--interval",
            "--tail",
            "--format",
        ],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work watch <projekt-id> [--interval SEK] [--tail N] \
             [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let interval_secs = match parse_opt::<u64>(&flags, "--interval") {
        Ok(v) => v.unwrap_or(2).max(1),
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let tail_n = match parse_opt::<usize>(&flags, "--tail") {
        Ok(v) => v.unwrap_or(10),
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(dir) = project_dir(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }

    if format == OutputFormat::Json {
        return render_watch_once(&dir, &project_id, format, tail_n, out, err);
    }
    // Der reale Prozess-stdout entscheidet, nicht der injizierte `out`-
    // Parameter (der in Tests ein `Vec<u8>` ist): ANSI-Redraw ist nur
    // sinnvoll, wenn tatsächlich ein Terminal dahinter sitzt. In Tests ist
    // das echte stdout nie ein Terminal — dieser Zweig ist damit deterministisch
    // testbar (siehe Tests unten), ohne ein TTY vortäuschen zu müssen.
    if !std::io::stdout().is_terminal() {
        return render_watch_once(&dir, &project_id, format, tail_n, out, err);
    }

    let _ = write!(out, "\x1b[?25l"); // Cursor verstecken
    let code = loop {
        if deps.cancel.load(Ordering::SeqCst) {
            break ExitCode::Success;
        }
        let _ = write!(out, "\x1b[2J\x1b[H"); // Bildschirm löschen, Cursor Zeile 1
        let code = render_watch_once(&dir, &project_id, format, tail_n, out, err);
        let _ = out.flush();
        if code != ExitCode::Success {
            break code;
        }
        let deadline = Instant::now() + Duration::from_secs(interval_secs);
        while Instant::now() < deadline {
            if deps.cancel.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let _ = write!(out, "\x1b[?25h"); // Cursor wiederherstellen
    let _ = out.flush();
    code
}

// ------------------------------------------------------------------- pause

fn cmd_pause(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked("pause", args, &["-w", "--workspace", "--dir"], &[], err)
    {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(err, "[FEHLER] Nutzung: agentkit work pause <projekt-id>");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let store = match open_project_or_request(&root, &project_id, ControlRequest::Pause, out, err) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let snapshot = store.snapshot();
    let Some(run_id) = latest_run_id(&snapshot) else {
        let _ = writeln!(err, "[FEHLER] Projekt '{project_id}' hat keinen Lauf.");
        return ExitCode::GeneralError;
    };
    let run = snapshot
        .runs
        .get(&run_id)
        .expect("run_id aus snapshot.runs");

    if run.status == RunStatus::Running {
        // This process holds the lock, so no runner is alive: the run was
        // created but never started, or it crashed. A crashed run's claimed
        // items need the recovery of the next start; a pause would only hide
        // that, so refuse as before #297.
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is marked running, but no process works on it (it was \
             not started yet, or its process crashed). 'work run'/'work resume' starts or \
             continues it; a live run is paused with 'work pause' while it runs."
        );
        return ExitCode::GeneralError;
    }

    // Pausing a terminal run would let resume and add-items reopen it.
    if matches!(run.status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {} and cannot be paused.",
            run_status_str(run.status)
        );
        return ExitCode::GeneralError;
    }

    match store.submit(WorkEvent::RunPaused {
        run: run_id.clone(),
        reason: "manuell pausiert (work pause)".to_string(),
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(out, "Lauf '{run_id}' pausiert.");
            ExitCode::Success
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

// --------------------------------------------- requests to a live run (#297)

/// Opens the project for writing like [`open_project`]. When the lock is
/// held by a live `work run` that reads requests (see `control`), it leaves
/// `request` for that runner instead and returns that path's exit code as
/// `Err`. Opening first means a request file left by a crashed runner never
/// turns a direct pause or cancel into a request nobody reads.
fn open_project_or_request(
    root: &Path,
    project_id: &str,
    request: ControlRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<WorkStore, ExitCode> {
    let Some(dir) = project_dir(root, project_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[ERROR] Project '{project_id}' not found under '{}'.",
            root.display()
        );
        return Err(ExitCode::GeneralError);
    }
    match WorkStore::open(&dir) {
        Ok(store) => Ok(store),
        Err(WorkError::Locked(_)) if control::runner_listening(&dir) => {
            Err(request_live_run(&dir, project_id, request, out, err))
        }
        Err(e) => {
            report_work_error(err, &e);
            Err(ExitCode::GeneralError)
        }
    }
}

/// Leaves `request` for the live runner of the project in `dir`. Reads the
/// journal without the lock only to refuse a run that already ended, with the
/// same message as the direct path. The request file is opened before that
/// check, so the request reaches the runner that was checked, never a later
/// one (see `control`).
fn request_live_run(
    dir: &Path,
    project_id: &str,
    request: ControlRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let (verb, done) = match request {
        ControlRequest::Pause => ("pause", "paused"),
        ControlRequest::Cancel => ("cancel", "canceled"),
    };
    let mut requests = match RequestFile::open(dir) {
        Ok(requests) => requests,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = writeln!(
                err,
                "[ERROR] The run of project '{project_id}' ended just now; nothing was \
                 requested. Check with 'agentkit work status {project_id}'."
            );
            return ExitCode::GeneralError;
        }
        Err(e) => {
            let _ = writeln!(
                err,
                "[ERROR] Could not leave the {verb} request in '{}': {e}",
                dir.join(CONTROL_FILE).display()
            );
            return ExitCode::GeneralError;
        }
    };
    let state = match WorkStore::open_read_only(dir) {
        Ok(state) => state,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    let Some(run_id) = latest_run_id(&state) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = state.runs[&run_id].status;
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {} and cannot be {done}.",
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }
    let pending = match requests.leave(request) {
        Ok(pending) => pending,
        Err(e) => {
            let _ = writeln!(
                err,
                "[ERROR] Could not leave the {verb} request in '{}': {e}",
                dir.join(CONTROL_FILE).display()
            );
            return ExitCode::GeneralError;
        }
    };
    let what = if pending == request {
        format!("{verb} requested. Its attempts stop at their next step, then the run is {done}.")
    } else {
        "a cancel is already requested, so the run is canceled, not paused.".to_string()
    };
    let _ = writeln!(
        out,
        "Run '{run_id}' is running in another process: {what} Check with 'agentkit work status \
         {project_id}'. If that process was killed, nothing reads the request: remove its stale \
         'work.lock' and run the command again."
    );
    ExitCode::Success
}

// ------------------------------------------------------------------ cancel

/// Cancels the latest run of a project (`RunCanceled`, which cascades to every
/// open item, see `state::apply`). The exclusive project lock is the
/// cross-process guard: while a `work run` is alive, this process never
/// writes the journal; it leaves a request and the runner cancels itself
/// once its workers have stopped (#297).
fn cmd_cancel(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked("cancel", args, &["-w", "--workspace", "--dir"], &[], err)
    {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(err, "[ERROR] Usage: agentkit work cancel <project-id>");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let store = match open_project_or_request(&root, project_id, ControlRequest::Cancel, out, err) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let before = store.snapshot();
    let Some(run_id) = latest_run_id(&before) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = before.runs[&run_id].status;
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {} and cannot be canceled.",
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }

    if let Err(e) = store.submit(WorkEvent::RunCanceled {
        run: run_id.clone(),
        at_ms: now_ms(),
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    let canceled_in = |state: &WorkState| {
        state
            .items
            .values()
            .filter(|i| i.run_id == run_id && i.status == WorkItemStatus::Canceled)
            .count()
    };
    let newly_canceled = canceled_in(&store.snapshot()) - canceled_in(&before);
    let _ = writeln!(
        out,
        "Run '{run_id}' canceled ({newly_canceled} open item(s) canceled)."
    );
    ExitCode::Success
}

// ----------------------------------------------------------------- cleanup

fn cmd_cleanup(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "cleanup",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &["--dry-run"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work cleanup <project-id> [--dry-run]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let root = work_root(&workspace, dir_override_of(&flags).as_deref());
    let Some(project_dir) = project_dir(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    let dry_run = flags.has(&["--dry-run"]);
    // Keep the writer lock through deletion. A preview must not repair or
    // compact the journal, even if it is the first reader after a crash.
    let store;
    let state = if dry_run {
        let Some(state) = open_project_read_only(&root, project_id, err) else {
            return ExitCode::GeneralError;
        };
        Arc::new(state)
    } else {
        let Some(opened) = open_project(&root, project_id, err) else {
            return ExitCode::GeneralError;
        };
        store = opened;
        store.snapshot()
    };
    let mut skipped = BTreeMap::new();
    let (base, branches) =
        match cleanup_candidates(&state, project_id, &workspace, &project_dir, &mut skipped) {
            Ok(plan) => plan,
            Err(e) => {
                let _ = writeln!(err, "[ERROR] {e}");
                return ExitCode::GeneralError;
            }
        };
    let mut result = ExitCode::Success;
    let mut done = Vec::new();
    for (branch, tip) in branches {
        if !dry_run {
            if let Err(e) =
                crate::git::delete_merged_branch(&workspace, &base, &branch, &tip, &project_dir)
            {
                let _ = writeln!(err, "[ERROR] {e}");
                skipped.insert(branch, "deletion failed");
                result = ExitCode::GeneralError;
                continue;
            }
        }
        done.push(branch);
    }
    match parse_format(flags.value(&["--format"])) {
        OutputFormat::Json => {
            let doc = json!({"dry_run": dry_run, "branches": done, "skipped": skipped});
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let action = if dry_run { "Would delete" } else { "Deleted" };
            let _ = writeln!(out, "{action} {} merged item branch(es).", done.len());
            for name in done {
                let _ = writeln!(out, "  {name}");
            }
            for (name, reason) in skipped {
                let _ = writeln!(out, "Kept '{name}' ({reason}).");
            }
        }
    }
    result
}

fn cleanup_candidates(
    state: &WorkState,
    project_id: &str,
    workspace: &str,
    project_dir: &Path,
    skipped: &mut BTreeMap<String, &'static str>,
) -> Result<(crate::git::CleanupBase, BTreeMap<String, String>), String> {
    let project = state
        .project
        .as_ref()
        .ok_or("Missing project in journal.")?;
    if project.id != project_id
        || canonical_or_raw(workspace) != canonical_or_raw(&project.workspace)
    {
        return Err(
            "Cleanup requires the original project ID and workspace. Check -w and --dir.".into(),
        );
    }
    if !project.git_isolation {
        return Err("Cleanup requires a project created with --git-isolation.".into());
    }
    let run_id = latest_run_id(state).ok_or("Project has no run.")?;
    let run = &state.runs[&run_id];
    if run.status != RunStatus::Completed
        || run.completion_reason != Some(CompletionReason::AllItemsDone)
        || !state.items.values().any(|i| {
            i.run_id == run_id
                && i.kind == WorkItemKind::Integration
                && i.status == WorkItemStatus::Completed
        })
    {
        return Err("Cleanup requires a successfully integrated run.".into());
    }
    let base = run
        .base_branch
        .as_deref()
        .ok_or("Run has no recorded base branch.")?;
    let target = crate::git::cleanup_base(workspace, base)?;
    let tips = crate::git::cleanup_tips(workspace, "refs/heads/work/")?;
    let mut branches = BTreeMap::new();
    for item in state.items.values().filter(|i| {
        i.run_id == run_id && i.status == WorkItemStatus::Completed && i.kind.writes_workspace()
    }) {
        let branch = item_branch_name(project_id, &item.id);
        let Some(tip) = tips.get(&branch) else {
            continue; // Already cleaned up.
        };
        let Some(tip) = tip else {
            skipped.insert(branch, "checked out, symbolic or tracking an upstream");
            continue;
        };
        if !crate::git::owns_branch(workspace, &branch, project_dir)? {
            skipped.insert(
                branch,
                "missing or different project directory in branch configuration",
            );
            continue;
        }
        if !target.contains(workspace, tip)? {
            skipped.insert(branch, "tip is not merged into the base branch");
            continue;
        }
        branches.insert(branch, tip.clone());
    }
    // A retry can leave several commits. A moved branch tip alone
    // does not prove that the base still retains every recorded ID. Every
    // commit is checked before a branch is taken out: an item can miss the
    // commit of an earlier attempt and that of its last one.
    let mut discarded = Vec::new();
    for artifact in state
        .artifacts
        .values()
        .filter(|a| a.kind == ArtifactKind::GitCommit)
    {
        let branch = item_branch_name(project_id, &artifact.work_item_id);
        let Some(tip) = branches.get(&branch) else {
            continue;
        };
        let commit = artifact
            .commit_id
            .as_deref()
            .ok_or_else(|| format!("Missing commit ID for '{branch}'."))?;
        if commit == tip || target.contains(workspace, commit)? {
            continue;
        }
        // Older versions could discard the commit of an earlier attempt, and
        // Git may have pruned it since. That concerns only this branch. A
        // missing commit of the last attempt means that the base lost
        // delivered work.
        let superseded = state.attempts.values().any(|a| {
            a.work_item_id == artifact.work_item_id
                && id_order(&a.id) > id_order(&artifact.attempt_id)
        });
        if !superseded {
            return Err(format!(
                "Recorded commit '{commit}' for '{branch}' is missing from '{base}'."
            ));
        }
        discarded.push(branch);
    }
    for branch in discarded {
        branches.remove(&branch);
        skipped.insert(
            branch,
            "the commit of an earlier attempt is not in the base branch",
        );
    }
    Ok((target, branches))
}

// --------------------------------------------------------------- add-items

/// Appends the items of an `--items` file to the latest run of an existing
/// project. Changing existing items is `edit-item`/`delete-item`.
fn cmd_add_items(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "add-items",
        args,
        &["-w", "--workspace", "--dir", "--items", "--verify-command"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work add-items <project-id> --items FILE"
        );
        return ExitCode::GeneralError;
    };
    let Some(items_path) = flags.value(&["--items"]) else {
        let _ = writeln!(err, "[ERROR] --items FILE is required.");
        return ExitCode::GeneralError;
    };
    let default_policy = match flags.value(&["--verify-command"]) {
        Some(cmd) if !cmd.trim().is_empty() => VerificationPolicy::AutomatedTests {
            command: cmd.trim().to_string(),
        },
        _ => VerificationPolicy::None,
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    let before = store.snapshot();
    let Some(run_id) = latest_run_id(&before) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = before.runs[&run_id].status;
    // A finished run keeps its final status; new pending items would
    // contradict it.
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {}: items cannot be added to it.",
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }

    if let Err(msg) = load_items_file(&store, &run_id, &items_path, &default_policy) {
        let _ = writeln!(err, "[ERROR] {msg}");
        return ExitCode::GeneralError;
    }
    let added = store.snapshot().items.len() - before.items.len();
    let _ = writeln!(out, "Added {added} item(s) to run '{run_id}'.");
    ExitCode::Success
}

// ------------------------------------------------------ edit-item / delete-item

/// The message of a refused edit or delete. `WorkState::check_editable`/
/// `check_deletable` hold the rules; their message is printed without the
/// error-kind prefix of `WorkError`'s `Display`.
fn report_item_change_error(err: &mut dyn Write, e: &WorkError) {
    match e {
        WorkError::Invalid(m) | WorkError::NotFound(m) => {
            let _ = writeln!(err, "[ERROR] {m}");
        }
        other => report_work_error(err, other),
    }
}

/// Parses the shared `<work-item-id> -p <project-id>` part of `edit-item` and
/// `delete-item` and opens the project with its lock.
fn open_item_project(
    cmd: &str,
    flags: &Flags,
    err: &mut dyn Write,
) -> Option<(WorkStore, WorkItemId)> {
    let ([item_id], Some(project_id)) = (
        flags.positionals.as_slice(),
        flags.value(&["-p", "--project"]),
    ) else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work {cmd} <work-item-id> -p <project-id> (see \
             'agentkit work --help')"
        );
        return None;
    };
    let root = work_root(&workspace_of(flags), dir_override_of(flags).as_deref());
    let store = open_project(&root, &project_id, err)?;
    Some((store, item_id.clone()))
}

/// Changes title, description or acceptance criteria of a pending or failed
/// item (`WorkItemEdited`). The rules live in `WorkState::check_editable`, so
/// the journal refuses what the CLI would refuse.
fn cmd_edit_item(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "edit-item",
        args,
        &[
            "-p",
            "--project",
            "-w",
            "--workspace",
            "--dir",
            "--title",
            "--description",
            "--criterion",
        ],
        &["--clear-criteria"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let criteria = flags.all("--criterion");
    if !criteria.is_empty() && flags.has(&["--clear-criteria"]) {
        let _ = writeln!(
            err,
            "[ERROR] --criterion and --clear-criteria exclude each other."
        );
        return ExitCode::GeneralError;
    }
    let trimmed = |v: Option<String>| v.map(|v| v.trim().to_string());
    let title = trimmed(flags.value(&["--title"]));
    let description = trimmed(flags.value(&["--description"]));
    let acceptance_criteria = if flags.has(&["--clear-criteria"]) {
        Some(Vec::new())
    } else if criteria.is_empty() {
        None
    } else {
        let list: Vec<String> = criteria.iter().map(|c| c.trim().to_string()).collect();
        if list.iter().any(String::is_empty) {
            let _ = writeln!(err, "[ERROR] --criterion must not be empty.");
            return ExitCode::GeneralError;
        }
        Some(list)
    };
    let changed: Vec<&str> = [
        ("title", title.is_some()),
        ("description", description.is_some()),
        ("acceptance criteria", acceptance_criteria.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect();
    if changed.is_empty() {
        let _ = writeln!(
            err,
            "[ERROR] Nothing to edit: give --title, --description, --criterion or \
             --clear-criteria."
        );
        return ExitCode::GeneralError;
    }
    let Some((store, item_id)) = open_item_project("edit-item", &flags, err) else {
        return ExitCode::GeneralError;
    };
    match store.submit(WorkEvent::WorkItemEdited {
        item: item_id.clone(),
        title,
        description,
        acceptance_criteria,
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(
                out,
                "Work item '{item_id}' updated ({}).",
                changed.join(", ")
            );
            ExitCode::Success
        }
        Err(e) => {
            report_item_change_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

/// Deletes a pending, failed or canceled item (`WorkItemDeleted`, a
/// tombstone). The rules live in `WorkState::check_deletable`.
fn cmd_delete_item(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "delete-item",
        args,
        &["-p", "--project", "-w", "--workspace", "--dir"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some((store, item_id)) = open_item_project("delete-item", &flags, err) else {
        return ExitCode::GeneralError;
    };
    if let Err(e) = store.submit(WorkEvent::WorkItemDeleted {
        item: item_id.clone(),
        at_ms: now_ms(),
    }) {
        report_item_change_error(err, &e);
        return ExitCode::GeneralError;
    }
    let snapshot = store.snapshot();
    let attempts = snapshot
        .attempts
        .values()
        .filter(|a| a.work_item_id == item_id)
        .count();
    let artifacts = snapshot
        .artifacts
        .values()
        .filter(|a| a.work_item_id == item_id)
        .count();
    let _ = writeln!(
        out,
        "Work item '{item_id}' deleted. Its {attempts} attempt(s) and {artifacts} artifact(s) \
         stay as history."
    );
    ExitCode::Success
}

// ----------------------------------------------------------------- migrate

/// `work migrate <project-id>`: upgrades an older journal format, see
/// [`WorkStore::migrate`].
fn cmd_migrate(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "migrate",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(err, "[ERROR] Usage: agentkit work migrate <project-id>");
        return ExitCode::GeneralError;
    };
    let root = work_root(&workspace_of(&flags), dir_override_of(&flags).as_deref());
    let Some(dir) = project_dir(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.join(JOURNAL_FILE).is_file() {
        let _ = writeln!(
            err,
            "[ERROR] Project '{project_id}' not found under '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }
    let report = match WorkStore::migrate(&dir) {
        Ok(report) => report,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    if report.dropped_torn_tail {
        let _ = writeln!(
            err,
            "[WARNING] The last journal line was incomplete (a crash during a write) and is \
             not in the migrated journal. The backup still has it."
        );
    }
    let backup = report.backup.as_ref().map(|b| b.display().to_string());
    match parse_format(flags.value(&["--format"])) {
        OutputFormat::Json => {
            let doc = json!({
                "project": project_id,
                "migrated": backup.is_some(),
                "from": report.from,
                "to": report.to,
                "migrated_lines": report.migrated_lines,
                "backup": backup,
                "dropped_torn_tail": report.dropped_torn_tail,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => match backup {
            Some(backup) => {
                let _ = writeln!(
                    out,
                    "Journal of project '{project_id}' migrated from schema_version {} to '{}' \
                     ({} line(s) rewritten). Backup: {backup}",
                    report
                        .from
                        .iter()
                        .map(|v| format!("'{v}'"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    report.to,
                    report.migrated_lines
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "Journal of project '{project_id}' is already at schema_version '{}'. \
                     Nothing changed.",
                    report.to
                );
            }
        },
    }
    ExitCode::Success
}

// ------------------------------------------------------------------- retry

fn cmd_retry(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "retry",
        args,
        &[
            "-p",
            "--project",
            "-w",
            "--workspace",
            "--dir",
            "--extra-attempts",
        ],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(item_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work retry <work-item-id> -p <projekt-id> \
             [--extra-attempts N]"
        );
        return ExitCode::GeneralError;
    };
    let extra_attempts = match parse_opt::<u32>(&flags, "--extra-attempts") {
        Ok(Some(0)) => {
            let _ = writeln!(err, "[FEHLER] --extra-attempts must be at least 1.");
            return ExitCode::GeneralError;
        }
        Ok(n) => n,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let Some(project_id) = flags.value(&["-p", "--project"]) else {
        let _ = writeln!(err, "[FEHLER] -p <projekt-id> ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let snapshot = store.snapshot();
    let Some(item) = snapshot.items.get(&item_id) else {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' existiert nicht in Projekt '{project_id}'."
        );
        return ExitCode::GeneralError;
    };
    if item.status != WorkItemStatus::Failed {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' ist nicht 'failed' (aktuell: '{}') — nur gescheiterte \
             Items können erneut versucht werden.",
            item.status
        );
        return ExitCode::GeneralError;
    }
    // Integration is a one-shot runtime merge. Releasing it would schedule
    // an ordinary agent, and retrying an earlier item would skip its merge.
    if snapshot
        .items
        .values()
        .any(|it| it.run_id == item.run_id && it.kind == WorkItemKind::Integration)
    {
        let _ = writeln!(
            err,
            "[ERROR] Git integration has already started. Resolve merge conflicts manually."
        );
        return ExitCode::GeneralError;
    }
    if item.attempt_count >= item.max_attempts && extra_attempts.is_none() {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' has used up its {} attempts. Retry it with \
             '--extra-attempts N' to raise its limit, or add a new work item instead (e.g. \
             through the agent with 'work_add_item').",
            item.max_attempts
        );
        return ExitCode::GeneralError;
    }
    // Raise the limit BEFORE the release: a crash in between leaves a `Failed`
    // item with attempts left, which `recovery::recover_all` releases on the
    // next run (the same gap as between `WorkItemFailed` and its release).
    if let Some(extra_attempts) = extra_attempts {
        if let Err(e) = store.submit(WorkEvent::WorkItemAttemptsExtended {
            item: item_id.clone(),
            extra_attempts,
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
        let _ = writeln!(
            out,
            "Work Item '{item_id}': attempt limit raised by {extra_attempts} to {}.",
            store.snapshot().items[&item_id].max_attempts
        );
    }

    match store.submit(WorkEvent::WorkItemReleased {
        item: item_id.clone(),
        reason: "manueller Retry (work retry)".to_string(),
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(out, "Work Item '{item_id}' zurückgesetzt auf 'pending'.");
            ExitCode::Success
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

// ------------------------------------------------------------------ budget

/// Zeigt das aktuelle Budget an oder überschreibt die angegebenen Felder.
/// Der Weg aus einem wegen `BudgetExceeded` pausierten Lauf (siehe
/// `runner::run_to_completion`, `Decision::BudgetExhausted`): ohne dieses
/// Unterkommando konnte ein Nutzer das Budget bisher nirgends ändern, obwohl
/// genau das die dokumentierte Erwartung war.
///
/// Ohne jedes der Werte-Flags journalt diese Funktion NICHTS — reines
/// Anzeigen darf die Sequenznummer nicht bewegen.
fn cmd_budget(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "budget",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--max-wall-time",
            "--max-items",
            "--max-attempts",
            "--max-steps",
            "--max-parallel",
            "--retry-backoff",
            "--max-tokens",
            "--max-model-calls",
            "--max-tool-calls",
            "--format",
        ],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work budget <projekt-id> [optionen]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let snapshot = store.snapshot();
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };

    let mut budget = project.budget.clone();
    let changed = match apply_budget_flags(&flags, &mut budget) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };

    if changed {
        if let Err(e) = store.submit(WorkEvent::BudgetUpdated {
            budget: budget.clone(),
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }

    match format {
        OutputFormat::Json => {
            let _ = writeln!(out, "{}", budget_json(&budget));
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "{}", budget_text(&budget));
        }
    }
    ExitCode::Success
}

// -------------------------------------------------------- approve/reject

/// Prüft, dass `item` wirklich auf eine manuelle Freigabe wartet, und liefert
/// den dafür zuständigen Versuch (`attempt_id`). Gemeinsamer Kern von
/// `cmd_approve`/`cmd_reject`: beide dürfen nur auf Items in
/// `AwaitingVerification` mit Policy `HumanApproval` wirken (siehe Hilfetext)
/// — ein automatisiertes Prüfkommando läuft synchron im Runner und lässt
/// diesen Zustand nie so stehen, dass ein Mensch hier eingreifen könnte.
fn require_awaiting_human_approval<'a>(
    snapshot: &'a WorkState,
    item_id: &str,
    err: &mut dyn Write,
) -> Option<&'a str> {
    let Some(item) = snapshot.items.get(item_id) else {
        let _ = writeln!(err, "[FEHLER] Work Item '{item_id}' existiert nicht.");
        return None;
    };
    if item.status != WorkItemStatus::AwaitingVerification
        || !matches!(item.verification_policy, VerificationPolicy::HumanApproval)
    {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' wartet nicht auf eine manuelle Freigabe (Status: \
             '{}', Policy: '{}').",
            item.status,
            verification_policy_str(&item.verification_policy)
        );
        return None;
    }
    let Some(lease) = snapshot.leases.get(item_id) else {
        // Strukturell unerreichbar: `WorkItemSubmittedForVerification` lässt
        // das Lease bewusst stehen (siehe event.rs), solange das Item
        // `AwaitingVerification` ist. Trotzdem kein `panic!` auf einer reinen
        // Nutzereingabe — eine klare Fehlermeldung ist der sicherere Fehlerfall.
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}': kein offener Versuch gefunden (interner \
             Zustandsfehler)."
        );
        return None;
    };
    Some(lease.attempt_id.as_str())
}

/// Gemeinsamer erster Schritt von `cmd_approve`/`cmd_reject`: parst die (für
/// beide identischen) Flags und liest Item- und Projekt-ID. Getrennt vom
/// zweiten Schritt ([`open_and_require_awaiting`]), weil `reject` dazwischen
/// noch `--reason` prüfen muss, BEVOR das Projekt überhaupt geöffnet wird
/// (ein fehlender Pflicht-Parameter soll nicht erst nach einem Datei-I/O
/// auffallen) — `approve` braucht diesen Zwischenschritt nicht.
fn parse_approval_flags(
    cmd: &str,
    args: &[String],
    usage: &str,
    err: &mut dyn Write,
) -> Result<(Flags, String, String), ExitCode> {
    let flags = parse_flags_checked(
        cmd,
        args,
        &["-p", "--project", "-w", "--workspace", "--dir", "--reason"],
        &[],
        err,
    )?;
    let Some(item_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(err, "[FEHLER] Nutzung: {usage}");
        return Err(ExitCode::GeneralError);
    };
    let Some(project_id) = flags.value(&["-p", "--project"]) else {
        let _ = writeln!(err, "[FEHLER] -p <projekt-id> ist erforderlich.");
        return Err(ExitCode::GeneralError);
    };
    Ok((flags, item_id, project_id))
}

/// Zweiter gemeinsamer Schritt: öffnet das Projekt und validiert über
/// [`require_awaiting_human_approval`], dass das Item wirklich wartet. Gibt
/// den geöffneten Store und den zuständigen Versuch zurück.
fn open_and_require_awaiting(
    flags: &Flags,
    item_id: &str,
    project_id: &str,
    err: &mut dyn Write,
) -> Result<(WorkStore, String), ExitCode> {
    let workspace = workspace_of(flags);
    let dir_override = dir_override_of(flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, project_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    let snapshot = store.snapshot();
    let Some(attempt_id) = require_awaiting_human_approval(&snapshot, item_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    let attempt_id = attempt_id.to_string();
    Ok((store, attempt_id))
}

fn cmd_approve(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let (flags, item_id, project_id) = match parse_approval_flags(
        "approve",
        args,
        "agentkit work approve <work-item-id> -p <projekt-id> [--reason TEXT]",
        err,
    ) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let (store, attempt_id) = match open_and_require_awaiting(&flags, &item_id, &project_id, err) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let workspace = store
        .snapshot()
        .project
        .as_ref()
        .map(|p| p.workspace.clone())
        .unwrap_or_default();
    match crate::delivery::check(&store, &workspace, &item_id, &attempt_id) {
        Ok(crate::delivery::Delivery::Present) => {}
        Ok(crate::delivery::Delivery::Missing(problem)) => {
            let _ = writeln!(
                err,
                "[ERROR] Work item '{item_id}' cannot be approved: {problem}. 'agentkit work run \
                 {project_id}' releases it for a new attempt."
            );
            return ExitCode::GeneralError;
        }
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }
    let reason = flags.value(&["--reason"]);
    let at_ms = now_ms();
    // Für die Promotion unten gebraucht — VOR dem Statuswechsel gelesen, aber
    // die Policy selbst ändert sich durch `VerificationApproved`/
    // `WorkItemCompleted` nicht.
    let policy = store
        .snapshot()
        .items
        .get(&item_id)
        .map(|it| it.verification_policy.clone())
        .unwrap_or_default();

    if let Err(e) = store.submit(WorkEvent::VerificationApproved {
        item: item_id.clone(),
        attempt: attempt_id.clone(),
        by: HUMAN_BY.to_string(),
        reason,
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    if let Err(e) = store.submit(WorkEvent::WorkItemCompleted {
        item: item_id.clone(),
        attempt: attempt_id,
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    // Verifizierte Claims promoten (§11, Phase 5b) — ein Fehlschlag bricht
    // NICHT ab (siehe `graph::promote_after_completion`), nur eine Warnung.
    if let Some(msg) = crate::graph::promote_after_completion(
        &store,
        deps.graph.as_ref(),
        &item_id,
        &policy,
        at_ms,
    ) {
        let _ = writeln!(err, "[work] Warnung: {msg}");
    }
    let _ = writeln!(out, "Work Item '{item_id}' freigegeben und abgeschlossen.");
    ExitCode::Success
}

fn cmd_reject(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let (flags, item_id, project_id) = match parse_approval_flags(
        "reject",
        args,
        "agentkit work reject <work-item-id> -p <projekt-id> --reason TEXT",
        err,
    ) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let Some(reason) = flags.value(&["--reason"]).filter(|r| !r.trim().is_empty()) else {
        let _ = writeln!(
            err,
            "[FEHLER] --reason ist erforderlich (der Grund landet im nächsten Arbeitspaket)."
        );
        return ExitCode::GeneralError;
    };
    let (store, attempt_id) = match open_and_require_awaiting(&flags, &item_id, &project_id, err) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let at_ms = now_ms();

    if let Err(e) = store.submit(WorkEvent::VerificationRejected {
        item: item_id.clone(),
        attempt: attempt_id.clone(),
        by: HUMAN_BY.to_string(),
        reason: reason.clone(),
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    // Derselbe Mechanismus wie ein regulärer fachlicher Fehlschlag (siehe
    // `runner::record_verification_rejected`) — reuse statt einer zweiten,
    // unabhängig gepflegten Kopie der "ist max_attempts erschöpft?"-Entscheidung.
    let released = match recovery::finish_failed_attempt(
        &store,
        &item_id,
        &attempt_id,
        |item| {
            format!(
                "Wiederholung {}/{} (manuell abgelehnt: {reason})",
                item.attempt_count + 1,
                item.max_attempts
            )
        },
        at_ms,
    ) {
        Ok(r) => r,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    if released {
        let _ = writeln!(
            out,
            "Work Item '{item_id}' abgelehnt und zurückgesetzt auf 'pending'."
        );
    } else {
        let _ = writeln!(
            out,
            "Work Item '{item_id}' abgelehnt — Versuche ausgeschöpft, bleibt 'failed'."
        );
    }
    ExitCode::Success
}
