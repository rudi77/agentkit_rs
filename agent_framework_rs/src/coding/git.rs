//! Git calls of the tools: hardened against configuration in the repository,
//! read-only and limited in time and size.

use super::*;

/// Deadline of every git child of the coding tools.
pub(super) const GIT_TIMEOUT_SECS: u64 = 30;

/// Variables that point Git at another repository, index or object store
/// (`git rev-parse --local-env-vars` without the configuration ones). A Git
/// hook that starts the agent passes them on; they win over `-C`, so Git would
/// answer for another repository than the one asked about.
pub(super) const GIT_LOCATION_VARS: &[&str] = &[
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
pub(super) const IGNORE_DIRTY_SUBMODULES: &str = "--ignore-submodules=dirty";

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
pub(super) fn hardened_git(repo: &Path) -> Command {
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
pub(super) const GIT_CONFIG_FILE_VARS: &[&str] =
    &["GIT_CONFIG", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"];

/// Variables that move the directory of the user's Git configuration (`APPDATA`:
/// Git for Windows). Without them Git uses the default place below the home
/// directory. `HOME` is not one of them: a workspace that is or contains the
/// home directory is legitimate, and without it the user's `safe.directory`
/// would be gone. A configuration these variables move into such a workspace is
/// not read.
pub(super) const GIT_CONFIG_DIR_VARS: &[&str] = &["XDG_CONFIG_HOME", "APPDATA"];

/// Does the content of `workspace` (canonical) decide what is in `dir`? True for
/// a relative path (it depends on the directory Git runs in), for one that leads
/// through the workspace and for a link into it.
pub(super) fn provided_by(workspace: &Path, dir: &Path) -> bool {
    !dir.is_absolute()
        || dir
            .ancestors()
            .any(|a| kanonisch(a).is_some_and(|real| real.starts_with(workspace)))
}

/// The value of `GIT_ALLOW_PROTOCOL` that allows no transport. Git has no word
/// for "none": every entry of the list, the empty one included, is a transport
/// name. So the only entry is a name nobody can know beforehand.
pub(super) fn no_transport() -> &'static str {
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
pub(super) fn in_bare_repository(dir: &Path) -> bool {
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
pub(super) fn filter_overrides(listing: &[u8]) -> Result<Vec<String>, String> {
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

/// The most a [`CodingTools::git_answer`] may return. A list of a million paths
/// fits; the limit only protects the memory.
pub(super) const GIT_QUERY_BYTES: usize = 256 * 1024 * 1024;
impl CodingTools {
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
    pub(super) fn git(&self, dir: &str, args: &[&str]) -> Result<String, String> {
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
    pub(super) fn git_output(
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
    pub(super) fn repository_filters_off(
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
    pub(super) fn git_arg(value: &str) -> Result<&str, String> {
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
}
