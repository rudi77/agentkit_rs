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
