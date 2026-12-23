//! A working copy for each writing member, so that several members can change
//! files at the same time without overwriting each other's work.
//!
//! Each copy is a detached Git worktree outside the workspace, made from a
//! snapshot of the workspace as it is, uncommitted and untracked files
//! included. At the end each member's changes are applied to the workspace,
//! uncommitted, as if the member had written there. Changes that do not fit
//! any more are never forced: they stay on a branch and the caller is told.
//!
//! Git runs here without an approval, so the repository's own configuration
//! must not start programs: hooks and content filters are off. Every copy
//! therefore holds the plain bytes of the workspace.

use crate::message::AgentId;
use agentkit::coding::CodingTools;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

/// Files listed per member in the report.
const LISTED_FILES: usize = 50;

struct Git {
    dir: PathBuf,
    config: Vec<String>,
}

impl Git {
    fn new(dir: &Path) -> Result<Self, String> {
        let mut git = Git {
            dir: dir.to_path_buf(),
            config: ["core.hooksPath=/dev/null", "core.fsmonitor=false"]
                .map(String::from)
                .to_vec(),
        };
        let filters = git
            .run(&["config", "--name-only", "-z", "--get-regexp", r"^filter\."])
            .unwrap_or_default();
        let drivers: BTreeSet<&str> = filters
            .split('\0')
            .filter_map(|key| key.strip_prefix("filter.")?.rsplit_once('.'))
            .map(|(driver, _)| driver)
            .collect();
        for driver in drivers {
            // `-c` ends the key at the first `=`, so it could not be turned off.
            if driver.contains('=') {
                return Err(format!("unsupported Git filter '{driver}'"));
            }
            for off in ["clean=", "smudge=", "process=", "required=false"] {
                git.config.push(format!("filter.{driver}.{off}"));
            }
        }
        Ok(git)
    }

    fn at(&self, dir: &Path) -> Git {
        Git {
            dir: dir.to_path_buf(),
            config: self.config.clone(),
        }
    }

    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, String> {
        let out = self.output(args, None, &[])?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    fn output<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        index: Option<&Path>,
        stdin: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut cmd = agentkit::git_command();
        cmd.arg("-C").arg(&self.dir);
        for setting in &self.config {
            cmd.arg("-c").arg(setting);
        }
        cmd.args(args)
            // `commit-tree` needs an identity; a fresh machine has none.
            .env("GIT_AUTHOR_NAME", "agentkit-swarm")
            .env("GIT_AUTHOR_EMAIL", "agentkit-swarm@localhost")
            .env("GIT_COMMITTER_NAME", "agentkit-swarm")
            .env("GIT_COMMITTER_EMAIL", "agentkit-swarm@localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let failed = |e: std::io::Error| format!("git could not run: {e}");
        let mut child = cmd.spawn().map_err(failed)?;
        // `git apply` reads its whole input before it writes anything, so
        // this cannot block on a full output pipe. A write error shows up
        // as a failed command.
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(stdin);
        }
        let out = child.wait_with_output().map_err(failed)?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let text = String::from_utf8_lossy(&out.stderr);
        let line = text.lines().find(|l| !l.trim().is_empty());
        Err(agentkit::one_line(line.unwrap_or("git failed"), 200))
    }

    /// Commits everything in this work tree (without ignored files) through
    /// an index of its own, so the user's index stays untouched.
    fn snapshot(&self, index: &Path, parent: Option<&str>) -> Result<String, String> {
        if let Some(parent) = parent {
            self.output(&["read-tree", parent], Some(index), &[])?;
        }
        self.output(&["add", "-A", "--", ":/"], Some(index), &[])?;
        let tree = self.output(&["write-tree"], Some(index), &[])?;
        let tree = String::from_utf8_lossy(&tree).trim().to_string();
        let mut args = vec!["commit-tree", &tree, "-m", "agentkit swarm: working copy"];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        self.run(&args)
    }
}

struct Copy {
    member: AgentId,
    /// Root of the worktree; the workspace may be a directory further down.
    root: PathBuf,
    coding: CodingTools,
}

/// The working copies of one swarm; dropping them removes the worktrees.
pub(crate) struct WorkingCopies {
    git: Git,
    /// Private directory with the worktrees and the temporary indexes.
    base: PathBuf,
    name: String,
    snapshot: String,
    /// Path of the workspace below the repository's root, `""` or `dir/`.
    prefix: String,
    copies: Vec<Copy>,
}

