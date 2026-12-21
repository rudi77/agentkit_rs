//! Under Git isolation the verifier sees the item's diff (issue #305): the
//! independent review item and the peer review get the change of the item
//! branch against its starting point in their brief, the human approval note
//! names the command for it, and the predecessors' changes stay out. All
//! tests work on real, temporary Git repositories.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::{new_cancel, AgentEvent};
use agentkit_work::{
    run_to_completion, AgentExecutor, AgentWorkPackage, CompletionReason, ExecutorKind,
    PeerReviewRequest, ProjectStatus, RunStatus, RunnerConfig, VerificationPolicy, WorkBudget,
    WorkEvent, WorkItem, WorkItemKind, WorkItemStatus, WorkProgress, WorkProject, WorkRun,
    WorkStore, WorkSubmission, WorkToolCtx,
};

// ------------------------------------------------------------------ helpers

fn tmp_dir(name: &str) -> PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_review_diff_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_repo(name: &str) -> (PathBuf, String) {
    let dir = tmp_dir(name);
    let base = agentkit_work::git::init_repo_with_commit(&dir.to_string_lossy());
    (dir, base)
}

fn setup(store: &WorkStore, base_revision: Option<&str>, git_isolation: bool) {
    store
        .submit(WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Review the item diff.".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation,
            },
        })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-1".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: base_revision.map(str::to_string),
                base_branch: base_revision.map(|_| "main".to_string()),
                completion_reason: None,
            },
        })
        .unwrap();
}

fn add(store: &WorkStore, id: &str, deps: &[&str], policy: VerificationPolicy) {
    add_with_attempts(store, id, deps, policy, 1);
}

fn add_with_attempts(
    store: &WorkStore,
    id: &str,
    deps: &[&str],
    policy: VerificationPolicy,
    max_attempts: u32,
) {
    store
        .submit(WorkEvent::WorkItemCreated {
            item: WorkItem {
                id: id.into(),
                run_id: "R-1".into(),
                title: format!("Item {id}"),
                description: "Write the file.".into(),
                kind: WorkItemKind::Implementation,
                status: WorkItemStatus::Pending,
                priority: 5,
                seq: agentkit_work::id_order(id),
                required_role: None,
                dependencies: deps.iter().map(|d| d.to_string()).collect(),
                acceptance_criteria: vec!["The file exists.".into()],
                verification_policy: policy,
                verifies: None,
                claims_promoted: false,
                executor: ExecutorKind::SingleAgent,
                attempt_count: 0,
                max_attempts,
                updated_at_ms: 0,
            },
        })
        .unwrap();
}

fn cfg(workspace: &Path) -> RunnerConfig {
    RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: workspace.to_string_lossy().to_string(),
        graph: None,
    }
}

/// Each implementation item writes its file (`files`) and submits; a later
/// attempt of the same item writes `retry.txt` instead. A review item
/// records whether the reviewed file is in its workspace and fails, so the
/// run ends. Every peer review records its prompt; the first
/// `peer_rejections` reject, the rest approve.
struct Writer {
    files: HashMap<&'static str, (&'static str, &'static str)>,
    review_sees_file: Mutex<Vec<bool>>,
    peer_prompts: Mutex<Vec<String>>,
    attempts: Mutex<HashMap<String, usize>>,
    peer_rejections: Mutex<usize>,
}

