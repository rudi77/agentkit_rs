//! What Git does not ignore below a search root: the Git filter of `glob_files`
//! and `grep`.
//!
//! Git answers through `git ls-files` instead of a `.gitignore` parser of our
//! own. Full Git semantics (nested files, negation, anchoring, directory-only
//! patterns, `.git/info/exclude`, `core.excludesFile`) come for free, and no
//! dependency is needed. Every way Git cannot answer means "do not filter":
//! the search then behaves as it did before the filter existed.

use super::{hardened_git, output_was_cut, run_with_timeout, RunOutcome, GIT_TIMEOUT_SECS, IGNORE};
use crate::agent::Cancel;
use std::collections::HashSet;
use std::path::Path;

/// The files Git lists below a search root, plus every folder on the way to
/// one, so the walk can skip ignored trees (`target/`, `dist/`) unread.
///
/// Keys are `/`-separated paths relative to the root. On Windows and macOS
/// they are lowercased: there the file system is usually case-insensitive, the
/// index may spell a tracked file differently from the directory entry, and a
/// missed match would hide the file. Elsewhere the spelling counts, because
/// `.ENV` and `.env` are two files there and folding would let an ignored one
/// through.
pub(super) struct GitVisible {
    listed: HashSet<String>,
    on_path: HashSet<String>,
}

/// How the walk treats one directory entry.
#[derive(Debug, PartialEq)]
pub(super) enum Visibility {
    /// Git lists the entry itself: a file, or a folder Git treats as one
    /// entry (nested repository, submodule), which is walked unfiltered.
    Listed,
    /// A folder with listed files below it: enter it and keep filtering.
    OnPath,
    /// Ignored by Git.
    Hidden,
}

impl GitVisible {
    /// Builds the sets from the NUL-separated output of `git ls-files -z`.
    /// Git ends a nested repository's entry with `/`; that slash is dropped.
    pub(super) fn from_listing(listing: &[u8]) -> Self {
        let mut listed = HashSet::new();
        let mut on_path = HashSet::new();
        for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let key = fold_case(String::from_utf8_lossy(entry).trim_end_matches('/'));
            let mut parent = key.as_str();
            // Stops at the first folder already known: its parents are too.
            while let Some(cut) = parent.rfind('/') {
                parent = &parent[..cut];
                if !on_path.insert(parent.to_string()) {
                    break;
                }
            }
            listed.insert(key);
        }
        GitVisible { listed, on_path }
    }

    /// The verdict for `path`, an entry below `root`.
    pub(super) fn verdict(&self, path: &Path, root: &Path) -> Visibility {
        let key = key(path, root);
        if self.listed.contains(&key) {
            Visibility::Listed
        } else if self.on_path.contains(&key) {
            Visibility::OnPath
        } else {
            Visibility::Hidden
        }
    }
}

/// `path` relative to `root` in the spelling of [`GitVisible`]'s keys. Lossy
/// like the listing, so a non-UTF-8 name maps to the same key on both sides.
fn key(path: &Path, root: &Path) -> String {
    let joined = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    fold_case(&joined)
}

