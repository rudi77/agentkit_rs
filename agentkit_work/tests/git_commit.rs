//! Git isolation: a success in the journal means that the work is committed
//! on the item branch, also after a failed `git commit` or a crash.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::{new_cancel, AgentEvent, Cancel, EventData, ExitCode, ToolRegistry};
use agentkit_work::{
    dispatch_with_io, recover_all, register_work_tools, run_to_completion, AgentExecutor,
    AgentWorkPackage, ArtifactKind, AttemptStatus, CompletionReason, ExecutorKind, FailureKind,
    PeerReviewRequest, ProjectStatus, RecoveryReport, RunStatus, RunnerConfig, VerificationPolicy,
    WorkArtifact, WorkBudget, WorkCliDeps, WorkError, WorkEvent, WorkItem, WorkItemKind,
    WorkItemStatus, WorkProject, WorkRun, WorkStore, WorkSubmission, WorkToolCtx,
};

// ------------------------------------------------------------------ helpers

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

/// A repository with one commit and a project with Git isolation in it.
struct Project {
    ws: PathBuf,
    store: Arc<WorkStore>,
}

impl Project {
    fn new(name: &str) -> Self {
        Self::with_budget(name, WorkBudget::default())
    }

    fn with_budget(name: &str, budget: WorkBudget) -> Self {
        static NR: AtomicUsize = AtomicUsize::new(0);
        let nr = NR.fetch_add(1, Ordering::Relaxed);
        let ws = std::env::temp_dir().join(format!(
            "agentkit_work_git_commit_{name}_{}_{nr}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let base = agentkit_work::git::init_repo_with_commit(&ws.to_string_lossy());
        let store = Arc::new(WorkStore::open(ws.join(".agentkit/work/demo")).unwrap());
        store
            .submit(WorkEvent::ProjectCreated {
                project: WorkProject {
                    id: "demo".into(),
                    title: "Demo".into(),
                    objective: "Keep the work.".into(),
                    workspace: ws.to_string_lossy().to_string(),
                    status: ProjectStatus::Active,
                    created_at_ms: 0,
                    budget,
                    git_isolation: true,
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
                    base_revision: Some(base),
                    base_branch: Some("main".into()),
                    completion_reason: None,
                },
            })
            .unwrap();
        Project { ws, store }
    }

    fn add(&self, id: &str, deps: &[&str], policy: VerificationPolicy) {
        self.store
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
                    acceptance_criteria: vec![],
                    verification_policy: policy,
                    verifies: None,
                    claims_promoted: false,
                    executor: ExecutorKind::SingleAgent,
                    attempt_count: 0,
                    max_attempts: 3,
                    updated_at_ms: 0,
                },
            })
            .unwrap();
    }

    fn run(&self, executor: &Script) -> Result<CompletionReason, WorkError> {
        let cfg = RunnerConfig {
            agent_id: "worker-1".into(),
            lease_secs: 600,
            heartbeat_secs: 30,
            workspace: self.ws.to_string_lossy().to_string(),
            graph: None,
        };
        run_to_completion(
            &self.store,
            "R-1",
            executor,
            &cfg,
            &new_cancel(),
            &mut |_| {},
        )
        .map(|outcome| outcome.reason)
    }

    /// Like [`Self::run`], with any executor and the stop switch in hand.
    fn run_with(&self, executor: &dyn AgentExecutor, cancel: &Cancel) -> CompletionReason {
        let cfg = RunnerConfig {
            agent_id: "worker-1".into(),
            lease_secs: 600,
            heartbeat_secs: 30,
            workspace: self.ws.to_string_lossy().to_string(),
            graph: None,
        };
        run_to_completion(&self.store, "R-1", executor, &cfg, cancel, &mut |_| {})
            .unwrap()
            .reason
    }

    fn worktree(&self, id: &str) -> PathBuf {
        self.store.dir().unwrap().join("worktrees").join(id)
    }

    /// Claims `id` as `attempt` and creates its worktree: the state of a
    /// process that dies during the attempt.
    fn claim_with_worktree(&self, id: &str, attempt: &str) -> PathBuf {
        self.store
            .submit(WorkEvent::WorkItemClaimed {
                item: id.into(),
                agent: "worker-1".into(),
                attempt: attempt.into(),
                lease_expires_ms: 1,
                at_ms: 0,
            })
            .unwrap();
        let worktree = self.worktree(id);
        agentkit_work::git::ensure_worktree(
            &self.ws.to_string_lossy(),
            &worktree,
            &format!("work/demo/{id}"),
            "main",
        )
        .unwrap();
        worktree
    }

    fn succeed_attempt(&self) {
        self.store
            .submit(WorkEvent::AttemptFinished {
                attempt: "A-1".into(),
                status: AttemptStatus::Succeeded,
                summary: Some("done".into()),
                failure: None,
                steps: 2,
                tool_calls: 1,
                at_ms: 1,
            })
            .unwrap();
    }

    fn submit_for_verification(&self, id: &str) {
        self.store
            .submit(WorkEvent::WorkItemSubmittedForVerification {
                item: id.into(),
                attempt: "A-1".into(),
                at_ms: 1,
            })
            .unwrap();
    }

    fn commit_in(&self, worktree: &Path) -> String {
        agentkit_work::git::commit_all(&worktree.to_string_lossy(), "work")
            .unwrap()
            .unwrap()
    }

    fn journal_commit(&self, id: &str, commit: &str) {
        self.store
            .submit(WorkEvent::ArtifactCreated {
                artifact: WorkArtifact {
                    id: "F-1".into(),
                    work_item_id: id.into(),
                    attempt_id: "A-1".into(),
                    kind: ArtifactKind::GitCommit,
                    rel_path: format!("work/demo/{id}"),
                    summary: format!("Commit {commit}"),
                    created_at_ms: 1,
                    commit_id: Some(commit.into()),
                },
            })
            .unwrap();
    }

    fn recover(&self) -> RecoveryReport {
        recover_all(&self.store, 5).unwrap()
    }

    fn status(&self, id: &str) -> WorkItemStatus {
        self.store.snapshot().items[id].status
    }

    fn cleanup(self) {
        let ws = self.ws.clone();
        drop(self);
        std::fs::remove_dir_all(ws).ok();
    }
}

