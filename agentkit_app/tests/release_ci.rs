//! A release is published only from a commit that passes CI (#434). Text checks
//! on the workflow files; they need no network.

const CI: &str = include_str!("../../.github/workflows/ci.yml");
const RELEASE: &str = include_str!("../../.github/workflows/release.yml");

/// The lines of one job in `release.yml`, up to the next key at its level.
fn job(name: &str) -> Vec<&'static str> {
    RELEASE
        .lines()
        .skip_while(|line| *line != format!("  {name}:"))
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("   "))
        .map(str::trim)
        .collect()
}

/// The CI jobs run as part of a release, so their actions are pinned as well.
#[test]
fn ci_workflow_pins_every_action_to_a_commit_sha() {
    let uses: Vec<&str> = CI
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once("uses: "))
        .map(|(_, action)| action)
        .collect();
    assert!(!uses.is_empty());
    for action in uses {
        let (spec, version) = action.split_once(" # ").unwrap_or((action, ""));
        let sha = spec.split_once('@').map_or("", |(_, sha)| sha);
        assert!(
            sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
            "not pinned to a commit: {action}"
        );
        assert!(!version.is_empty(), "no version comment: {action}");
    }
}

/// Whatever the release job downloads gets signed and published.
#[test]
fn release_job_downloads_only_artifacts_of_its_build_jobs() {
    assert!(job("release").contains(&r#"pattern: "{agentkit-*,ctxman-crate}""#));
    assert!(!CI.contains("upload-artifact"));
    let mut names: Vec<&str> = RELEASE
        .lines()
        .filter_map(|line| line.trim().strip_prefix("asset: "))
        .collect();
    assert_eq!(names.len(), 12);
    names.push("agentkit-pakete");
    assert!(names.iter().all(|name| name.starts_with("agentkit-")));
    // Every upload has one of these names, so the pattern misses none.
    let uploads: Vec<&str> = RELEASE
        .split("uses: actions/upload-artifact@")
        .skip(1)
        .filter_map(|step| step.split_once(" name: ")?.1.lines().next())
        .collect();
    assert_eq!(
        uploads,
        ["${{ matrix.asset }}", "agentkit-pakete", "ctxman-crate"]
    );
}

#[test]
fn release_job_needs_the_ci_workflow_of_the_same_commit() {
    // A path without a ref runs the file from the commit of the release run.
    assert!(job("ci").contains(&"uses: ./.github/workflows/ci.yml"));
    assert!(
        !job("ci").iter().any(|line| line.starts_with("if:")),
        "a skipped CI job must not be possible"
    );
    let release = job("release");
    let needs = release
        .iter()
        .find_map(|line| line.strip_prefix("needs: ["))
        .expect("the release job needs other jobs");
    let needs: Vec<&str> = needs.trim_end_matches(']').split(", ").collect();
    assert_eq!(needs, ["ci", "build", "ctxman"]);
    assert!(CI.lines().any(|line| line == "  workflow_call:"));
}

/// Every workflow, also a new one: a tag can be moved to other code, a commit
/// cannot. Local reusable workflows (`./…`) come from the same commit anyway.
#[test]
fn every_workflow_pins_its_actions_to_a_commit_sha() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows");
    let mut pinned = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if !path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines().map(str::trim) {
            let key = line.strip_prefix("- ").unwrap_or(line);
            let Some(action) = key.strip_prefix("uses:").map(str::trim) else {
                continue;
            };
            if action.starts_with("./") {
                continue;
            }
            let spec = action.split_once(" #").map_or(action, |(spec, _)| spec);
            let sha = spec.trim().split_once('@').map_or("", |(_, sha)| sha);
            assert!(
                sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                "{}: not pinned to a commit: {action}",
                path.display()
            );
            pinned += 1;
        }
    }
    assert!(pinned > 0, "no action found in {dir}");
}
