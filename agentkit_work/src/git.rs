//! Dünne, synchrone Hülle um `std::process::Command` für die Git-Isolation
//! (Phase 7, §19). Genau die Operationen, die `runner.rs` braucht — kein
//! allgemeiner Git-Client, keine Abstraktion auf Vorrat (Guidelines §2/§4).
//!
//! Kein Shell-Aufruf: jede Funktion übergibt Argumente als Array direkt an
//! `git`, nie über `sh -c`/`cmd /C` — dieselbe Begründung wie bei
//! `runner::run_verification_command`. Jede Funktion gibt `Result<_, String>`
//! zurück; die Fehlermeldung enthält die kürzeste aussagekräftige Zeile von
//! `stderr` (bei Git meist die ERSTE nicht-leere Zeile, `fatal: …`/`error: …`
//! — anders als bei einem Testkommando, wo die LETZTE Zeile das Ergebnis
//! trägt, siehe `runner::last_meaningful_line`), nie den ganzen Dump.
//!
//! Kein `git2`/`libgit2` (Guidelines §4: keine neue Dependency ohne Not,
//! dieselbe Linie wie der Verzicht auf `rusqlite` in diesem Crate) — ein
//! installiertes `git`-Binary reicht, und `std::process::Command` hält den
//! C-Compiler draußen.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::Path;
use std::process::{Output, Stdio};

/// Laufzeit-Identität für jeden Commit/Merge, den diese Runtime selbst
/// erzeugt. Bewusst NICHT die globale `user.name`/`user.email`-Konfiguration
/// der Maschine: eine frische Testumgebung (CI, Container, ein frisch
/// `git init`-tes Repo) hat oft keine gesetzt, und `git commit` bricht dann
/// hart mit "Please tell me who you are" ab — ein Vorhaben dürfte dann nie
/// git-isoliert laufen, ohne dass der Bediener erst manuell `git config`
/// aufruft. Jeder schreibende Aufruf übergibt die Identität deshalb PRO
/// AUFRUF (`-c user.name=… -c user.email=…`, siehe [`run_as_runtime`]),
/// unabhängig vom Zustand der Maschine oder des Repositories.
const RUNTIME_GIT_NAME: &str = "agentkit-work";
const RUNTIME_GIT_EMAIL: &str = "agentkit-work@localhost";

/// Führt `git <args>` im Workspace aus, ohne Shell — Argumente einzeln im
/// Array, kein zusammengesetzter String.
fn run(workspace: &str, args: &[&str]) -> Result<Output, String> {
    agentkit::git_command()
        .args(args)
        .current_dir(workspace)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))
}

/// Wie [`run`], aber MIT der Laufzeit-Identität als Commit-Autor — für jede
/// Operation, die selbst einen Commit erzeugt (`commit`, `merge`).
fn run_as_runtime(workspace: &str, args: &[&str]) -> Result<Output, String> {
    let name_cfg = format!("user.name={RUNTIME_GIT_NAME}");
    let email_cfg = format!("user.email={RUNTIME_GIT_EMAIL}");
    let mut full: Vec<&str> = vec!["-c", &name_cfg, "-c", &email_cfg];
    full.extend_from_slice(args);
    run(workspace, &full)
}

/// Die kürzeste aussagekräftige Zeile aus `stderr` — bei Git meist die
/// ERSTE nicht-leere Zeile (`fatal: …`), weitere Zeilen sind meist nur
/// Zusatz-Hinweise (`hint: …`). Gekürzt auf eine knappe Länge, dasselbe
/// Muster wie `runner::last_meaningful_line`.
fn shortest_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("git-Kommando fehlgeschlagen (keine Fehlerausgabe)");
    agentkit::one_line(line, 200)
}

fn require_success(output: Output, context: &str) -> Result<String, String> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!("{context}: {}", shortest_line(&output.stderr)))
    }
}