type Step = Box<dyn FnOnce(&Path) -> Result<(), String> + Send>;

/// Plays one step per attempt. Peer reviews answer with `verdicts` in order
/// (approve when none is left) and record their prompts.
struct Script {
    steps: Mutex<VecDeque<Step>>,
    verdicts: Mutex<VecDeque<&'static str>>,
    prompts: Mutex<Vec<String>>,
}

impl Script {
    fn new(steps: Vec<Step>) -> Self {
        Script {
            steps: Mutex::new(steps.into()),
            verdicts: Mutex::new(VecDeque::new()),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

impl AgentExecutor for Script {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let step = self.steps.lock().unwrap().pop_front();
        let step = step.ok_or("no step left")?;
        step(Path::new(&pkg.workspace))?;
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".into(),
            criteria: vec![],
        });
        Ok("done".into())
    }

    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.prompts.lock().unwrap().push(req.prompt.clone());
        let verdict = self.verdicts.lock().unwrap().pop_front();
        Ok(format!("VERDICT: {}", verdict.unwrap_or("APPROVED")))
    }
}

fn write(file: &'static str) -> Step {
    Box::new(move |ws| {
        std::fs::write(ws.join(file), format!("content of {file}\n")).unwrap();
        Ok(())
    })
}

/// An attempt that changes nothing and expects `file` in its worktree.
fn finds(file: &'static str) -> Step {
    Box::new(move |ws| {
        assert!(ws.join(file).exists(), "{file} is missing");
        Ok(())
    })
}

/// W-1 is verified by `command`. Its attempt A-1 committed `feature.txt`, was
/// interrupted during the verification and is released. Returns the commit.
fn retry_on_retained_commit(project: &Project, command: &str) -> String {
    let command = command.to_string();
    project.add("W-1", &[], VerificationPolicy::AutomatedTests { command });
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    let commit = project.commit_in(&worktree);
    project.journal_commit("W-1", &commit);
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    assert_eq!(project.recover().released_items, ["W-1"]);
    commit
}

fn install_hook(ws: &Path, script: &str) -> PathBuf {
    let hook = ws.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    hook
}

// ------------------------------------------------------------ failed commit

/// A pre-commit hook rejects the work of W-2: the attempt fails with Git's
/// message, the run stops, and nothing is lost. After the hook is fixed, the
/// next run continues on the kept work and delivers it.
#[test]
fn a_rejecting_commit_hook_fails_the_attempt_and_keeps_the_work_for_the_next_run() {
    let project = Project::new("hook");
    project.add("W-1", &[], VerificationPolicy::None);
    project.add("W-2", &["W-1"], VerificationPolicy::None);
    let hook = install_hook(
        &project.ws,
        "#!/bin/sh\nif git diff --cached --name-only | grep -q feature.txt; then\n  \
         echo 'lint: feature.txt is not formatted' >&2\n  exit 1\nfi\n",
    );

    let err = project
        .run(&Script::new(vec![write("first.txt"), write("feature.txt")]))
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("W-2") && err.contains("lint: feature.txt"),
        "{err}"
    );
    let state = project.store.snapshot();
    let attempt = &state.attempts["A-2"];
    assert_eq!(attempt.status, AttemptStatus::Failed);
    let failure = attempt.failure.as_ref().unwrap();
    assert_eq!(failure.kind, FailureKind::CommitFailure);
    assert!(failure.message.contains("lint: feature.txt"), "{failure:?}");
    assert_eq!(state.items["W-2"].status, WorkItemStatus::Pending);
    assert_eq!(state.items["W-2"].attempt_count, 1);
    assert!(project.worktree("W-2").join("feature.txt").exists());

    std::fs::remove_file(hook).unwrap();
    assert_eq!(project.recover(), RecoveryReport::default());
    let second = Script::new(vec![Box::new(|ws: &Path| {
        assert!(ws.join("first.txt").exists(), "the predecessor's work");
        assert!(ws.join("feature.txt").exists(), "the uncommitted work");
        Ok(())
    })]);

    assert_eq!(
        project.run(&second).unwrap(),
        CompletionReason::AllItemsDone
    );
    assert!(project.ws.join("feature.txt").exists());
    assert!(git(&project.ws, &["ls-files"]).contains("feature.txt"));
    project.cleanup();
}

/// With a free worker slot the failed item must not start again before the
/// run stops: a second attempt would cost another try and the kept work.
#[test]
fn a_failed_commit_starts_no_further_attempt_with_a_free_worker() {
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..WorkBudget::default()
    };
    for _ in 0..5 {
        let project = Project::with_budget("parallel", budget.clone());
        project.add("W-1", &[], VerificationPolicy::None);
        install_hook(&project.ws, "#!/bin/sh\nexit 1\n");
        let executor = Script::new(vec![write("feature.txt"), write("second.txt")]);

        project.run(&executor).unwrap_err();

        assert_eq!(project.store.snapshot().attempts.len(), 1);
        assert_eq!(project.store.snapshot().items["W-1"].attempt_count, 1);
        assert!(project.worktree("W-1").join("feature.txt").exists());
        project.cleanup();
    }
}

/// The journal promises the commit with the success, so the commit has to
/// come first in it.
#[test]
fn the_commit_is_journaled_before_the_success() {
    let project = Project::new("order");
    project.add("W-1", &[], VerificationPolicy::None);
    project
        .run(&Script::new(vec![write("feature.txt")]))
        .unwrap();

    let journal = std::fs::read_to_string(project.store.dir().unwrap().join("work.jsonl")).unwrap();
    let line = |needles: [&str; 2]| {
        journal
            .lines()
            .position(|l| !l.contains("snapshot") && needles.iter().all(|n| l.contains(n)))
            .unwrap_or_else(|| panic!("{needles:?} in {journal}"))
    };
    let commit = line(["artifact_created", "git_commit"]);
    let success = line(["attempt_finished", "succeeded"]);
    assert!(commit < success, "{journal}");
    project.cleanup();
}

