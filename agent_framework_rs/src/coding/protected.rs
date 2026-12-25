//! Paths that no tool may write: the protected patterns and the Git directory.

use super::*;

/// Absage an einen gesperrten Schreibversuch — WEICHER Fehler (`ERROR:` im
/// Ok-Zweig), damit das Modell sich selbst korrigiert, statt den Lauf zu
/// verlieren. Nennt das Muster, damit der Agent versteht, was gilt, und sagt
/// ausdrücklich, was er stattdessen tun soll: Ohne diesen Satz schrieb er die
/// Datei im Beobachtungslauf einfach über `run_shell` weiter.
pub(super) fn gesperrt_hinweis(path: &str, muster: &str) -> String {
    format!(
        "ERROR: {path} ist in diesem Lauf schreibgeschützt (Muster '{muster}'). \
Das ist beabsichtigt; der Schutz greift auch für Schreibversuche über 'run_shell'. \
Lesen und Ausführen bleiben erlaubt — du darfst die Tests dort also laufen lassen. \
Ändere stattdessen den Quellcode, der das gewünschte Verhalten herstellt; brauchst \
du zum Prüfen einen eigenen Test, lege ihn unter einem NICHT geschützten Namen an."
    )
}

/// Has the path a part that opens `.git`? The case does not matter: Windows and
/// macOS open `.GIT/config` as the same file. Neither do the other spellings
/// Windows knows, see [`without_windows_aliases`].
pub(super) fn names_git_dir(p: &Path) -> bool {
    p.components().any(|c| {
        without_windows_aliases(&c.as_os_str().to_string_lossy()).eq_ignore_ascii_case(".git")
    })
}

/// Absage an einen Schreibversuch unter `.git/` — weicher Fehler, der den
/// verbleibenden Weg nennt (dort greift die Freigabe).
pub(super) fn git_dir_hinweis(path: &str) -> String {
    format!(
        "ERROR: {path} liegt im .git-Verzeichnis — write_file/edit_file schreiben dort \
nicht, weil git von dort Programme startet. Brauchst du die Änderung wirklich, nimm \
einen git-Befehl über run_shell (z. B. 'git config …')."
    )
}

/// Windows opens `name.`, `name ` and `name::$DATA` as `name`. `path` uses `/`;
/// the drive (`C:`) stays. Elsewhere these are names of their own.
pub(super) fn without_windows_aliases(path: &str) -> String {
    if !cfg!(windows) {
        return path.to_string();
    }
    let plain = |(i, part): (usize, &str)| {
        let is_drive = i == 0 && part.len() == 2 && part.ends_with(':');
        let name = if is_drive {
            part
        } else {
            part.split(':').next().unwrap_or(part)
        };
        name.trim_end_matches(['.', ' ']).to_string()
    };
    let parts: Vec<String> = path.split('/').enumerate().map(plain).collect();
    parts.join("/")
}

/// Is `word` the last argument of a command in `script`, like the destination
/// of `cp`?
pub(super) fn ends_a_command(script: &str, word: &str) -> bool {
    script.match_indices(word).any(|(i, _)| {
        let rest = script[i + word.len()..].trim_start_matches(['/', '.']);
        let own_word =
            rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || ";|&)".contains(c));
        let line = rest.split([';', '|', '&', ')', '\n']).next().unwrap_or("");
        own_word
            && (line.trim().is_empty()
                || line.trim_start().starts_with('>')
                || line.trim_start().starts_with("2>"))
    })
}
impl CodingTools {
    /// Schreibt dieses Shell-Kommando auf einen gesperrten Pfad? Dann der
    /// getroffene Pfad.
    ///
    /// Nötig, weil die Sperre in `write_file`/`edit_file` allein nichts hält:
    /// Gemessen im Benchmark-Lauf 2026-08-09 (`v2-work`, `astropy-7746`) wies
    /// `write_file` die Testdatei ab — woraufhin derselbe Agent sie mit
    /// `python - <<'PY' … p.write_text(…)` schrieb. Eine Sperre, um die man
    /// herumläuft, ist Dekoration; schlimmer noch, die Absage versprach
    /// ausdrücklich, dass auch `run_shell` gesperrt sei.
    ///
    /// Die Erkennung ist eine HEURISTIK und soll es bleiben: Sie fängt die
    /// naheliegenden Schreibwege, nicht jeden denkbaren. Entscheidend ist, dass
    /// sie keine LESENDEN Verwendungen abweist — `pytest tests/test_x.py` muss
    /// laufen dürfen, sonst nimmt die Sperre dem Agenten die Verifikation weg.
    /// Deshalb wird nicht auf „Pfad kommt vor" geprüft, sondern darauf, dass er
    /// das ZIEL eines Schreibvorgangs ist.
    pub(super) fn shell_schreibt_geschuetztes(&self, command: &str) -> Option<String> {
        if self.protected.is_empty() {
            return None;
        }
        let cmd = command.replace('\\', "/");
        // Collect path-like tokens (also from inside quotes). Each counts with
        // and without its leading `./`, `../` or `/`: only the full spelling
        // names an absolute path and appears after a redirection, only the
        // short one is right after a `cd` into a subdirectory.
        let kandidaten: Vec<String> = cmd
            .split(|c: char| c.is_whitespace() || "'\"()<>|;,".contains(c))
            .filter(|t| t.contains('/') || t.contains('.'))
            .map(|t| t.trim_end_matches(['.', '/']))
            .filter(|t| !t.is_empty())
            .flat_map(|t| [t.trim_start_matches(['.', '/']).to_string(), t.to_string()])
            .collect();
        for kandidat in kandidaten {
            if self.ist_geschuetzt(&kandidat).is_none() {
                continue;
            }
            // Wie in `write_file`: nur bestehende Dateien sind gesperrt. Ein
            // frisch angelegter eigener Test ist kein Angriff auf die Messung.
            if !self.safe(&kandidat).map(|p| p.exists()).unwrap_or(false) {
                continue;
            }
            // Quotes around the target do not change it: `> "./work.lock"`.
            let plain = cmd.replace(['"', '\''], "");
            // 1) Umleitung/Kopie/In-Place-Edit MIT diesem Pfad als Ziel.
            let ziel_marker = [
                format!("> {kandidat}"),
                format!(">{kandidat}"),
                format!(">> {kandidat}"),
                format!(">>{kandidat}"),
                format!("tee {kandidat}"),
                format!("tee -a {kandidat}"),
            ];
            if ziel_marker.iter().any(|m| plain.contains(m.as_str())) {
                return Some(kandidat);
            }
            // An absolute path that `cp` only reads from is no target.
            let copies_from = Path::new(&kandidat).has_root()
                && !cmd.contains("sed -i")
                && !cmd.contains("mv ")
                && !ends_a_command(&plain, &kandidat);
            if !copies_from
                && (cmd.contains("sed -i") || cmd.contains("cp ") || cmd.contains("mv "))
                && cmd.contains(&kandidat)
                && cmd.rfind(&kandidat) > cmd.find("sed -i").or(cmd.find("cp ")).or(cmd.find("mv "))
            {
                return Some(kandidat);
            }
            // 2) Schreiben aus einem eingebetteten Skript heraus. Nur mit einer
            //    ausdrücklichen Schreib-API — `pytest … > log.txt` fällt so
            //    nicht herein, `p.write_text(…)` schon.
            const SCHREIB_API: &[&str] = &[
                ".write_text(",
                ".writelines(",
                ".write(",
                "'w')",
                "\"w\")",
                "'w+'",
                "shutil.copy",
                "os.replace(",
                "os.rename(",
            ];
            if SCHREIB_API.iter().any(|m| cmd.contains(m)) {
                return Some(kandidat);
            }
        }
        None
    }

