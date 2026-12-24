//! Projektbezogene Sitzungsdateien — damit `--session` nicht von Hand
//! verwaltet werden muss.
//!
//! Jede interaktive Sitzung schreibt ihren Verlauf automatisch unter
//! `<config_dir>/sessions/<projekt>/<zeitstempel>.json`. `--continue` setzt die
//! jüngste Sitzung dieses Projekts fort, `--resume`/`/sessions` zeigen die
//! Liste. Der Inhalt ist **exakt** das Format von
//! [`crate::ShortTermMemory::save`] — eine automatisch angelegte Datei lässt
//! sich also genauso mit `--session <datei>` laden wie eine selbst benannte,
//! und `/export --json` schreibt dasselbe.
//!
//! Bewusst **keine** Metadaten-Datei: Datum, Titel und Zug-Zahl werden aus der
//! Datei selbst abgeleitet (mtime + erste User-Nachricht). Ein zweiter,
//! parallel zu pflegender Index wäre eine weitere Sache, die kaputtgehen kann.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::config_dir;
use crate::memory::{content, one_line, ShortTermMemory};

/// Eine gefundene Sitzung mit dem, was zur Auswahl nötig ist.
pub struct SessionInfo {
    pub path: PathBuf,
    /// Zeitpunkt der letzten Änderung (für „vor 5 Min").
    pub modified: SystemTime,
    /// Anzahl der Züge (User-Nachrichten).
    pub turns: usize,
    /// Erste User-Nachricht, gekürzt — als Wiedererkennungshilfe.
    pub title: String,
}

/// Verzeichnis der Sitzungen dieses Projekts. Der Name trägt den letzten
/// Pfadteil (lesbar) plus einen Hash des vollen Pfades (eindeutig) — zwei
/// gleichnamige Projektordner an verschiedenen Orten bleiben so getrennt.
fn project_dir(workspace: &str) -> Option<PathBuf> {
    let voll = Path::new(workspace)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(workspace));
    let name = voll
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "projekt".to_string());
    let sicher: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let hash = fnv1a(&voll.to_string_lossy());
    Some(
        config_dir()?
            .join("sessions")
            .join(format!("{sicher}-{hash:08x}")),
    )
}

/// Pfad für eine neue Sitzung (`<projekt>/<UTC-Zeitstempel>.json`). Legt das
/// Verzeichnis an. Der Zeitstempel ist für Menschen da, die den Ordner
/// durchsehen oder eine Datei an `--session` weiterreichen — die Auflistung
/// selbst sortiert nach mtime, nicht nach Namen.
pub fn new_session_path(workspace: &str) -> Option<PathBuf> {
    let dir = project_dir(workspace)?;
    std::fs::create_dir_all(&dir).ok()?;
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(dir.join(format!("{}.json", zeitstempel(secs))))
}

/// An ID for a session of a server, which can open several in one second.
/// [`session_path`] turns it into a file name, readable like the timestamps of
/// [`new_session_path`].
pub(crate) fn new_session_id() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let secs = now.map_or(0, |d| d.as_secs());
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{:x}-{n}", zeitstempel(secs), std::process::id())
}

/// The file of session `id` of this project, whether it exists or not. `None`
/// for an ID that is not a plain name: it can come from a client, which must
/// not reach other files with it.
pub fn session_path(workspace: &str, id: &str) -> Option<PathBuf> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || id.len() > 100 || !id.chars().all(plain) {
        return None;
    }
    let dir = project_dir(workspace)?;
    std::fs::create_dir_all(&dir).ok()?;
    // Canonical, so that `context_dir_for` gives the same directory before and
    // after the file exists.
    Some(dir.canonicalize().ok()?.join(format!("{id}.json")))
}

/// Wo der Zustand des Kontext-Managements einer Sitzung liegt:
/// `<config_dir>/ctx/<projekt>/<sitzung>/`, parallel zu ihrer Datei unter
/// `sessions/`. Kontext ist Sitzungszustand, kein Wissen — er gehört nicht in
/// den Workspace.
///
/// Eine Sitzungsdatei außerhalb von `sessions/` (`--session notizen.json`)
/// bekommt ein Verzeichnis unter dem Hash ihres Ordners, damit zwei
/// gleichnamige Dateien an verschiedenen Orten sich nicht den Zustand teilen.
pub fn context_dir_for(session: &Path) -> Option<PathBuf> {
    context_dir_in(&config_dir()?, session)
}

