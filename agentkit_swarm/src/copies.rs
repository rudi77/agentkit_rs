//! A working copy for each writing member, so that several members can change
//! files at the same time without overwriting each other's work.
//!
//! Each copy is a plain directory outside the workspace with the files of the
//! repository as they are, uncommitted and untracked ones included, ignored
//! ones not. At the end each member's changes are applied to the workspace,
//! uncommitted, as if the member had written there. Changes that do not fit
//! any more are never forced: the copy stays and the caller is told where.
//!
//! No Git worktrees on purpose. Git would read contents through the filters of
//! a repository that nobody checked, and through a `.git` entry in the copy
//! that its member can replace. Here Git only lists names, always through the
//! repository of the workspace, and nothing is written into that repository.

use crate::message::AgentId;
use agentkit::coding::CodingTools;
use agentkit::RunHandle;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Names listed per member in the report.
const LISTED_FILES: usize = 15;

/// Which repository says what is ignored in the directory `top`. A copy has no
/// `.git` of its own, so for a nested swarm it is passed on.
#[derive(Clone)]
pub(crate) struct Repo {
    git_dir: PathBuf,
    /// Root of the files, in the repository or in a copy of it.
    top: PathBuf,
    /// The workspace below `top`, possibly empty.
    prefix: PathBuf,
}

impl Repo {
    fn of_workspace(coding: &CodingTools) -> Result<Repo, String> {
        let ws = coding.workspace();
        let ask = |what: &str| {
            let out = coding.git_query(ws, &["rev-parse", what])?;
            let line = out.strip_suffix(b"\n").unwrap_or(&out);
            Ok::<_, String>(path_of(line.strip_suffix(b"\r").unwrap_or(line)))
        };
        let top = ask("--show-toplevel")
            .map_err(|e| format!("the workspace is not in a Git work tree ({e})"))?;
        if coding
            .git_query(ws, &["check-ignore", "-q", "--no-index", "."])
            .is_ok()
        {
            return Err("Git ignores the workspace".to_string());
        }
        Ok(Repo {
            git_dir: ask("--absolute-git-dir")?,
            top,
            prefix: ask("--show-prefix")?,
        })
    }

    /// `git ls-files` for the files below `top`; paths relative to it.
    fn list(&self, coding: &CodingTools, options: &[&str]) -> Result<Vec<PathBuf>, String> {
        let option = |name: &str, dir: &Path| {
            let mut option = OsString::from(name);
            option.push(dir);
            option
        };
        let mut args = vec![
            option("--git-dir=", &self.git_dir),
            option("--work-tree=", &self.top),
        ];
        args.extend(["ls-files", "-z", "--exclude-standard"].map(OsString::from));
        args.extend(options.iter().map(OsString::from));
        let out = coding.git_query(&self.top, &args)?;
        Ok(out
            .split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .map(path_of)
            .collect())
    }
}

fn path_of(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    let name = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes);
    #[cfg(not(unix))]
    let name = String::from_utf8_lossy(bytes).into_owned();
    PathBuf::from(name)
}

struct Copy {
    member: AgentId,
    repo: Repo,
    coding: CodingTools,
    /// Set when changes in it did not reach the workspace.
    keep: Cell<bool>,
}

/// The working copies of one swarm; dropping them removes all that are merged.
pub(crate) struct WorkingCopies {
    coding: CodingTools,
    repo: Repo,
    /// Private directory with the copies and `start`.
    base: PathBuf,
    /// The files every copy began with, relative to the root.
    files: BTreeSet<PathBuf>,
    copies: Vec<Copy>,
}

/// What a change does to one file of the workspace.
enum Step {
    /// Take the member's version.
    Take,
    /// Both sides changed the text in different places.
    Text(Vec<u8>, fs::Permissions),
    Delete,
}