impl Writer {
    fn new(files: &[(&'static str, &'static str, &'static str)]) -> Self {
        Writer {
            files: files
                .iter()
                .map(|(id, file, content)| (*id, (*file, *content)))
                .collect(),
            review_sees_file: Mutex::new(Vec::new()),
            peer_prompts: Mutex::new(Vec::new()),
            attempts: Mutex::new(HashMap::new()),
            peer_rejections: Mutex::new(0),
        }
    }
}

impl AgentExecutor for Writer {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let ws = Path::new(&pkg.workspace);
        if pkg.item.kind == WorkItemKind::Review {
            self.review_sees_file
                .lock()
                .unwrap()
                .push(ws.join("feature.txt").exists());
            return Err("review ends here".to_string());
        }
        let earlier = {
            let mut attempts = self.attempts.lock().unwrap();
            let n = attempts.entry(pkg.item.id.clone()).or_insert(0);
            *n += 1;
            *n - 1
        };
        let (file, content) = if earlier == 0 {
            self.files[pkg.item.id.as_str()]
        } else {
            ("retry.txt", "from the retry\n")
        };
        std::fs::write(ws.join(file), content).unwrap();
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: format!("{file} written."),
            criteria: vec![],
        });
        Ok("done".to_string())
    }

    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.peer_prompts.lock().unwrap().push(req.prompt.clone());
        let reject = {
            let mut left = self.peer_rejections.lock().unwrap();
            let reject = *left > 0;
            *left = left.saturating_sub(1);
            reject
        };
        Ok(if reject {
            "Not yet.\nVERDICT: REJECTED".to_string()
        } else {
            "Looks right.\nVERDICT: APPROVED".to_string()
        })
    }
}

fn run(store: &Arc<WorkStore>, executor: &Writer, ws: &Path) -> (CompletionReason, Vec<String>) {
    let mut notes = Vec::new();
    let reason = run_to_completion(store, "R-1", executor, &cfg(ws), &new_cancel(), &mut |p| {
        if let WorkProgress::Note(n) = p {
            notes.push(n);
        }
    })
    .unwrap()
    .reason;
    (reason, notes)
}

// -------------------------------------------------------------------- tests