fn context_dir_in(root: &Path, session: &Path) -> Option<PathBuf> {
    // Every file name has a directory of its own: `notes.json` has `notes`, any
    // other name has itself plus a `+` (`notes+`, `notes.txt+`). A stem that ends
    // in `+` counts as another name, or `notes+.json` would meet `notes`.
    let name = session.file_name()?.to_string_lossy();
    let name = match name.strip_suffix(".json") {
        Some(stem) if !stem.is_empty() && !stem.ends_with('+') => stem.to_string(),
        _ => format!("{name}+"),
    };
    let ordner = real_parent(session)?;
    let sessions = root.join("sessions");
    let sessions = sessions.canonicalize().unwrap_or(sessions);
    let projekt = match ordner.parent() {
        Some(p) if p == sessions => ordner.file_name()?.to_string_lossy().to_string(),
        _ => format!("extern-{:08x}", fnv1a(&ordner.to_string_lossy())),
    };
    Some(root.join("ctx").join(projekt).join(name))
}

/// The real folder of a session file, the same before and after the file or
/// the folder exists (saving a session creates it). Never a relative path: as a
/// key it would be the same in every project.
fn real_parent(session: &Path) -> Option<PathBuf> {
    if let Ok(file) = session.canonicalize() {
        return Some(file.parent()?.to_path_buf());
    }
    // `join` keeps an absolute path.
    let file = std::env::current_dir().ok()?.join(session);
    let parent = file.parent()?;
    let (existing, real) = parent
        .ancestors()
        .find_map(|dir| Some((dir, dir.canonicalize().ok()?)))?;
    // Component by component: drops a `.` and uses one separator.
    let missing = parent.strip_prefix(existing).ok()?;
    Some(missing.components().fold(real, |dir, part| dir.join(part)))
}

/// Where the persistent `/undo` stack of a session lives (opt-in,
/// `"persist_undo": true`): `<config_dir>/checkpoints/<project>/<session file name>/`.
/// Never in the workspace: the entries are copies of edited files.
pub fn checkpoint_dir_for(session: &Path) -> Option<PathBuf> {
    checkpoint_dir_in(&config_dir()?, session)
}

/// All stored `/undo` checkpoints (`<config_dir>/checkpoints`).
pub fn checkpoints_root() -> Option<PathBuf> {
    Some(config_dir()?.join(CHECKPOINTS))
}

/// Deletes the stored `/undo` stacks of this workspace whose session file is
/// gone (see [`crate::coding::sweep_orphans`]). Returns how many.
pub fn sweep_checkpoint_dirs(workspace: &str) -> usize {
    checkpoints_root().map_or(0, |root| {
        crate::coding::sweep_orphans(&root, Path::new(workspace))
    })
}

const CHECKPOINTS: &str = "checkpoints";

/// The key is the session file's absolute parent directory (canonical,
/// without `\\?\`) plus its full file name, so one session file maps to one
/// directory, given relatively or absolutely, before and after the file
/// exists.
fn checkpoint_dir_in(root: &Path, session: &Path) -> Option<PathBuf> {
    let name = session.file_name()?;
    let parent = session
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let ordner = crate::coding::stable_path(parent);
    let sessions = crate::coding::stable_path(&root.join("sessions"));
    let projekt = match ordner.parent() {
        Some(p) if p == sessions => ordner.file_name()?.to_string_lossy().to_string(),
        _ => format!("extern-{:08x}", fnv1a(&ordner.to_string_lossy())),
    };
    Some(root.join(CHECKPOINTS).join(projekt).join(name))
}

/// Räumt den Kontext-Zustand von Sitzungen dieses Projekts weg, deren Datei
/// es nicht mehr gibt — mit der Sitzung verschwindet ihr Zustand. Liefert,
/// wie viele Verzeichnisse entfernt wurden.
///
/// Sitzungsdateien löscht agentkit nie selbst; wer eine von Hand entfernt,
/// soll nicht noch ein zweites Verzeichnis kennen müssen. Deshalb hier ein
/// Abgleich, den die Frontends beim Start aufrufen.
pub fn sweep_context_dirs(workspace: &str) -> usize {
    let (Some(root), Some(sessions)) = (config_dir(), project_dir(workspace)) else {
        return 0;
    };
    match sessions.file_name() {
        Some(name) => sweep_in(&sessions, &root.join("ctx").join(name)),
        None => 0,
    }
}

fn sweep_in(sessions: &Path, ctx: &Path) -> usize {
    let Ok(eintraege) = std::fs::read_dir(ctx) else {
        return 0;
    };
    let mut entfernt = 0;
    for dir in eintraege.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Some(name) = dir.file_name() else {
            continue;
        };
        // The names of `context_dir_in`, and the plain file name that older
        // versions used for other extensions.
        let name = name.to_string_lossy();
        let there = sessions.join(format!("{name}.json")).exists()
            || sessions.join(&*name).exists()
            || name
                .strip_suffix('+')
                .is_some_and(|file| sessions.join(file).exists());
        if !there && std::fs::remove_dir_all(&dir).is_ok() {
            entfernt += 1;
        }
    }
    entfernt
}