/// Ob `workspace` innerhalb eines Git-Arbeitsbaums liegt — die Prüfung hinter
/// `agentkit work create --git-isolation`: ein Vorhaben außerhalb eines
/// Git-Repos soll mit einer klaren deutschen Meldung abgelehnt werden, nicht
/// mit einem kryptischen Git-Fehler mitten im ersten Lauf.
pub fn is_repo(workspace: &str) -> bool {
    run(workspace, &["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Aktueller Commit (`git rev-parse HEAD`).
pub fn current_commit(workspace: &str) -> Result<String, String> {
    require_success(
        run(workspace, &["rev-parse", "HEAD"])?,
        "aktueller Commit nicht ermittelbar",
    )
}

/// The local branch name, or `"HEAD"` for a detached checkout. Abbreviating
/// HEAD would add a `heads/` prefix when a tag has the same name.
pub fn current_branch(workspace: &str) -> Result<String, String> {
    let output = run(workspace, &["symbolic-ref", "--quiet", "HEAD"])?;
    if output.status.code() == Some(1) {
        return Ok("HEAD".into());
    }
    let head = require_success(output, "cannot determine current branch")?;
    head.strip_prefix("refs/heads/")
        .map(str::to_owned)
        .ok_or_else(|| format!("HEAD does not name a local branch: {head}"))
}

/// Ob der Arbeitsbaum sauber ist — keine offene, uncommittete Änderung
/// (verfolgt oder nicht). Grundlage für die harte Ablehnung vor dem Anlegen
/// eines Item-Branches (§19): fremde uncommittete Änderungen dürfen nicht in
/// einen Item-Commit geraten.
///
/// `.agentkit/` (die eigene Buchführung dieser Laufzeit — Journal und
/// Artefakte, siehe `agentkit_work/README.md` Abschnitt „Git-Isolation") ist
/// dabei bewusst ausgenommen: `agentkit work create` legt `work.jsonl` schon
/// VOR dem ersten Lauf im Workspace an, also unterhalb desselben
/// Arbeitsbaums. Ohne Ausnahme wäre der Arbeitsbaum nie sauber, sobald ein
/// Vorhaben existiert, und jeder `--git-isolation`-Lauf ab dem zweiten Item
/// schlüge mit „Arbeitsbaum nicht sauber" fehl — das Feature wäre ohne ein
/// vom Bediener selbst gepflegtes `.gitignore` unbenutzbar.
///
/// Der Ausschluss läuft über eine Pathspec-Ausschlussregel (`:(exclude)…`),
/// nicht per Nachfilterung der Textausgabe: `git status --porcelain` selbst
/// bietet genau diesen Mechanismus, um Pfade von vornherein weg­zulassen —
/// dieselbe Pathspec-Magie verwendet `commit_all` unten beim Staging. Das ist
/// robuster als ein String-Filter auf die Statuszeilen (der bei geänderten
/// Formaten oder umbenannten/verschobenen Pfaden brechen könnte) und drückt
/// die Absicht direkt in der Git-Anfrage aus statt im Ergebnis nachträglich.
pub fn is_clean(workspace: &str) -> Result<bool, String> {
    let out = require_success(
        run(
            workspace,
            &["status", "--porcelain", "--", ".", ":(exclude).agentkit"],
        )?,
        "Arbeitsbaum-Status nicht ermittelbar",
    )?;
    Ok(out.trim().is_empty())
}

/// Files with uncommitted changes that keep `git merge` from bringing in
/// `branches`, in the whole repository, also beside a workspace that is a
/// subdirectory: every staged one, whatever it has to do with the merge, and
/// the unstaged or untracked ones the branches change as well.
pub(crate) fn merge_blockers(workspace: &str, branches: &[String]) -> Result<Vec<String>, String> {
    let diff = ["diff", "--name-only", "--no-renames", "--no-ext-diff", "-z"];
    // Git also refuses over a file that `git add -N` only announced.
    let staged = [&diff[..], &["--cached", "--ita-visible-in-index"]].concat();
    let mut blockers = whole_repo_files(workspace, &staged)?;

    let mut incoming = BTreeSet::new();
    for branch in branches {
        if branch_exists(workspace, branch)? {
            let range = format!("HEAD...refs/heads/{branch}");
            incoming.extend(whole_repo_files(
                workspace,
                &[&diff[..], &[&range, "--"]].concat(),
            )?);
        }
    }
    let untracked = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "--full-name",
        "-z",
        ":/",
    ];
    for command in [&diff[..], &untracked] {
        let changed = whole_repo_files(workspace, command)?;
        blockers.extend(changed.intersection(&incoming).cloned());
    }
    Ok(blockers.into_iter().collect())
}

/// The file names a Git command with `-z` lists. Not trimmed: a name may start
/// or end with a space.
fn whole_repo_files(workspace: &str, args: &[&str]) -> Result<BTreeSet<String>, String> {
    let output = run(workspace, &[WHOLE_REPO, args].concat())?;
    if !output.status.success() {
        return Err(format!(
            "cannot list the changed files: {}",
            shortest_line(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

/// Wechselt auf einen vorhandenen Branch/eine Revision.
pub fn checkout(workspace: &str, branch_or_rev: &str) -> Result<(), String> {
    require_success(
        run(workspace, &["checkout", branch_or_rev])?,
        &format!("Wechsel auf '{branch_or_rev}' fehlgeschlagen"),
    )?;
    Ok(())
}

/// Ob `branch` als lokaler Branch existiert (`git rev-parse --verify --quiet
/// refs/heads/<branch>`) — `--quiet` unterdrückt Git-eigene Fehlerausgabe für
/// den erwarteten "existiert nicht"-Fall, der hier kein Fehler ist.
pub(crate) fn branch_exists(workspace: &str, branch: &str) -> Result<bool, String> {
    let refname = format!("refs/heads/{branch}");
    let output = run(workspace, &["rev-parse", "--verify", "--quiet", &refname])?;
    Ok(output.status.success())
}

pub(crate) struct CleanupBase {
    name: String,
    commit: String,
}

pub(crate) fn cleanup_base(workspace: &str, base: &str) -> Result<CleanupBase, String> {
    let name = current_branch(workspace)?;
    // Older journals used --abbrev-ref. Never reinterpret a literal
    // heads/foo branch as foo while both exist.
    let legacy_match =
        base.strip_prefix("heads/") == Some(name.as_str()) && !branch_exists(workspace, base)?;
    if name == "HEAD" || (name != base && !legacy_match) {
        return Err(format!(
            "Check out the recorded base branch '{base}' before cleanup."
        ));
    }
    let commit = require_success(
        run(
            workspace,
            &[
                "show-ref",
                "--verify",
                "--hash",
                &format!("refs/heads/{name}"),
            ],
        )?,
        "cannot resolve the recorded base branch",
    )?;
    Ok(CleanupBase { name, commit })
}

/// Exclude symbolic refs, checkouts in any worktree and tracking branches.
pub(crate) fn cleanup_tips(
    workspace: &str,
    pattern: &str,
) -> Result<HashMap<String, Option<String>>, String> {
    // Keep paths out of the output: unlike ref names, they can contain
    // spaces and newlines.
    let format = concat!(
        "--format=%(refname:strip=2) ",
        "%(if)%(symref)%(worktreepath)%(upstream)%(then)protected%(else)%(objectname)%(end)"
    );
    let refs = require_success(
        run(workspace, &["for-each-ref", format, pattern])?,
        "cannot list local branches",
    )?;
    Ok(refs
        .lines()
        .filter_map(|line| {
            let (name, tip) = line.split_once(' ')?;
            Some((
                name.to_owned(),
                (tip != "protected").then(|| tip.to_owned()),
            ))
        })
        .collect())
}

impl CleanupBase {
    /// Whether the base contains `commit`; a commit Git has pruned is not in it.
    pub(crate) fn contains(&self, workspace: &str, commit: &str) -> Result<bool, String> {
        commit_reachable(workspace, commit, &self.commit)
    }
}

pub(crate) fn delete_merged_branch(
    workspace: &str,
    base: &CleanupBase,
    branch: &str,
    tip: &str,
    project_dir: &Path,
) -> Result<(), String> {
    let tips = cleanup_tips(workspace, &format!("refs/heads/{branch}"))?;
    if tips.get(branch).and_then(Option::as_deref) != Some(tip)
        || !owns_branch(workspace, branch, project_dir)?
    {
        return Err(format!("Branch '{branch}' changed during cleanup."));
    }
    let current = cleanup_base(workspace, &base.name)?;
    if current.name != base.name || current.commit != base.commit {
        return Err(format!(
            "Base branch '{}' changed during cleanup.",
            base.name
        ));
    }
    delete_against_base(workspace, branch, &base.name)
}

fn delete_against_base(workspace: &str, branch: &str, base: &str) -> Result<(), String> {
    // Give -d the exact local base as a command-only upstream. Even if HEAD
    // switches after the check, Git checks the merge against that branch.
    require_success(
        run(
            workspace,
            &[
                "--no-replace-objects",
                "-c",
                &format!("branch.{branch}.remote=."),
                "-c",
                &format!("branch.{branch}.merge=refs/heads/{base}"),
                "branch",
                "-d",
                "--",
                branch,
            ],
        )?,
        &format!("cannot delete '{branch}'"),
    )?;
    Ok(())
}

/// Test-Fixture: legt `branch` bei `start_point` an (falls nötig) und checkt
/// ihn im Arbeitsbaum von `workspace` aus. So sah ein Versuch aus, BEVOR jedes
/// Item seinen eigenen Worktree bekam — die Tests stellen damit den Fußabdruck
/// eines damals abgestürzten Laufs nach (`recovery::recover_git_branch`) und
/// bauen Branches für die Merge-Tests. Die Laufzeit selbst wechselt den Branch
/// im Arbeitsbaum des Bedieners nicht mehr (siehe [`ensure_worktree`]).
#[cfg(any(test, feature = "test-support"))]
pub fn ensure_item_branch(workspace: &str, branch: &str, start_point: &str) -> Result<(), String> {
    if branch_exists(workspace, branch)? {
        return checkout(workspace, branch);
    }
    require_success(
        run(workspace, &["checkout", "-b", branch, start_point])?,
        &format!("Branch '{branch}' nicht anlegbar"),
    )?;
    Ok(())
}

/// Der Pfad von `workspace` relativ zur Wurzel seines Arbeitsbaums (`git
/// rev-parse --show-prefix`), ohne abschließenden Schrägstrich — leer, wenn
/// der Workspace die Wurzel selbst ist. Ein Worktree bildet immer das GANZE
/// Repository ab; liegt der Projekt-Workspace in einem Unterordner, arbeitet
/// der Agent im selben Unterordner des Worktrees.
pub fn workspace_prefix(workspace: &str) -> Result<String, String> {
    let out = require_success(
        run(workspace, &["rev-parse", "--show-prefix"])?,
        "Lage des Workspace im Repository nicht ermittelbar",
    )?;
    Ok(out.trim_end_matches('/').to_string())
}

/// Vergisst Worktrees, deren Verzeichnis nicht mehr existiert (`git worktree
/// prune`) — sonst hielte Git einen Branch für „schon ausgecheckt", dessen
/// Worktree ein abgestürzter Prozess oder der Bediener längst gelöscht hat.
pub fn prune_worktrees(workspace: &str) -> Result<(), String> {
    require_success(
        run(workspace, &["worktree", "prune"])?,
        "Aufräumen verwaister Worktrees fehlgeschlagen",
    )?;
    Ok(())
}

fn project_path(dir: &Path) -> Result<String, String> {
    dir.canonicalize()
        .map_err(|e| format!("Cannot resolve project directory '{}': {e}", dir.display()))?
        .into_os_string()
        .into_string()
        .map_err(|_| "Project directory is not valid UTF-8.".to_owned())
}

fn branch_owner(workspace: &str, branch: &str) -> Result<Option<String>, String> {
    let key = format!("branch.{branch}.agentkit-owner");
    let output = run(
        workspace,
        &["config", "--local", "--null", "--get-all", &key],
    )?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let value = require_success(output, "cannot read item branch owner")?;
    Ok(Some(value.strip_suffix('\0').unwrap_or(&value).to_owned()))
}

pub(crate) fn owns_branch(workspace: &str, branch: &str, dir: &Path) -> Result<bool, String> {
    Ok(branch_owner(workspace, branch)? == Some(project_path(dir)?))
}

/// Prepare a clean worktree at an absolute path, discarding uncommitted
/// changes on retries. An existing branch keeps its last commit.
pub fn ensure_worktree(
    workspace: &str,
    path: &std::path::Path,
    branch: &str,
    start_point: &str,
) -> Result<(), String> {
    ensure_project_worktree(workspace, path, branch, start_point, None)
}

/// An error when `branch` is marked for another project directory than `owner`.
fn refuse_foreign_branch(workspace: &str, branch: &str, owner: Option<&str>) -> Result<(), String> {
    let Some(expected) = owner else {
        return Ok(());
    };
    if branch_owner(workspace, branch)?.is_some_and(|actual| actual != expected) {
        return Err(format!(
            "Branch '{branch}' belongs to another project directory."
        ));
    }
    Ok(())
}

/// Whether the worktree at `path` stands on `branch`, so that an attempt can
/// continue on its uncommitted changes. The same ownership rule applies as in
/// [`ensure_project_worktree`].
pub(crate) fn has_project_worktree(
    workspace: &str,
    path: &Path,
    branch: &str,
    project_dir: Option<&Path>,
) -> Result<bool, String> {
    if !path.join(".git").exists() || current_branch(&path.to_string_lossy())? != branch {
        return Ok(false);
    }
    let owner = project_dir.map(project_path).transpose()?;
    refuse_foreign_branch(workspace, branch, owner.as_deref())?;
    Ok(true)
}

pub(crate) fn ensure_project_worktree(
    workspace: &str,
    path: &Path,
    branch: &str,
    start_point: &str,
    project_dir: Option<&Path>,
) -> Result<(), String> {
    let _admin = worktree_admin();
    let owner = project_dir.map(project_path).transpose()?;
    let existing = branch_exists(workspace, branch)?;
    if existing {
        refuse_foreign_branch(workspace, branch, owner.as_deref())?;
    }
    prune_worktrees(workspace)?;
    let path_str = path.to_string_lossy().to_string();
    if path.join(".git").exists() {
        if current_branch(&path_str).as_deref() == Ok(branch) {
            return discard_changes(&path_str, "HEAD");
        }
        remove_worktree_locked(workspace, path)?;
    } else if path.exists() {
        std::fs::remove_dir_all(path).map_err(|e| format!("'{path_str}' nicht entfernbar: {e}"))?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("'{}' nicht anlegbar: {e}", parent.display()))?;
    }
    let output = if existing {
        run(workspace, &["worktree", "add", &path_str, branch])?
    } else {
        run(
            workspace,
            &["worktree", "add", "-b", branch, &path_str, start_point],
        )?
    };
    require_success(output, &format!("cannot create worktree for '{branch}'"))?;
    // Branch names are shared across --dir roots. Only claim branches we
    // created. Git removes this local config section with the branch.
    if let (false, Some(owner)) = (existing, owner) {
        let key = format!("branch.{branch}.agentkit-owner");
        require_success(
            run(workspace, &["config", "--local", &key, &owner])?,
            "cannot record item branch owner",
        )?;
    }
    Ok(())
}

/// Removes the worktree at `path`, including uncommitted changes. A missing
/// worktree is harmless. The branch stays available for integration until
/// the operator explicitly runs `work cleanup`.
pub fn remove_worktree(workspace: &str, path: &std::path::Path) -> Result<(), String> {
    let _admin = worktree_admin();
    remove_worktree_locked(workspace, path)
}

/// Sperre um das Anlegen und Entfernen von Worktrees. Beides ändert die
/// gemeinsame Verwaltung des Repositories (`.git/worktrees`), und mehrere
/// Worker tun es gleichzeitig; Git sperrt dort zwar selbst, antwortet auf
/// eine belegte Sperre aber mit einem Fehler statt zu warten. Die Arbeit IM
/// Worktree (Index, Commit, Merge) braucht die Sperre nicht — jeder Worktree
/// hat seinen eigenen Index.
fn worktree_admin() -> std::sync::MutexGuard<'static, ()> {
    static ADMIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Eine vergiftete Sperre schützt keine Daten, nur die Reihenfolge.
    ADMIN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn remove_worktree_locked(workspace: &str, path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        return prune_worktrees(workspace);
    }
    let path_str = path.to_string_lossy().to_string();
    let output = run(workspace, &["worktree", "remove", "--force", &path_str])?;
    if !output.status.success() {
        // Git kennt das Verzeichnis nicht (mehr) als Worktree — dann ist es
        // ein gewöhnlicher Rest, der einfach gelöscht wird.
        std::fs::remove_dir_all(path).map_err(|e| format!("'{path_str}' nicht entfernbar: {e}"))?;
    }
    prune_worktrees(workspace)
}

/// Setzt den Arbeitsbaum HART auf `start_point` zurück und entfernt nicht
/// verfolgte Dateien — der Rollback nach einem gescheiterten Versuch (§19):
/// verworfen statt aufgehoben, damit der nächste Versuch sauber startet; die
/// Diagnose steht ohnehin im Journal (Failure) und in den Artefakten, nicht
/// im Arbeitsbaum.
///
/// `.agentkit` ist von `git clean` explizit ausgeschlossen (`-e .agentkit`):
/// es enthält das eigene, gerade OFFENE Journal dieser Laufzeit (siehe
/// `agentkit_work/README.md`) — ein `clean`, das es mit entfernt, würde dem
/// laufenden Prozess seine eigene Datenbasis unter den Füßen wegziehen.
///
/// Like the reset, `clean` covers the whole worktree and not only a workspace
/// in a subdirectory of it, so nothing of the attempt stays beside that.
pub fn discard_changes(workspace: &str, start_point: &str) -> Result<(), String> {
    require_success(
        run(workspace, &["reset", "--hard", start_point])?,
        &format!("Zurücksetzen auf '{start_point}' fehlgeschlagen"),
    )?;
    require_success(
        run(workspace, &["clean", "-fd", "-e", ".agentkit", "--", ":/"])?,
        "Aufräumen nicht verfolgter Dateien fehlgeschlagen",
    )?;
    Ok(())
}

/// Stagt alles außer `.agentkit` und committet, falls dabei überhaupt etwas
/// gestagt wurde. `Ok(None)`, wenn der Versuch nichts geändert hat — das ist
/// KEIN Fehler (eine Analyse ändert oft keine Dateien), sonst
/// `Ok(Some(commit_id))`.
///
/// Der Ausschluss von `.agentkit` (die eigene Buchführung dieser Laufzeit,
/// siehe [`is_clean`] oben für dieselbe Begründung und dieselbe
/// Pathspec-Ausschlussregel) sitzt direkt IM Staging-Befehl, nicht als
/// nachträglicher `reset` auf den bereits gestagten Pfad: ein Item-Commit
/// soll die fachliche Änderung enthalten, nicht das Journal, das sie gerade
/// beschreibt — sonst würde jeder Commit um den kompletten Laufzeitzustand
/// wachsen, und zwei Item-Branches, die beide `work.jsonl` ändern, hätten bei
/// JEDEM Merge einen garantierten Konflikt im Journal.
///
/// Stages the whole worktree (`:/`), also when `workspace` is a subdirectory
/// of it: an agent with a shell changes files above its workspace, too, for
/// example the lock file in the root of a monorepo. The worktree belongs to
/// the item alone, so there is nothing foreign in it.
pub fn commit_all(workspace: &str, message: &str) -> Result<Option<String>, String> {
    require_success(
        run(workspace, &["add", "-A", "--", ":/", ":(exclude).agentkit"])?,
        "Staging fehlgeschlagen",
    )?;

    let staged = run(
        workspace,
        &[WHOLE_REPO, &["diff", "--cached", "--quiet"]].concat(),
    )?;
    if staged.status.success() {
        // Exit 0 heißt: keine Differenz zum letzten Commit gestagt.
        return Ok(None);
    }

    require_success(
        run_as_runtime(workspace, &["commit", "-m", message])?,
        "Commit fehlgeschlagen",
    )?;
    current_commit(workspace).map(Some)
}

/// Before `diff`: also show what lies beside a workspace in a subdirectory,
/// whatever the user's configuration says.
const WHOLE_REPO: &[&str] = &["-c", "diff.relative=false"];

/// Ausgang eines Merge-Versuchs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged,
    Conflict,
}

/// Merged `branch` in den aktuellen Branch (`--no-ff`, damit der Merge immer
/// einen eigenen Commit erzeugt und die Integrationsgeschichte sichtbar
/// bleibt). Ein Konflikt ist KEIN `Err` — der Aufrufer soll die betroffenen
/// Dateien sehen können ([`conflicted_files`]) und selbst entscheiden, den
/// Merge abzubrechen ([`abort_merge`]); nur ein anderer, harter Git-Fehler
/// (unbekannter Branch, korruptes Repo, …) wird als `Err` gemeldet.
/// After an `Err` no merge is left open: a hook that rejects the merge commit
/// would otherwise leave the merged files staged, and the next `git commit`
/// would complete the merge the hook refused.
pub fn merge(workspace: &str, branch: &str, message: &str) -> Result<MergeOutcome, String> {
    merge_with(workspace, branch, message, "--no-ff")
}

/// Wie [`merge`], aber mit Vorspulen, wo es geht (`--ff`) — für die
/// Vorgänger-Branches eines abhängigen Items (`runner::GitAttemptCtx::
/// prepare`): mit genau EINEM Vorgänger steht der Item-Branch danach exakt
/// auf dessen Stand, ohne eigenen Merge-Commit, und ein bereits enthaltener
/// Vorgänger (Retry) ist ein No-Op.
pub fn merge_fast_forward(
    workspace: &str,
    branch: &str,
    message: &str,
) -> Result<MergeOutcome, String> {
    merge_with(workspace, branch, message, "--ff")
}

fn merge_with(
    workspace: &str,
    branch: &str,
    message: &str,
    ff_mode: &str,
) -> Result<MergeOutcome, String> {
    // A merge someone else left open is not ours to abort, and its conflicts
    // are not conflicts of this merge.
    if merge_in_progress(workspace) {
        return Err(format!(
            "'{branch}' cannot be merged: another merge is still in progress in \
             '{workspace}'. Finish it or end it with 'git merge --abort'."
        ));
    }
    // The full name: Git would resolve a tag of the same name first.
    let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let refname = format!("refs/heads/{short}");
    let tip = run(workspace, &["rev-parse", "--verify", "--quiet", &refname])?;
    let tip = String::from_utf8_lossy(&tip.stdout).trim().to_string();
    // `branch.<name>.mergeOptions` of the user may say `--no-commit` or
    // `--squash`: Git would then report success without a merge commit.
    let args = [
        "merge",
        "--commit",
        "--no-squash",
        ff_mode,
        "-m",
        message,
        &refname,
    ];
    let output = run_as_runtime(workspace, &args)?;
    if output.status.success() {
        return Ok(MergeOutcome::Merged);
    }
    // Ein Merge kann aus zwei Gründen scheitern: einem echten Konflikt (dann
    // stehen die betroffenen Dateien im Status) oder einem harten Git-Fehler
    // (z. B. der Branch existiert nicht). Konfliktdateien unterscheiden die
    // beiden Fälle zuverlässiger als der Exit-Code allein.
    // Someone may have started a merge since the check above: only one of this
    // branch is ours.
    let own_merge = open_merge(workspace).is_some_and(|head| head == tip);
    match conflicted_files(workspace) {
        Ok(files) if own_merge && !files.is_empty() => Ok(MergeOutcome::Conflict),
        _ => {
            let mut message = format!(
                "Merge von '{branch}' fehlgeschlagen: {}",
                shortest_line(&output.stderr)
            );
            if own_merge {
                if let Err(e) = abort_merge(workspace) {
                    message.push_str(&format!(" The merge is still open: {e}"));
                }
            }
            Err(message)
        }
    }
}

/// Whether a merge was started in this working tree and neither committed nor
/// aborted. `false` as well when Git cannot answer: the checks that follow
/// report that. Looks at the file itself: `rev-parse --verify MERGE_HEAD` would
/// also find a branch or tag of that name.
pub fn merge_in_progress(workspace: &str) -> bool {
    open_merge(workspace).is_some()
}

/// The commit an open merge brings in: the content of `MERGE_HEAD`.
fn open_merge(workspace: &str) -> Option<String> {
    let out = run(workspace, &["rev-parse", "--git-path", "MERGE_HEAD"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout);
    let path = std::path::Path::new(workspace).join(path.trim_end_matches(['\r', '\n']));
    let head = std::fs::read_to_string(path).ok()?;
    Some(head.trim().to_string())
}

/// Bricht einen laufenden Merge-Konflikt ab und stellt den Stand vor dem
/// Merge-Versuch wieder her.
pub fn abort_merge(workspace: &str) -> Result<(), String> {
    require_success(
        run(workspace, &["merge", "--abort"])?,
        "Merge-Abbruch fehlgeschlagen",
    )?;
    Ok(())
}

/// The change from `from` to `to` as text: a `--stat` summary, then the
/// patch. For the verifier of a git-isolated item, which does not see the
/// item branch otherwise. External diff drivers and textconv filters are
/// off: the text must come from Git itself, not from a program the
/// repository configures. `--` ends the revisions, so a file named like a
/// branch cannot make them ambiguous.
///
/// Reads at most `max_bytes` (plus one, to notice the cut) of Git's output
/// and then stops Git: a diff of a large generated file must not be held in
/// memory whole, only to be cut afterwards. The flag says whether the text
/// was cut.
pub fn diff(
    workspace: &str,
    from: &str,
    to: &str,
    max_bytes: usize,
) -> Result<(String, bool), String> {
    let args = [
        "-c",
        "diff.relative=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--stat",
        "--patch",
        from,
        to,
        "--",
    ];
    let mut child = agentkit::git_command()
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    let mut text = Vec::new();
    let read = child
        .stdout
        .take()
        .map(|stdout| {
            stdout
                .take(max_bytes as u64 + 1)
                .read_to_end(&mut text)
                .map(|_| ())
        })
        .unwrap_or(Ok(()));
    let cut = text.len() > max_bytes;
    if cut || read.is_err() {
        // Git may still be writing; the rest is not wanted.
        let _ = child.kill();
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    read.map_err(|e| format!("diff {from}..{to} not readable: {e}"))?;
    if cut || output.status.success() {
        text.truncate(max_bytes);
        Ok((String::from_utf8_lossy(&text).into_owned(), cut))
    } else {
        Err(format!(
            "diff {from}..{to} not available: {}",
            shortest_line(&output.stderr)
        ))
    }
}

/// Turns the exit code of a Git command that answers a question (0 yes, 1 no)
/// into a value. Any other code is an error, never a "no".
fn yes_or_no(output: Output, context: &str) -> Result<bool, String> {
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("{context}: {}", shortest_line(&output.stderr))),
    }
}

/// Whether `commit` exists and is reachable from `target`. A commit that Git
/// has pruned is not reachable; only a failing Git command is an error.
fn commit_reachable(workspace: &str, commit: &str, target: &str) -> Result<bool, String> {
    // Journal values must identify actual objects, never revision expressions.
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("Invalid Git commit ID '{commit}'."));
    }
    let context = format!("Cannot check commit '{commit}'");
    let exists = run(
        workspace,
        &["--no-replace-objects", "cat-file", "-e", commit],
    )?;
    if !yes_or_no(exists, &context)? {
        return Ok(false);
    }
    let ancestor = run(
        workspace,
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            commit,
            target,
        ],
    )?;
    yes_or_no(ancestor, &context)
}

/// Whether the local branch `branch` exists and contains `commit`.
pub(crate) fn branch_contains(workspace: &str, branch: &str, commit: &str) -> Result<bool, String> {
    let refname = format!("refs/heads/{branch}");
    let exists = run(workspace, &["show-ref", "--verify", "--quiet", &refname])?;
    if !yes_or_no(exists, &format!("Cannot check branch '{branch}'"))? {
        return Ok(false);
    }
    commit_reachable(workspace, commit, &refname)
}

/// Whether `workspace` holds changes that [`commit_all`] would commit. Unlike
/// [`is_clean`] the answer does not depend on the user's Git settings:
/// untracked files always count (`status.showUntrackedFiles`), and so does a
/// moved submodule, but not a change inside one (`diff.ignoreSubmodules`).
pub(crate) fn has_uncommitted_work(workspace: &str) -> Result<bool, String> {
    let out = require_success(
        run(
            workspace,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=dirty",
                "--",
                ":/",
                ":(exclude).agentkit",
            ],
        )?,
        "cannot read the status of the worktree",
    )?;
    Ok(!out.is_empty())
}