impl WorkingCopies {
    pub fn create(coding: &CodingTools, members: &[AgentId]) -> Result<Self, String> {
        let git = Git::new(coding.workspace())?;
        let top = git
            .run(&["rev-parse", "--show-toplevel"])
            .map_err(|e| format!("the workspace is not in a Git work tree ({e})"))?;
        let prefix = git.run(&["rev-parse", "--show-prefix"])?;
        let head = git.run(&["rev-parse", "--verify", "--quiet", "HEAD"]).ok();

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let name = format!(
            "{now}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let base = std::env::temp_dir().join(format!("agentkit-swarm-{name}"));
        create_private_dir(&base).map_err(|e| format!("{}: {e}", base.display()))?;

        // From here on `Drop` cleans up, also after an error.
        let mut copies = WorkingCopies {
            git: git.at(Path::new(&top)),
            base,
            name,
            snapshot: String::new(),
            prefix,
            copies: Vec::new(),
        };
        copies.snapshot = copies
            .git
            .snapshot(&copies.base.join("index"), head.as_deref())?;
        for (i, member) in members.iter().enumerate() {
            // Numbered: a member ID need not be a valid file name.
            let root = copies.base.join(format!("copy-{}", i + 1));
            let args = ["worktree", "add", "--quiet", "--detach"].map(OsStr::new);
            let target = [root.as_os_str(), OsStr::new(&copies.snapshot)];
            copies.git.run(&[&args[..], &target[..]].concat())?;
            let workspace = root.join(&copies.prefix);
            copies.copies.push(Copy {
                member: member.clone(),
                coding: coding.in_workspace(&workspace),
                root,
            });
        }
        Ok(copies)
    }

    pub fn coding(&self, member: &str) -> Option<&CodingTools> {
        self.copies
            .iter()
            .find(|c| c.member == member)
            .map(|c| &c.coding)
    }

    /// Applies the members' changes to the workspace, in member order, and
    /// reports what happened to each. Call it once no member runs any more.
    pub fn merge(&self) -> Value {
        self.copies
            .iter()
            .map(|copy| self.merge_one(copy))
            .collect()
    }

    fn merge_one(&self, copy: &Copy) -> Value {
        let work = self.git.at(&copy.root);
        let index = self.base.join("merge-index");
        std::fs::remove_file(&index).ok();
        let changed = work
            .snapshot(&index, Some(&self.snapshot))
            .and_then(|commit| {
                let files = work.output(
                    &["diff", "--name-only", "-z", &self.snapshot, &commit],
                    None,
                    &[],
                )?;
                let files: Vec<String> = String::from_utf8_lossy(&files)
                    .split('\0')
                    .filter(|f| !f.is_empty())
                    .map(String::from)
                    .collect();
                Ok((commit, files))
            });
        let (commit, files) = match changed {
            Ok(changed) => changed,
            // Nothing to put on a branch: leave the copy itself.
            Err(e) => {
                return json!({
                    "member": copy.member,
                    "status": "not_merged",
                    "reason": e,
                    "kept_in": self.keep(copy),
                })
            }
        };
        if files.is_empty() {
            return json!({"member": copy.member, "status": "unchanged"});
        }
        let mut report = json!({
            "member": copy.member,
            "status": "merged",
            "files": files.iter().take(LISTED_FILES).collect::<Vec<_>>(),
            "file_count": files.len(),
        });
        if let Err(reason) = self.apply(&commit, &files) {
            report["status"] = json!("not_merged");
            report["reason"] = json!(reason);
            let branch = format!("agentkit-swarm/{}/{}", self.name, branch_part(copy));
            match self.git.run(&["branch", "--no-track", &branch, &commit]) {
                Ok(_) => report["branch"] = json!(branch),
                Err(_) => report["kept_in"] = self.keep(copy),
            }
        }
        report
    }

    fn apply(&self, commit: &str, files: &[String]) -> Result<(), String> {
        if let Some(file) = files.iter().find(|f| !f.starts_with(&self.prefix)) {
            return Err(format!("'{file}' lies outside the workspace"));
        }
        let args = [
            "diff",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &self.snapshot,
            commit,
        ];
        let patch = self.git.output(&args, None, &[])?;
        // Without `--reject` it applies everything or nothing.
        self.git
            .output(&["apply", "--whitespace=nowarn", "-"], None, &patch)
            .map(|_| ())
    }

    /// Moves a copy that could not be read out of the directory `Drop` removes.
    fn keep(&self, copy: &Copy) -> Value {
        let target = self.base.with_extension(branch_part(copy));
        let args = ["worktree", "move"].map(OsStr::new);
        let paths = [copy.root.as_os_str(), target.as_os_str()];
        match self.git.run(&[&args[..], &paths[..]].concat()) {
            Ok(_) => json!(target.display().to_string()),
            Err(_) => Value::Null,
        }
    }
}

impl Drop for WorkingCopies {
    fn drop(&mut self) {
        for copy in self.copies.iter().filter(|c| c.root.exists()) {
            let args = ["worktree", "remove", "--force"].map(OsStr::new);
            let _ = self
                .git
                .run(&[&args[..], &[copy.root.as_os_str()]].concat());
        }
        std::fs::remove_dir_all(&self.base).ok();
    }
}

/// The member's number and ID as part of a branch or directory name.
fn branch_part(copy: &Copy) -> String {
    let id: String = copy
        .member
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    let number = copy.root.file_name().unwrap_or_default().to_string_lossy();
    format!("{number}-{id}")
}

/// The copies hold the user's files, so on a shared machine nobody else may
/// read them. Fails if the directory exists.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Repo {
            let dir =
                std::env::temp_dir().join(format!("agentkit_copies_{name}_{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let repo = Repo(dir);
            repo.git(&["init", "-q"]);
            repo.write("a.txt", "one\n");
            repo.write("sub/b.txt", "two\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", "start"]);
            repo
        }
        fn git(&self, args: &[&str]) -> String {
            Git::new(&self.0).unwrap().run(args).unwrap()
        }
        fn write(&self, file: &str, text: &str) {
            std::fs::write(self.0.join(file), text).unwrap();
        }
        fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.0.join(file)).unwrap()
        }
        fn copies(&self, dir: &str) -> WorkingCopies {
            let coding = CodingTools::new(self.0.join(dir).to_str().unwrap(), false);
            WorkingCopies::create(&coding, &["x/1".into(), "y".into()]).unwrap()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn write(copies: &WorkingCopies, member: &str, file: &str, text: &str) {
        let dir = copies.coding(member).unwrap().workspace();
        std::fs::write(dir.join(file), text).unwrap();
    }

    #[test]
    fn copies_start_from_the_uncommitted_state_and_merge_uncommitted() {
        let repo = Repo::new("merge");
        repo.write("a.txt", "one changed\n");
        repo.write("new.txt", "untracked\n");
        let head = repo.git(&["rev-parse", "HEAD"]);
        let copies = repo.copies("");
        for file in ["a.txt", "new.txt"] {
            let copy = copies.coding("y").unwrap().workspace().join(file);
            assert_eq!(std::fs::read_to_string(copy).unwrap(), repo.read(file));
        }
        write(&copies, "x/1", "a.txt", "from x\n");
        write(&copies, "y", "sub/c.txt", "from y\n");
        assert_eq!(repo.read("a.txt"), "one changed\n", "isolated until merge");

        let report = copies.merge();
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        drop(copies);
        assert_eq!(repo.read("a.txt"), "from x\n");
        assert_eq!(repo.read("sub/c.txt"), "from y\n");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), head);
        assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
        assert_eq!(repo.git(&["worktree", "list"]).lines().count(), 1);
        assert_eq!(repo.git(&["branch", "--list", "agentkit-swarm/*"]), "");
    }

    #[test]
    fn a_conflict_keeps_the_later_work_on_a_branch() {
        let repo = Repo::new("conflict");
        let copies = repo.copies("");
        write(&copies, "x/1", "a.txt", "from x\n");
        write(&copies, "y", "a.txt", "from y\n");
        write(&copies, "y", "only-y.txt", "y\n");
        let report = copies.merge();
        drop(copies);
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "not_merged", "{report}");
        assert_eq!(repo.read("a.txt"), "from x\n");
        assert!(!repo.0.join("only-y.txt").exists(), "all or nothing");
        let kept = format!("{}:a.txt", report[1]["branch"].as_str().unwrap());
        assert_eq!(repo.git(&["show", &kept]), "from y");
    }

    #[test]
    fn a_workspace_below_the_repository_root_works() {
        let repo = Repo::new("prefix");
        let copies = repo.copies("sub");
        write(&copies, "x/1", "b.txt", "changed\n");
        write(&copies, "y", "../a.txt", "escaped\n");
        let report = copies.merge();
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "not_merged", "{report}");
        assert_eq!(repo.read("sub/b.txt"), "changed\n");
        assert_eq!(repo.read("a.txt"), "one\n");
    }

    #[cfg(unix)]
    #[test]
    fn hooks_and_filters_of_the_repository_do_not_run() {
        use std::os::unix::fs::PermissionsExt;
        let repo = Repo::new("untrusted");
        let marker = repo.0.join("ran");
        let touch = format!("touch '{}'; cat", marker.display());
        let hook = repo.0.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\n{touch} </dev/null\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        repo.write(".gitattributes", "*.txt filter=evil\n");
        repo.git(&["config", "filter.evil.clean", &touch]);
        repo.git(&["config", "filter.evil.smudge", &touch]);
        let copies = repo.copies("");
        write(&copies, "y", "a.txt", "from y\n");
        let report = copies.merge();
        assert_eq!(report[1]["status"], "merged", "{report}");
        drop(copies);
        assert!(!marker.exists());
        assert_eq!(repo.read("a.txt"), "from y\n");
    }

    #[test]
    fn outside_a_repository_it_is_an_error() {
        let dir = std::env::temp_dir().join(format!("agentkit_copies_no_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let coding = CodingTools::new(dir.to_str().unwrap(), false);
        assert!(WorkingCopies::create(&coding, &["x".into()]).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
