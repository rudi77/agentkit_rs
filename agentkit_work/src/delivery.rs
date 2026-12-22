//! Whether the work of a succeeded attempt is on its item branch under Git
//! isolation. Every path that submits or completes an item asks here: the
//! runner, the recovery, `work approve` and the independent review.

use crate::error::WorkError;
use crate::model::{item_branch_name, ArtifactKind, WorkItemStatus};
use crate::store::WorkStore;

/// The answer of [`check`]. A Git command that fails is neither of the two:
/// it is an `Err`, and the caller completes nothing.
pub(crate) enum Delivery {
    /// The work is on the item branch, or the item has no branch of its own.
    Present,
    /// It is not; the text says what is wrong and where the changes are.
    Missing(String),
}

/// Checks the work of `attempt_id`. `workspace` is the project's workspace in
/// the operator's working tree.
///
/// With a journaled commit, the commit has to exist and to be in the item
/// branch. Without one, the attempt may have changed nothing: then its
/// worktree is on the item branch and has nothing left to commit. For an item
/// that already waits for its verification the worktree proves less. A
/// synchronous check may have written files into it, and an item waiting for
/// a verdict from outside has no worktree any more.
pub(crate) fn check(
    store: &WorkStore,
    workspace: &str,
    item_id: &str,
    attempt_id: &str,
) -> Result<Delivery, WorkError> {
    let snapshot = store.snapshot();
    let (Some(project), Some(item)) = (snapshot.project.as_ref(), snapshot.items.get(item_id))
    else {
        return Ok(Delivery::Present);
    };
    if !project.git_isolation || !item.kind.writes_workspace() {
        return Ok(Delivery::Present);
    }
    let git_error = |e: String| {
        WorkError::Invalid(format!(
            "Item '{item_id}': cannot check whether its work is on the item branch: {e}"
        ))
    };
    let branch = item_branch_name(&project.id, item_id);
    let commit = snapshot
        .artifacts
        .values()
        .filter(|a| a.attempt_id == attempt_id && a.kind == ArtifactKind::GitCommit)
        .find_map(|a| a.commit_id.as_deref());
    if let Some(commit) = commit {
        let present = crate::git::branch_contains(workspace, &branch, commit).map_err(git_error)?;
        return Ok(if present {
            Delivery::Present
        } else {
            Delivery::Missing(format!("its commit '{commit}' is not in branch '{branch}'"))
        });
    }

    let awaiting = item.status == WorkItemStatus::AwaitingVerification;
    if awaiting && !item.verification_policy.sync_checks().is_empty() {
        return Ok(Delivery::Present);
    }
    let worktree = crate::runner::item_worktree(store, workspace, item_id);
    if !worktree.join(".git").exists() {
        return Ok(if awaiting {
            Delivery::Present
        } else {
            Delivery::Missing(format!(
                "the journal names no commit on branch '{branch}', and its worktree is gone"
            ))
        });
    }
    let current = crate::git::current_branch(&worktree.to_string_lossy()).map_err(git_error)?;
    if current != branch {
        return Ok(Delivery::Missing(wrong_branch(
            &current, &branch, &worktree,
        )));
    }
    let prefix = crate::git::workspace_prefix(workspace).map_err(git_error)?;
    let agent_workspace = worktree.join(prefix);
    if crate::git::has_uncommitted_work(&agent_workspace.to_string_lossy()).map_err(git_error)? {
        return Ok(Delivery::Missing(format!(
            "its changes are not committed on branch '{branch}'. They are in the worktree '{}', \
             and the next attempt continues on them",
            worktree.display()
        )));
    }
    Ok(Delivery::Present)
}

/// The problem of a worktree that has left its item branch. The next attempt
/// creates the worktree anew, so the text tells the operator to act before.
pub(crate) fn wrong_branch(current: &str, branch: &str, worktree: &std::path::Path) -> String {
    let current = match current {
        "HEAD" => "a detached HEAD".to_string(),
        name => format!("branch '{name}'"),
    };
    format!(
        "its worktree '{}' is on {current} instead of the item branch '{branch}'. Save what you \
         need from it: the next attempt starts again from the item branch",
        worktree.display()
    )
}