/// A commit on a detached HEAD would never reach the integration.
#[test]
fn work_on_a_detached_head_is_no_success() {
    let project = Project::new("detached");
    project.add("W-1", &[], VerificationPolicy::None);
    let executor = Script::new(vec![Box::new(|ws: &Path| {
        git(ws, &["checkout", "--detach"]);
        std::fs::write(ws.join("feature.txt"), "x").unwrap();
        Ok(())
    })]);

    let err = project.run(&executor).unwrap_err().to_string();

    assert!(
        err.contains("detached HEAD") && err.contains("work/demo/W-1"),
        "{err}"
    );
    let state = project.store.snapshot();
    let failure = state.attempts["A-1"].failure.as_ref().unwrap();
    assert_eq!(failure.kind, FailureKind::CommitFailure);
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);
    project.cleanup();
}

/// A verification command that drops the commit from the branch: the passed
/// check does not complete the item.
#[test]
fn a_check_that_moves_the_branch_does_not_complete_the_item() {
    let project = Project::new("moved_by_check");
    let command = "git reset --hard main".to_string();
    project.add("W-1", &[], VerificationPolicy::AutomatedTests { command });

    let err = project
        .run(&Script::new(vec![write("feature.txt")]))
        .unwrap_err()
        .to_string();

    assert!(err.contains("not in branch"), "{err}");
    assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
    project.cleanup();
}

