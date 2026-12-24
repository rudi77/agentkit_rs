//! `--patch`: der Agent arbeitet auf einer Kopie des Workspaces, und heraus
//! kommt ein Unified Diff statt geänderter Dateien.
//!
//! Zwei Teile, beide ohne neue Abhängigkeit: [`Worktree`] legt die Kopie an
//! und vergleicht sie am Ende mit dem Stand vom Anfang, [`unified_diff`] schreibt
//! die Unterschiede einer Datei im Format, das `git apply` und `patch -p1` lesen.
//!
//! Was hier NICHT isoliert ist: `run_shell` läuft in der Kopie, kann aber wie
//! immer auch außerhalb des Workspaces wirken (`rm ~/x`). Die Kopie schützt
//! den Workspace, sie ist keine Sandbox.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Ordner, die ohne Git-Index weder kopiert noch verglichen werden: Rauschen
/// (Build-Ausgaben, Abhängigkeiten), das niemand im Patch sehen will.
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
];

/// Kontextzeilen je Hunk — wie `diff -u` und `git diff`.
const CONTEXT: usize = 3;

fn create_private_dir(path: &Path) -> io::Result<()> {
    let builder = &mut std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn reserve_root(parent: &Path, nonce: u64) -> io::Result<PathBuf> {
    // The nonce spreads names out. Only an exclusive mkdir grants ownership.
    for attempt in 0..128 {
        let root = parent.join(format!("agentkit-patch-{nonce:016x}-{attempt}"));
        match create_private_dir(&root) {
            Ok(()) => return Ok(root),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No free patch directory",
    ))
}

#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// A temporary workspace copy. Drop also cleans up partially copied trees.
pub struct Worktree {
    original: PathBuf,
    copy: PathBuf,
    /// A second copy that stays as it is: the old side of the diff. The user may
    /// go on working in `original`, and their edits are not the agent's.
    base: PathBuf,
    root: PathBuf,
    #[cfg(unix)]
    root_id: (u64, u64),
    /// Liegt der Workspace in einem Git-Repo? Dann bestimmt Git, welche
    /// Dateien dazugehören (`.gitignore` gilt), sonst [`SKIP_DIRS`].
    repository: Option<Repository>,
    files: BTreeSet<String>,
    /// Links and submodules of the workspace: the copy does not have them.
    left_out: Vec<String>,
}

/// The Git repository around the workspace.
struct Repository {
    git_dir: PathBuf,
    /// The path of the workspace in it, empty or `pkg/`: patch paths start at
    /// the root of the repository, or `git apply` skips them without a word.
    prefix: String,
    /// Stands for the root of the repository around the copy, with the ignore
    /// files above the workspace. The copy lies below it at `prefix`.
    copy_root: PathBuf,
}

impl Worktree {
    /// Copy regular files into a private worktree, but no links: one that leads
    /// out of the workspace would lead to the user's files. In Git repositories, only
    /// include tracked and non-ignored files (`ls-files -co --exclude-standard`).
    pub fn create(workspace: &Path) -> io::Result<Worktree> {
        use std::hash::BuildHasher;
        let original = workspace.canonicalize()?;
        let (in_git, files) = match git_files(&original) {
            Some(files) => (true, files),
            None => (false, walk(&original, SKIP_DIRS)),
        };
        // Before the copy exists: an error leaves nothing behind.
        let location = match in_git {
            true => Some((
                rev_parse(&original, "--absolute-git-dir")?,
                rev_parse(&original, "--show-prefix")?,
            )),
            false => None,
        };
        let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
        let root = reserve_root(&std::env::temp_dir(), nonce)?;
        let name = original
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "ws".into());
        let mut base = name.clone();
        base.push(".base");
        let mut copy = root.join(name);
        let repository = location.map(|(git_dir, prefix)| {
            if !prefix.is_empty() {
                copy = root.join("repository").join(&prefix);
            }
            Repository {
                git_dir: git_dir.into(),
                copy_root: match prefix.is_empty() {
                    true => copy.clone(),
                    false => root.join("repository"),
                },
                prefix,
            }
        });
        let tree = Worktree {
            original,
            base: root.join(base),
            copy,
            #[cfg(unix)]
            root_id: identity(&root)?,
            root,
            repository,
            files: BTreeSet::new(),
            left_out: Vec::new(),
        };
        tree.copy_ignore_files_above()?;
        create_private_dir(&tree.copy)?;
        create_private_dir(&tree.base)?;
        tree.copy_files(files)
    }

    /// Creates the directories above the copy with their `.gitignore`.
    fn copy_ignore_files_above(&self) -> io::Result<()> {
        let Some(repository) = &self.repository else {
            return Ok(());
        };
        let depth = Path::new(&repository.prefix).components().count();
        let above = self.original.ancestors().zip(self.copy.ancestors());
        for (from, to) in above.skip(1).take(depth) {
            std::fs::create_dir_all(to)?;
            let ignore = from.join(".gitignore");
            if ignore.is_file() {
                std::fs::copy(ignore, to.join(".gitignore"))?;
            }
        }
        Ok(())
    }

    fn copy_files(mut self, files: BTreeSet<String>) -> io::Result<Self> {
        for rel in &files {
            let src = self.original.join(rel);
            let Ok(meta) = std::fs::symlink_metadata(&src) else {
                continue; // The index may still list a deleted file.
            };
            if !meta.is_file() {
                // Git lists no files below a submodule. If it does, a tracked file
                // has become a directory.
                if !(meta.is_dir() && files.iter().any(|f| is_below(f, rel))) {
                    self.left_out.push(rel.clone());
                }
                continue;
            }
            let base = self.base.join(rel);
            let dst = self.copy.join(rel);
            for path in [&base, &dst] {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::copy(&src, &base)?;
            std::fs::copy(&base, &dst)?;
            self.files.insert(rel.clone());
        }
        Ok(self)
    }

    /// What the agent does not see: links and submodules.
    pub fn left_out(&self) -> &[String] {
        &self.left_out
    }

    /// Pfad der Kopie — dorthin zeigt der Workspace des Agenten.
    pub fn path(&self) -> &Path {
        &self.copy
    }

    /// Return a Git patch and warnings for binary or non-UTF-8 content.
    pub fn diff(&self) -> io::Result<(String, Vec<String>)> {
        let compared = self.compare()?;
        Ok((compared.patch, compared.omitted))
    }

    /// What the agent changed in its copy, and what the user changed meanwhile.
    pub fn compare(&self) -> io::Result<Comparison> {
        let mut paths = self.files.clone();
        // In a repository only Git decides what does not belong to it.
        let skip = match self.repository {
            Some(_) => &[".git"][..],
            None => SKIP_DIRS,
        };
        let mut added: Vec<String> = walk(&self.copy, skip)
            .into_iter()
            .filter(|p| !self.files.contains(p))
            .collect();
        let mut result = Comparison::default();
        if let Some(repository) = &self.repository {
            // The rules the copy ends with: those are in the patch as well.
            match check_ignore(repository.git_in(&self.copy), &added) {
                Ok(ignored) => added.retain(|p| !ignored.contains(p)),
                Err(e) => {
                    // An ignored file may hold a secret.
                    result.omitted.push(format!(
                        "{} new file(s) omitted from patch, Git cannot tell which of them are \
                         ignored: {e}",
                        added.len()
                    ));
                    added.clear();
                }
            }
        }
        paths.extend(added);

        let patch = &mut result.patch;
        let prefix = self.repository.as_ref().map_or("", |r| &r.prefix);
        for rel in &paths {
            let path = &format!("{prefix}{rel}");
            let old = read_file(&self.base.join(rel))?;
            let in_copy = self.copy.join(rel);
            if in_copy.is_symlink() {
                result
                    .omitted
                    .push(format!("{rel}: link omitted from patch"));
                continue;
            }
            // Behind a link lies a file of somebody else, maybe outside the copy.
            let new = match behind_a_link(&self.copy, rel) {
                true => PatchFile::default(),
                false => read_file(&in_copy)?,
            };
            if old == new {
                continue;
            }
            // For the agent nothing was there, but Git would not write to it.
            let mut left_out = self.left_out.iter();
            if let Some(taken) = left_out.find(|left| *left == rel || is_below(rel, left)) {
                result.omitted.push(format!(
                    "{rel}: change omitted from patch, '{taken}' is a link or a submodule"
                ));
                continue;
            }
            // An error means the path is something else now, so changed as well.
            if !read_file(&self.original.join(rel)).is_ok_and(|now| now == old) {
                result.edited_meanwhile.push(rel.clone());
            }
            if old.bytes == new.bytes {
                patch.push_str(&diff_header(path, old.mode, new.mode));
                continue;
            }
            match (old.text(), new.text()) {
                (Ok(a), Ok(b)) => {
                    patch.push_str(&diff_header(path, old.mode, new.mode));
                    append_hunks(patch, path, a, b);
                }
                _ => result
                    .omitted
                    .push(format!("{rel}: changed binary file omitted from patch")),
            }
        }
        Ok(result)
    }
}

/// The result of [`Worktree::compare`].
#[derive(Default)]
pub struct Comparison {
    /// The changes of the agent as a Git patch.
    pub patch: String,
    /// Warnings about changes that are not in the patch.
    pub omitted: Vec<String>,
    /// Files in the patch or in `omitted` that somebody else changed in the
    /// workspace during the run: the patch does not know that edit.
    pub edited_meanwhile: Vec<String>,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        // Skip cleanup if the root was replaced before this check.
        #[cfg(unix)]
        if identity(&self.root).ok() != Some(self.root_id) {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Whether the path `rel` lies below the directory `dir`.
fn is_below(rel: &str, dir: &str) -> bool {
    rel.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether a directory on the way from `base` to `rel` is a link.
fn behind_a_link(base: &Path, rel: &str) -> bool {
    let mut dirs = Path::new(rel).ancestors().skip(1);
    dirs.any(|dir| !dir.as_os_str().is_empty() && base.join(dir).is_symlink())
}

const REGULAR_MODE: &str = "100644";

#[derive(Default, PartialEq)]
struct PatchFile {
    // A missing file and an empty file both have zero bytes.
    mode: Option<&'static str>,
    bytes: Vec<u8>,
}

impl PatchFile {
    fn text(&self) -> Result<Option<&str>, ()> {
        if self.mode.is_none() {
            return Ok(None);
        }
        if self.bytes.contains(&0) {
            return Err(());
        }
        std::str::from_utf8(&self.bytes).map(Some).map_err(|_| ())
    }
}

fn read_file(path: &Path) -> io::Result<PatchFile> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::MetadataExt;
                // Git tracks only the owner execute bit for regular files.
                if meta.mode() & 0o100 != 0 {
                    "100755"
                } else {
                    REGULAR_MODE
                }
            };
            #[cfg(not(unix))]
            let mode = REGULAR_MODE;
            Ok(PatchFile {
                mode: Some(mode),
                bytes: std::fs::read(path)?,
            })
        }
        Ok(_) => Ok(PatchFile::default()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PatchFile::default()),
        Err(e) => Err(e),
    }
}

