//! `agentkit config init` on a system with other users.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("agentkit_config_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&home).ok();
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn init(home: &Path) {
    let out = Command::new("sh")
        .args(["-c", "umask 022; exec \"$0\" config init"])
        .arg(env!("CARGO_BIN_EXE_agentkit"))
        .env("AGENTKIT_HOME", home)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn assert_private(file: &Path) {
    let mode = std::fs::metadata(file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// The file is there for the API key: only the user may read it (issue #576).
#[test]
fn only_the_user_can_read_the_new_config() {
    let home = home("init");
    init(&home);
    assert_private(&home.join("config.json"));
    std::fs::remove_dir_all(&home).ok();
}

/// A link to a missing file (dotfiles): the target is created, the link stays.
#[test]
fn a_link_to_a_missing_file_stays() {
    let home = home("link");
    let (link, target) = (home.join("config.json"), home.join("dotfile.json"));
    std::os::unix::fs::symlink(&target, &link).unwrap();
    init(&home);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_private(&target);
    std::fs::remove_dir_all(&home).ok();
}