/// The independent review item runs in the operator's workspace, where the
/// unmerged item branch is not checked out. Its description carries the
/// diff, so the reviewer judges code it can actually see.
#[test]
fn independent_review_item_gets_the_diff_of_the_item_branch() {
    let (dir, base) = git_repo("independent");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::IndependentAgent);
    let executor = Writer::new(&[("W-1", "feature.txt", "the new feature line\n")]);

    run(&store, &executor, &dir);

    let state = store.snapshot();
    let review = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Review)
        .expect("review item was created");
    let d = &review.description;
    assert!(
        d.contains("+the new feature line"),
        "added line missing:\n{d}"
    );
    assert!(d.contains("feature.txt"), "file name missing:\n{d}");
    assert!(
        d.contains(&format!(
            "git diff --no-ext-diff --no-textconv {base} refs/heads/work/demo/W-1"
        )),
        "diff command missing:\n{d}"
    );
    assert!(
        !d.contains("- `work/demo/W-1`"),
        "the branch must not be listed as a file to read:\n{d}"
    );
    let seen = executor.review_sees_file.lock().unwrap().clone();
    assert!(
        !seen.is_empty() && seen.iter().all(|sees| !sees),
        "the reviewer's workspace must not hold the change: {seen:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The peer reviewer works in the worktree; the brief adds which lines
/// changed.
#[test]
fn peer_review_brief_gets_the_diff_under_git_isolation() {
    let (dir, base) = git_repo("peer");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::PeerReview);
    let executor = Writer::new(&[("W-1", "feature.txt", "peer reviewed line\n")]);

    let (reason, _) = run(&store, &executor, &dir);

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let prompts = executor.peer_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let p = &prompts[0];
    assert!(p.contains("## Changes of this attempt"), "{p}");
    assert!(p.contains("+peer reviewed line"), "{p}");
    assert!(
        p.contains(&format!(
            "git diff --no-ext-diff --no-textconv {base} refs/heads/work/demo/W-1"
        )),
        "{p}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The diff starts after the merged predecessors: the reviewer of W-2 sees
/// W-2's change, not W-1's again.
#[test]
fn diff_leaves_out_the_changes_of_predecessors() {
    let (dir, base) = git_repo("predecessors");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::None);
    add(&store, "W-2", &["W-1"], VerificationPolicy::PeerReview);
    let executor = Writer::new(&[
        ("W-1", "first.txt", "from the predecessor\n"),
        ("W-2", "second.txt", "from the reviewed item\n"),
    ]);

    let (reason, _) = run(&store, &executor, &dir);

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let w1_tip = git(&dir, &["rev-parse", "work/demo/W-1"]);
    let prompts = executor.peer_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let p = &prompts[0];
    assert!(p.contains("+from the reviewed item"), "{p}");
    assert!(!p.contains("from the predecessor"), "{p}");
    assert!(
        p.contains(&format!(
            "git diff --no-ext-diff --no-textconv {w1_tip} refs/heads/work/demo/W-2"
        )),
        "the starting point is the predecessor's tip:\n{p}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A human approver gets the command that shows the change: the operator's
/// working tree does not hold it.
#[test]
fn human_approval_note_names_the_diff_command() {
    let (dir, base) = git_repo("human");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::HumanApproval);
    let executor = Writer::new(&[("W-1", "feature.txt", "awaiting a human\n")]);

    let (reason, notes) = run(&store, &executor, &dir);

    assert_eq!(reason, CompletionReason::AwaitingVerification);
    let expected =
        format!("Changes: 'git diff --no-ext-diff --no-textconv {base} refs/heads/work/demo/W-1'");
    assert!(
        notes.iter().any(|n| n.contains(&expected)),
        "note with '{expected}' missing: {notes:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Without Git isolation the reviewer reads the shared workspace, which
/// holds the change; there is no branch to compare and no diff section.
#[test]
fn without_git_isolation_the_brief_has_no_diff_section() {
    let dir = tmp_dir("plain");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, None, false);
    add(&store, "W-1", &[], VerificationPolicy::PeerReview);
    let executor = Writer::new(&[("W-1", "feature.txt", "plain\n")]);

    let (reason, notes) = run(&store, &executor, &dir);

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let prompts = executor.peer_prompts.lock().unwrap();
    assert!(!prompts[0].contains("## Changes of this attempt"));
    assert!(notes.iter().all(|n| !n.contains("git diff")));
    std::fs::remove_dir_all(&dir).ok();
}

/// A rejected attempt's commit stays on the branch and is merged with it
/// later. With predecessors, the retry's diff still starts after their
/// merge, so the reviewer of the retry sees the rejected attempt's change
/// too, not only the retry's own.
#[test]
fn retry_diff_after_predecessors_keeps_the_rejected_attempts_change() {
    let (dir, base) = git_repo("retry");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::None);
    add_with_attempts(&store, "W-2", &["W-1"], VerificationPolicy::PeerReview, 2);
    let executor = Writer::new(&[
        ("W-1", "first.txt", "from the predecessor\n"),
        ("W-2", "second.txt", "from the rejected attempt\n"),
    ]);
    *executor.peer_rejections.lock().unwrap() = 1;

    let (reason, _) = run(&store, &executor, &dir);

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let w1_tip = git(&dir, &["rev-parse", "work/demo/W-1"]);
    let prompts = executor.peer_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2, "one rejected, one approved review");
    let retry = &prompts[1];
    assert!(retry.contains("+from the retry"), "{retry}");
    assert!(
        retry.contains("+from the rejected attempt"),
        "the rejected attempt's commit is still on the branch:\n{retry}"
    );
    assert!(!retry.contains("from the predecessor"), "{retry}");
    assert!(
        retry.contains(&format!(
            "git diff --no-ext-diff --no-textconv {w1_tip} refs/heads/work/demo/W-2"
        )),
        "{retry}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A tag named like the item branch does not stand in for the branch: the
/// diff names the branch in full.
#[test]
fn a_tag_named_like_the_item_branch_does_not_replace_it() {
    let (dir, base) = git_repo("tag");
    git(&dir, &["tag", "work/demo/W-1", &base]);
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, Some(&base), true);
    add(&store, "W-1", &[], VerificationPolicy::PeerReview);
    let executor = Writer::new(&[("W-1", "feature.txt", "on the branch, not the tag\n")]);

    run(&store, &executor, &dir);

    let prompts = executor.peer_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("+on the branch, not the tag"),
        "{}",
        prompts[0]
    );
    std::fs::remove_dir_all(&dir).ok();
}