/// Dateien, die Git im Workspace kennt oder nicht ignoriert. `None`, wenn der
/// Workspace in keinem Repo liegt (oder `git` fehlt).
fn git_files(ws: &Path) -> Option<BTreeSet<String>> {
    let out = agentkit::git_command()
        .arg("-C")
        .arg(ws)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).to_string())
            .collect(),
    )
}

impl Repository {
    /// Git in the directory `copy`, as if `copy_root` were the root of the
    /// repository.
    fn git_in(&self, copy: &Path) -> Command {
        let mut git = agentkit::git_command();
        git.arg("-C")
            .arg(copy)
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.copy_root);
        git
    }
}

/// `git rev-parse <option>` in `ws`, for an option that prints one path.
fn rev_parse(ws: &Path, option: &str) -> io::Result<String> {
    let out = agentkit::git_command()
        .arg("-C")
        .arg(ws)
        .args(["rev-parse", option])
        .output()?;
    if !out.status.success() {
        return Err(git_error(&out));
    }
    // With replacement characters the patch would name another directory.
    let mut path = String::from_utf8(out.stdout).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the path of the workspace or its repository is not valid UTF-8",
        )
    })?;
    // Only the line end Git adds: a directory name may end with one itself.
    if path.ends_with('\n') {
        path.pop();
    }
    Ok(path)
}