/// A-1 committed its work, but its verification was interrupted. A-2 finds the
/// work complete and changes nothing, so it has no commit of its own. A check
/// that drops the commit of A-1 must not complete the item; the error names
/// the commit, so that it can be restored.
#[test]
fn a_check_that_drops_the_commit_of_an_earlier_attempt_does_not_complete_the_item() {
    let project = Project::new("moved_by_check_retry");
    let commit = retry_on_retained_commit(&project, "git reset --hard main");

    let err = project
        .run(&Script::new(vec![finds("feature.txt")]))
        .unwrap_err()
        .to_string();

    assert!(err.contains(&commit), "{err}");
    assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
    let state = project.store.snapshot();
    let failure = state.attempts["A-2"].failure.as_ref().unwrap();
    assert_eq!(failure.kind, FailureKind::CommitFailure);
    // The named commit is enough to get the work back.
    git(&project.ws, &["branch", "restored", &commit]);
    let files = git(
        &project.ws,
        &["ls-tree", "-r", "--name-only", "refs/heads/restored"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    project.cleanup();
}

/// The same when the check drops the commit and then rejects: a retry on the
/// shortened branch would pass without it and nobody would learn of the loss.
/// Also when a later check of a composite cannot give a verdict.
#[test]
fn a_dropped_commit_is_reported_whatever_the_check_answers() {
    let tests = |command: &str| VerificationPolicy::AutomatedTests {
        command: command.to_string(),
    };
    let reset = "git reset --hard main";
    let cases = [
        (
            "rejected",
            tests("git show-ref --verify --quiet refs/heads/none"),
        ),
        ("review", VerificationPolicy::PeerReview),
        ("not_startable", tests("agentkit-no-such-program")),
    ];
    for (name, second) in cases {
        let project = Project::new(name);
        let policy = VerificationPolicy::Composite(vec![tests(reset), second]);
        project.add("W-1", &[], policy);
        let executor = Script::new(vec![write("feature.txt"), finds("feature.txt")]);
        executor.verdicts.lock().unwrap().push_back("REJECTED");

        let err = project.run(&executor).unwrap_err().to_string();

        assert!(err.contains("is no longer in branch"), "{name}: {err}");
        let state = project.store.snapshot();
        assert_eq!(state.attempts.len(), 1, "{name}: no retry");
        let failure = state.attempts["A-1"].failure.as_ref().unwrap();
        assert_eq!(failure.kind, FailureKind::CommitFailure, "{name}");
        project.cleanup();
    }
}

/// A rejection that leaves the branch alone is an ordinary retry.
#[test]
fn a_rejection_that_keeps_the_commits_leads_to_a_retry() {
    let project = Project::new("plain_rejection");
    let command = "git ls-files --error-unmatch second.txt".to_string();
    project.add("W-1", &[], VerificationPolicy::AutomatedTests { command });

    let reason = project
        .run(&Script::new(vec![write("first.txt"), write("second.txt")]))
        .unwrap();

    assert_eq!(reason, CompletionReason::AllItemsDone);
    project.cleanup();
}

/// A check that leaves the branch alone or commits on top of it passes, and
/// the retained commit is delivered.
#[test]
fn a_check_that_keeps_the_earlier_commits_completes_the_retry() {
    for command in [
        "git status",
        "git -c user.name=t -c user.email=t@example.com commit --allow-empty -m checked",
    ] {
        let project = Project::new("kept_by_check_retry");
        retry_on_retained_commit(&project, command);

        let reason = project
            .run(&Script::new(vec![finds("feature.txt")]))
            .unwrap();

        assert_eq!(reason, CompletionReason::AllItemsDone, "{command}");
        let files = git(&project.ws, &["ls-files"]);
        assert!(files.contains("feature.txt"), "{command}: {files}");
        project.cleanup();
    }
}

/// W-1 with `feature.txt` finished in A-1, but not committed: a hook, gone by
/// now, rejected the commit. Returns the path of the kept file.
fn uncommitted_work(project: &Project) -> PathBuf {
    project.add("W-1", &[], VerificationPolicy::None);
    let hook = install_hook(&project.ws, "#!/bin/sh\nexit 1\n");
    project
        .run(&Script::new(vec![write("feature.txt")]))
        .unwrap_err();
    std::fs::remove_file(hook).unwrap();
    project.worktree("W-1").join("feature.txt")
}

fn token_limit(max_tokens: u64) -> WorkBudget {
    WorkBudget {
        max_tokens: Some(max_tokens),
        ..WorkBudget::default()
    }
}

/// The next attempt finds the kept file and delivers it.
fn delivers_the_kept_work(project: &Project) {
    let reason = project
        .run(&Script::new(vec![finds("feature.txt")]))
        .unwrap();
    assert_eq!(reason, CompletionReason::AllItemsDone);
    let files = git(&project.ws, &["ls-files"]);
    assert!(files.contains("feature.txt"), "{files}");
}

/// A parallel attempt used up the budget after the claim, so nobody begins.
struct BudgetGone;

impl AgentExecutor for BudgetGone {
    fn execute(
        &self,
        _: &AgentWorkPackage,
        _: WorkToolCtx,
        store: Arc<WorkStore>,
        _: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        store
            .submit(WorkEvent::AttemptUsageRecorded {
                attempt: "A-1".into(),
                usage: agentkit_work::AttemptUsage {
                    input_tokens: 100,
                    ..Default::default()
                },
                at_ms: 0,
            })
            .unwrap();
        Ok("(max_steps erreicht)".into())
    }
}

/// Runs `act` on the worktree and the store, reports a model step, and returns
/// `answer` without a submission. The stop switch is set on the way if
/// `answer` is the sentinel of a stopped agent.
struct Ends<F> {
    act: F,
    answer: Result<&'static str, &'static str>,
    cancel: Cancel,
}

impl<F: Fn(&Path, &Arc<WorkStore>)> Ends<F> {
    fn new(answer: Result<&'static str, &'static str>, act: F) -> Self {
        let cancel = new_cancel();
        Ends {
            act,
            answer,
            cancel,
        }
    }
}

impl<F: Fn(&Path, &Arc<WorkStore>) + Sync> AgentExecutor for Ends<F> {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        _: WorkToolCtx,
        store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        on_event(&AgentEvent::new(
            agentkit::STEP,
            EventData::Step { step: 1 },
        ));
        (self.act)(Path::new(&pkg.workspace), &store);
        if self.answer == Ok(STOPPED) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        self.answer.map(String::from).map_err(String::from)
    }
}

const STOPPED: &str = "(abgebrochen)";

fn failure_kind(project: &Project, attempt: &str) -> FailureKind {
    let state = project.store.snapshot();
    state.attempts[attempt].failure.as_ref().unwrap().kind
}

/// An attempt that never began changed nothing: the uncommitted work of the
/// attempt before it stays, and the attempt after it delivers it.
#[test]
fn kept_changes_survive_an_attempt_that_found_the_budget_used_up() {
    let project = Project::with_budget("not_begun", token_limit(100));
    let kept = uncommitted_work(&project);

    let reason = project.run_with(&BudgetGone, &new_cancel());

    assert_eq!(reason, CompletionReason::BudgetExceeded);
    assert!(kept.exists(), "the uncommitted work");
    let state = project.store.snapshot();
    assert_eq!(state.items["W-1"].attempt_count, 1);
    let attempt = &state.attempts["A-2"];
    assert_eq!(attempt.status, AttemptStatus::Interrupted);
    let failure = attempt.failure.as_ref().unwrap();
    assert!(failure.message.contains("budget"), "{failure:?}");

    project
        .store
        .submit(WorkEvent::BudgetUpdated {
            budget: token_limit(1000),
            at_ms: 0,
        })
        .unwrap();
    delivers_the_kept_work(&project);
    project.cleanup();
}

/// The same for a stop, however often it happens.
#[test]
fn kept_changes_survive_a_stop_that_changed_nothing() {
    let project = Project::new("stopped_untouched");
    let kept = uncommitted_work(&project);

    for attempt in ["A-2", "A-3"] {
        let executor = Ends::new(Ok(STOPPED), |_, _| {});
        let reason = project.run_with(&executor, &executor.cancel);
        assert_eq!(reason, CompletionReason::Canceled);
        assert!(kept.exists(), "the uncommitted work");
        assert_eq!(failure_kind(&project, attempt), FailureKind::CommitFailure);
        assert_eq!(project.store.snapshot().items["W-1"].attempt_count, 1);
    }

    delivers_the_kept_work(&project);
    project.cleanup();
}

/// An attempt that changed something is rolled back, whether it edited the kept
/// file (same length), added one, deleted one or committed. No event tells the
/// runtime about it.
#[test]
fn an_attempt_that_changed_the_kept_files_is_rolled_back() {
    let edit = |ws: &Path| std::fs::write(ws.join("feature.txt"), "CONTENT of feature.txt\n");
    let add = |ws: &Path| std::fs::write(ws.join("half.txt"), "x");
    let delete = |ws: &Path| std::fs::remove_file(ws.join("readme.txt"));
    let commit = |ws: &Path| {
        agentkit_work::git::commit_all(&ws.to_string_lossy(), "half").unwrap();
        Ok(())
    };
    type Change<'a> = &'a (dyn Fn(&Path) -> std::io::Result<()> + Sync);
    let changes: [(&str, Change); 4] = [
        ("edit", &edit),
        ("add", &add),
        ("delete", &delete),
        ("commit", &commit),
    ];
    for (name, change) in changes {
        let project = Project::new(name);
        let kept = uncommitted_work(&project);
        let executor = Ends::new(Ok(STOPPED), |ws, _| change(ws).unwrap());

        project.run_with(&executor, &executor.cancel);

        assert!(!kept.exists(), "{name}");
        assert!(!kept.with_file_name("half.txt").exists(), "{name}");
        assert_eq!(
            failure_kind(&project, "A-2"),
            FailureKind::Interrupted,
            "{name}"
        );
        project.cleanup();
    }
}

/// The worktree was not on the item branch, so A-2 got a new one: nothing of
/// A-1 is in it, and the journal must not say so.
#[test]
fn a_recreated_worktree_holds_no_kept_work() {
    let project = Project::new("recreated");
    let kept = uncommitted_work(&project);
    git(&project.worktree("W-1"), &["checkout", "--detach"]);
    let executor = Ends::new(Ok(STOPPED), |_, _| {});

    project.run_with(&executor, &executor.cancel);

    assert!(!kept.exists());
    assert_eq!(failure_kind(&project, "A-2"), FailureKind::Interrupted);
    project.cleanup();
}

/// An executor that fails before it changes anything, until no attempt is left:
/// the worktree still stays for the operator.
#[test]
fn kept_changes_survive_executor_errors_until_the_last_attempt() {
    let project = Project::new("executor_error");
    let kept = uncommitted_work(&project);

    let reason = project.run_with(&Ends::new(Err("no model"), |_, _| {}), &new_cancel());

    assert_eq!(reason, CompletionReason::Blocked);
    assert_eq!(project.status("W-1"), WorkItemStatus::Failed);
    assert!(kept.exists(), "the uncommitted work");
    let state = project.store.snapshot();
    let failure = state.attempts["A-3"].failure.as_ref().unwrap();
    assert_eq!(failure.kind, FailureKind::CommitFailure);
    assert!(failure.message.contains("no model"), "{failure:?}");
    project.cleanup();
}

/// Two predecessors contradict each other. The attempt fails before the agent
/// starts, and the worktree with the kept work is not removed.
#[test]
fn kept_changes_survive_a_conflict_between_predecessors() {
    let project = Project::new("predecessors");
    let commit_on = |branch: &str, text: &str| {
        git(&project.ws, &["checkout", "-q", "-b", branch, "main"]);
        std::fs::write(project.ws.join("readme.txt"), text).unwrap();
        agentkit_work::git::commit_all(&project.ws.to_string_lossy(), text).unwrap();
        git(&project.ws, &["checkout", "-q", "main"]);
    };
    for (nr, id) in ["W-1", "W-2"].into_iter().enumerate() {
        project.add(id, &[], VerificationPolicy::None);
        commit_on(&format!("work/demo/{id}"), id);
        let attempt = format!("A-{}", nr + 1);
        finish(&project, id, &attempt, None);
    }
    project.add("W-3", &["W-1", "W-2"], VerificationPolicy::None);
    let kept = project
        .claim_with_worktree("W-3", "A-3")
        .join("feature.txt");
    std::fs::write(&kept, "finished").unwrap();
    finish(&project, "W-3", "A-3", Some(FailureKind::CommitFailure));

    let reason = project.run_with(&Script::new(vec![]), &new_cancel());

    assert_eq!(reason, CompletionReason::Blocked);
    assert!(kept.exists(), "the uncommitted work");
    let state = project.store.snapshot();
    let failure = state.attempts["A-4"].failure.as_ref().unwrap();
    assert_eq!(failure.kind, FailureKind::CommitFailure);
    assert!(failure.message.contains("readme.txt"), "{failure:?}");
    project.cleanup();
}

/// Journals the end of `attempt` of `id`, claimed here if it is not yet.
fn finish(project: &Project, id: &str, attempt: &str, failure: Option<FailureKind>) {
    let submit = |event| project.store.submit(event).unwrap();
    if !project.store.snapshot().attempts.contains_key(attempt) {
        submit(WorkEvent::WorkItemClaimed {
            item: id.into(),
            agent: "worker-1".into(),
            attempt: attempt.into(),
            lease_expires_ms: 1,
            at_ms: 0,
        });
    }
    submit(WorkEvent::AttemptFinished {
        attempt: attempt.into(),
        status: failure.map_or(AttemptStatus::Succeeded, |_| AttemptStatus::Failed),
        summary: None,
        failure: failure.map(|kind| agentkit_work::FailureInfo {
            kind,
            message: "x".into(),
        }),
        steps: 1,
        tool_calls: 1,
        at_ms: 1,
    });
    let (item, attempt) = (id.to_string(), attempt.to_string());
    if failure.is_none() {
        submit(WorkEvent::WorkItemCompleted {
            item,
            attempt,
            at_ms: 1,
        });
        return;
    }
    submit(WorkEvent::WorkItemFailed {
        item: item.clone(),
        attempt,
        at_ms: 1,
    });
    submit(WorkEvent::WorkItemReleased {
        item,
        reason: "x".into(),
        at_ms: 1,
    });
}

/// The process dies right after the claim, before the agent starts.
#[test]
fn kept_changes_survive_a_crash_before_the_agent_starts() {
    let project = Project::new("crash_claimed");
    let kept = uncommitted_work(&project);
    project
        .store
        .submit(WorkEvent::WorkItemClaimed {
            item: "W-1".into(),
            agent: "worker-1".into(),
            attempt: "A-2".into(),
            lease_expires_ms: 1,
            at_ms: 0,
        })
        .unwrap();

    assert_eq!(project.recover().interrupted_attempts, ["A-2"]);

    assert_eq!(failure_kind(&project, "A-2"), FailureKind::CommitFailure);
    delivers_the_kept_work(&project);
    assert!(
        !kept.exists(),
        "the worktree is released after the delivery"
    );
    project.cleanup();
}

/// The process dies while the agent runs. The recovery happens inside the
/// attempt here, so that it finds what a dead process leaves behind.
#[test]
fn a_crash_during_the_agent_keeps_only_untouched_work() {
    for (change, expected) in [
        (false, FailureKind::CommitFailure),
        (true, FailureKind::Interrupted),
    ] {
        let project = Project::new("crash_running");
        uncommitted_work(&project);
        let executor = Ends::new(Err("dead"), |ws: &Path, store: &Arc<WorkStore>| {
            if store.snapshot().attempts["A-2"].finished_at_ms.is_some() {
                return;
            }
            if change {
                std::fs::write(ws.join("feature.txt"), "half").unwrap();
            }
            recover_all(store, u64::MAX).unwrap();
            assert_eq!(
                store.snapshot().attempts["A-2"]
                    .failure
                    .as_ref()
                    .unwrap()
                    .kind,
                expected
            );
        });
        let cfg = RunnerConfig {
            agent_id: "worker-1".into(),
            lease_secs: 600,
            heartbeat_secs: 30,
            workspace: project.ws.to_string_lossy().to_string(),
            graph: None,
        };
        // The rest of this attempt has no lease any more; its outcome is not
        // the subject here.
        let _ = run_to_completion(
            &project.store,
            "R-1",
            &executor,
            &cfg,
            &new_cancel(),
            &mut |_| {},
        );
        assert!(project.store.snapshot().attempts["A-2"]
            .finished_at_ms
            .is_some());
        project.cleanup();
    }
}

/// Kept changes are reused only under the ownership rule of every worktree.
#[test]
fn kept_changes_on_a_branch_of_another_project_are_not_reused() {
    let project = Project::new("owner");
    project.add("W-1", &[], VerificationPolicy::None);
    let hook = install_hook(&project.ws, "#!/bin/sh\nexit 1\n");
    project
        .run(&Script::new(vec![write("feature.txt")]))
        .unwrap_err();
    std::fs::remove_file(hook).unwrap();
    git(
        &project.ws,
        &["config", "branch.work/demo/W-1.agentkit-owner", "elsewhere"],
    );

    let err = project
        .run(&Script::new(vec![write("second.txt")]))
        .unwrap_err()
        .to_string();

    assert!(err.contains("another project directory"), "{err}");
    assert!(project.worktree("W-1").join("feature.txt").exists());
    project.cleanup();
}

// ----------------------------------------------------------------- recovery

fn policies() -> Vec<VerificationPolicy> {
    let tests = VerificationPolicy::AutomatedTests {
        command: "git --version".into(),
    };
    vec![
        VerificationPolicy::None,
        VerificationPolicy::HumanApproval,
        VerificationPolicy::IndependentAgent,
        VerificationPolicy::PeerReview,
        tests.clone(),
        VerificationPolicy::Composite(vec![tests, VerificationPolicy::PeerReview]),
    ]
}

/// The journal of an older version: a succeeded attempt whose changes were
/// never committed. Whatever the policy, recovery neither completes nor
/// submits it; the next attempt finds the work.
#[test]
fn recovery_never_finishes_a_succeeded_attempt_without_its_commit() {
    for policy in policies() {
        let project = Project::new("uncommitted");
        project.add("W-1", &[], policy.clone());
        let worktree = project.claim_with_worktree("W-1", "A-1");
        // The user's Git setting must not hide a new file from the check.
        git(&project.ws, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(worktree.join("feature.txt"), "x").unwrap();
        project.succeed_attempt();

        let report = project.recover();

        assert_eq!(report.released_items, ["W-1"], "{policy:?}");
        assert_eq!(report.notes.len(), 1, "{policy:?}");
        assert!(report.notes[0].contains("not committed"), "{report:?}");
        let state = project.store.snapshot();
        assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);
        assert_eq!(state.items["W-1"].attempt_count, 0, "a crash costs none");
        let failure = state.attempts["A-1"].failure.as_ref().unwrap();
        assert_eq!(failure.kind, FailureKind::CommitFailure);
        assert_eq!(project.recover(), RecoveryReport::default());

        let next = Script::new(vec![Box::new(|ws: &Path| {
            assert!(ws.join("feature.txt").exists(), "the uncommitted work");
            Ok(())
        })]);
        let _ = project.run(&next);
        assert!(
            git(&project.ws, &["ls-tree", "--name-only", "work/demo/W-1"]).contains("feature.txt")
        );
        project.cleanup();
    }
}

#[test]
fn recovery_finishes_a_succeeded_attempt_whose_commit_is_on_the_branch() {
    for (policy, expected) in [
        (VerificationPolicy::None, WorkItemStatus::Completed),
        (
            VerificationPolicy::HumanApproval,
            WorkItemStatus::AwaitingVerification,
        ),
    ] {
        let project = Project::new("committed");
        project.add("W-1", &[], policy);
        let worktree = project.claim_with_worktree("W-1", "A-1");
        std::fs::write(worktree.join("feature.txt"), "x").unwrap();
        let commit = project.commit_in(&worktree);
        project.journal_commit("W-1", &commit);
        project.succeed_attempt();
        // Build output after the commit is no uncommitted work.
        std::fs::write(worktree.join("output.log"), "x").unwrap();

        assert_eq!(project.recover(), RecoveryReport::default());

        assert_eq!(project.status("W-1"), expected);
        project.cleanup();
    }
}

/// The approval is journaled, the process dies, and the commit leaves the
/// branch: an approval of a synchronous check does not replace the work.
#[test]
fn recovery_does_not_complete_an_approved_attempt_whose_commit_is_gone() {
    for policy in policies().into_iter().skip(1) {
        let project = Project::new("approved");
        project.add("W-1", &[], policy.clone());
        let worktree = project.claim_with_worktree("W-1", "A-1");
        std::fs::write(worktree.join("feature.txt"), "x").unwrap();
        let commit = project.commit_in(&worktree);
        project.journal_commit("W-1", &commit);
        project.succeed_attempt();
        project.submit_for_verification("W-1");
        project
            .store
            .submit(WorkEvent::VerificationApproved {
                item: "W-1".into(),
                attempt: "A-1".into(),
                by: "check".into(),
                reason: None,
                at_ms: 2,
            })
            .unwrap();
        git(&worktree, &["reset", "--hard", "main"]);

        assert_eq!(project.recover().released_items, ["W-1"], "{policy:?}");
        assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
        project.cleanup();
    }
}

/// A pruned commit is a missing one. A Git command that fails is neither:
/// recovery reports it and leaves the item as it is.
#[test]
fn recovery_tells_a_pruned_commit_from_a_git_error() {
    let project = Project::new("pruned");
    project.add("W-1", &[], VerificationPolicy::None);
    project.claim_with_worktree("W-1", "A-1");
    project.journal_commit("W-1", &"1".repeat(40));
    project.succeed_attempt();
    assert_eq!(project.recover().released_items, ["W-1"]);
    project.cleanup();

    let project = Project::new("git_error");
    project.add("W-1", &[], VerificationPolicy::None);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    let commit = project.commit_in(&worktree);
    project.journal_commit("W-1", &commit);
    project.succeed_attempt();
    std::fs::rename(project.ws.join(".git"), project.ws.join("moved")).unwrap();
    let err = recover_all(&project.store, 5).unwrap_err().to_string();
    assert!(err.contains("cannot check"), "{err}");
    assert_eq!(project.status("W-1"), WorkItemStatus::Running);
    project.cleanup();
}

/// The process dies while recovery releases the item: the next recovery
/// finishes the release and still counts no attempt.
#[test]
fn a_crash_during_the_release_costs_no_attempt() {
    let project = Project::new("second_crash");
    project.add("W-1", &[], VerificationPolicy::None);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    project.succeed_attempt();
    let copy = project.ws.join(".agentkit/work/copy");
    std::fs::create_dir_all(&copy).unwrap();
    project.recover();
    let journal = std::fs::read_to_string(project.store.dir().unwrap().join("work.jsonl")).unwrap();
    let released = journal
        .lines()
        .position(|l| l.contains("work_item_released"))
        .unwrap();
    let before: String = journal.split_inclusive('\n').take(released).collect();
    std::fs::write(copy.join("work.jsonl"), before).unwrap();

    let store = WorkStore::open(&copy).unwrap();
    assert_eq!(
        store.snapshot().items["W-1"].status,
        WorkItemStatus::Running
    );
    recover_all(&store, 6).unwrap();

    let item = store.snapshot().items["W-1"].clone();
    assert_eq!(item.status, WorkItemStatus::Pending);
    assert_eq!(item.attempt_count, 0);
    drop(store);
    project.cleanup();
}

#[test]
fn recovery_releases_an_attempt_whose_journaled_commit_left_the_branch() {
    let project = Project::new("lost_commit");
    project.add("W-1", &[], VerificationPolicy::None);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    let commit = project.commit_in(&worktree);
    project.journal_commit("W-1", &commit);
    project.succeed_attempt();
    git(&worktree, &["reset", "--hard", "main"]);

    let report = project.recover();

    assert!(report.notes[0].contains(&commit), "{report:?}");
    assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
    project.cleanup();
}

/// Without a journaled commit a clean worktree shows that there was nothing
/// to commit. A missing worktree shows nothing, so the item is tried again.
#[test]
fn recovery_without_a_journaled_commit_depends_on_the_worktree() {
    let project = Project::new("no_change");
    project.add("W-1", &[], VerificationPolicy::None);
    project.claim_with_worktree("W-1", "A-1");
    project.succeed_attempt();
    assert_eq!(project.recover(), RecoveryReport::default());
    assert_eq!(project.status("W-1"), WorkItemStatus::Completed);
    project.cleanup();

    let project = Project::new("worktree_gone");
    project.add("W-1", &[], VerificationPolicy::None);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    project.succeed_attempt();
    std::fs::remove_dir_all(worktree).unwrap();
    assert!(project.recover().notes[0].contains("worktree is gone"));
    assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
    project.cleanup();
}

/// An older version could submit an uncommitted attempt for approval. An
/// approval waiting on an attempt without changes stays as it is: its
/// worktree is gone in the normal course.
#[test]
fn an_item_waiting_for_approval_is_released_only_when_its_work_is_uncommitted() {
    let project = Project::new("awaiting");
    project.add("W-1", &[], VerificationPolicy::HumanApproval);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    assert_eq!(project.recover().released_items, ["W-1"]);
    assert_eq!(project.status("W-1"), WorkItemStatus::Pending);
    project.cleanup();

    let project = Project::new("awaiting_no_change");
    project.add("W-1", &[], VerificationPolicy::HumanApproval);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    agentkit_work::git::remove_worktree(&project.ws.to_string_lossy(), &worktree).unwrap();
    assert_eq!(project.recover(), RecoveryReport::default());
    assert_eq!(project.status("W-1"), WorkItemStatus::AwaitingVerification);
    project.cleanup();
}

/// The process died after the commit and before its journal entry: the next
/// attempt builds on that commit, so its reviewer has to see it.
#[test]
fn a_commit_the_journal_does_not_know_is_part_of_the_reviewed_diff() {
    let project = Project::new("unjournaled");
    project.add("W-1", &[], VerificationPolicy::None);
    project.add("W-2", &["W-1"], VerificationPolicy::PeerReview);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("first.txt"), "from the predecessor\n").unwrap();
    let commit = project.commit_in(&worktree);
    project.journal_commit("W-1", &commit);
    project.succeed_attempt();
    project.recover();
    let worktree = project.claim_with_worktree("W-2", "A-2");
    git(&worktree, &["merge", "--ff-only", "work/demo/W-1"]);
    std::fs::write(worktree.join("second.txt"), "before the crash\n").unwrap();
    project.commit_in(&worktree);
    assert_eq!(project.recover().interrupted_attempts, ["A-2"]);

    let executor = Script::new(vec![write("third.txt")]);
    let reason = project.run(&executor).unwrap();

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let prompts = executor.prompts.lock().unwrap();
    assert!(prompts[0].contains("+before the crash"), "{}", prompts[0]);
    assert!(
        prompts[0].contains("+content of third.txt"),
        "{}",
        prompts[0]
    );
    assert!(
        !prompts[0].contains("from the predecessor"),
        "{}",
        prompts[0]
    );
    drop(prompts);
    project.cleanup();
}

