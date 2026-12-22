//! Requests to a run that another process holds the lock of.

use std::io::Write;
use std::path::Path;

use agentkit::{printable_line, ExitCode};

use crate::control::{self, ControlRequest, RequestFile, CONTROL_FILE};
use crate::error::WorkError;
use crate::model::RunStatus;
use crate::store::WorkStore;

use super::display::run_status_str;
use super::project::{latest_run_id, project_dir, report_work_error};

/// Opens the project for writing like
/// [`open_project`](super::project::open_project). When the lock is
/// held by a live `work run` that reads requests (see `control`), it leaves
/// `request` for that runner instead and returns that path's exit code as
/// `Err`. Opening first means a request file left by a crashed runner never
/// turns a direct pause or cancel into a request nobody reads.
pub(super) fn open_project_or_request(
    root: &Path,
    project_id: &str,
    request: ControlRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<WorkStore, ExitCode> {
    let Some(dir) = project_dir(root, project_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[ERROR] Project '{project_id}' not found under '{}'.",
            root.display()
        );
        return Err(ExitCode::GeneralError);
    }
    match WorkStore::open(&dir) {
        Ok(store) => Ok(store),
        Err(WorkError::Locked(_)) if control::runner_listening(&dir) => {
            Err(request_live_run(&dir, project_id, request, out, err))
        }
        Err(e) => {
            report_work_error(err, &e);
            Err(ExitCode::GeneralError)
        }
    }
}

/// Leaves `request` for the live runner of the project in `dir`. Reads the
/// journal without the lock only to refuse a run that already ended, with the
/// same message as the direct path. The request file is opened before that
/// check, so the request reaches the runner that was checked, never a later
/// one (see `control`).
fn request_live_run(
    dir: &Path,
    project_id: &str,
    request: ControlRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let (verb, done) = match request {
        ControlRequest::Pause => ("pause", "paused"),
        ControlRequest::Cancel => ("cancel", "canceled"),
    };
    let mut requests = match RequestFile::open(dir) {
        Ok(requests) => requests,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = writeln!(
                err,
                "[ERROR] The run of project '{project_id}' ended just now; nothing was \
                 requested. Check with 'agentkit work status {project_id}'."
            );
            return ExitCode::GeneralError;
        }
        Err(e) => {
            let _ = writeln!(
                err,
                "[ERROR] Could not leave the {verb} request in '{}': {e}",
                dir.join(CONTROL_FILE).display()
            );
            return ExitCode::GeneralError;
        }
    };
    let state = match WorkStore::open_read_only(dir) {
        Ok(state) => state,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    let Some(run_id) = latest_run_id(&state) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = state.runs[&run_id].status;
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let run_id = printable_line(&run_id);
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {} and cannot be {done}.",
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }
    let pending = match requests.leave(request) {
        Ok(pending) => pending,
        Err(e) => {
            let _ = writeln!(
                err,
                "[ERROR] Could not leave the {verb} request in '{}': {e}",
                dir.join(CONTROL_FILE).display()
            );
            return ExitCode::GeneralError;
        }
    };
    let what = if pending == request {
        format!("{verb} requested. Its attempts stop at their next step, then the run is {done}.")
    } else {
        "a cancel is already requested, so the run is canceled, not paused.".to_string()
    };
    let run_id = printable_line(&run_id);
    let _ = writeln!(
        out,
        "Run '{run_id}' is running in another process: {what} Check with 'agentkit work status \
         {project_id}'. If that process was killed, nothing reads the request: remove its stale \
         'work.lock' and run the command again."
    );
    ExitCode::Success
}