fn git_error(out: &Output) -> io::Error {
    io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string())
}

/// Which of the relative `paths` does `git` ignore? They need not exist.
fn check_ignore(mut git: Command, paths: &[String]) -> io::Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = git
        .args(["check-ignore", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = Vec::new();
    for p in paths {
        // A name like `:(glob)x` would be an instruction to Git without `./`.
        input.extend_from_slice(b"./");
        input.extend_from_slice(p.as_bytes());
        input.push(0);
    }
    let stdin = child.stdin.take();
    // Git answers while it reads. Writing everything first blocks both sides
    // as soon as its answers fill the pipe.
    let out = std::thread::scope(|scope| {
        // Without a thread Git gets no paths and ignores nothing: a diff that
        // is too long is better than none.
        let _ = std::thread::Builder::new().spawn_scoped(scope, move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&input);
            }
        });
        child.wait_with_output()
    })?;
    // 1: none of them is ignored.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(git_error(&out));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|p| p.strip_prefix(b"./"))
        .map(|p| String::from_utf8_lossy(p).to_string())
        .collect())
}

/// Alle Dateien unter `base` als `/`-getrennte Pfade relativ dazu, ohne die
/// Ordner mit einem Namen aus `skip`. A link counts as a file.
fn walk(base: &Path, skip: &[&str]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = entry.file_name();
                if !skip.iter().any(|s| name == *s) {
                    stack.push(p);
                }
            } else if kind.is_file() || kind.is_symlink() {
                if let Ok(rel) = p.strip_prefix(base) {
                    let rel: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect();
                    out.insert(rel.join("/"));
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------ Diff

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Eq,
    Del,
    Ins,
}

/// Generate a text patch with the default regular-file mode.
/// `None` means the file does not exist.
pub fn unified_diff(path: &str, old: Option<&str>, new: Option<&str>) -> String {
    if old == new {
        return String::new();
    }
    let mut out = diff_header(path, old.map(|_| REGULAR_MODE), new.map(|_| REGULAR_MODE));
    append_hunks(&mut out, path, old, new);
    out
}

/// `path` as Git writes it in a patch, quoted if it contains characters that
/// would end the name or the line.
fn header_name(side: &str, path: &str) -> String {
    let name = format!("{side}/{path}");
    if !name.contains(|c: char| c.is_ascii_control() || c == '"' || c == '\\') {
        return name;
    }
    let mut quoted = String::from("\"");
    for c in name.chars() {
        match c {
            '"' | '\\' => quoted.extend(['\\', c]),
            c if c.is_ascii_control() => quoted.push_str(&format!("\\{:03o}", u32::from(c))),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn diff_header(path: &str, old: Option<&str>, new: Option<&str>) -> String {
    let (a, b) = (header_name("a", path), header_name("b", path));
    let mut out = format!("diff --git {a} {b}\n");
    match (old, new) {
        (None, Some(mode)) => out.push_str(&format!("new file mode {mode}\n")),
        (Some(mode), None) => out.push_str(&format!("deleted file mode {mode}\n")),
        (Some(a), Some(b)) if a != b => {
            out.push_str(&format!("old mode {a}\nnew mode {b}\n"));
        }
        _ => {}
    }
    out
}

fn append_hunks(out: &mut String, path: &str, old: Option<&str>, new: Option<&str>) {
    // Git needs only a mode header to create or remove an empty file.
    let a = old.unwrap_or_default();
    let b = new.unwrap_or_default();
    if a == b {
        return;
    }
    let null = || "/dev/null".to_string();
    let from = old.map_or_else(null, |_| header_name("a", path));
    let to = new.map_or_else(null, |_| header_name("b", path));
    out.push_str(&format!("--- {from}\n+++ {to}\n"));
    let a: Vec<_> = a.split_inclusive('\n').collect();
    let b: Vec<_> = b.split_inclusive('\n').collect();
    let ops = diff_ops(&a, &b);
    // Hunk headers use the line positions before each operation.
    let mut pos = Vec::with_capacity(ops.len() + 1);
    let (mut i, mut j) = (0usize, 0usize);
    for op in &ops {
        pos.push((i, j));
        match op {
            Op::Eq => {
                i += 1;
                j += 1;
            }
            Op::Del => i += 1,
            Op::Ins => j += 1,
        }
    }
    pos.push((i, j));

    let changes: Vec<usize> = (0..ops.len()).filter(|k| ops[*k] != Op::Eq).collect();
    let mut c = 0;
    while c < changes.len() {
        let start = changes[c].saturating_sub(CONTEXT);
        let mut last = changes[c];
        // Merge hunks when their context lines overlap or touch.
        while c + 1 < changes.len() && changes[c + 1] <= last + 2 * CONTEXT + 1 {
            c += 1;
            last = changes[c];
        }
        c += 1;
        let end = (last + CONTEXT + 1).min(ops.len());
        let (os, ns) = pos[start];
        let (oe, ne) = pos[end];
        let (ol, nl) = (oe - os, ne - ns);
        let head = |s: usize, l: usize| if l == 0 { s } else { s + 1 };
        out.push_str(&format!(
            "@@ -{},{ol} +{},{nl} @@\n",
            head(os, ol),
            head(ns, nl)
        ));
        for k in start..end {
            let (ai, bj) = pos[k];
            let (prefix, line) = match ops[k] {
                Op::Eq => (' ', a[ai]),
                Op::Del => ('-', a[ai]),
                Op::Ins => ('+', b[bj]),
            };
            out.push(prefix);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
}

/// Kürzeste Edit-Folge (Myers, O((N+M)·D)). Gemeinsamer Anfang und Ende
/// werden vorab abgeschnitten; wird die Suche zu teuer (riesige, völlig
/// verschiedene Dateien), gilt die ganze Mitte als ersetzt — ein korrekter,
/// nur nicht minimaler Patch.
fn diff_ops(a: &[&str], b: &[&str]) -> Vec<Op> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops = vec![Op::Eq; pre];
    ops.extend(myers(am, bm));
    ops.extend(std::iter::repeat(Op::Eq).take(suf));
    ops
}

fn myers(a: &[&str], b: &[&str]) -> Vec<Op> {
    /// Obergrenze für den gemerkten Suchverlauf (Einträge). Darüber lohnt die
    /// minimale Lösung den Speicher nicht.
    const TRACE_LIMIT: usize = 20_000_000;
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (n + m) as usize;
    let off = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=max as isize {
        if trace.len() * v.len() > TRACE_LIMIT {
            break;
        }
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = (k + off) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    let Some(dmax) = found else {
        let mut ops = vec![Op::Del; a.len()];
        ops.extend(std::iter::repeat(Op::Ins).take(b.len()));
        return ops;
    };
    let (mut x, mut y) = (n, m);
    let mut rev = Vec::new();
    for d in (0..=dmax).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && v[(k - 1 + off) as usize] < v[(k + 1 + off) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = v[(prev_k + off) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            rev.push(Op::Eq);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            rev.push(if x == prev_x { Op::Ins } else { Op::Del });
        }
        x = prev_x;
        y = prev_y;
    }
    rev.reverse();
    rev
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_is_private_and_cleans_up_after_copy_errors() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        let occupied = reserve_root(&ws, 42).unwrap();
        std::fs::write(occupied.join("keep"), "original").unwrap();
        assert_ne!(reserve_root(&ws, 42).unwrap(), occupied);
        let tree = Worktree::create(&ws).unwrap();
        let root = tree.root.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for path in [root.as_path(), tree.path()] {
                assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
            }
        }
        // A directory at the destination makes copy fail even when running as root.
        std::fs::write(ws.join("file"), "data").unwrap();
        std::fs::create_dir(tree.path().join("file")).unwrap();
        assert!(tree.copy_files(BTreeSet::from(["file".into()])).is_err());
        assert!(!root.exists());
        assert_eq!(std::fs::read(occupied.join("keep")).unwrap(), b"original");
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn worktree_skips_a_replaced_root() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        let tree = Worktree::create(&ws).unwrap();
        let root = tree.root.clone();
        std::fs::rename(&root, ws.join("moved")).unwrap();
        create_private_dir(&root).unwrap();
        drop(tree);
        assert!(root.is_dir());
        std::fs::remove_dir(root).unwrap();
        std::fs::remove_dir_all(ws).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = agentkit::git_command()
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// `git apply` reads paths from the root of the repository and skips those
    /// outside the current directory without an error.
    #[test]
    fn a_patch_from_a_subdirectory_applies() {
        patch_applies_in("pkg/ä b");
        // Characters Git quotes in a header; Windows does not allow them.
        #[cfg(unix)]
        patch_applies_in("pkg/tab\there \"quoted\" back\\slash\nline\n");
    }

    fn patch_applies_in(subdirectory: &str) {
        let repo = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        git(&repo, &["init", "-q"]);
        let ws = repo.join(subdirectory);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("old.txt"), "old\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        std::fs::write(wt.path().join("old.txt"), "new\n").unwrap();
        std::fs::write(wt.path().join("added.txt"), "added\n").unwrap();
        let (patch, _) = wt.diff().unwrap();
        std::fs::write(repo.join(".git/fix.diff"), patch).unwrap();

        for dir in [&ws, &repo] {
            std::fs::write(ws.join("old.txt"), "old\n").unwrap();
            std::fs::remove_file(ws.join("added.txt")).ok();
            let file = repo.join(".git/fix.diff");
            git(dir, &["apply", file.to_str().unwrap()]);
            let changed = std::fs::read_to_string(ws.join("old.txt")).unwrap();
            assert_eq!(changed.trim_end(), "new", "from {}", dir.display());
            assert!(ws.join("added.txt").exists(), "from {}", dir.display());
        }
        drop(wt);
        std::fs::remove_dir_all(repo).unwrap();
    }

    fn git_ignored(ws: &Path, paths: &[String]) -> BTreeSet<String> {
        let mut git = agentkit::git_command();
        git.arg("-C").arg(ws);
        check_ignore(git, paths).unwrap()
    }

    fn files_in(patch: &str) -> Vec<&str> {
        patch
            .lines()
            .filter_map(|line| line.strip_prefix("+++ b/"))
            .collect()
    }

    /// In a repository `.gitignore` decides, not the name of a directory.
    #[test]
    fn new_files_in_a_directory_named_target_are_in_the_patch() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join(".gitignore"), "/target/\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        for dir in ["src/target", "src/venv", "target", ".git"] {
            std::fs::create_dir_all(wt.path().join(dir)).unwrap();
            std::fs::write(wt.path().join(dir).join("new.txt"), "new\n").unwrap();
        }
        let (patch, _) = wt.diff().unwrap();

        assert_eq!(files_in(&patch), ["src/target/new.txt", "src/venv/new.txt"]);
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// The patch changes the ignore rules too, so its files have to follow them.
    /// The rules above the workspace go on applying.
    #[test]
    fn the_ignore_rules_of_the_copy_decide() {
        let repo = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        git(&repo, &["init", "-q"]);
        let ws = repo.join("pkg/sub");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(repo.join(".gitignore"), "*.log\n/pkg/sub/build/\n").unwrap();
        std::fs::write(ws.join(".gitignore"), "/old/\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        std::fs::write(wt.path().join(".gitignore"), "/now/\n").unwrap();
        for file in ["old/a", "now/a", "build/a", "a.log", "a"] {
            let file = wt.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "new\n").unwrap();
        }
        let (patch, warnings) = wt.diff().unwrap();

        let expected = ["pkg/sub/.gitignore", "pkg/sub/a", "pkg/sub/old/a"];
        assert_eq!(files_in(&patch), expected);
        assert!(warnings.is_empty(), "{warnings:?}");
        drop(wt);
        std::fs::remove_dir_all(repo).unwrap();
    }

    /// Git would take the name for an instruction and check no path at all.
    #[cfg(unix)]
    #[test]
    fn a_name_that_looks_like_a_git_pathspec_does_not_switch_off_the_rules() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join(".gitignore"), "ignored\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        for file in [":(glob)note", "ignored"] {
            std::fs::write(wt.path().join(file), "new\n").unwrap();
        }
        let (patch, warnings) = wt.diff().unwrap();

        assert_eq!(files_in(&patch), [":(glob)note"]);
        assert!(warnings.is_empty(), "{warnings:?}");
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// An ignored file may hold a secret, so no answer means no new file.
    #[test]
    fn new_files_are_left_out_with_a_warning_when_git_gives_no_answer() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join("old.txt"), "old\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        std::fs::write(wt.path().join("old.txt"), "changed\n").unwrap();
        std::fs::write(wt.path().join("new.txt"), "new\n").unwrap();
        std::fs::remove_dir_all(ws.join(".git")).unwrap();
        let (patch, warnings) = wt.diff().unwrap();

        assert_eq!(files_in(&patch), ["old.txt"]);
        assert!(warnings[0].starts_with("1 new file(s)"), "{warnings:?}");
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_named_and_never_followed() {
        use std::os::unix::fs::symlink;
        for in_git in [true, false] {
            let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
            let elsewhere = reserve_root(&std::env::temp_dir(), 7).unwrap();
            std::fs::write(elsewhere.join("k.txt"), "private\n").unwrap();
            if in_git {
                git(&ws, &["init", "-q"]);
            }
            for dir in ["d", "e"] {
                std::fs::create_dir(ws.join(dir)).unwrap();
                std::fs::write(ws.join(dir).join("k.txt"), "k\n").unwrap();
            }
            symlink("d/k.txt", ws.join("link.txt")).unwrap();
            symlink("d", ws.join("dl")).unwrap();

            let wt = Worktree::create(&ws).unwrap();
            assert_eq!(wt.left_out(), ["dl", "link.txt"]);
            let copy = wt.path();
            std::fs::write(copy.join("d/k.txt"), "changed\n").unwrap();
            // Where the workspace has a link, Git would refuse a new file.
            std::fs::write(copy.join("link.txt"), "x\n").unwrap();
            std::fs::create_dir(copy.join("dl")).unwrap();
            std::fs::write(copy.join("dl/k.txt"), "k\n").unwrap();
            // The agent makes links itself, one in the place of a directory.
            symlink("d", copy.join("new")).unwrap();
            std::fs::remove_dir_all(copy.join("e")).unwrap();
            symlink(&elsewhere, copy.join("e")).unwrap();

            let (patch, warnings) = wt.diff().unwrap();
            let named: Vec<&str> = warnings
                .iter()
                .map(|w| w.split(':').next().unwrap())
                .collect();
            assert_eq!(named, ["dl/k.txt", "e", "link.txt", "new"], "{warnings:?}");
            assert_eq!(files_in(&patch), ["d/k.txt"]);
            assert!(!patch.contains("private"), "{patch}");
            drop(wt);
            assert!(elsewhere.join("k.txt").exists());
            std::fs::remove_dir_all(ws).unwrap();
            std::fs::remove_dir_all(elsewhere).unwrap();
        }
    }

    #[test]
    fn a_submodule_is_named_and_a_file_that_became_a_directory_is_copied() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        let sub = ws.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "a\n").unwrap();
        std::fs::write(ws.join("turn"), "a file\n").unwrap();
        for dir in [&sub, &ws] {
            git(dir, &["init", "-q"]);
            git(dir, &["add", "."]);
            git(dir, &["commit", "-q", "-m", "x"]);
        }
        std::fs::remove_file(ws.join("turn")).unwrap();
        std::fs::create_dir(ws.join("turn")).unwrap();
        std::fs::write(ws.join("turn/b.txt"), "b\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        assert_eq!(wt.left_out(), ["sub"]);
        std::fs::write(wt.path().join("turn/b.txt"), "changed\n").unwrap();
        let (patch, warnings) = wt.diff().unwrap();
        assert_eq!(files_in(&patch), ["turn/b.txt"]);
        assert!(warnings.is_empty(), "{warnings:?}");
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// The user goes on working while the agent works on its copy.
    #[test]
    fn edits_of_the_user_during_the_run_are_not_in_the_patch() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        for file in ["user.txt", "both.txt"] {
            std::fs::write(ws.join(file), "start\n").unwrap();
        }

        let wt = Worktree::create(&ws).unwrap();
        for file in ["user.txt", "both.txt", "new.txt"] {
            std::fs::write(ws.join(file), "user\n").unwrap();
        }
        for file in ["both.txt", "new.txt", "agent.txt"] {
            std::fs::write(wt.path().join(file), "agent\n").unwrap();
        }

        let compared = wt.compare().unwrap();
        let patch = compared.patch;
        assert!(!patch.contains("user"), "{patch}");
        assert!(patch.contains("-start\n+agent\n"), "{patch}");
        assert!(compared.omitted.is_empty(), "{:?}", compared.omitted);
        assert_eq!(compared.edited_meanwhile, ["both.txt", "new.txt"]);
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// The other changes of the agent must not get lost because of it.
    #[test]
    fn a_directory_the_user_replaced_by_a_file_does_not_stop_the_patch() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        std::fs::create_dir(ws.join("src")).unwrap();
        for file in ["src/a.txt", "b.txt"] {
            std::fs::write(ws.join(file), "start\n").unwrap();
        }

        let wt = Worktree::create(&ws).unwrap();
        for file in ["src/a.txt", "b.txt"] {
            std::fs::write(wt.path().join(file), "agent\n").unwrap();
        }
        std::fs::remove_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src"), "file\n").unwrap();

        let compared = wt.compare().unwrap();
        assert_eq!(files_in(&compared.patch), ["b.txt", "src/a.txt"]);
        assert_eq!(compared.edited_meanwhile, ["src/a.txt"]);
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }

    /// More ignored paths than fit into the pipes between the two processes.
    #[test]
    fn many_ignored_paths_do_not_block() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        // Without the ignore file of the person who runs the test.
        for args in [&["init", "-q"][..], &["config", "core.excludesFile", ""]] {
            let mut git = agentkit::git_command();
            assert!(git
                .arg("-C")
                .arg(&ws)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(ws.join(".gitignore"), "build/\n").unwrap();
        // The paths need not exist.
        let mut paths: Vec<String> = (0..4_000)
            .map(|i| format!("build/some/deep/output/directory/compiled-module-{i:050}.js"))
            .collect();
        paths.push("src/kept.js".into());

        let (tx, rx) = std::sync::mpsc::channel();
        let dir = ws.clone();
        std::thread::spawn(move || tx.send(git_ignored(&dir, &paths)));
        let ignored = rx.recv_timeout(std::time::Duration::from_secs(30));
        let ignored = ignored.expect("git and agentkit wait for each other");
        assert_eq!(ignored.len(), 4_000);
        assert!(!ignored.contains("src/kept.js"));
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn empty_files_have_only_git_mode_headers() {
        assert_eq!(
            unified_diff("empty", None, Some("")),
            "diff --git a/empty b/empty\nnew file mode 100644\n"
        );
        assert_eq!(
            unified_diff("empty", Some(""), None),
            "diff --git a/empty b/empty\ndeleted file mode 100644\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_apply_preserves_executable_modes_and_empty_files() {
        use std::os::unix::fs::PermissionsExt;

        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        let write = |path: PathBuf, text: &str, mode| {
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        write(ws.join("script"), "same\n", 0o644);
        write(ws.join("edited"), "before\n", 0o755);
        write(ws.join("removed"), "", 0o755);
        write(ws.join("other"), "same\n", 0o644);
        let tree = Worktree::create(&ws).unwrap();
        write(tree.path().join("script"), "same\n", 0o700);
        write(tree.path().join("edited"), "after\n", 0o644);
        std::fs::remove_file(tree.path().join("removed")).unwrap();
        write(tree.path().join("added"), "", 0o755);
        write(tree.path().join("other"), "same\n", 0o651);

        let (patch, warnings) = tree.diff().unwrap();
        assert!(warnings.is_empty());
        assert!(!patch.contains("a/other"));
        assert!(patch.contains("old mode 100644\nnew mode 100755\n"));
        assert!(patch.contains("old mode 100755\nnew mode 100644\n--- a/edited\n"));
        assert!(patch.contains("new file mode 100755\n"));
        assert!(patch.contains("deleted file mode 100755\n"));

        let diff = tree.root.join("changes.diff");
        std::fs::write(&diff, patch).unwrap();
        let applied = Command::new("git")
            .current_dir(&ws)
            .arg("apply")
            .arg(&diff)
            .output()
            .unwrap();
        assert!(applied.status.success(), "{applied:?}");
        for name in ["script", "edited", "added"] {
            let actual = ws.join(name);
            let expected = tree.path().join(name);
            let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o100;
            assert_eq!(mode(&actual), mode(&expected), "{name}");
            let contents = std::fs::read(expected).unwrap();
            assert_eq!(std::fs::read(actual).unwrap(), contents, "{name}");
        }
        assert!(!ws.join("removed").exists());
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn gleiche_inhalte_ergeben_keinen_diff() {
        assert_eq!(unified_diff("a", Some("x\n"), Some("x\n")), "");
    }

    #[test]
    fn aenderung_mit_kontext() {
        let alt = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let neu = "1\n2\n3\n4\nfünf\n6\n7\n8\n9\n";
        let d = unified_diff("src/z.txt", Some(alt), Some(neu));
        assert_eq!(
            d,
            "diff --git a/src/z.txt b/src/z.txt\n--- a/src/z.txt\n+++ b/src/z.txt\n\
             @@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+fünf\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn neue_und_geloeschte_datei() {
        let d = unified_diff("n.txt", None, Some("a\nb\n"));
        assert!(
            d.contains(
                "new file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n"
            ),
            "{d}"
        );
        let d = unified_diff("g.txt", Some("a\n"), None);
        assert!(
            d.contains(
                "deleted file mode 100644\n--- a/g.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-a\n"
            ),
            "{d}"
        );
    }

    #[test]
    fn fehlender_zeilenumbruch_wird_markiert() {
        let d = unified_diff("f", Some("a\nb"), Some("a\nb\n"));
        assert!(d.ends_with("-b\n\\ No newline at end of file\n+b\n"), "{d}");
    }

    #[test]
    fn weit_auseinander_liegende_aenderungen_ergeben_zwei_hunks() {
        let alt: String = (1..=30).map(|i| format!("{i}\n")).collect();
        let neu: String = (1..=30)
            .map(|i| match i {
                3 => "drei\n".to_string(),
                27 => "x\n".to_string(),
                _ => format!("{i}\n"),
            })
            .collect();
        let d = unified_diff("f", Some(&alt), Some(&neu));
        assert_eq!(d.matches("@@ -").count(), 2, "{d}");
        // Die Zeilen, die als Kontext gelten, müssen stimmen.
        assert!(d.contains("@@ -1,6 +1,6 @@"), "{d}");
    }

    #[test]
    fn myers_liefert_minimale_folge() {
        let a = ["a\n", "b\n", "c\n", "a\n", "b\n", "b\n", "a\n"];
        let b = ["c\n", "b\n", "a\n", "b\n", "a\n", "c\n"];
        let ops = diff_ops(&a, &b);
        let edits = ops.iter().filter(|o| **o != Op::Eq).count();
        assert_eq!(edits, 5, "klassisches Myers-Beispiel: D = 5");
    }

    /// Kopie anlegen, darin ändern, Patch prüfen — außerhalb eines Git-Repos
    /// (Temp-Verzeichnis), also über den Verzeichnis-Walk.
    #[test]
    fn worktree_liefert_patch_und_laesst_original_unberuehrt() {
        let ws = std::env::temp_dir().join(format!("agentkit_patch_ws_{}", std::process::id()));
        std::fs::remove_dir_all(&ws).ok();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("target")).unwrap();
        std::fs::write(
            ws.join("src/main.rs"),
            "fn main() {\n    println!(\"hi\");\n}\n",
        )
        .unwrap();
        std::fs::write(ws.join("alt.txt"), "weg\n").unwrap();
        std::fs::write(ws.join("target/gross.bin"), "build").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        assert!(
            !wt.path().join("target").exists(),
            "Build-Ordner wird nicht kopiert"
        );
        std::fs::write(
            wt.path().join("src/main.rs"),
            "fn main() {\n    log::info!(\"hi\");\n}\n",
        )
        .unwrap();
        std::fs::remove_file(wt.path().join("alt.txt")).unwrap();
        std::fs::write(wt.path().join("neu.txt"), "da\n").unwrap();

        let (patch, hinweise) = wt.diff().unwrap();
        assert!(hinweise.is_empty());
        assert!(
            patch.contains("-    println!(\"hi\");\n+    log::info!(\"hi\");\n"),
            "{patch}"
        );
        assert!(patch.contains("+++ /dev/null"), "{patch}");
        assert!(patch.contains("+++ b/neu.txt"), "{patch}");
        // Das Original bleibt, wie es war.
        assert!(std::fs::read_to_string(ws.join("src/main.rs"))
            .unwrap()
            .contains("println!"));
        assert!(ws.join("alt.txt").exists());

        let kopie = wt.path().to_path_buf();
        drop(wt);
        assert!(!kopie.exists(), "die Kopie wird beim Drop gelöscht");
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn binary_change_yields_omission_warning() {
        let ws = reserve_root(&std::env::temp_dir(), u64::from(std::process::id())).unwrap();
        std::fs::write(ws.join("image.bin"), [0u8, 159, 146, 150]).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();

        let wt = Worktree::create(&ws).unwrap();
        std::fs::write(wt.path().join("image.bin"), [0u8, 255, 1, 2]).unwrap();
        std::fs::write(wt.path().join("a.txt"), "two\n").unwrap();

        let (patch, warnings) = wt.diff().unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("image.bin"), "{warnings:?}");
        assert!(warnings[0].contains("omitted from patch"), "{warnings:?}");
        assert!(!patch.contains("image.bin"), "{patch}");
        assert!(patch.contains("+two"), "{patch}");
        drop(wt);
        std::fs::remove_dir_all(ws).unwrap();
    }
}