/// An agent merges another branch and leaves the commit to the runtime. That
/// merge is the item's work, so the reviewer of a retry has to see it. Only
/// the merges of the predecessors stay out.
#[test]
fn a_merge_made_by_the_agent_is_part_of_the_reviewed_diff() {
    let project = Project::new("agent_merge");
    let side = project.ws.join(".agentkit/side");
    agentkit_work::git::ensure_worktree(&project.ws.to_string_lossy(), &side, "side", "main")
        .unwrap();
    std::fs::write(side.join("side.txt"), "from the side branch\n").unwrap();
    project.commit_in(&side);
    project.add("W-1", &[], VerificationPolicy::None);
    project.add("W-2", &[], VerificationPolicy::None);
    project.add("W-3", &["W-1", "W-2"], VerificationPolicy::PeerReview);
    let executor = Script::new(vec![
        write("first.txt"),
        write("second.txt"),
        Box::new(|ws: &Path| {
            // Git checks the committer identity even with --no-commit.
            git(
                ws,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@localhost",
                    "merge",
                    "--no-commit",
                    "--no-ff",
                    "side",
                ],
            );
            Ok(())
        }),
        write("third.txt"),
    ]);
    executor.verdicts.lock().unwrap().push_back("REJECTED");

    let reason = project.run(&executor).unwrap();

    assert_eq!(reason, CompletionReason::AllItemsDone);
    let prompts = executor.prompts.lock().unwrap();
    assert!(
        prompts[1].contains("+from the side branch"),
        "{}",
        prompts[1]
    );
    assert!(prompts[1].contains("+content of third.txt"));
    assert!(!prompts[1].contains("+content of first.txt"));
    assert!(!prompts[1].contains("+content of second.txt"));
    drop(prompts);
    project.cleanup();
}

