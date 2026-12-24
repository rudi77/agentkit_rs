//! `scripts/agentkit_setup.ps1 -Uninstall`, run for real in a temporary
//! directory. It needs no network, and the user PATH stays as it is: the
//! temporary directory is not in it.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit-setup-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn write(path: PathBuf) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "x").unwrap();
    path
}

/// The examples as the release archive unpacks them.
fn write_examples(dir: &Path) {
    write(dir.join("examples/win_triage/README.md"));
    std::fs::write(dir.join("examples/VERSION"), "v0.13.0\n").unwrap();
}

fn uninstall(dir: &Path) -> String {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/agentkit_setup.ps1");
    let out = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .arg("-Uninstall")
        .arg("-InstallDir")
        .arg(dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

#[test]
fn uninstall_keeps_the_files_of_others() {
    let dir = temp_dir("shared [tools]");
    let exe = write(dir.join("bin/agentkit.exe"));
    write_examples(&dir);
    let tool = write(dir.join("bin/other.exe"));
    let notes = write(dir.join("notes.txt"));

    let out = uninstall(&dir);

    assert!(!exe.exists(), "{out}");
    assert!(!dir.join("examples").exists(), "{out}");
    assert!(tool.exists(), "{out}");
    assert!(notes.exists(), "{out}");
    assert!(out.contains("Kept, not empty"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uninstall_keeps_an_examples_directory_that_is_not_ours() {
    let dir = temp_dir("examples");
    write(dir.join("bin/agentkit.exe"));
    let theirs = write(dir.join("examples/mine.txt"));
    // Another project may have a version file too.
    std::fs::write(dir.join("examples/VERSION"), "v1.2.3\n").unwrap();

    let out = uninstall(&dir);

    assert!(theirs.exists(), "{out}");
    assert!(!dir.join("bin").exists(), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uninstall_leaves_nothing_behind_in_its_own_directory() {
    let dir = temp_dir("own");
    write(dir.join("bin/agentkit.exe"));
    write_examples(&dir);

    let out = uninstall(&dir);

    assert!(!dir.exists(), "{out}");
    assert!(!out.contains("Kept, not empty"), "{out}");
}
