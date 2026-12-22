//! `agentkit completions <shell>` — die Vervollständigungs-Skripte für bash, zsh,
//! fish und PowerShell.

use agentkit::ExitCode;

/// `agentkit completions <shell>` — gibt ein Vervollständigungs-Skript auf stdout aus, das
/// in die jeweilige Shell eingebunden wird (siehe README/INSTALL). Unbekannte/fehlende
/// Shell ⇒ Hinweis auf stderr und Exit 3.
pub(super) fn emit_completions(shell: Option<&str>) -> std::io::Result<()> {
    let script = match shell.map(|s| s.to_lowercase()) {
        Some(ref s) if s == "bash" => COMPLETIONS_BASH,
        Some(ref s) if s == "zsh" => COMPLETIONS_ZSH,
        Some(ref s) if s == "fish" => COMPLETIONS_FISH,
        Some(ref s) if s == "powershell" || s == "pwsh" => COMPLETIONS_PWSH,
        other => {
            eprintln!(
                "Nutzung: agentkit completions <bash|zsh|fish|powershell>{}",
                other
                    .map(|s| format!("\n[ERROR] unbekannte Shell: {s}"))
                    .unwrap_or_default()
            );
            std::process::exit(ExitCode::ContextError.code());
        }
    };
    print!("{script}");
    Ok(())
}

/// Gemeinsame Optionsliste (für die bash-`compgen`-Vervollständigung).
pub(super) const COMPLETIONS_BASH: &str = include_str!("completions/agentkit.bash");

pub(super) const COMPLETIONS_ZSH: &str = include_str!("completions/agentkit.zsh");

pub(super) const COMPLETIONS_FISH: &str = include_str!("completions/agentkit.fish");

pub(super) const COMPLETIONS_PWSH: &str = include_str!("completions/agentkit.ps1");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::pruefe_golden;

    /// Alle vier Shell-Completion-Skripte müssen auch das Verb `viz` kennen.
    #[test]
    fn alle_completions_kennen_das_verb_viz() {
        for (name, script) in [
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            assert!(
                script.contains("viz"),
                "{name}-Completion kennt 'viz' nicht"
            );
            assert!(
                script.contains("--trace-file"),
                "{name}-Completion kennt '--trace-file' nicht"
            );
        }
    }

    /// Alle vier Shell-Completion-Skripte müssen das Verb `work` kennen — sonst
    /// tippt niemand `agentkit work …` per Tab fertig, obwohl es das Verb gibt.
    #[test]
    fn alle_completions_kennen_das_verb_work() {
        for (name, script) in [
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            assert!(
                script.contains("work"),
                "{name}-Completion kennt 'work' nicht"
            );
        }
    }

    /// Phase 8 (Observability): alle vier Completion-Generatoren müssen auch
    /// das neue `work watch`-Unterkommando anbieten, sonst tippt niemand es
    /// per Tab fertig, obwohl es existiert.
    #[test]
    fn alle_completions_kennen_das_unterkommando_watch() {
        for (name, script) in [
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            assert!(
                script.contains("watch"),
                "{name}-Completion kennt das Unterkommando 'watch' nicht"
            );
        }
    }

    /// Alle vier Shell-Completion-Skripte müssen `--upgrade` kennen — sonst
    /// tippt niemand es per Tab fertig, obwohl die Option existiert.
    #[test]
    fn alle_completions_kennen_die_option_upgrade() {
        for (name, script) in [
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            assert!(
                script.contains("upgrade"),
                "{name}-Completion kennt 'upgrade' nicht"
            );
        }
    }

    /// Every shell offers `--image`, and the full help lists it.
    #[test]
    fn image_is_listed_in_help_and_completions() {
        for (name, script, option) in [
            ("bash", COMPLETIONS_BASH, "opts=\"$opts --image\""),
            ("zsh", COMPLETIONS_ZSH, "--image["),
            ("fish", COMPLETIONS_FISH, "-l image "),
            ("powershell", COMPLETIONS_PWSH, "'--image'"),
            ("help", &crate::hilfe::cli_help_text(), "--image FILE"),
        ] {
            assert!(script.contains(option), "{name} does not list --image");
        }
    }

    /// `emit_completions` druckt die Skripte mit `print!`, also ohne Zusatz.
    #[test]
    fn golden_completions() {
        for (fixture, ist, soll) in [
            (
                "completions_bash.txt",
                COMPLETIONS_BASH,
                include_str!("golden/completions_bash.txt"),
            ),
            (
                "completions_zsh.txt",
                COMPLETIONS_ZSH,
                include_str!("golden/completions_zsh.txt"),
            ),
            (
                "completions_fish.txt",
                COMPLETIONS_FISH,
                include_str!("golden/completions_fish.txt"),
            ),
            (
                "completions_powershell.txt",
                COMPLETIONS_PWSH,
                include_str!("golden/completions_powershell.txt"),
            ),
        ] {
            pruefe_golden(fixture, ist, soll);
        }
    }
}