/// Lowercase only where the file system usually ignores case (see
/// [`GitVisible`]).
pub(super) fn fold_case(path: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

/// Variables that point Git at another repository, index or object store
/// (`git rev-parse --local-env-vars` without the configuration ones). A Git
/// hook that starts the agent passes them on; they win over `-C` and would
/// filter the search root against the wrong repository.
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

/// Ask Git which files below the directory `root` it does not ignore.
///
/// `None` means "do not filter": `root` is not inside a work tree (or Git
/// refuses it, e.g. as an unsafe directory), `root` itself is ignored, or Git
/// is missing, fails, times out or is cancelled, or the listing is too large
/// for the output buffer (its middle would be missing, and with it files). An ignored root was named on
/// purpose (or is the workspace), so it is searched like before rather than
/// coming back empty; the same holds for ripgrep with an explicit path.
pub(super) fn git_visible(root: &Path, cancel: Option<&Cancel>) -> Option<GitVisible> {
    let run = |args: &[&str]| {
        let mut cmd = hardened_git(root);
        for var in GIT_LOCATION_VARS {
            cmd.env_remove(var);
        }
        cmd.args(args);
        match run_with_timeout(cmd, GIT_TIMEOUT_SECS, cancel) {
            Ok(RunOutcome::Done(out)) => Some(out),
            _ => None,
        }
    };
    // Exit 1: inside a work tree and not ignored. 0: ignored. 128: no work tree.
    // `--no-index`: a tracked file below an ignored root must not make the
    // root count as not ignored.
    let probe = run(&["check-ignore", "-q", "--no-index", "."])?;
    if probe.status.code() != Some(1) {
        return None;
    }
    // Tracked plus untracked-but-not-ignored files, relative to `root`. The
    // fixed ignore folders are excluded too: the walk skips them anyway, and
    // without this Git would list a `node_modules` no `.gitignore` names.
    let excludes: Vec<String> = IGNORE
        .iter()
        .map(|name| format!("--exclude={name}/"))
        .collect();
    let mut args = vec![
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    args.extend(excludes.iter().map(String::as_str));
    let out = run(&args)?;
    (out.status.success() && !output_was_cut(&out.stdout))
        .then(|| GitVisible::from_listing(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_marks_files_and_the_folders_above_them() {
        let git = GitVisible::from_listing(b"src/a/x.rs\0README.md\0nested/\0");
        let root = Path::new("root");
        let verdict = |rel: &str| git.verdict(&root.join(rel), root);
        assert_eq!(verdict("src/a/x.rs"), Visibility::Listed);
        assert_eq!(verdict("README.md"), Visibility::Listed);
        assert_eq!(verdict("src"), Visibility::OnPath);
        assert_eq!(verdict("src/a"), Visibility::OnPath);
        // A nested repository arrives as `nested/` and is taken whole.
        assert_eq!(verdict("nested"), Visibility::Listed);
        assert_eq!(verdict("target"), Visibility::Hidden);
        assert_eq!(verdict("src/a/y.rs"), Visibility::Hidden);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_different_case_never_hides_a_listed_file() {
        let git = GitVisible::from_listing(b"Src/Main.rs\0");
        let root = Path::new("root");
        assert_eq!(
            git.verdict(&root.join("src").join("main.rs"), root),
            Visibility::Listed
        );
        assert_eq!(git.verdict(&root.join("SRC"), root), Visibility::OnPath);
    }

    /// On a case-sensitive file system a tracked `.ENV` must not let an
    /// ignored `.env` through.
    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn the_case_counts_on_a_case_sensitive_system() {
        let git = GitVisible::from_listing(b".ENV\0");
        let root = Path::new("root");
        assert_eq!(git.verdict(&root.join(".ENV"), root), Visibility::Listed);
        assert_eq!(git.verdict(&root.join(".env"), root), Visibility::Hidden);
    }

    /// A listing whose middle the output buffer dropped is not used: the
    /// files in the middle would be hidden.
    #[test]
    fn a_cut_listing_is_recognised() {
        use super::super::{Ausgabe, AUSGABE_ENDE_BYTES, AUSGABE_KOPF_BYTES};
        let full = AUSGABE_KOPF_BYTES + AUSGABE_ENDE_BYTES;
        let mut fits = Ausgabe::default();
        fits.push(&vec![b'a'; full]);
        assert!(!output_was_cut(&fits.into_bytes()));
        let mut cut = Ausgabe::default();
        cut.push(&vec![b'a'; full + 1]);
        assert!(output_was_cut(&cut.into_bytes()));
    }

    #[test]
    fn an_empty_listing_hides_everything() {
        let git = GitVisible::from_listing(b"");
        let root = Path::new("root");
        assert_eq!(git.verdict(&root.join("a.txt"), root), Visibility::Hidden);
    }
}
