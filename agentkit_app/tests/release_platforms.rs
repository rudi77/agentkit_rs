//! Release platforms (#291, #292): the build matrix in `.github/workflows/release.yml`,
//! the asset choice of `agentkit --upgrade` (`upgrade::asset_name`), the
//! composite action and the install docs must name the same assets. These are
//! text checks on files outside the crate; they need no network.

use std::collections::BTreeSet;
use std::path::PathBuf;

use agentkit_app::upgrade::{asset_name, asset_name_for_libc};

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

/// The entries of the build matrix, each as its `key: value` pairs.
fn matrix_entries() -> Vec<Vec<(String, String)>> {
    let yml = repo_file(".github/workflows/release.yml");
    let mut entries: Vec<Vec<(String, String)>> = Vec::new();
    let mut in_include = false;
    for line in yml.lines() {
        let t = line.trim();
        if t == "include:" {
            in_include = true;
            continue;
        }
        if !in_include || t.starts_with('#') || t.is_empty() {
            continue;
        }
        if t == "steps:" {
            break;
        }
        let (t, new_entry) = match t.strip_prefix("- ") {
            Some(rest) => (rest, true),
            None => (t, false),
        };
        let Some((k, v)) = t.split_once(": ") else {
            continue;
        };
        if new_entry {
            entries.push(Vec::new());
        }
        let v = v.trim().trim_matches('"').to_string();
        entries.last_mut().unwrap().push((k.to_string(), v));
    }
    entries
}

fn field<'a>(entry: &'a [(String, String)], key: &str) -> Option<&'a str> {
    entry
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Every asset `agentkit --upgrade` can pick, over all platforms with a
/// release, for glibc (platform default) and static musl builds.
fn upgrade_assets() -> BTreeSet<&'static str> {
    let mut names = BTreeSet::new();
    for os in ["linux", "windows", "macos"] {
        for arch in ["x86_64", "aarch64"] {
            for musl in [false, true] {
                for tui in [true, false] {
                    if let Ok(name) = asset_name_for_libc(os, arch, musl, tui) {
                        names.insert(name);
                    }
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
            && cond.contains("runner.arch == 'X64'")
            && cond.contains("!matrix.target"),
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

#[test]
fn matrix_parser_sees_every_asset() {
    // Guards the parser of the tests below: it must find each `asset:` line.
    let entries = matrix_entries();
    let assets: Vec<String> = entries
        .iter()
        .filter_map(|e| field(e, "asset").map(str::to_string))
        .collect();
    assert_eq!(assets, matrix_assets());
    assert_eq!(entries.len(), assets.len());
}

#[test]
fn release_matrix_builds_static_musl_assets_for_linux_x86_64() {
    // #292: both variants, own names with `-musl`, built for the musl target
    // on an x86_64 Linux runner; the variant matches the upgrade mapping.
    let entries = matrix_entries();
    let musl: Vec<_> = entries
        .iter()
        .filter(|e| field(e, "target").is_some())
        .collect();
    assert_eq!(musl.len(), 2, "voll and cli");
    for entry in musl {
        let asset = field(entry, "asset").unwrap();
        assert_eq!(field(entry, "target"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(field(entry, "os"), Some("ubuntu-latest"), "{asset}");
        let tui = field(entry, "variant") == Some("voll");
        assert_eq!(
            Ok(asset),
            asset_name_for_libc("linux", "x86_64", true, tui),
            "{asset}"
        );
        assert_eq!(
            field(entry, "features").unwrap().contains("tui"),
            tui,
            "{asset}"
        );
    }
}

#[test]
fn release_workflow_builds_and_checks_the_musl_target() {
    let yml = repo_file(".github/workflows/release.yml");
    // The C parts (`ring`) need the musl C compiler.
    assert!(yml.contains("rustup target add x86_64-unknown-linux-musl"));
    assert!(yml.contains("musl-tools"));
    // `target` reaches the build and the path of the built binary.
    assert!(yml.contains(r#"${TARGET:+--target "$TARGET"}"#));
    assert!(yml.contains("agentkit_app/target/${TARGET:+$TARGET/}release/agentkit"));
    // Static linking and a start on Alpine are checked, after the build.
    let check = pos(&yml, "name: musl binary is static and starts on Alpine");
    assert!(pos(&yml, "name: Build") < check);
    let step = &yml[check..];
    assert!(step.contains("statically linked"));
    assert!(step.contains("alpine:3"));
    assert!(step.contains("--network none"));
    assert!(step.contains(":ro"));
}

#[test]
fn release_workflow_checks_the_sandbox_in_the_musl_build() {
    // #292: Landlock goes through libc syscall wrappers; the musl build must
    // enforce `--sandbox` too. Fails only where the runner kernel has Landlock.
    let yml = repo_file(".github/workflows/release.yml");
    let check = pos(&yml, "name: musl binary enforces the sandbox");
    assert!(pos(&yml, "name: Build") < check);
    let step = &yml[check..];
    let step = &step[..step.find("- name:").unwrap_or(step.len())];
    assert!(step.contains("matrix.target == 'x86_64-unknown-linux-musl'"));
    assert!(step.contains("--sandbox --demo"));
    assert!(step.contains("/sys/kernel/security/lsm"));
    assert!(step.contains("exit 1"));
}

#[test]
fn cli_upgrade_keeps_a_musl_build_on_the_musl_asset() {
    // #292: `agentkit --upgrade` must pass the libc of its own build to the
    // asset choice; `fuehre_upgrade_aus` would pick the glibc asset on musl.
    let src = repo_file("agentkit_app/src/bin/agentkit/verben.rs").replace("\r\n", "\n");
    // The variant with the `upgrade` feature; the other one only refuses.
    let start = pos(&src, "fn run_upgrade_cmd(gewuenscht");
    let body = &src[start..];
    let body = &body[..body.find("\n}\n").expect("end of run_upgrade_cmd")];
    assert!(body.contains(r#"cfg!(target_env = "musl")"#));
    assert!(body.contains("upgrade::upgrade_with_libc("));
    assert!(!body.contains("fuehre_upgrade_aus("));
}

#[test]
fn action_keeps_the_glibc_asset() {
    // #292: the Action stays on the glibc asset; the musl assets are for
    // manual downloads (e.g. Alpine).
    let yml = repo_file("action.yml");
    for line in yml.lines().filter(|l| l.contains("asset=")) {
        assert!(
            !line.contains("musl"),
            "action.yml downloads a musl asset: {line}"
        );
    }
}

fn pos(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not found"))
}