/// Identifies the state of the worktree at `root`: branch, commit and every file
/// that [`commit_all`] would record. Two equal values mean that nothing in it
/// changed. The tree is built in a copy of the index at `temp_index`, so the
/// index and the refs stay as they are.
pub(crate) fn fingerprint(root: &Path, temp_index: &Path) -> Result<String, String> {
    let context = "cannot read the state of the worktree";
    let io = |e: std::io::Error| format!("{context}: {e}");
    let workspace = root.to_string_lossy();
    let branch = current_branch(&workspace)?;
    let head = current_commit(&workspace)?;
    let index = require_success(
        run(&workspace, &["rev-parse", "--git-path", "index"])?,
        context,
    )?;
    let index = root.join(index);
    std::fs::copy(&index, temp_index).map_err(io)?;
    let with_copy = |args: &[&str]| {
        let output = agentkit::git_command()
            .args(args)
            .current_dir(root)
            .env("GIT_INDEX_FILE", temp_index)
            .output()
            .map_err(io)?;
        require_success(output, context)
    };
    // Git re-reads a file that is as new as the index. The copy must not look
    // newer than the original, or a change right after it would go unnoticed.
    let tree = std::fs::metadata(&index)
        .and_then(|meta| meta.modified())
        .and_then(|time| {
            let copy = std::fs::File::options().write(true).open(temp_index)?;
            copy.set_modified(time)
        })
        .map_err(io)
        .and_then(|()| with_copy(&["add", "-A", "--", ".", ":(exclude,glob)**/.agentkit/**"]))
        .and_then(|_| with_copy(&["write-tree"]));
    let _ = std::fs::remove_file(temp_index);
    Ok(format!("{branch} {head} {}", tree?))
}

