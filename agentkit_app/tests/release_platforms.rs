//! Release platforms (#291): the build matrix in `.github/workflows/release.yml`,
//! the asset choice of `agentkit --upgrade` (`upgrade::asset_name`), the
//! composite action and the install docs must name the same assets. These are
//! text checks on files outside the crate; they need no network.

use std::collections::BTreeSet;
use std::path::PathBuf;

use agentkit_app::upgrade::asset_name;

fn repo_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The `asset:` values of the build matrix.
fn matrix_assets() -> Vec<String> {
    repo_file(".github/workflows/release.yml")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("asset: "))
        .map(|a| a.trim().to_string())
        .collect()
}

/// Every asset `agentkit --upgrade` can pick, over all platforms with a release.
fn upgrade_assets() -> BTreeSet<&'static str> {
    let mut names = BTreeSet::new();
    for os in ["linux", "windows", "macos"] {
        for arch in ["x86_64", "aarch64"] {
            for tui in [true, false] {
                if let Ok(name) = asset_name(os, arch, tui) {
                    names.insert(name);
                }
            }
        }
    }
    names
}

#[test]
fn release_matrix_builds_exactly_the_assets_upgrade_downloads() {
    let matrix = matrix_assets();
    let unique: BTreeSet<&str> = matrix.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        matrix.len(),
        "duplicate asset in the matrix: {matrix:?}"
    );
    assert_eq!(unique, upgrade_assets());
}

#[test]
fn release_matrix_covers_macos_and_aarch64() {
    let matrix = matrix_assets();
    for asset in [
        "agentkit-linux-aarch64",
        "agentkit-cli-linux-aarch64",
        "agentkit-macos-x86_64",
        "agentkit-cli-macos-x86_64",
        "agentkit-macos-aarch64",
        "agentkit-cli-macos-aarch64",
    ] {
        assert!(matrix.iter().any(|a| a == asset), "{asset} not built");
    }
}

#[test]
fn only_one_build_job_uploads_the_packages() {
    // Several jobs uploading the same artifact name make the second upload fail.
    let yml = repo_file(".github/workflows/release.yml");
    let upload = pos(&yml, "name: Skills- und Plugin-Pakete hochladen");
    let cond = yml[upload..].lines().nth(1).unwrap_or_default();
    assert!(
        cond.contains("matrix.variant == 'cli'")
            && cond.contains("runner.os == 'Linux'")
            && cond.contains("runner.arch == 'X64'"),
        "package upload must be limited to one job: `{}`",
        cond.trim()
    );
}

#[test]
fn action_downloads_the_cli_asset_of_its_runner_platform() {
    // Each `case` branch maps a `$RUNNER_OS/$RUNNER_ARCH` pattern to an asset;
    // the asset must be the one `agentkit --upgrade` picks for that platform
    // (cli variant), so a swapped or wrong mapping fails here.
    let yml = repo_file("action.yml");
    let matrix = matrix_assets();
    let mut seen = BTreeSet::new();
    for line in yml.lines() {
        let Some((pattern, rest)) = line.trim().split_once(") ") else {
            continue;
        };
        let Some(rest) = rest.trim().strip_prefix("asset=") else {
            continue;
        };
        let asset = rest.split(';').next().unwrap().trim();
        let (os, arch) = match pattern {
            "Linux/X64" => ("linux", "x86_64"),
            "Linux/ARM64" => ("linux", "aarch64"),
            // Windows has only an x86_64 asset; Windows on Arm runs it emulated.
            "Windows/*" => ("windows", "x86_64"),
            "macOS/X64" => ("macos", "x86_64"),
            "macOS/ARM64" => ("macos", "aarch64"),
            other => panic!("unexpected runner pattern `{other}` in action.yml"),
        };
        assert_eq!(Ok(asset), asset_name(os, arch, false), "{pattern}");
        assert!(matrix.iter().any(|a| a == asset), "{asset} not built");
        assert!(seen.insert(pattern), "duplicate pattern {pattern}");
    }
    assert_eq!(seen.len(), 5, "Linux x64/ARM64, Windows, macOS x64/ARM64");
}

#[test]
fn install_docs_and_release_skill_list_every_asset() {
    for rel in ["INSTALL.md", ".claude/skills/release/SKILL.md"] {
        let text = repo_file(rel);
        for asset in matrix_assets() {
            assert!(
                text.contains(&format!("`{asset}`")),
                "{rel} does not list {asset}"
            );
        }
    }
}

fn pos(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}
