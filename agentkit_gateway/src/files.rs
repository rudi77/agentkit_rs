//! Files between the chat and the working directory. Both sides are untrusted:
//! the chat names the files it uploads, and the agent, which may follow text
//! from a web page, names the files it sends.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Received files, relative to the working directory.
const INBOX: &str = ".agentkit/chat";

/// A line `[[file:PATH]]` in an answer sends the file.
const MARKER: (&str, &str) = ("[[file:", "]]");

/// Names Windows reserves for devices, whatever the extension.
const DEVICES: [&str; 6] = ["con", "prn", "aux", "nul", "com", "lpt"];

/// The name as a single harmless path component.
fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '[' | ']' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', ' ']);
    if cleaned.is_empty() {
        return "file".to_string();
    }
    let (stem, ext) = split_extension(cleaned);
    // File systems limit a name to 255 bytes; this leaves room for a counter.
    let stem: String = stem.chars().take(50).collect();
    let ext: String = ext.chars().take(12).collect();
    let device = stem.split('.').next().unwrap_or_default().to_lowercase();
    let reserved = DEVICES.contains(&device.trim_end_matches(|c: char| c.is_ascii_digit()));
    format!("{}{stem}{ext}", if reserved { "_" } else { "" })
}

/// `("report", ".pdf")`; the extension is empty if there is none.
fn split_extension(name: &str) -> (&str, &str) {
    name.rfind('.')
        .filter(|&dot| dot > 0)
        .map_or((name, ""), |dot| name.split_at(dot))
}

/// The inbox below `workspace`. A repository can bring `.agentkit` as a
/// symlink, so the result is checked against the working directory.
fn inbox(workspace: &Path) -> Result<PathBuf, String> {
    let dir = workspace.join(INBOX);
    let error = |e: std::io::Error| format!("{}: {e}", dir.display());
    let root = workspace.canonicalize().map_err(error)?;
    // Before creating anything: `create_dir_all` would follow the link too.
    let parent = workspace.join(".agentkit");
    if let Ok(real) = parent.canonicalize() {
        if !real.starts_with(&root) {
            return Err(format!("{} leads out of the project", parent.display()));
        }
    }
    std::fs::create_dir_all(&dir).map_err(error)?;
    let real = dir.canonicalize().map_err(error)?;
    if !real.starts_with(&root) {
        return Err(format!("{} leads out of the project", dir.display()));
    }
    // Private uploads must not end up in a commit.
    if let Ok(mut ignore) = create_new(&real.join(".gitignore")) {
        ignore.write_all(b"*\n").map_err(error)?;
    }
    Ok(real)
}

fn create_new(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Stores a received file under a free name and returns its path relative to
/// the working directory. Never overwrites a file.
pub(crate) fn store(workspace: &Path, name: &str, data: &[u8]) -> Result<String, String> {
    let dir = inbox(workspace)?;
    let name = safe_name(name);
    let (stem, ext) = split_extension(&name);
    for n in 1.. {
        let candidate = match n {
            1 => name.clone(),
            n => format!("{stem}-{n}{ext}"),
        };
        match create_new(&dir.join(&candidate)) {
            Ok(mut file) => {
                file.write_all(data)
                    .map_err(|e| format!("{candidate}: {e}"))?;
                return Ok(format!("{INBOX}/{candidate}"));
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{candidate}: {e}")),
        }
    }
    unreachable!("the counter does not end")
}

/// Reads a file for sending: `(name, content)`. Only regular files whose real
/// location is inside the working directory.
pub(crate) fn load(workspace: &Path, path: &str, limit: u64) -> Result<(String, Vec<u8>), String> {
    let error = |e: std::io::Error| format!("{path}: {e}");
    let root = workspace.canonicalize().map_err(error)?;
    let real = root.join(path.trim()).canonicalize().map_err(error)?;
    if !real.starts_with(&root) {
        return Err(format!("{path} is outside the project"));
    }
    let meta = real.metadata().map_err(error)?;
    if !meta.is_file() {
        return Err(format!("{path} is not a file"));
    }
    if meta.len() == 0 {
        return Err(format!("{path} is empty"));
    }
    if meta.len() > limit {
        return Err(format!(
            "{path} is too large for this chat ({} MB, limit {} MB)",
            meta.len().div_ceil(1 << 20),
            limit >> 20
        ));
    }
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((name, std::fs::read(&real).map_err(error)?))
}

/// Cuts the `[[file:PATH]]` lines out of `text` and returns their paths.
pub(crate) fn take_markers(text: &mut String) -> Vec<String> {
    let mut paths = Vec::new();
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let path = line
                .trim()
                .strip_prefix(MARKER.0)
                .and_then(|rest| rest.strip_suffix(MARKER.1));
            paths.extend(path.map(|p| p.trim().to_string()));
            path.is_none()
        })
        .collect();
    let kept = kept.join("\n");
    *text = kept;
    paths
}