/// The oldest commit on the first-parent line of `HEAD` that is not contained
/// in any of `bases` and does not merge one of them. `None`: `HEAD` adds no
/// commit of its own. A merge of something else is the item's own work, for
/// example one the agent resolved and left for the runtime to commit.
pub(crate) fn first_own_commit(
    workspace: &str,
    bases: &[String],
) -> Result<Option<String>, String> {
    let outside = |options: &[&str], rev: &str| {
        let mut args = vec!["rev-list"];
        args.extend(options);
        args.extend([rev, "--not"]);
        args.extend(bases.iter().map(String::as_str));
        args.push("--");
        require_success(run(workspace, &args)?, "cannot list the item's commits")
    };
    let commits = outside(&["--first-parent", "--reverse", "--parents"], "HEAD")?;
    for line in commits.lines() {
        let mut ids = line.split_whitespace();
        let Some(commit) = ids.next() else { continue };
        let merged: Vec<&str> = ids.skip(1).collect();
        let mut merges_only_bases = !merged.is_empty();
        for parent in merged {
            merges_only_bases &= outside(&["--max-count=1"], parent)?.is_empty();
        }
        if !merges_only_bases {
            return Ok(Some(commit.to_string()));
        }
    }
    Ok(None)
}

/// The parent of `commit` (`git rev-parse --verify <commit>^1`).
pub fn parent_commit(workspace: &str, commit: &str) -> Result<String, String> {
    let rev = format!("{commit}^1");
    require_success(
        run(workspace, &["rev-parse", "--verify", "--quiet", &rev])?,
        &format!("parent of '{commit}' not found"),
    )
}