impl WorkingCopies {
    /// `repo` is given if the workspace itself is a copy.
    pub fn create(
        coding: &CodingTools,
        members: &[AgentId],
        repo: Option<Repo>,
    ) -> Result<Self, String> {
        let repo = match repo {
            Some(repo) => repo,
            None => Repo::of_workspace(coding)?,
        };
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let base = std::env::temp_dir().join(format!(
            "agentkit-swarm-{now}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        create_private_dir(&base).map_err(|e| format!("{}: {e}", base.display()))?;

        // From here on `Drop` cleans up, also after an error.
        let mut copies = WorkingCopies {
            // A stop ends the members, but what they wrote is still merged.
            coding: coding.clone().with_run_handle(RunHandle::new()),
            files: BTreeSet::new(),
            copies: Vec::new(),
            base,
            repo,
        };
        let failed = |file: &Path, e: io::Error| format!("{}: {e}", file.display());
        let start = copies.start();
        for file in copies
            .repo
            .list(coding, &["--cached", "--others"])?
            .into_iter()
            .collect::<BTreeSet<_>>()
        {
            // Skips deleted files, submodules and nested repositories.
            let target = start.join(&file);
            if copy_file(&copies.repo.top, &file, &target).map_err(|e| failed(&file, e))? {
                copies.files.insert(file);
            }
        }
        for (i, member) in members.iter().enumerate() {
            // Numbered: a member ID need not be a valid file name.
            let top = copies.base.join(format!("copy-{}", i + 1));
            // The workspace may be an empty directory, which Git does not list.
            let workspace = top.join(&copies.repo.prefix);
            fs::create_dir_all(&workspace).map_err(|e| failed(&workspace, e))?;
            for file in &copies.files {
                copy_file(&start, file, &top.join(file)).map_err(|e| failed(file, e))?;
            }
            copies.copies.push(Copy {
                member: member.clone(),
                coding: coding.in_workspace(&workspace),
                repo: Repo {
                    top,
                    ..copies.repo.clone()
                },
                keep: Cell::new(false),
            });
        }
        Ok(copies)
    }

    /// The common starting point of all copies.
    fn start(&self) -> PathBuf {
        self.base.join("start")
    }

    fn copy(&self, member: &str) -> Option<&Copy> {
        self.copies.iter().find(|c| c.member == member)
    }

    pub fn coding(&self, member: &str) -> Option<&CodingTools> {
        self.copy(member).map(|c| &c.coding)
    }

    pub fn repo(&self, member: &str) -> Option<&Repo> {
        self.copy(member).map(|c| &c.repo)
    }

    /// Applies the members' changes to the workspace, in member order, and
    /// reports what happened to each. Call it once no member runs any more.
    /// Their background shells end first, so that the copies are final.
    pub fn merge(&self) -> Value {
        let stopped: Vec<_> = self
            .copies
            .iter()
            .map(|copy| copy.coding.stop_background_shells())
            .collect();
        self.copies
            .iter()
            .zip(stopped)
            .map(|(copy, stopped)| {
                let mut report = json!({"member": copy.member, "status": "unchanged"});
                if !stopped.is_empty() {
                    report["stopped_shells"] = json!(stopped);
                }
                if let Err(reason) = self.merge_one(copy, &mut report) {
                    copy.keep.set(true);
                    report["status"] = json!("not_merged");
                    report["reason"] = json!(reason);
                    report["kept_in"] = json!(copy.repo.top.display().to_string());
                }
                report
            })
            .collect()
    }

    fn merge_one(&self, copy: &Copy, report: &mut Value) -> Result<(), String> {
        let (files, left_out) = self.files_of(copy)?;
        if !left_out.is_empty() {
            report["left_out"] = listed(&left_out);
            report["left_out_count"] = json!(left_out.len());
        }
        let start = self.start();
        let mut changed = Vec::new();
        for file in self.files.union(&files) {
            if !same(&start, &copy.repo.top, file).map_err(|e| e.to_string())? {
                changed.push(file.clone());
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        report["files"] = listed(&changed);
        report["file_count"] = json!(changed.len());

        // A file that became a directory, or the reverse, is a deletion and an
        // addition: what the same change deletes does not block it.
        let mut deleted = BTreeSet::new();
        for file in &changed {
            if find(&copy.repo.top, file)
                .map_err(|e| e.to_string())?
                .is_none_or(|meta| meta.is_dir())
            {
                deleted.insert(file.clone());
            }
        }
        // All or nothing: every file is checked before the first is written.
        let mut steps = Vec::new();
        let mut conflicts = Vec::new();
        for file in &changed {
            match self.step(copy, file, &deleted) {
                Ok(step) => steps.extend(step.map(|step| (file, matches!(step, Step::Delete)))),
                Err(reason) => conflicts.push(format!("{}: {reason}", file.display())),
            }
        }
        if !conflicts.is_empty() {
            conflicts.truncate(LISTED_FILES);
            return Err(conflicts.join("; "));
        }
        steps.sort_by_key(|(_, delete)| !delete);
        for (done, (file, _)) in steps.iter().enumerate() {
            // Checked again: the user may have saved the file just now. The
            // deletions come first, so nothing is left to overlook here.
            let step = self.step(copy, file, &BTreeSet::new());
            let written = step.and_then(|step| match step {
                Some(step) => self.write(copy, file, &step).map_err(|e| e.to_string()),
                None => Ok(()),
            });
            written.map_err(|e| {
                format!(
                    "stopped at {}: {e}; {done} of {} files are already in the workspace",
                    file.display(),
                    steps.len()
                )
            })?;
        }
        report["status"] = json!("merged");
        Ok(())
    }

    /// The files of a copy, and what is not taken over: ignored files and the
    /// history of repositories the member created.
    fn files_of(&self, copy: &Copy) -> Result<(BTreeSet<PathBuf>, Vec<PathBuf>), String> {
        let mut aside = Vec::new();
        let listed = self.list_with_nested(copy, &mut aside);
        // Back in place, also after an error: the copy may be kept.
        for (git, parked) in aside.iter().rev() {
            fs::rename(parked, copy.repo.top.join(git))
                .map_err(|e| format!("{}: {e}", git.display()))?;
        }
        let (files, ignored) = listed?;
        // Git does not look into the directory of a submodule. The copy began
        // without its files, so all of them are the member's.
        let mut all = BTreeSet::new();
        for file in files {
            // A tracked file that became a directory: Git lists what is in it,
            // without the ignored files.
            let was = find(&self.start(), &file).map_err(|e| e.to_string())?;
            let is = find(&copy.repo.top, &file).map_err(|e| e.to_string())?;
            if was.is_some_and(|m| !m.is_dir()) && is.is_some_and(|m| m.is_dir()) {
                continue;
            }
            walk(&copy.repo.top, file, &mut all).map_err(|e| e.to_string())?;
        }
        let mut left_out: Vec<PathBuf> = aside.into_iter().map(|(git, _)| git).collect();
        // Git never names the one at the top.
        let root = PathBuf::from(".git");
        if find(&copy.repo.top, &root).is_ok_and(|meta| meta.is_some()) {
            left_out.push(root);
        }
        left_out.extend(ignored);
        Ok((all, left_out))
    }

    /// Lists the files and the ignored ones. Git shows a nested repository as
    /// one entry; while its `.git` is parked in `base`, it is a directory like
    /// any other. `aside` gets what was moved, and where.
    fn list_with_nested(
        &self,
        copy: &Copy,
        aside: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(BTreeSet<PathBuf>, Vec<PathBuf>), String> {
        let top = &copy.repo.top;
        loop {
            let files = copy.repo.list(&self.coding, &["--cached", "--others"])?;
            let before = aside.len();
            for dir in &files {
                let git = dir.join(".git");
                // Never through a link: that would be somebody else's.
                if find(top, &git).map_err(|e| e.to_string())?.is_none() {
                    continue;
                }
                let parked = self.base.join(format!("git-{}", aside.len()));
                fs::rename(top.join(&git), &parked)
                    .map_err(|e| format!("{}: {e}", git.display()))?;
                aside.push((git, parked));
            }
            if aside.len() == before {
                let ignored = ["--others", "--ignored", "--directory"];
                return Ok((
                    files.into_iter().collect(),
                    copy.repo.list(&self.coding, &ignored)?,
                ));
            }
        }
    }

    /// What to do with a changed file, `None` if the workspace has the same
    /// change already. An error is a conflict. `deleted`: files that will be
    /// gone from the workspace before this one is written.
    fn step(
        &self,
        copy: &Copy,
        file: &Path,
        deleted: &BTreeSet<PathBuf>,
    ) -> Result<Option<Step>, String> {
        if !file.starts_with(&self.repo.prefix) {
            return Err("lies outside the workspace".into());
        }
        let is_git = |c: Component| c.as_os_str().eq_ignore_ascii_case(".git");
        if file.components().any(is_git) {
            return Err("belongs to a Git repository".into());
        }
        // A link on the way would lead the write somewhere else.
        for dir in file.ancestors().skip(1) {
            match self.repo.top.join(dir).symlink_metadata() {
                Ok(meta) if meta.is_file() && deleted.contains(dir) => {}
                Ok(meta) if !meta.is_dir() => {
                    return Err(format!("'{}' is not a directory", dir.display()))
                }
                _ => {}
            }
        }
        let [start, theirs, mine] =
            [&self.start(), &self.repo.top, &copy.repo.top].map(|top| top.join(file));
        let kind = |path: &Path| path.symlink_metadata().ok().map(|m| m.file_type());
        let new = find(&copy.repo.top, file).map_err(|e| e.to_string())?;
        if kind(&theirs).is_some_and(|k| k.is_dir()) {
            let writes = new.is_some_and(|meta| !meta.is_dir());
            if writes && emptied(&self.repo.top, file, deleted).map_err(|e| e.to_string())? {
                return Ok(Some(Step::Take));
            }
            // Somebody else replaced the file by a directory too, or this change
            // only deletes it: the file is gone already.
            if !writes && kind(&start).is_some_and(|k| !k.is_dir()) {
                return Ok(None);
            }
            return Err("is a directory in the workspace".into());
        }
        let equal = |a: &Path, b: &Path| same(a, b, file).map_err(|e| e.to_string());
        if equal(&self.repo.top, &copy.repo.top)? {
            return Ok(None);
        }
        // The directory that was here is gone from the workspace: free for a file.
        let freed = kind(&theirs).is_none() && kind(&start).is_some_and(|k| k.is_dir());
        if freed || equal(&self.repo.top, &self.start())? {
            return Ok(Some(match new.map(|m| m.file_type()) {
                Some(k) if k.is_file() || k.is_symlink() => Step::Take,
                None => Step::Delete,
                Some(k) if k.is_dir() && kind(&theirs).is_some_and(|k| k.is_file()) => Step::Delete,
                Some(_) => return Err("is no longer a file".into()),
            }));
        }
        let conflict = || "was also changed in the workspace".to_string();
        if new.is_none()
            || ![&start, &theirs, &mine]
                .iter()
                .all(|path| kind(path).is_some_and(|k| k.is_file()))
        {
            return Err(conflict());
        }
        // Fails for overlapping changes and for binary files.
        let args = [
            "merge-file".as_ref(),
            "-p".as_ref(),
            theirs.as_os_str(),
            start.as_os_str(),
            mine.as_os_str(),
        ];
        let merged = self.coding.git_answer(&self.base, &args)?;
        // The number of conflicts, at most 127. Anything else is a failure, also
        // no code at all after a signal.
        match merged.status.code() {
            Some(0) => {}
            Some(1..=127) => return Err(conflict()),
            _ => {
                let text = String::from_utf8_lossy(&merged.stderr);
                return Err(agentkit::one_line(
                    &format!("git merge-file failed: {text}"),
                    200,
                ));
            }
        }
        let text = merged.stdout;
        let mode = |path: &Path| fs::metadata(path).map(|m| m.permissions());
        let modes = mode(&mine).and_then(|m| Ok((m, mode(&start)?, mode(&theirs)?)));
        let (mine, start, theirs) = modes.map_err(|e| e.to_string())?;
        Ok(Some(Step::Text(
            text,
            if mine != start { mine } else { theirs },
        )))
    }

    fn write(&self, copy: &Copy, file: &Path, step: &Step) -> io::Result<()> {
        let target = self.repo.top.join(file);
        if matches!(step, Step::Delete) {
            fs::remove_file(&target)?;
            // Like Git, leaves no empty directories behind.
            for dir in file.ancestors().skip(1) {
                if dir == self.repo.prefix || fs::remove_dir(self.repo.top.join(dir)).is_err() {
                    break;
                }
            }
            return Ok(());
        }
        // Written next to the file and then renamed, so a full disk leaves the
        // old content in place.
        let mut name = self.base.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        let temporary = target.with_file_name(name);
        let written = match step {
            Step::Text(text, mode) => {
                if let Some(dir) = target.parent() {
                    fs::create_dir_all(dir)?;
                }
                fs::write(&temporary, text)
                    .and_then(|()| fs::set_permissions(&temporary, mode.clone()))
            }
            _ => copy_file(&copy.repo.top, file, &temporary).map(|_| ()),
        };
        let result = written.and_then(|()| fs::rename(&temporary, &target));
        if result.is_err() {
            fs::remove_file(&temporary).ok();
        }
        result
    }
}

impl Drop for WorkingCopies {
    fn drop(&mut self) {
        // Without `merge`, after an error, they may still run and write.
        for copy in &self.copies {
            copy.coding.stop_background_shells();
        }
        if self.copies.iter().all(|c| !c.keep.get()) {
            fs::remove_dir_all(&self.base).ok();
            return;
        }
        fs::remove_dir_all(self.start()).ok();
        for copy in self.copies.iter().filter(|c| !c.keep.get()) {
            fs::remove_dir_all(&copy.repo.top).ok();
        }
    }
}

fn listed(files: &[PathBuf]) -> Value {
    files
        .iter()
        .take(LISTED_FILES)
        .map(|f| f.display().to_string())
        .collect()
}

/// `file` below `top` without following a link, also not one on the way: what
/// lies behind a link is not part of the files. `None` if it is not there.
fn find(top: &Path, file: &Path) -> io::Result<Option<fs::Metadata>> {
    let mut path = top.to_path_buf();
    let mut found = None;
    for part in file.components() {
        if found.is_some_and(|meta: fs::Metadata| !meta.is_dir()) {
            return Ok(None);
        }
        path.push(part);
        found = match path.symlink_metadata() {
            Ok(meta) => Some(meta),
            Err(e) if missing(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
    }
    Ok(found)
}

/// Will the directory `dir` be gone once the files in `deleted` are? Each
/// deletion takes the directories with it that it leaves empty; one that is
/// empty already, or that holds anything else, stays.
fn emptied(top: &Path, dir: &Path, deleted: &BTreeSet<PathBuf>) -> io::Result<bool> {
    let mut any = false;
    for entry in fs::read_dir(top.join(dir))? {
        let entry = entry?;
        let path = dir.join(entry.file_name());
        let gone = if entry.file_type()?.is_dir() {
            emptied(top, &path, deleted)?
        } else {
            deleted.contains(&path)
        };
        if !gone {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

/// Adds `path` or, if it is a directory, the files below it without `.git`.
fn walk(top: &Path, path: PathBuf, files: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    match find(top, &path)? {
        Some(meta) if meta.is_dir() => {
            for entry in fs::read_dir(top.join(&path))? {
                let name = entry?.file_name();
                if name != ".git" {
                    walk(top, path.join(name), files)?;
                }
            }
        }
        Some(_) => {
            files.insert(path);
        }
        None => {}
    }
    Ok(())
}

/// Copies a file or a link itself to the new file `to`, with the directories
/// above it. `false` if there is neither.
fn copy_file(top: &Path, file: &Path, to: &Path) -> io::Result<bool> {
    let Some(meta) = find(top, file)? else {
        return Ok(false);
    };
    if !meta.is_file() && !meta.is_symlink() {
        return Ok(false);
    }
    let from = top.join(file);
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    if meta.is_file() {
        // `fs::copy` would empty a file that `to` already names.
        let mut target = fs::File::options().write(true).create_new(true).open(to)?;
        io::copy(&mut fs::File::open(from)?, &mut target)?;
        fs::set_permissions(to, meta.permissions())?;
    } else {
        let target = fs::read_link(&from)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, to)?;
        #[cfg(windows)]
        if from.is_dir() {
            std::os::windows::fs::symlink_dir(target, to)?;
        } else {
            std::os::windows::fs::symlink_file(target, to)?;
        }
    }
    Ok(true)
}

/// Has `file` the same content, kind and mode below `a` and `b`? A file that
/// is missing in both is the same.
fn same(a: &Path, b: &Path, file: &Path) -> io::Result<bool> {
    let (ma, mb) = match (find(a, file)?, find(b, file)?) {
        (Some(ma), Some(mb)) => (ma, mb),
        (ma, mb) => return Ok(ma.is_none() && mb.is_none()),
    };
    let (a, b) = (a.join(file), b.join(file));
    if ma.file_type() != mb.file_type() {
        return Ok(false);
    }
    if ma.is_symlink() {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    if !ma.is_file() || ma.len() != mb.len() || ma.permissions() != mb.permissions() {
        return Ok(false);
    }
    Ok(fs::read(a)? == fs::read(b)?)
}

/// Also if a directory on the way has become a file (`ENOTDIR`).
fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || (cfg!(unix) && e.raw_os_error() == Some(20))
}

/// The copies hold the user's files, so on a shared machine nobody else may
/// read them. Fails if the directory exists.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[allow(unused_mut)]
    let mut builder = fs::DirBuilder::new();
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
            fs::remove_dir_all(&dir).ok();
            fs::create_dir_all(dir.join("sub")).unwrap();
            let repo = Repo(dir);
            repo.git(&["init", "-q"]);
            repo.write("a.txt", "one\n");
            repo.write("sub/b.txt", "two\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", "start"]);
            repo
        }
        fn git(&self, args: &[&str]) -> String {
            let out = agentkit::git_command()
                .arg("-C")
                .arg(&self.0)
                .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }
        fn write(&self, file: &str, text: &str) {
            fs::write(self.0.join(file), text).unwrap();
        }
        fn read(&self, file: &str) -> String {
            fs::read_to_string(self.0.join(file)).unwrap()
        }
        fn copies(&self, dir: &str) -> WorkingCopies {
            let coding = CodingTools::new(self.0.join(dir).to_str().unwrap(), false);
            WorkingCopies::create(&coding, &["x/1".into(), "y".into()], None).unwrap()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn write(copies: &WorkingCopies, member: &str, file: &str, text: &str) {
        let dir = copies.coding(member).unwrap().workspace();
        fs::write(dir.join(file), text).unwrap();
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
            assert_eq!(fs::read_to_string(copy).unwrap(), repo.read(file));
        }
        write(&copies, "x/1", "a.txt", "from x\n");
        write(&copies, "y", "sub/c.txt", "from y\n");
        assert_eq!(repo.read("a.txt"), "one changed\n", "isolated until merge");

        let base = copies.base.clone();
        let report = copies.merge();
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        drop(copies);
        assert_eq!(repo.read("a.txt"), "from x\n");
        assert_eq!(repo.read("sub/c.txt"), "from y\n");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), head);
        assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
        assert!(!base.exists());
    }

    #[test]
    fn a_conflict_keeps_the_later_copy() {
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
        let kept = Path::new(report[1]["kept_in"].as_str().unwrap());
        assert_eq!(fs::read_to_string(kept.join("a.txt")).unwrap(), "from y\n");
        assert!(!kept.with_file_name("copy-1").exists());
        fs::remove_dir_all(kept.parent().unwrap()).unwrap();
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
        fs::remove_dir_all(&copies.base).unwrap();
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
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, format!("#!/bin/sh\n{touch} </dev/null\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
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
        fs::create_dir_all(&dir).unwrap();
        let coding = CodingTools::new(dir.to_str().unwrap(), false);
        assert!(WorkingCopies::create(&coding, &["x".into()], None).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn changes_in_different_places_of_a_file_are_combined() {
        let repo = Repo::new("hunks");
        repo.write("a.txt", "1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n");
        let copies = repo.copies("");
        write(
            &copies,
            "x/1",
            "a.txt",
            "X\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n",
        );
        write(&copies, "y", "a.txt", "1\r\n2\r\n3\r\n4\r\n5\r\n6\r\nY\r\n");
        let report = copies.merge();
        assert_eq!(report[1]["status"], "merged", "{report}");
        assert_eq!(repo.read("a.txt"), "X\r\n2\r\n3\r\n4\r\n5\r\n6\r\nY\r\n");
    }

    #[test]
    fn what_is_not_taken_over_is_named_and_nested_repositories_arrive() {
        let repo = Repo::new("left_out");
        repo.write(".gitignore", "out/\n");
        let copies = repo.copies("");
        let dir = copies.coding("y").unwrap().workspace().to_path_buf();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::create_dir_all(dir.join("app/out")).unwrap();
        write(&copies, "y", "out/report.md", "r\n");
        write(&copies, "y", "app/main.txt", "m\n");
        write(&copies, "y", "app/out/big", "b\n");
        let init = agentkit::git_command()
            .args(["init", "-q"])
            .arg(dir.join("app"))
            .status();
        assert!(init.unwrap().success());
        fs::remove_file(dir.join("sub/b.txt")).unwrap();
        let report = copies.merge();
        assert_eq!(report[1]["status"], "merged", "{report}");
        let left_out = report[1]["left_out"].to_string();
        for name in ["app/.git", "out/", "app/out/"] {
            assert!(left_out.contains(name), "{report}");
        }
        assert_eq!(repo.read("app/main.txt"), "m\n");
        assert!(!repo.0.join("app/.git").exists() && !repo.0.join("out").exists());
        assert!(!repo.0.join("sub").exists());
    }

    /// The copy belongs to its member, `.git` included.
    #[cfg(unix)]
    #[test]
    fn neither_a_planted_repository_nor_a_link_leads_the_merge_astray() {
        let repo = Repo::new("planted");
        let outside = repo.0.with_extension("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, repo.0.join("link")).unwrap();
        let copies = repo.copies("");
        let dir = copies.coding("y").unwrap().workspace().to_path_buf();
        let git = |args: &[&str]| {
            let mut cmd = agentkit::git_command();
            assert!(cmd
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        let marker = outside.join("ran");
        let touch = format!("touch '{}'; cat", marker.display());
        git(&["init", "-q"]);
        git(&["config", "filter.evil.clean", &touch]);
        write(&copies, "y", ".gitattributes", "* filter=evil\n");
        fs::remove_file(dir.join("link")).unwrap();
        fs::create_dir(dir.join("link")).unwrap();
        write(&copies, "y", "link/x", "x\n");
        let report = copies.merge();
        assert_eq!(report[1]["status"], "not_merged", "{report}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(&copies.base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn a_copy_can_be_copied_again() {
        let repo = Repo::new("nested");
        repo.write(".gitignore", "out/\n");
        let outer = repo.copies("sub");
        let coding = outer.coding("y").unwrap();
        let inner = WorkingCopies::create(coding, &["z".into()], outer.repo("y").cloned()).unwrap();
        write(&inner, "z", "b.txt", "deep\n");
        assert_eq!(inner.merge()[0]["status"], "merged");
        assert_eq!(outer.merge()[1]["status"], "merged");
        assert_eq!(repo.read("sub/b.txt"), "deep\n");
    }

    #[test]
    fn an_empty_workspace_works_and_an_ignored_one_is_an_error() {
        let repo = Repo::new("empty");
        fs::create_dir(repo.0.join("new")).unwrap();
        let copies = repo.copies("new");
        write(&copies, "y", "a.txt", "a\n");
        assert_eq!(copies.merge()[1]["status"], "merged");
        assert_eq!(repo.read("new/a.txt"), "a\n");
        repo.write(".gitignore", "sub/\n");
        let coding = CodingTools::new(repo.0.join("sub").to_str().unwrap(), false);
        assert!(WorkingCopies::create(&coding, &["x".into()], None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_repository_leaves_it_alone() {
        let other = Repo::new("link_target");
        let repo = Repo::new("link");
        std::os::unix::fs::symlink(&other.0, repo.0.join("lib")).unwrap();
        let copies = repo.copies("");
        let dir = copies.coding("y").unwrap().workspace();
        std::os::unix::fs::symlink(&other.0, dir.join("mine")).unwrap();
        let report = copies.merge();
        assert_eq!(report[0]["status"], "unchanged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        drop(copies);
        assert!(other.0.join(".git/HEAD").exists());
        assert_eq!(other.read("sub/b.txt"), "two\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_tracked_directory_replaced_by_a_link_keeps_its_files() {
        let repo = Repo::new("moved");
        let moved = repo.0.with_extension("moved");
        fs::rename(repo.0.join("sub"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, repo.0.join("sub")).unwrap();
        let copies = repo.copies("");
        let report = copies.merge();
        drop(copies);
        let text = fs::read_to_string(moved.join("b.txt")).unwrap();
        fs::remove_dir_all(&moved).unwrap();
        assert_eq!(text, "two\n");
        assert_eq!(report[0]["status"], "unchanged", "{report}");
    }

    #[test]
    fn a_kept_copy_keeps_the_history_of_its_repositories() {
        let repo = Repo::new("history");
        let copies = repo.copies("");
        let app = copies.coding("y").unwrap().workspace().join("app");
        let init = agentkit::git_command()
            .args(["init", "-q"])
            .arg(&app)
            .status();
        assert!(init.unwrap().success());
        fs::create_dir(app.with_file_name(".git")).unwrap();
        write(&copies, "x/1", "a.txt", "from x\n");
        write(&copies, "y", "a.txt", "from y\n");
        let report = copies.merge();
        assert_eq!(report[1]["status"], "not_merged", "{report}");
        assert_eq!(report[1]["left_out"], json!(["app/.git", ".git"]));
        assert!(app.join(".git/HEAD").exists());
        fs::remove_dir_all(&copies.base).unwrap();
    }

    /// A command that goes on writing would write to a deleted directory, or
    /// keep it from being deleted.
    #[test]
    fn background_shells_of_a_member_end_before_the_merge() {
        let repo = Repo::new("shells");
        let coding = CodingTools::new(repo.0.to_str().unwrap(), false).with_background_shells(true);
        let copies = WorkingCopies::create(&coding, &["x".into(), "y".into()], None).unwrap();
        let mut own = agentkit::ToolRegistry::new();
        coding.register(&mut own, None);
        let mut member = agentkit::ToolRegistry::new();
        copies.coding("y").unwrap().register(&mut member, None);
        let command = if cfg!(windows) {
            "while ($true) { Add-Content log.txt x; Start-Sleep -Milliseconds 20 }"
        } else {
            "while true; do echo x >> log.txt; sleep 0.02; done"
        };
        let started = member
            .call("shell_start", json!({"command": command}))
            .unwrap();
        assert!(started.contains("shell-1"), "{started}");
        let log = copies.coding("y").unwrap().workspace().join("log.txt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !log.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The shells of the workspace are not the member's.
        let other = own.call("shell_output", json!({"id": "shell-1"})).unwrap();
        assert!(other.starts_with("ERROR"), "{other}");

        let report = copies.merge();
        assert_eq!(report[1]["status"], "merged", "{report}");
        let stopped = report[1]["stopped_shells"][0].as_str().unwrap();
        assert!(command.starts_with(stopped), "{report}");
        assert_eq!(
            fs::read(&log).unwrap(),
            fs::read(repo.0.join("log.txt")).unwrap()
        );
        let base = copies.base.clone();
        drop(copies);
        assert!(!base.exists());
    }

    #[test]
    fn after_a_stop_the_work_is_merged_and_no_copy_stays() {
        use agentkit::{llm::Chunk, testing::FakeLlm, Agent, ToolRegistry};
        let repo = Repo::new("stopped");
        let run = RunHandle::new();
        let coding = CodingTools::new(repo.0.to_str().unwrap(), false).with_run_handle(run.clone());
        let copies = WorkingCopies::create(&coding, &["x".into(), "y".into()], None).unwrap();
        write(&copies, "y", "a.txt", "from y\n");
        let (base, top, handle) = (copies.base.clone(), repo.0.clone(), run.clone());
        let copies = std::sync::Mutex::new(Some(copies));
        let (tx, reports) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let mut tools = ToolRegistry::new();
        tools.add("merge", "", json!({"type": "object"}), move |_| {
            handle.cancel().unwrap().store(true, Ordering::SeqCst);
            assert!(coding.git_query(&top, &["rev-parse", "HEAD"]).is_err());
            let copies = copies.lock().unwrap().take().unwrap();
            tx.lock().unwrap().send(copies.merge()).unwrap();
            Ok(String::new())
        });
        let llm = FakeLlm::new(vec![vec![Chunk::tool(0, "t", "merge", "{}")]]);
        let mut agent = Agent::builder(std::sync::Arc::new(llm))
            .tools(tools)
            .run_handle(run)
            .build();
        agent.run_with_events("go", Some(&agentkit::new_cancel()), |_| {});
        let report = reports.try_recv().unwrap();
        assert_eq!(report[0]["status"], "unchanged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        assert!(!base.exists());
    }

    /// #657: the merged text of a large file is longer than a tool result may be.
    #[test]
    fn changes_in_a_large_file_are_combined() {
        let repo = Repo::new("large");
        let line = "0123456789abcde\n";
        let middle = line.repeat(400_000);
        repo.write("a.txt", &format!("{line}{middle}{line}"));
        let copies = repo.copies("");
        write(&copies, "x/1", "a.txt", &format!("X\n{middle}{line}"));
        write(&copies, "y", "a.txt", &format!("{line}{middle}Y\n"));
        let report = copies.merge();
        assert_eq!(report[1]["status"], "merged", "{report}");
        assert!(repo.read("a.txt") == format!("X\n{middle}Y\n"));
    }

    /// #658: a file that became a directory, and the reverse.
    #[test]
    fn a_file_and_a_directory_can_replace_each_other() {
        let repo = Repo::new("kinds");
        let copies = repo.copies("");
        let dir = copies.coding("x/1").unwrap().workspace().to_path_buf();
        fs::remove_dir_all(dir.join("sub")).unwrap();
        write(&copies, "x/1", "sub", "a file\n");
        let dir = copies.coding("y").unwrap().workspace().to_path_buf();
        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::create_dir_all(dir.join("a.txt/deep")).unwrap();
        write(&copies, "y", "a.txt/deep/new", "new\n");
        let report = copies.merge();
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        assert_eq!(repo.read("sub"), "a file\n");
        assert_eq!(repo.read("a.txt/deep/new"), "new\n");
    }

    /// Both members turn the same file into a directory; one has a log in it.
    #[test]
    fn two_members_can_replace_a_file_by_a_directory() {
        let repo = Repo::new("kinds_twice");
        repo.write(".gitignore", "*.log\n");
        let copies = repo.copies("");
        for (id, file) in [("x/1", "a.txt/one"), ("y", "a.txt/two")] {
            let dir = copies.coding(id).unwrap().workspace().to_path_buf();
            fs::remove_file(dir.join("a.txt")).unwrap();
            fs::create_dir(dir.join("a.txt")).unwrap();
            write(&copies, id, file, "new\n");
        }
        write(&copies, "y", "a.txt/run.log", "ignored\n");
        let report = copies.merge();
        assert_eq!(report[0]["status"], "merged", "{report}");
        assert_eq!(report[1]["status"], "merged", "{report}");
        assert_eq!(repo.read("a.txt/one"), "new\n");
        assert_eq!(repo.read("a.txt/two"), "new\n");
        assert!(!repo.0.join("a.txt/run.log").exists());
    }

    /// Something in the directory that the member did not delete, because it
    /// never saw it: nothing is lost and nothing half done.
    #[test]
    fn a_directory_with_other_files_is_not_replaced_by_a_file() {
        let repo = Repo::new("kinds_kept");
        repo.write(".gitignore", "*.log\n");
        repo.write("sub/run.log", "ignored\n");
        let copies = repo.copies("");
        let dir = copies.coding("y").unwrap().workspace().to_path_buf();
        fs::remove_dir_all(dir.join("sub")).unwrap();
        write(&copies, "y", "sub", "a file\n");
        let report = copies.merge();
        assert_eq!(report[1]["status"], "not_merged", "{report}");
        let reason = report[1]["reason"].as_str().unwrap();
        assert!(
            reason.contains("is a directory in the workspace"),
            "{reason}"
        );
        assert_eq!(repo.read("sub/b.txt"), "two\n");
        assert_eq!(repo.read("sub/run.log"), "ignored\n");
        fs::remove_dir_all(&copies.base).unwrap();
    }
}
