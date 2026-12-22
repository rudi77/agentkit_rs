//! `work cleanup`: removes item branches and worktrees that are no longer needed.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::json;

use crate::model::{
    id_order, item_branch_name, ArtifactKind, CompletionReason, RunStatus, WorkItemKind,
    WorkItemStatus,
};
use crate::state::WorkState;

use super::flags::{dir_override_of, parse_flags_checked, parse_format, workspace_of};
use super::project::{
    canonical_or_raw, latest_run_id, open_project, open_project_read_only, project_dir, work_root,
};

pub(super) fn cmd_cleanup(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "cleanup",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &["--dry-run"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work cleanup <project-id> [--dry-run]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let root = work_root(&workspace, dir_override_of(&flags).as_deref());
    let Some(project_dir) = project_dir(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    let dry_run = flags.has(&["--dry-run"]);
    // Keep the writer lock through deletion. A preview must not repair or
    // compact the journal, even if it is the first reader after a crash.
    let store;
    let state = if dry_run {
        let Some(state) = open_project_read_only(&root, project_id, err) else {
            return ExitCode::GeneralError;
        };
        Arc::new(state)
    } else {
        let Some(opened) = open_project(&root, project_id, err) else {
            return ExitCode::GeneralError;
        };
        store = opened;
        store.snapshot()
    };
    let mut skipped = BTreeMap::new();
    let (base, branches) =
        match cleanup_candidates(&state, project_id, &workspace, &project_dir, &mut skipped) {
            Ok(plan) => plan,
            Err(e) => {
                let _ = writeln!(err, "[ERROR] {e}");
                return ExitCode::GeneralError;
            }
        };
    let mut result = ExitCode::Success;
    let mut done = Vec::new();
    for (branch, tip) in branches {
        if !dry_run {
            if let Err(e) =
                crate::git::delete_merged_branch(&workspace, &base, &branch, &tip, &project_dir)
            {
                let _ = writeln!(err, "[ERROR] {e}");
                skipped.insert(branch, "deletion failed");
                result = ExitCode::GeneralError;
                continue;
            }
        }
        done.push(branch);
    }
    match parse_format(flags.value(&["--format"])) {
        OutputFormat::Json => {
            let doc = json!({"dry_run": dry_run, "branches": done, "skipped": skipped});
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let action = if dry_run { "Would delete" } else { "Deleted" };
            let _ = writeln!(out, "{action} {} merged item branch(es).", done.len());
            for name in done {
                let _ = writeln!(out, "  {}", printable_line(&name));
            }
            for (name, reason) in skipped {
                let name = printable_line(&name);
                let _ = writeln!(out, "Kept '{name}' ({reason}).");
            }
        }
    }
    result
}

fn cleanup_candidates(
    state: &WorkState,
    project_id: &str,
    workspace: &str,
    project_dir: &Path,
    skipped: &mut BTreeMap<String, &'static str>,
) -> Result<(crate::git::CleanupBase, BTreeMap<String, String>), String> {
    let project = state
        .project
        .as_ref()
        .ok_or("Missing project in journal.")?;
    if project.id != project_id
        || canonical_or_raw(workspace) != canonical_or_raw(&project.workspace)
    {
        return Err(
            "Cleanup requires the original project ID and workspace. Check -w and --dir.".into(),
        );
    }
    if !project.git_isolation {
        return Err("Cleanup requires a project created with --git-isolation.".into());
    }
    let run_id = latest_run_id(state).ok_or("Project has no run.")?;
    let run = &state.runs[&run_id];
    if run.status != RunStatus::Completed
        || run.completion_reason != Some(CompletionReason::AllItemsDone)
        || !state.items.values().any(|i| {
            i.run_id == run_id
                && i.kind == WorkItemKind::Integration
                && i.status == WorkItemStatus::Completed
        })
    {
        return Err("Cleanup requires a successfully integrated run.".into());
    }
    let base = run
        .base_branch
        .as_deref()
        .ok_or("Run has no recorded base branch.")?;
    let target = crate::git::cleanup_base(workspace, base)?;
    let tips = crate::git::cleanup_tips(workspace, "refs/heads/work/")?;
    let mut branches = BTreeMap::new();
    for item in state.items.values().filter(|i| {
        i.run_id == run_id && i.status == WorkItemStatus::Completed && i.kind.writes_workspace()
    }) {
        let branch = item_branch_name(project_id, &item.id);
        let Some(tip) = tips.get(&branch) else {
            continue; // Already cleaned up.
        };
        let Some(tip) = tip else {
            skipped.insert(branch, "checked out, symbolic or tracking an upstream");
            continue;
        };
        if !crate::git::owns_branch(workspace, &branch, project_dir)? {
            skipped.insert(
                branch,
                "missing or different project directory in branch configuration",
            );
            continue;
        }
        if !target.contains(workspace, tip)? {
            skipped.insert(branch, "tip is not merged into the base branch");
            continue;
        }
        branches.insert(branch, tip.clone());
    }
    // A retry can leave several commits. A moved branch tip alone
    // does not prove that the base still retains every recorded ID. Every
    // commit is checked before a branch is taken out: an item can miss the
    // commit of an earlier attempt and that of its last one.
    let mut discarded = Vec::new();
    for artifact in state
        .artifacts
        .values()
        .filter(|a| a.kind == ArtifactKind::GitCommit)
    {
        let branch = item_branch_name(project_id, &artifact.work_item_id);
        let Some(tip) = branches.get(&branch) else {
            continue;
        };
        let commit = artifact
            .commit_id
            .as_deref()
            .ok_or_else(|| format!("Missing commit ID for '{branch}'."))?;
        if commit == tip || target.contains(workspace, commit)? {
            continue;
        }
        // Older versions could discard the commit of an earlier attempt, and
        // Git may have pruned it since. That concerns only this branch. A
        // missing commit of the last attempt means that the base lost
        // delivered work.
        let superseded = state.attempts.values().any(|a| {
            a.work_item_id == artifact.work_item_id
                && id_order(&a.id) > id_order(&artifact.attempt_id)
        });
        if !superseded {
            return Err(format!(
                "Recorded commit '{commit}' for '{branch}' is missing from '{base}'."
            ));
        }
        discarded.push(branch);
    }
    for branch in discarded {
        branches.remove(&branch);
        skipped.insert(
            branch,
            "the commit of an earlier attempt is not in the base branch",
        );
    }
    Ok((target, branches))
}