/// Dateien mit ungelöstem Merge-Konflikt (`git diff --name-only
/// --diff-filter=U`) — nur während eines laufenden, noch nicht
/// abgebrochenen Konflikts aussagekräftig.
pub fn conflicted_files(workspace: &str) -> Result<Vec<String>, String> {
    let out = require_success(
        run(
            workspace,
            &[WHOLE_REPO, &["diff", "--name-only", "--diff-filter=U"]].concat(),
        )?,
        "Konfliktdateien nicht ermittelbar",
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Test-Fixture: initialisiert `workspace` (muss schon als Verzeichnis
/// existieren) als frisches Git-Repository mit genau einem Commit
/// (`readme.txt`) und gibt dessen Commit-ID zurück — offline und
/// deterministisch, keine globale `user.name`/`user.email`-Konfiguration
/// nötig (siehe [`RUNTIME_GIT_NAME`]/[`RUNTIME_GIT_EMAIL`]).
///
/// Befund 3 des Reviews: exakt diese „lege ein Wegwerf-Repo mit einem Commit
/// an"-Sequenz stand vorher DREIMAL fast identisch ausgeschrieben — hier
/// (`tmp_repo`), in `tests/runner.rs` (`git_repo`) und inline in
/// `tests/cli.rs`. EIN Ort statt drei Kopien (Rule of Three, Guidelines §2/§3).
///
/// `pub`, hinter `cfg(test)` ODER dem Feature `test-support`: Integrationstests
/// unter `tests/` sind eigene Crates und sehen nur die öffentliche API dieses
/// Crates, kein `cfg(test)`-Item aus den Unit-Tests dieses Moduls — eine
/// private Funktion würde sie nicht erreichen. Das Feature ist über eine
/// selbstreferenzierende Dev-Dependency in `Cargo.toml` nur während `cargo
/// test` aktiv, nie im Default-Build (siehe dort für die Begründung, warum
/// das weniger neue Oberfläche schafft als eine dauerhaft öffentliche
/// Test-Hilfsfunktion).
#[cfg(any(test, feature = "test-support"))]
pub fn init_repo_with_commit(workspace: &str) -> String {
    run(workspace, &["init", "--initial-branch=main", "-q"]).expect("git init im Test-Fixture");
    std::fs::write(
        std::path::Path::new(workspace).join("readme.txt"),
        "erste Zeile\n",
    )
    .expect("readme.txt im Test-Fixture schreibbar");
    run(workspace, &["add", "-A"]).expect("git add im Test-Fixture");
    require_success(
        run_as_runtime(workspace, &["commit", "-m", "initial"]).expect("git commit ausführbar"),
        "initial",
    )
    .expect("git commit im Test-Fixture");
    current_commit(workspace).expect("aktueller Commit im Test-Fixture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_repo(name: &str) -> std::path::PathBuf {
        static NR: AtomicUsize = AtomicUsize::new(0);
        let nr = NR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agentkit_work_git_{name}_{}_{nr}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.to_string_lossy().to_string();
        init_repo_with_commit(&ws);
        dir
    }

    #[test]
    fn cleanup_accepts_the_recorded_base_when_a_tag_has_the_same_name() {
        let dir = tmp_repo("cleanup_tag");
        let ws = dir.to_str().unwrap();
        require_success(run(ws, &["tag", "main"]).unwrap(), "tag").unwrap();
        assert_eq!(current_branch(ws).unwrap(), "main");
        let legacy = require_success(
            run(ws, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "legacy name",
        )
        .unwrap();
        assert_eq!(legacy, "heads/main");
        for name in ["main", &legacy] {
            assert_eq!(cleanup_base(ws, name).unwrap().name, "main");
        }
        require_success(
            run(ws, &["branch", "heads/main", "HEAD"]).unwrap(),
            "literal branch",
        )
        .unwrap();
        assert!(cleanup_base(ws, &legacy).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn another_project_cannot_reuse_a_marked_branch() {
        let dir = tmp_repo("branch_owner");
        let ws = dir.to_str().unwrap();
        let branch = "work/demo/W-1";
        let wt = dir.join(".agentkit/worktrees/W-1");
        ensure_project_worktree(ws, &wt, branch, "HEAD", Some(&dir)).unwrap();
        remove_worktree(ws, &wt).unwrap();
        let other = dir.join(".agentkit/other");
        std::fs::create_dir_all(&other).unwrap();
        let err = ensure_project_worktree(ws, &wt, branch, "HEAD", Some(&other)).unwrap_err();
        assert!(err.contains("another project directory"), "{err}");
        assert!(owns_branch(ws, branch, &dir).unwrap());
        assert!(!wt.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_never_uses_a_later_checkout_for_ancestry_or_deletion() {
        let dir = tmp_repo("cleanup_checkout");
        let ws = dir.to_str().unwrap();
        let branch = "work/demo/W-1";
        let wt = dir.join(".agentkit/worktrees/W-1");
        ensure_project_worktree(ws, &wt, branch, "HEAD", Some(&dir)).unwrap();
        std::fs::write(wt.join("later.txt"), "unmerged").unwrap();
        let tip = commit_all(wt.to_str().unwrap(), "later").unwrap().unwrap();
        remove_worktree(ws, &wt).unwrap();
        let base = cleanup_base(ws, "main").unwrap();
        ensure_item_branch(ws, "other", &tip).unwrap();
        assert!(!base.contains(ws, &tip).unwrap());
        let err = delete_merged_branch(ws, &base, branch, &tip, &dir).unwrap_err();
        assert!(err.contains("recorded base"), "{err}");
        // A checkout between the final check and Git starting must also
        // leave this tip alone, even though it is merged into HEAD.
        assert!(delete_against_base(ws, branch, &base.name).is_err());
        assert!(branch_exists(ws, branch).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn frisches_repo_ist_sauber_und_is_repo_erkennt_es() {
        let dir = tmp_repo("clean");
        let ws = dir.to_string_lossy().to_string();
        assert!(is_repo(&ws));
        assert!(is_clean(&ws).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ein_nicht_repo_verzeichnis_wird_erkannt() {
        let dir = std::env::temp_dir().join(format!(
            "agentkit_work_git_kein_repo_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.to_string_lossy().to_string();
        assert!(!is_repo(&ws));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn uncommittete_aenderung_macht_den_arbeitsbaum_unsauber() {
        let dir = tmp_repo("unsauber");
        let ws = dir.to_string_lossy().to_string();
        std::fs::write(dir.join("neu.txt"), "x").unwrap();
        assert!(!is_clean(&ws).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_item_branch_legt_an_und_zweiter_aufruf_wechselt_nur() {
        let dir = tmp_repo("branch");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();
        ensure_item_branch(&ws, "work/demo/W-1", &start).unwrap();
        assert_eq!(current_branch(&ws).unwrap(), "work/demo/W-1");
        checkout(&ws, "main").unwrap();
        // Zweiter Aufruf (Retry-Simulation): der Branch existiert schon,
        // darf also nicht erneut ANGELEGT werden, nur gewechselt.
        ensure_item_branch(&ws, "work/demo/W-1", &start).unwrap();
        assert_eq!(current_branch(&ws).unwrap(), "work/demo/W-1");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Der Worktree liegt dort, wo ihn der Runner anlegt: unter `.agentkit`
    /// INNERHALB des Haupt-Arbeitsbaums. Der Test hält fest, dass der
    /// Haupt-Arbeitsbaum dabei sauber bleibt und beide Bäume unabhängig sind.
    #[test]
    fn worktree_unter_agentkit_laesst_den_hauptbaum_sauber_und_unberuehrt() {
        let dir = tmp_repo("worktree");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();
        let wt = dir.join(".agentkit").join("worktrees").join("W-1");
        let wt_str = wt.to_string_lossy().to_string();

        ensure_worktree(&ws, &wt, "work/demo/W-1", &start).unwrap();
        assert_eq!(current_branch(&wt_str).unwrap(), "work/demo/W-1");
        assert_eq!(current_branch(&ws).unwrap(), "main");
        assert!(is_clean(&ws).unwrap(), "Hauptbaum bleibt sauber");

        std::fs::write(wt.join("neu.txt"), "im worktree").unwrap();
        assert!(commit_all(&wt_str, "W-1").unwrap().is_some());
        assert!(
            !dir.join("neu.txt").exists(),
            "Hauptbaum sieht die Datei nicht"
        );
        assert!(is_clean(&ws).unwrap());

        remove_worktree(&ws, &wt).unwrap();
        assert!(!wt.exists());
        assert!(
            branch_exists(&ws, "work/demo/W-1").unwrap(),
            "Branch bleibt"
        );
        assert_eq!(
            merge(&ws, "work/demo/W-1", "merge W-1").unwrap(),
            MergeOutcome::Merged
        );
        assert!(dir.join("neu.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_worktree_verwirft_reste_und_behaelt_den_letzten_commit() {
        let dir = tmp_repo("worktree_retry");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();
        let wt = dir.join(".agentkit").join("worktrees").join("W-1");
        let wt_str = wt.to_string_lossy().to_string();

        ensure_worktree(&ws, &wt, "work/demo/W-1", &start).unwrap();
        std::fs::write(wt.join("fertig.txt"), "committet").unwrap();
        commit_all(&wt_str, "W-1").unwrap();
        std::fs::write(wt.join("rest.txt"), "uncommittet").unwrap();

        ensure_worktree(&ws, &wt, "work/demo/W-1", &start).unwrap();
        assert!(wt.join("fertig.txt").exists());
        assert!(!wt.join("rest.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ensure_worktree_legt_nach_geloeschtem_verzeichnis_neu_an() {
        let dir = tmp_repo("worktree_weg");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();
        let wt = dir.join(".agentkit").join("worktrees").join("W-1");

        ensure_worktree(&ws, &wt, "work/demo/W-1", &start).unwrap();
        // Ohne `prune` hielte Git den Branch weiter für ausgecheckt.
        std::fs::remove_dir_all(&wt).unwrap();
        ensure_worktree(&ws, &wt, "work/demo/W-1", &start).unwrap();
        assert_eq!(
            current_branch(&wt.to_string_lossy()).unwrap(),
            "work/demo/W-1"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn workspace_prefix_ist_leer_an_der_wurzel_und_nennt_den_unterordner() {
        let dir = tmp_repo("prefix");
        let ws = dir.to_string_lossy().to_string();
        assert_eq!(workspace_prefix(&ws).unwrap(), "");
        std::fs::create_dir_all(dir.join("a").join("b")).unwrap();
        let sub = dir.join("a").join("b").to_string_lossy().to_string();
        assert_eq!(workspace_prefix(&sub).unwrap(), "a/b");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_all_erzeugt_commit_bei_aenderung_und_none_ohne_aenderung() {
        let dir = tmp_repo("commit");
        let ws = dir.to_string_lossy().to_string();
        assert_eq!(commit_all(&ws, "nichts geändert").unwrap(), None);

        std::fs::write(dir.join("neu.txt"), "inhalt").unwrap();
        let commit = commit_all(&ws, "neue datei").unwrap();
        assert!(commit.is_some());
        assert_eq!(current_commit(&ws).unwrap(), commit.unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_all_laesst_agentkit_verzeichnis_unangetastet() {
        let dir = tmp_repo("agentkit_ausschluss");
        let ws = dir.to_string_lossy().to_string();
        std::fs::create_dir_all(dir.join(".agentkit").join("work")).unwrap();
        std::fs::write(
            dir.join(".agentkit").join("work").join("work.jsonl"),
            "sollte nie committet werden\n",
        )
        .unwrap();
        std::fs::write(dir.join("code.txt"), "echte aenderung").unwrap();
        commit_all(&ws, "commit ohne .agentkit").unwrap();
        let tracked = require_success(
            run(&ws, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap(),
            "ls-tree",
        )
        .unwrap();
        assert!(!tracked.contains(".agentkit"), "{tracked}");
        assert!(tracked.contains("code.txt"), "{tracked}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn zwei_nicht_ueberlappende_branches_mergen_konfliktfrei() {
        let dir = tmp_repo("merge_ok");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();

        ensure_item_branch(&ws, "work/demo/W-1", &start).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        commit_all(&ws, "W-1").unwrap();
        checkout(&ws, "main").unwrap();

        ensure_item_branch(&ws, "work/demo/W-2", &start).unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        commit_all(&ws, "W-2").unwrap();
        checkout(&ws, "main").unwrap();

        assert_eq!(
            merge(&ws, "work/demo/W-1", "merge W-1").unwrap(),
            MergeOutcome::Merged
        );
        assert_eq!(
            merge(&ws, "work/demo/W-2", "merge W-2").unwrap(),
            MergeOutcome::Merged
        );
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());
        assert!(is_clean(&ws).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn zwei_branches_mit_gleicher_zeile_erzeugen_konflikt_und_abort_stellt_sauberen_stand_wieder_her(
    ) {
        let dir = tmp_repo("merge_konflikt");
        let ws = dir.to_string_lossy().to_string();
        let start = current_commit(&ws).unwrap();

        ensure_item_branch(&ws, "work/demo/W-1", &start).unwrap();
        std::fs::write(dir.join("readme.txt"), "geaendert von W-1\n").unwrap();
        commit_all(&ws, "W-1").unwrap();
        checkout(&ws, "main").unwrap();

        ensure_item_branch(&ws, "work/demo/W-2", &start).unwrap();
        std::fs::write(dir.join("readme.txt"), "geaendert von W-2\n").unwrap();
        commit_all(&ws, "W-2").unwrap();
        checkout(&ws, "main").unwrap();

        assert_eq!(
            merge(&ws, "work/demo/W-1", "merge W-1").unwrap(),
            MergeOutcome::Merged
        );
        let outcome = merge(&ws, "work/demo/W-2", "merge W-2").unwrap();
        assert_eq!(outcome, MergeOutcome::Conflict);
        let files = conflicted_files(&ws).unwrap();
        assert_eq!(files, vec!["readme.txt".to_string()]);

        abort_merge(&ws).unwrap();
        assert!(is_clean(&ws).unwrap(), "nach dem Abbruch sauber");
        assert_eq!(current_branch(&ws).unwrap(), "main");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #305: `diff` stops reading at the cap and says so; under the cap the
    /// whole text comes back uncut.
    #[test]
    fn diff_is_read_only_up_to_the_cap() {
        let dir = tmp_repo("diff_cap");
        let ws = dir.to_string_lossy().to_string();
        let base = current_commit(&ws).unwrap();
        std::fs::write(
            dir.join("big.txt"),
            "a line of a large file\n".repeat(20_000),
        )
        .unwrap();
        commit_all(&ws, "big").unwrap().expect("commit");
        let (text, cut) = diff(&ws, &base, "HEAD", 1000).unwrap();
        assert!(cut);
        assert!(text.len() <= 1000, "{}", text.len());
        assert!(text.contains("big.txt"), "{text}");
        let (whole, cut) = diff(&ws, &base, "HEAD", 10_000_000).unwrap();
        assert!(!cut);
        assert!(whole.len() > 400_000, "{}", whole.len());
        assert!(diff(&ws, &base, "refs/heads/no-such-branch", 1000).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
