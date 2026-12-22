//! `work migrate`: rewrites an older journal format.

use std::io::Write;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::json;

use crate::store::{WorkStore, JOURNAL_FILE};

use super::flags::{dir_override_of, parse_flags_checked, parse_format, workspace_of};
use super::project::{project_dir, report_work_error, work_root};

/// `work migrate <project-id>`: upgrades an older journal format, see
/// [`WorkStore::migrate`].
pub(super) fn cmd_migrate(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "migrate",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(err, "[ERROR] Usage: agentkit work migrate <project-id>");
        return ExitCode::GeneralError;
    };
    let root = work_root(&workspace_of(&flags), dir_override_of(&flags).as_deref());
    let Some(dir) = project_dir(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.join(JOURNAL_FILE).is_file() {
        let _ = writeln!(
            err,
            "[ERROR] Project '{project_id}' not found under '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }
    let report = match WorkStore::migrate(&dir) {
        Ok(report) => report,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    if report.dropped_torn_tail {
        let _ = writeln!(
            err,
            "[WARNING] The last journal line was incomplete (a crash during a write) and is \
             not in the migrated journal. The backup still has it."
        );
    }
    let backup = report.backup.as_ref().map(|b| b.display().to_string());
    match parse_format(flags.value(&["--format"])) {
        OutputFormat::Json => {
            let doc = json!({
                "project": project_id,
                "migrated": backup.is_some(),
                "from": report.from,
                "to": report.to,
                "migrated_lines": report.migrated_lines,
                "backup": backup,
                "dropped_torn_tail": report.dropped_torn_tail,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => match backup {
            Some(backup) => {
                let _ = writeln!(
                    out,
                    "Journal of project '{project_id}' migrated from schema_version {} to '{}' \
                     ({} line(s) rewritten). Backup: {backup}",
                    report
                        .from
                        .iter()
                        .map(|v| format!("'{}'", printable_line(v)))
                        .collect::<Vec<_>>()
                        .join(", "),
                    report.to,
                    report.migrated_lines
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "Journal of project '{project_id}' is already at schema_version '{}'. \
                     Nothing changed.",
                    report.to
                );
            }
        },
    }
    ExitCode::Success
}