/// The media type of an image a model can read, by its signature.
pub(crate) fn image_type(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::tests::TempDir;

    #[test]
    fn names_from_the_chat_become_one_harmless_component() {
        for (name, safe) in [
            ("report.pdf", "report.pdf"),
            ("../../etc/passwd", "passwd"),
            ("..\\..\\boot.ini", "boot.ini"),
            (".bashrc", "bashrc"),
            ("..", "file"),
            ("", "file"),
            ("a\nb:c.txt", "a_b_c.txt"),
            ("NUL.txt", "_NUL.txt"),
            ("com1", "_com1"),
            ("contract.pdf", "contract.pdf"),
            ("Übersicht 2026.xlsx", "Übersicht 2026.xlsx"),
        ] {
            assert_eq!(safe_name(name), safe, "{name:?}");
        }
        let long = safe_name(&format!("{}.pdf", "ä".repeat(400)));
        assert!(long.len() < 200 && long.ends_with(".pdf"), "{long}");
    }

    #[test]
    fn stored_files_never_replace_each_other_and_stay_out_of_git() {
        let ws = TempDir::new("store");
        assert_eq!(store(&ws.0, "a.txt", b"1").unwrap(), ".agentkit/chat/a.txt");
        assert_eq!(
            store(&ws.0, "a.txt", b"2").unwrap(),
            ".agentkit/chat/a-2.txt"
        );
        assert_eq!(
            std::fs::read(ws.0.join(".agentkit/chat/a.txt")).unwrap(),
            b"1"
        );
        let ignore = std::fs::read_to_string(ws.0.join(".agentkit/chat/.gitignore")).unwrap();
        assert_eq!(ignore, "*\n");
    }

    #[test]
    fn only_files_inside_the_project_are_sent() {
        let ws = TempDir::new("load");
        std::fs::create_dir(ws.0.join("sub")).unwrap();
        std::fs::write(ws.0.join("sub/a.txt"), "hello").unwrap();
        std::fs::write(ws.0.join("empty"), "").unwrap();
        let load = |path: &str| super::load(&ws.0, path, 5);
        assert_eq!(load("sub/a.txt"), Ok(("a.txt".into(), b"hello".to_vec())));
        let absolute = ws.0.join("sub/a.txt");
        assert!(load(absolute.to_str().unwrap()).is_ok());
        assert!(load("sub").unwrap_err().contains("not a file"));
        assert!(load("empty").unwrap_err().contains("empty"));
        assert!(load("missing").is_err());
        let outside = std::env::current_exe().unwrap();
        let e = load(outside.to_str().unwrap()).unwrap_err();
        assert!(e.contains("outside the project"), "{e}");
        assert!(super::load(&ws.0, "sub/a.txt", 4)
            .unwrap_err()
            .contains("too large"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_lead_nowhere_outside() {
        let (ws, other) = (TempDir::new("link"), TempDir::new("link_target"));
        std::fs::write(other.0.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(other.0.join("secret"), ws.0.join("innocent")).unwrap();
        assert!(load(&ws.0, "innocent", 9).unwrap_err().contains("outside"));

        std::os::unix::fs::symlink(&other.0, ws.0.join(".agentkit")).unwrap();
        assert!(store(&ws.0, "a", b"x").unwrap_err().contains("out of"));
        assert!(!other.0.join("chat").exists(), "nothing was created");
    }

    #[test]
    fn markers_are_cut_out_of_the_answer() {
        let mut text = "Here it is:\n[[file: out/a.pdf ]]\nInline [[file:b]] stays.".to_string();
        assert_eq!(take_markers(&mut text), ["out/a.pdf"]);
        assert_eq!(text, "Here it is:\nInline [[file:b]] stays.");
    }
}
