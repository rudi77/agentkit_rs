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

/// The value of every `uses` key in `workflow` with the comment of its line. A
/// scan of the lines, no YAML parser: it knows the key as a list item, in a flow
/// mapping and in quotes. A value it cannot read comes back empty and so counts
/// as not pinned.
fn used_actions(workflow: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    for line in workflow.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let (code, comment) = line.split_once(" #").unwrap_or((line, ""));
        for (at, _) in code.match_indices("uses") {
            let before = code[..at].trim_end_matches(['"', '\'']);
            let after = code[at + "uses".len()..].trim_start_matches(['"', '\'']);
            let is_key = before.is_empty() || before.ends_with([' ', '{', ',']);
            let Some(value) = after.trim_start().strip_prefix(':').filter(|_| is_key) else {
                continue;
            };
            let value = value.split([',', '}']).next().unwrap_or("").trim();
            found.push((value.trim_matches(['"', '\'']), comment.trim()));
        }
    }
    found
}

/// Whether a `uses` value needs no change: a commit with its version as a
/// comment, or a local reusable workflow (`./…`), which comes from the same
/// commit anyway.
fn is_pinned(action: &str, version: &str) -> bool {
    let sha = action.split_once('@').map_or("", |(_, sha)| sha);
    let is_commit = sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit());
    action.starts_with("./") || (is_commit && !version.is_empty())
}

#[test]
fn the_pin_check_reads_every_way_to_write_an_action() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let forms = [
        "uses: ACTION",
        "- uses: ACTION",
        "-   uses:   ACTION",
        "- { uses: ACTION }",
        "- {name: x, uses: ACTION, with: {a: b}}",
        "- uses: 'ACTION'",
        "- \"uses\": \"ACTION\"",
    ];
    for form in forms {
        let check = |action: &str, comment: &str| {
            let line = format!("      {}{comment}", form.replace("ACTION", action));
            let found = used_actions(&line);
            assert_eq!(found.len(), 1, "{line}");
            assert_eq!(found[0].0, action, "{line}");
            is_pinned(found[0].0, found[0].1)
        };
        assert!(check(&format!("a/b@{sha}"), " # v7"), "{form}");
        assert!(!check(&format!("a/b@{sha}"), ""), "{form}: no version");
        assert!(!check("a/b@v7", " # v7"), "{form}: a tag");
        assert!(check("./.github/workflows/ci.yml", ""), "{form}: local");
    }
    // The value on the next line is not read, so it does not pass.
    assert_eq!(used_actions("- uses:\n    a/b@v7"), [("", "")]);
    assert!(used_actions("# uses: a/b@v7\nname: reuses: x").is_empty());
}

/// Every workflow, also a new one: a tag can be moved to other code, a commit
/// cannot.
#[test]
fn every_workflow_pins_its_actions_to_a_commit_sha() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows");
    let mut actions = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if !path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (action, version) in used_actions(&text) {
            assert!(
                is_pinned(action, version),
                "{}: not pinned to a commit with a version comment: {action:?}",
                path.display()
            );
            actions += 1;
        }
    }
    assert!(actions > 0, "no action found in {dir}");
}