/// A file name for the branch that `/fork` saves before rewinding to `turn`
/// that does not exist yet in the current directory. Without the collision
/// check a second fork at the same turn would overwrite the first one, in a
/// command whose whole purpose is to keep the old branch.
pub fn free_fork_path(turn: usize) -> String {
    let candidate = format!("agentkit-ast-zug{turn}.json");
    if !Path::new(&candidate).exists() {
        return candidate;
    }
    for n in 2..100 {
        let candidate = format!("agentkit-ast-zug{turn}-{n}.json");
        if !Path::new(&candidate).exists() {
            return candidate;
        }
    }
    candidate
}

/// Alle Sitzungen dieses Projekts, **neueste zuerst**.
pub fn list_sessions(workspace: &str) -> Vec<SessionInfo> {
    let Some(dir) = project_dir(workspace) else {
        return Vec::new();
    };
    let Ok(eintraege) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<SessionInfo> = eintraege
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| session_info(&p))
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.modified));
    out
}

/// Die zuletzt geänderte Sitzung dieses Projekts (`--continue`).
///
/// Geht bewusst NICHT über [`list_sessions`]: dort würde jede Datei des
/// Projekts gelesen und geparst, nur um einen Pfad zurückzugeben — bei jedem
/// `-c`-Start und mit jedem Lauf länger. Hier reicht die mtime.
pub fn latest_session(workspace: &str) -> Option<PathBuf> {
    std::fs::read_dir(project_dir(workspace)?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// Liest Titel und Zug-Zahl aus einer Sitzungsdatei. `None`, wenn sie nicht
/// lesbar oder kein Verlauf ist — eine kaputte Datei soll die Liste nicht
/// sprengen, sondern schlicht fehlen.
///
/// Bewusst über [`ShortTermMemory::load`] und `turn_starts()` statt eigenem
/// Parsen: so ist das „gleiches Format wie `--session`" aus der Modul-Doku
/// vom Compiler getragen und nicht bloß behauptet.
fn session_info(path: &Path) -> Option<SessionInfo> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let mem = ShortTermMemory::load(path.to_str()?).ok()?;
    let starts = mem.turn_starts();
    Some(SessionInfo {
        path: path.to_path_buf(),
        modified,
        turns: starts.len(),
        title: starts
            .first()
            .map(|i| one_line(content(&mem.messages[*i]), 60))
            .unwrap_or_else(|| "(leer)".to_string()),
    })
}

/// „vor 5 Min" / „vor 2 Std" / „vor 3 Tagen" — grob genug zum Wiedererkennen.
pub fn relatives_alter(t: SystemTime) -> String {
    let Ok(d) = SystemTime::now().duration_since(t) else {
        return "gerade eben".to_string();
    };
    let s = d.as_secs();
    match s {
        0..=59 => "gerade eben".to_string(),
        60..=3599 => format!("vor {} Min", s / 60),
        3600..=86399 => format!("vor {} Std", s / 3600),
        _ => format!("vor {} Tagen", s / 86400),
    }
}

/// `JJJJMMTT-HHMMSS` in UTC aus Unix-Sekunden. Eigene Rechnung statt einer
/// Datums-Abhängigkeit: es geht nur um einen sortierbaren, lesbaren Dateinamen.
fn zeitstempel(secs: u64) -> String {
    let (tage, rest) = (secs / 86_400, secs % 86_400);
    let (h, min, s) = (rest / 3600, (rest % 3600) / 60, rest % 60);
    let (j, m, t) = civil_from_days(tage as i64);
    format!("{j:04}{m:02}{t:02}-{h:02}{min:02}{s:02}")
}

/// Tage seit 1970-01-01 -> (Jahr, Monat, Tag). Howard Hinnants `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// FNV-1a (32 Bit) — deterministisch über Programm- und Rust-Versionen hinweg.
/// `DefaultHasher` wäre das nicht: dessen Ergebnis darf sich zwischen
/// Rust-Versionen ändern, und die Sitzungen eines Projekts wären nach einem
/// Toolchain-Update plötzlich unauffindbar.
///
/// (`agentkit_graph::model::content_hash` rechnet dasselbe in 64 Bit, aus
/// demselben Grund. Zwei Vorkommen sind noch keine Abstraktion wert — beim
/// dritten gehört ein gemeinsamer Helfer her.)
fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Der Kontext-Zustand liegt parallel zur Sitzungsdatei — und verschwindet
    /// mit ihr.
    #[test]
    fn kontext_zustand_liegt_neben_der_sitzung_und_geht_mit_ihr() {
        let root = std::env::temp_dir().join(format!("agentkit_ctxdir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions").join("projekt-0000abcd");
        std::fs::create_dir_all(&sessions).unwrap();
        let (alt, neu) = (
            sessions.join("20260101-000000.json"),
            sessions.join("20260102-000000.json"),
        );
        std::fs::write(&alt, "[]").unwrap();
        std::fs::write(&neu, "[]").unwrap();

        let ctx = root.join("ctx").join("projekt-0000abcd");
        assert_eq!(
            context_dir_in(&root, &alt),
            Some(ctx.join("20260101-000000"))
        );
        // Eine Sitzungsdatei woanders bekommt einen eigenen, vom Ort abhängigen Platz.
        let extern_a = context_dir_in(&root, Path::new("/tmp/a/notizen.json")).unwrap();
        let extern_b = context_dir_in(&root, Path::new("/tmp/b/notizen.json")).unwrap();
        assert!(extern_a.starts_with(root.join("ctx")) && extern_a.ends_with("notizen"));
        assert_ne!(extern_a, extern_b);

        for datei in [&alt, &neu] {
            std::fs::create_dir_all(context_dir_in(&root, datei).unwrap()).unwrap();
        }
        assert_eq!(sweep_in(&sessions, &ctx), 0, "beide Sitzungen gibt es noch");
        std::fs::remove_file(&alt).unwrap();
        assert_eq!(sweep_in(&sessions, &ctx), 1);
        assert!(!ctx.join("20260101-000000").exists());
        assert!(ctx.join("20260102-000000").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// A session file that does not exist yet has the context directory it will
    /// have later. A relative name belongs to the current directory; two
    /// projects with the same name must not share one state.
    #[test]
    fn context_dir_is_stable_for_a_new_session_file() {
        let root = std::env::temp_dir().join(format!("agentkit_ctxnew_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project")).unwrap();
        let project = root.join("project");
        for session in [
            project.join("notes.json"),
            project.join("notes.txt"),
            project.join("new").join("notes.json"),
            project.join(".").join("other").join("notes.json"),
        ] {
            let before = context_dir_in(&root, &session).unwrap();
            std::fs::create_dir_all(session.parent().unwrap()).unwrap();
            std::fs::write(&session, "[]").unwrap();
            assert_eq!(context_dir_in(&root, &session), Some(before));
        }
        assert_ne!(
            context_dir_in(&root, &project.join("notes.json")),
            context_dir_in(&root, &project.join("notes.txt"))
        );
        let ctx = root.join("ctx").join("project");
        std::fs::create_dir_all(ctx.join("notes.txt")).unwrap();
        assert_eq!(sweep_in(&project, &ctx), 0, "the session exists");

        // No `chdir` in a test: compare with the absolute spelling.
        let cwd = std::env::current_dir().unwrap();
        for name in ["ctx-new-session.json", "no-such-folder/notes.json"] {
            let relative = context_dir_in(&root, Path::new(name)).unwrap();
            assert_eq!(
                Some(&relative),
                context_dir_in(&root, &cwd.join(name)).as_ref()
            );
            let without_place = format!("extern-{:08x}", fnv1a(""));
            assert!(!relative.starts_with(root.join("ctx").join(without_place)));
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// Two session files never share a context directory, however alike their
    /// names are, and the sweep finds the file of each.
    #[test]
    fn similar_session_names_have_their_own_context_dir() {
        let root = std::env::temp_dir().join(format!("agentkit_ctxpairs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions").join("app-0000abcd");
        std::fs::create_dir_all(&sessions).unwrap();
        let names = [
            "notes",
            "notes.json",
            "notes.txt",
            "notes.txt.json",
            "notes+",
            "notes+.json",
        ];
        let dir_of = |name: &str| context_dir_in(&root, &sessions.join(name)).unwrap();
        let dirs: std::collections::HashSet<_> = names.iter().map(|n| dir_of(n)).collect();
        assert_eq!(dirs.len(), names.len(), "{dirs:?}");

        let ctx = root.join("ctx").join("app-0000abcd");
        for name in names {
            std::fs::write(sessions.join(name), "[]").unwrap();
            std::fs::create_dir_all(dir_of(name)).unwrap();
        }
        assert_eq!(sweep_in(&sessions, &ctx), 0, "every session exists");
        for name in ["notes.txt", "notes.txt.json"] {
            std::fs::remove_file(sessions.join(name)).unwrap();
        }
        assert_eq!(sweep_in(&sessions, &ctx), 2);
        assert!(!dir_of("notes.txt").exists() && !dir_of("notes.txt.json").exists());
        assert!(dir_of("notes").exists() && dir_of("notes.json").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// One session file, one checkpoint directory: relative or absolute,
    /// before or after the file exists, with or without `.`; the extension
    /// is part of the key.
    #[test]
    fn checkpoint_dir_is_stable_for_one_session_file() {
        let root = std::env::temp_dir().join(format!("agentkit_cpdir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("sessions").join("app-0000abcd");
        std::fs::create_dir_all(&project).unwrap();
        let session = project.join("20260101-000000.json");

        let before = checkpoint_dir_in(&root, &session).unwrap();
        std::fs::write(&session, "[]").unwrap();
        let after = checkpoint_dir_in(&root, &session).unwrap();
        let dotted = checkpoint_dir_in(&root, &project.join(".").join("20260101-000000.json"));
        assert_eq!(before, after);
        assert_eq!(Some(&before), dotted.as_ref());
        assert_eq!(
            before,
            root.join("checkpoints")
                .join("app-0000abcd")
                .join("20260101-000000.json")
        );
        assert_ne!(
            Some(before),
            checkpoint_dir_in(&root, &project.join("20260101-000000.txt"))
        );

        // Relative = against the current directory; no `chdir` in a test.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            checkpoint_dir_in(&root, Path::new("notes.json")),
            checkpoint_dir_in(&root, &cwd.join("notes.json"))
        );
        let extern_dir = checkpoint_dir_in(&root, Path::new("notes.json")).unwrap();
        assert!(extern_dir.starts_with(root.join("checkpoints")));
        assert!(extern_dir.ends_with("notes.json"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// `\\?\C:\…` and `C:\…` are one place on Windows.
    #[cfg(windows)]
    #[test]
    fn checkpoint_dir_ignores_the_verbatim_prefix() {
        let root = std::env::temp_dir().join(format!("agentkit_cpvb_{}", std::process::id()));
        let project = root.join("sessions").join("app-0000abcd");
        std::fs::create_dir_all(&project).unwrap();
        let plain = crate::coding::stable_path(&project).join("s.json");
        let verbatim = PathBuf::from(format!(r"\\?\{}", plain.display()));
        assert_eq!(
            checkpoint_dir_in(&root, &plain),
            checkpoint_dir_in(&root, &verbatim)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn zeitstempel_ist_utc_und_sortierbar() {
        assert_eq!(zeitstempel(0), "19700101-000000");
        // 2024-02-29T12:34:56Z — Schaltjahr, damit die Datumsrechnung stimmt.
        assert_eq!(zeitstempel(1_709_210_096), "20240229-123456");
        // Sortierung als Text == Sortierung nach Zeit.
        assert!(zeitstempel(1_709_210_096) < zeitstempel(1_709_210_097));
    }

    /// The ID can come from a client: it must not name a file elsewhere.
    #[test]
    fn a_session_id_is_a_plain_name() {
        for id in ["", "..", "../x", "a/b", "a\\b", "C:x", "a.json", "a\0"] {
            assert_eq!(session_path(".", id), None, "{id:?}");
        }
        let (a, b) = (new_session_id(), new_session_id());
        assert_ne!(a, b, "two sessions in one second");
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn fnv1a_ist_stabil_und_unterscheidet() {
        assert_eq!(fnv1a(""), 0x811c_9dc5);
        assert_eq!(fnv1a("a"), 0xe40c_292c);
        assert_ne!(fnv1a("/a/projekt"), fnv1a("/b/projekt"));
    }

    #[test]
    fn relatives_alter_stuft_ab() {
        let vor = |s| SystemTime::now() - std::time::Duration::from_secs(s);
        assert_eq!(relatives_alter(vor(5)), "gerade eben");
        assert_eq!(relatives_alter(vor(300)), "vor 5 Min");
        assert_eq!(relatives_alter(vor(7200)), "vor 2 Std");
        assert_eq!(relatives_alter(vor(3 * 86_400)), "vor 3 Tagen");
    }

    /// Gleichnamige Projektordner an verschiedenen Orten dürfen sich die
    /// Sitzungen nicht teilen.
    #[test]
    fn project_dir_trennt_gleichnamige_projekte() {
        let a = project_dir("/tmp/eins/app").unwrap();
        let b = project_dir("/tmp/zwei/app").unwrap();
        assert_ne!(a, b);
        assert!(a.to_string_lossy().contains("app-"));
    }
}
