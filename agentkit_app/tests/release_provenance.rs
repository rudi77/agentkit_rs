//! Offline checks for the signing boundary in the release workflow (#310).

const WORKFLOW: &str = include_str!("../../.github/workflows/release.yml");

#[test]
fn only_the_release_job_can_sign_and_publish_attestations() {
    let (_, release) = WORKFLOW.split_once("\n  release:").unwrap();
    let (job, _) = release.split_once("\n    steps:").unwrap();
    for grant in ["id-token: write", "attestations: write"] {
        assert!(
            job.lines().any(|line| line.trim() == grant),
            "missing {grant} in release"
        );
        assert_eq!(
            WORKFLOW.matches(grant).count(),
            1,
            "only release may have {grant}"
        );
    }
}

#[test]
fn release_attests_the_entire_upload_after_generating_checksums() {
    let (_, release) = WORKFLOW.split_once("\n  release:").unwrap();
    let mut steps = release.split("\n      - ");
    steps
        .find(|s| s.contains("mv \"$RUNNER_TEMP/SHA256SUMS\" SHA256SUMS"))
        .expect("finish SHA256SUMS before signing");
    let attest = steps
        .find(|s| s.contains("uses: actions/attest@"))
        .expect("attest the finished assets");
    let upload = steps
        .find(|s| s.contains("uses: softprops/action-gh-release@"))
        .expect("publish only after signing");

    let guard = upload
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("if:"))
        .unwrap();
    assert!(attest.lines().any(|line| line.trim() == guard));
    assert!(!attest.contains("continue-on-error"));
    assert!(attest
        .lines()
        .any(|line| line.trim() == "subject-path: artifacts/*"));
    assert!(upload
        .lines()
        .any(|line| line.trim() == "files: artifacts/*"));
}