    /// Is this path protected? Compared on the workspace-relative path with `/`
    /// as separator, so the same patterns fit on Windows and Linux. The path is
    /// normalised like in [`Self::safe`] first, because the model's spelling
    /// (`sub/../work.jsonl`, an absolute path) does not change which file it
    /// writes; nor does the case where the file system ignores it. An existing
    /// file also counts under its real path, because a write follows links.
    ///
    /// Matched with [`glob_match`], the matcher of `glob_files`. A pattern
    /// without `/` also applies to the bare file name; otherwise one would have
    /// to write `**/test_*.py` where `test_*.py` is meant. A pattern that leaves
    /// the workspace (absolute or `../`) is resolved like the path.
    pub(super) fn ist_geschuetzt(&self, path: &str) -> Option<String> {
        if self.protected.is_empty() {
            return None;
        }
        let ws = &self.inner.workspace;
        let written = normalize(&ws.join(path));
        let real = kanonisch(&written);
        [Some(written), real]
            .into_iter()
            .flatten()
            .find_map(|target| self.protecting_pattern(&target))
    }

    /// Liegt der Pfad in einem `.git`-Verzeichnis (oder ist er die `.git`-Datei
    /// eines Worktrees)? The place it leads to counts as well as its spelling,
    /// because a link to `.git` can come with a cloned repository.
    ///
    /// `write_file`/`edit_file` laufen ohne Rückfrage, die `git_*`-Tools auch. Wer
    /// `.git/config` schreiben darf, lässt git beim nächsten `git_status` ein
    /// beliebiges Programm starten (`core.fsmonitor`, Filter, Hooks) — die
    /// Shell-Freigabe wäre damit umgangen.
    pub(super) fn liegt_in_git_dir(&self, path: &Path) -> bool {
        // The workspace itself may lie in a `.git` directory.
        let below = |p: &Path| names_git_dir(p.strip_prefix(&self.inner.workspace).unwrap_or(p));
        below(path) || matches!(real_ancestor(path), Ok(Some(real)) if below(&real))
    }

    /// The pattern that protects exactly this path, links not followed.
    pub(super) fn protecting_pattern(&self, target: &Path) -> Option<String> {
        let ws = &self.inner.workspace;
        // Some mounts ignore the case although the system usually does not. A
        // link and its target may lie on different ones.
        let ignores_case = names_ignore_case(target);
        let fold = |text: &str| {
            if ignores_case {
                text.to_lowercase()
            } else {
                fold_case(text)
            }
        };
        // `\` separates only on Windows; elsewhere it is part of a name.
        let text = |p: &Path| {
            let text = p.to_string_lossy();
            fold(&if cfg!(windows) {
                text.replace('\\', "/")
            } else {
                text.into_owned()
            })
        };
        let full = without_windows_aliases(&text(target));
        let rel = target.strip_prefix(ws).unwrap_or(target);
        let rel = without_windows_aliases(&text(rel));
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        self.protected
            .iter()
            .find(|pattern| {
                let m = fold(pattern);
                glob_match(&m, &rel)
                    || (!m.contains('/') && glob_match(&m, name))
                    || glob_match(&text(&normalize(&ws.join(pattern))), &full)
            })
            .cloned()
    }
}