// ------------------------------------------------- approval from outside

/// `work approve` runs without a recovery before it, so it checks the work
/// itself.
#[test]
fn approve_refuses_an_item_whose_work_is_not_committed() {
    let project = Project::new("approve");
    project.add("W-1", &[], VerificationPolicy::HumanApproval);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    let Project { ws, store } = project;
    drop(store);
    let approve = || {
        let argv: Vec<String> = ["approve", "W-1", "-p", "demo", "-w"]
            .into_iter()
            .map(str::to_string)
            .chain([ws.to_string_lossy().to_string()])
            .collect();
        let deps = WorkCliDeps {
            llm: &|_, _| Err("no model needed".to_string()),
            approve: Arc::new(|_: &str| false),
            extra_tools: None,
            cancel: new_cancel(),
            graph: None,
            build_executor: None,
            system_extra: None,
            agent_setup: None,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            trace: None,
        };
        let mut err = Vec::new();
        let code = dispatch_with_io(&argv, deps, &mut Vec::new(), &mut err);
        (code, String::from_utf8(err).unwrap())
    };

    let (code, err) = approve();

    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("not committed"), "{err}");
    let dir = ws.join(".agentkit/work/demo");
    let status = |dir: &Path| WorkStore::open(dir).unwrap().snapshot().items["W-1"].status;
    assert_eq!(status(&dir), WorkItemStatus::AwaitingVerification);

    std::fs::remove_file(worktree.join("feature.txt")).unwrap();
    let (code, err) = approve();
    assert_eq!(code, ExitCode::Success, "{err}");
    assert_eq!(status(&dir), WorkItemStatus::Completed);
    std::fs::remove_dir_all(ws).ok();
}

