//! Supply-chain guards for the release pipeline (issue #61): the release
//! workflow pins its actions to commit SHAs and publishes `SHA256SUMS`, and the
//! two download paths that run a release binary (`action.yml` and the Windows
//! setup script) verify against it before they use the file. These are text
//! checks on files outside the crate; they need no network.

use std::path::PathBuf;

fn repo_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Position of `needle` in `text`, panicking with a readable message.
fn pos(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}

#[test]
fn release_workflow_pins_every_action_to_a_commit_sha() {
    let yml = repo_file(".github/workflows/release.yml");
    let mut seen = 0;
    for line in yml.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let Some((_, spec)) = line.split_once("uses:") else {
            continue;
        };
        let spec = spec.split('#').next().unwrap().trim();
        // Our own CI workflow, called by path: it has no ref and runs from the same commit.
        if spec == "./.github/workflows/ci.yml" {
            continue;
        }
        let (_, rev) = spec
            .split_once('@')
            .unwrap_or_else(|| panic!("no @ref in `{line}`"));
        assert!(
            rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit()),
            "action not pinned to a commit SHA: `{}`",
            line.trim()
        );
        seen += 1;
    }
    assert!(seen > 0, "no `uses:` lines found");
}

#[test]
fn release_workflow_publishes_sha256sums_before_the_release_step() {
    let yml = repo_file(".github/workflows/release.yml");
    let sums = pos(&yml, "sha256sum");
    assert!(yml.contains("SHA256SUMS"));
    assert!(
        sums < pos(&yml, "softprops/action-gh-release"),
        "SHA256SUMS must exist before the release step uploads `artifacts/*`"
    );
}

#[test]
fn action_verifies_the_download_before_it_runs_the_binary() {
    let yml = repo_file("action.yml");
    let verify = pos(&yml, "sha256sum");
    assert!(yml.contains("SHA256SUMS"));
    assert!(
        verify < pos(&yml, "chmod +x"),
        "verification must come before the binary is made executable"
    );
    assert!(
        verify < pos(&yml, "--version"),
        "verification must come before the binary is run"
    );
}

#[test]
fn setup_script_verifies_the_download_before_it_installs_it() {
    let ps1 = repo_file("scripts/agentkit_setup.ps1");
    assert!(ps1.contains("Get-FileHash"));
    let verify = pos(&ps1, "Confirm-AssetChecksum $tmp $Asset");
    let install = ps1
        .rfind("Move-Item -Force $tmp $ExePath")
        .expect("Move-Item not found");
    assert!(
        verify < install,
        "verification must come before the download replaces the installed executable"
    );
    assert!(
        ps1.contains("Confirm-AssetChecksum $zipTmp 'agentkit-examples.zip'"),
        "the examples archive is verified too"
    );
}

#[test]
fn legacy_setup_download_uses_the_same_verification_path() {
    let ps1 = repo_file("scripts/agentkit_setup.ps1");
    let fallback = pos(&ps1, "agentkit-rust-windows-x86_64.exe");
    let verify = pos(&ps1, "Confirm-AssetChecksum $tmp $Asset");
    let first_install = pos(&ps1, "Move-Item -Force $tmp $ExePath");
    assert!(fallback < verify && verify < first_install);
}

#[test]
fn action_propagates_checksum_transfer_errors() {
    let yml = repo_file("action.yml");
    let fetch = yml
        .lines()
        .find(|line| line.contains("curl") && line.contains("SHA256SUMS"))
        .unwrap();
    assert!(!fetch.contains("|| true"));
}

#[test]
fn release_workflow_publishes_the_setup_script_before_sha256sums() {
    let yml = repo_file(".github/workflows/release.yml");
    let copy = pos(
        &yml,
        "cp scripts/agentkit_setup.ps1 artifacts/agentkit_setup.ps1",
    );
    assert!(
        copy < pos(&yml, "sha256sum"),
        "the setup script must be in `artifacts/` before `SHA256SUMS` is generated"
    );
}

#[test]
fn install_docs_pipe_the_setup_script_from_a_release_not_from_main() {
    let moving = "raw.githubusercontent.com/rudi77/agentkit_rs/main/scripts/agentkit_setup.ps1";
    let release = "github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1";
    for rel in [
        "README.md",
        "INSTALL.md",
        "agent_framework_rs/README.md",
        "scripts/agentkit_setup.ps1",
    ] {
        let text = repo_file(rel);
        assert!(
            !text.contains(moving),
            "{rel} still pipes the setup script from main"
        );
        assert!(
            text.contains(release),
            "{rel} does not point to the release asset"
        );
    }
}

#[test]
fn setup_script_is_ascii_only() {
    // Windows PowerShell 5.1 reads a script without BOM in the ANSI code page;
    // a non-ASCII character (em dash, umlaut) can then break parsing.
    let ps1 = repo_file("scripts/agentkit_setup.ps1");
    let bad: Vec<(usize, &str)> = ps1
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.is_ascii())
        .map(|(i, l)| (i + 1, l))
        .collect();
    assert!(
        bad.is_empty(),
        "scripts/agentkit_setup.ps1 must be ASCII-only, non-ASCII lines: {bad:?}"
    );
}
