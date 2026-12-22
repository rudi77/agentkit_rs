//! Finding and opening a project directory, and the run every verb works on.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::{id_order, now_ms, slug, RunStatus, WorkRun};
use crate::state::WorkState;
use crate::store::WorkStore;

use super::display::indented;

/// Kanonisiert einen Pfad, soweit auflösbar — sonst der rohe String
/// unverändert (kein harter Fehler: `canonicalize` scheitert z. B., wenn das
/// Ziel noch nicht existiert, und nicht jeder Aufrufer kennt hier ein
/// existierendes Verzeichnis). Gemeinsamer Kern von `cmd_create` (Befund 5
/// des Code-Reviews) und `warn_workspace_mismatch`.
pub(super) fn canonical_or_raw(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|c| c.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

/// `<workspace>/.agentkit/work`, oder `--dir`, falls gesetzt — `--dir`
/// überschreibt NUR diese Wurzel, die Projekt-ID wird immer noch angehängt
/// (siehe Verzeichnis-Layout in der Moduldoku).
pub(super) fn work_root(workspace: &str, dir: Option<&str>) -> PathBuf {
    match dir {
        Some(d) => PathBuf::from(d),
        None => Path::new(workspace).join(".agentkit").join("work"),
    }
}

/// Nächste freie Projekt-ID: der Slug des Titels, bei Kollision mit
/// `-2`, `-3`, … versehen (siehe Plan „Datenmodell").
pub(super) fn unique_project_id(root: &Path, title: &str) -> String {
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

/// Creates the directory of a new project and returns its ID with it. The
/// directory is the reservation: if another process takes the ID first, the next
/// free one is used.
pub(super) fn reserve_project_dir(
    root: &Path,
    title: &str,
) -> Result<(String, PathBuf), WorkError> {
    let io = |path: &Path, e: std::io::Error| WorkError::Io(format!("{}: {e}", path.display()));
    std::fs::create_dir_all(root).map_err(|e| io(root, e))?;
    loop {
        let id = unique_project_id(root, title);
        let dir = root.join(&id);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io(&dir, e)),
        }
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

pub(super) fn report_work_error(err: &mut dyn Write, e: &WorkError) {
    // The error may quote the journal, whose text is untrusted.
    let _ = writeln!(err, "[ERROR] {}", indented(&e.to_string()));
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
pub(super) fn warn_workspace_mismatch(
    err: &mut dyn Write,
    invoked_workspace: &str,
    persisted_workspace: &str,
) {
    let invoked = canonical_or_raw(invoked_workspace);
    let persisted = canonical_or_raw(persisted_workspace);
    if invoked != persisted {
        let [invoked, persisted, persisted_workspace] =
            [&invoked, &persisted, persisted_workspace].map(agentkit::printable_line);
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
pub(super) fn project_dir(root: &Path, project_id: &str, err: &mut dyn Write) -> Option<PathBuf> {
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
pub(super) fn open_project(
    root: &Path,
    project_id: &str,
    err: &mut dyn Write,
) -> Option<WorkStore> {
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
pub(super) fn open_project_read_only(
    root: &Path,
    project_id: &str,
    err: &mut dyn Write,
) -> Option<WorkState> {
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
pub(super) fn latest_run_id(state: &WorkState) -> Option<String> {
    state.runs.keys().max_by_key(|id| id_order(id)).cloned()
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
pub(super) fn start_first_run(
    store: &WorkStore,
    project_id: &str,
    workspace: &str,
    git_isolation: bool,
) -> Result<(), WorkError> {
    store.submit(first_run_started(project_id, workspace, git_isolation))?;
    Ok(())
}

/// The event of [`start_first_run`]. `cmd_create` also validates the items file
/// with it, before there is a store.
pub(super) fn first_run_started(
    project_id: &str,
    workspace: &str,
    git_isolation: bool,
) -> WorkEvent {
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
    WorkEvent::RunStarted { run }
}