/// Calls `work_verdict` with an approval as the review item `review`.
fn approve_as_reviewer(project: &Project, review: &str) -> String {
    let mut tools = ToolRegistry::new();
    let ctx = WorkToolCtx {
        run_id: "R-1".into(),
        work_item_id: review.into(),
        attempt_id: "A-9".into(),
        agent_id: "reviewer".into(),
        max_attempts: 3,
        project_id: "demo".into(),
        repository_revision: None,
        artifacts_dir: project.ws.join(".agentkit/artifacts"),
        submission: Arc::new(Mutex::new(None)),
        gateway: None,
        verifies: Some("W-1".into()),
    };
    register_work_tools(&mut tools, project.store.clone(), ctx);
    tools
        .call(
            "work_verdict",
            serde_json::json!({"approved": true, "reason": "fine"}),
        )
        .unwrap()
}

fn add_review(project: &Project, id: &str, attempt: &str) {
    let mut item = project.store.snapshot().items["W-1"].clone();
    item.id = id.into();
    item.seq = agentkit_work::id_order(id);
    item.kind = WorkItemKind::Review;
    item.status = WorkItemStatus::Pending;
    item.verification_policy = VerificationPolicy::None;
    item.verifies = Some("W-1".into());
    item.description = format!("Prüfe den Versuch '{attempt}' von Work Item 'W-1' (Item W-1).");
    project
        .store
        .submit(WorkEvent::WorkItemCreated { item })
        .unwrap();
}

/// Its author item was released and tried again: the first review only knows
/// the old result, so it can neither approve the new one nor keep it waiting.
#[test]
fn a_review_gives_no_verdict_on_a_later_attempt() {
    let project = Project::new("stale_review");
    project.add("W-1", &[], VerificationPolicy::IndependentAgent);
    let worktree = project.claim_with_worktree("W-1", "A-1");
    std::fs::write(worktree.join("feature.txt"), "x").unwrap();
    let commit = project.commit_in(&worktree);
    project.journal_commit("W-1", &commit);
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    add_review(&project, "W-2", "A-0");

    let answer = approve_as_reviewer(&project, "W-2");
    assert!(answer.contains("earlier attempt"), "{answer}");
    assert_eq!(project.status("W-1"), WorkItemStatus::AwaitingVerification);
    // Nobody else reviews the attempt, so recovery releases the item.
    assert_eq!(project.recover().released_items, ["W-1"]);
    project.cleanup();
}

#[test]
fn a_review_cannot_complete_an_attempt_whose_commit_is_gone() {
    let project = Project::new("review_lost");
    project.add("W-1", &[], VerificationPolicy::IndependentAgent);
    project.claim_with_worktree("W-1", "A-1");
    project.journal_commit("W-1", &"1".repeat(40));
    project.succeed_attempt();
    project.submit_for_verification("W-1");
    add_review(&project, "W-2", "A-1");

    let answer = approve_as_reviewer(&project, "W-2");

    assert!(answer.contains("No approval recorded"), "{answer}");
    let item = project.store.snapshot().items["W-1"].clone();
    assert_eq!(item.status, WorkItemStatus::Pending);
    assert_eq!(item.attempt_count, 0);
    project.cleanup();
}

// -------------------------------------------------------------------- retry

/// Commits `file` like an agent with a shell, then fails. The commit makes the
/// rollback visible: preparing the next attempt only removes uncommitted files.
fn commit_then_fail(file: &'static str) -> Step {
    Box::new(move |ws| {
        std::fs::write(ws.join(file), "half done").unwrap();
        agentkit_work::git::commit_all(&ws.to_string_lossy(), "half done").unwrap();
        Err("model error".to_string())
    })
}

/// Attempt 1 is rejected, attempt 2 fails, attempt 3 is approved. Attempt 3
/// continues on the commit of attempt 1, without the leftovers of attempt 2,
/// and the result holds both commits. The same with a predecessor.
#[test]
fn a_failed_retry_keeps_the_commit_of_the_rejected_attempt() {
    for deps in [&[][..], &["W-1"][..]] {
        let project = Project::new("retry");
        project.add("W-1", &[], VerificationPolicy::None);
        project.add("W-2", deps, VerificationPolicy::PeerReview);
        let executor = Script::new(vec![
            write("other.txt"),
            write("first_attempt.txt"),
            commit_then_fail("second_attempt.txt"),
            Box::new(|ws: &Path| {
                assert!(ws.join("first_attempt.txt").exists(), "the rejected work");
                assert!(!ws.join("second_attempt.txt").exists(), "rolled back");
                std::fs::write(ws.join("third_attempt.txt"), "x").unwrap();
                Ok(())
            }),
        ]);
        executor.verdicts.lock().unwrap().push_back("REJECTED");

        let reason = project.run(&executor).unwrap();

        assert_eq!(reason, CompletionReason::AllItemsDone);
        let files = git(&project.ws, &["ls-files"]);
        assert!(files.contains("first_attempt.txt"), "{deps:?}: {files}");
        assert!(files.contains("third_attempt.txt"), "{deps:?}: {files}");
        assert!(!files.contains("second_attempt.txt"), "{deps:?}: {files}");
        let prompts = executor.prompts.lock().unwrap();
        assert!(prompts[1].contains("+content of first_attempt.txt"));
        drop(prompts);
        project.cleanup();
    }
}
