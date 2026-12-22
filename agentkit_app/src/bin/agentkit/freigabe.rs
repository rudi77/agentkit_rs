//! Freigabe von Shell-Befehlen: die Regeln einer Sitzung (samt dauerhafter
//! Allowlist aus der Config) und die Rückfrage am Terminal.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::coding::ApproveFn;

use super::render::notify;
use super::terminal::{eprintln, println};
use super::Pal;

/// Die Freigabe-Policy ohne Rückfrage-Kanal: `-y` und die dauerhafte
/// Allowlist aus `config.json` gelten, alles andere wird abgelehnt.
pub(super) fn policy_ohne_rueckfrage(yes: bool) -> ApproveFn {
    let perms = Permissions::aus_umgebung(yes);
    Arc::new(move |cmd: &str| !perms.fragt_nach(cmd))
}

// ------------------------------------------------------------- Freigabe-Regeln

/// Freigabe-Regeln für `run_shell` — die Policy hinter dem [`ApproveFn`].
///
/// Zwei Wege zu „ohne Rückfrage": sitzungsweit (Antwort „immer" oder `-y`) und
/// **explizit dauerhaft** über `~/.agentkit/config.json` (`allow`, Umweg über
/// `AGENTKIT_ALLOW` — siehe `agent_framework_rs/src/config.rs`). Die dauerhafte
/// Freigabe ist pro Programm begrenzt (kein Blanko-„alles erlauben") und wird
/// beim Start sichtbar gemeldet, damit sie niemand vergisst. Ein Blanko-Auto-
/// Modus bleibt `-y` und wird weiterhin nicht gespeichert.
///
/// Geregelt wird nach dem **ersten Wort** des Befehls (`cargo`, `git`, `ls`).
/// Feiner wäre trügerisch: `cargo test` und `cargo publish` unterscheiden sich
/// nicht an der Länge des Präfixes, sondern in dem, was sie tun — dafür ist die
/// Einzelfrage der ehrlichere Weg.
#[derive(Default)]
pub(super) struct Permissions {
    /// Erste Wörter, die nicht mehr nachfragen (Sitzung + `config.json`-Allowlist).
    erlaubt: std::collections::BTreeSet<String>,
    /// `-y`: alles ohne Rückfrage.
    pub(super) alles: bool,
}

impl Permissions {
    /// Das erste Wort eines Befehls — der Schlüssel der Regel (siehe
    /// [`agentkit::config::shell_programm`], dieselbe Zerlegung nutzt das TUI).
    /// Die Regeln selbst laufen über `shell_programme`/`ohne_rueckfrage`; das
    /// hier hält nur noch der Test, der die Zerlegung festschreibt.
    #[cfg(test)]
    fn programm(command: &str) -> &str {
        agentkit::config::shell_programm(command)
    }

    /// Baut die Regeln aus der Umgebung: `alles` wie bisher aus `-y`, dazu die
    /// dauerhafte Allowlist aus `AGENTKIT_ALLOW` (von `config.json` gesetzt).
    pub(super) fn aus_umgebung(alles: bool) -> Permissions {
        Permissions {
            erlaubt: agentkit::config::allow_liste(),
            alles,
        }
    }

    /// Braucht dieser Befehl noch eine Rückfrage?
    ///
    /// Bei einer Kette (`cd x && cargo build`) muss JEDER Teilbefehl erlaubt
    /// sein — siehe [`agentkit::config::ohne_rueckfrage`].
    fn fragt_nach(&self, command: &str) -> bool {
        !self.alles && !agentkit::config::ohne_rueckfrage(command, |p| self.erlaubt.contains(p))
    }

    /// Merkt „für diese Sitzung immer erlauben" — gibt das Gemerkte zurück:
    /// das erste Wort, bei einer Kette die ersten Wörter aller Teilbefehle
    /// (`cd, cargo`), sonst fragte dieselbe Kette gleich wieder nach.
    fn erlaube_dauerhaft(&mut self, command: &str) -> String {
        let programme = agentkit::config::shell_programme(command);
        self.erlaubt.extend(programme.iter().cloned());
        programme.join(", ")
    }
}

/// Merkt das Programm für diese Sitzung UND trägt es in `~/.agentkit/config.json` ein.
/// Gibt die fertige Meldung zurück statt sie zu drucken — den Strom wählt der Aufrufer
/// (`/permissions` schreibt auf stdout, die Rückfrage auf stderr).
fn dauerhaft_erlauben(command: &str, perms: &Mutex<Permissions>, pal: Pal) -> String {
    let gemerkt = perms.lock().unwrap().erlaube_dauerhaft(command);
    // Je Programm ein Eintrag — die Config kennt nur einzelne Programme.
    let eingetragen = agentkit::config::shell_programme(command)
        .iter()
        .map(|prog| agentkit::config::add_allow_entry(prog))
        .reduce(|a, b| a.and(b))
        .unwrap_or_else(|| Err("kein Programm im Befehl".to_string()));
    match eingetragen {
        Ok((pfad, _neu)) => format!(
            "{}✓ »{gemerkt}« steht jetzt in {} — auch in künftigen Läufen ohne Rückfrage.{}",
            pal.green,
            pfad.display(),
            pal.reset
        ),
        // Die Sitzungsregel greift trotzdem — nur das Merken über den Lauf hinaus fehlt.
        Err(e) => format!(
            "{}[WARN] »{gemerkt}« konnte nicht dauerhaft eingetragen werden: {e}{}",
            pal.yellow, pal.reset
        ),
    }
}

/// `/permissions` — die Regeln dieser Sitzung zeigen bzw. zurücksetzen.
pub(super) fn handle_permissions(rest: &[&str], perms: &Mutex<Permissions>, pal: Pal) {
    if matches!(rest.first(), Some(&"allow") | Some(&"erlauben")) {
        let Some(prog) = rest.get(1).copied() else {
            println!(
                "{}Nutzung: /permissions allow <programm>{}",
                pal.gray, pal.reset
            );
            return;
        };
        println!("{}", dauerhaft_erlauben(prog, perms, pal));
        return;
    }
    let mut p = perms.lock().unwrap();
    if matches!(rest.first(), Some(&"reset") | Some(&"zurücksetzen")) {
        p.erlaubt.clear();
        p.alles = false;
        println!(
            "{}✓ Freigabe-Regeln zurückgesetzt — es wird wieder jedes Mal gefragt.{}",
            pal.green, pal.reset
        );
        println!(
            "{}Einträge aus der config.json gelten beim nächsten Start wieder.{}",
            pal.gray, pal.reset
        );
        return;
    }
    let aus_config = agentkit::config::allow_liste();
    if p.alles {
        println!(
            "{}Alle Shell-Befehle laufen ohne Rückfrage (-y).{}",
            pal.yellow, pal.reset
        );
    } else if p.erlaubt.is_empty() {
        println!(
            "{}Jeder Shell-Befehl wird einzeln freigegeben.{}",
            pal.gray, pal.reset
        );
    } else {
        println!("{}Ohne Rückfrage in dieser Sitzung{}", pal.bold, pal.reset);
        for prog in &p.erlaubt {
            let herkunft = if aus_config.contains(prog) {
                " (config.json)"
            } else {
                ""
            };
            println!("  {}{prog}{herkunft}{}", pal.cyan, pal.reset);
        }
    }
    println!(
        "{}/permissions reset setzt die Regeln zurück, /permissions allow <programm> trägt eine dauerhafte Freigabe ein.{}",
        pal.gray, pal.reset
    );
}

// ------------------------------------------------------------------ Approval

/// Solange eine Freigabe aussteht, gehört die stderr-Zeile der Rückfrage.
/// Der Spinner im Hauptthread schreibt sonst mit `\r` die Auswahlzeile weg —
/// der Anwender tippt dann blind in ein „denkt nach …".
pub(super) static FREIGABE_LAEUFT: AtomicBool = AtomicBool::new(false);

/// Wer auf die Statuszeile schreibt, hält diese Sperre. Der Spinner gibt sie
/// nach jedem Bild wieder her; die Rückfrage hält sie bis zur Antwort.
pub(super) static STDERR_ZEILE: Mutex<()> = Mutex::new(());

/// approve-Callback für `run_shell`: fragt mit eingefärbtem Prompt nach.
pub(super) fn confirm_shell(
    command: &str,
    pal: Pal,
    notify_on: bool,
    perms: &Mutex<Permissions>,
) -> bool {
    // Schon erlaubt (per `-y` oder „immer") -> gar nicht erst fragen.
    if !perms.lock().unwrap().fragt_nach(command) {
        return true;
    }
    // Eine wartende Freigabe blockiert den Agenten — wer nebenher etwas
    // anderes tut, soll das mitbekommen.
    notify("agentkit: Freigabe nötig", notify_on);
    // Was „immer" sich merken würde — bei einer Kette alle Programme.
    let prog = agentkit::config::shell_programme(command).join(", ");

    // Ab hier gehört die Statuszeile der Rückfrage — der Spinner im Hauptthread
    // muss draußen bleiben, sonst überschreibt sein `\r` die Auswahlzeile.
    // `Drop` statt manuellem Rücksetzen vor jedem `return`: kein Pfad kann das
    // Zurücksetzen vergessen, auch der Fehlerpfad von `read_line` nicht.
    struct FreigabeGuard;
    impl Drop for FreigabeGuard {
        fn drop(&mut self) {
            FREIGABE_LAEUFT.store(false, Ordering::SeqCst);
        }
    }
    FREIGABE_LAEUFT.store(true, Ordering::SeqCst);
    let _guard = FreigabeGuard;
    // Wartet, bis ein laufender Spinner-Tick fertig ist, und blockiert alle
    // weiteren — der Guard bleibt über das `read_line` gehalten, denn solange
    // eine Antwort aussteht, darf nichts anderes in die Statuszeile schreiben.
    let _zeile = STDERR_ZEILE.lock().unwrap();
    // Spinner-Reste wegräumen, bevor die Frage kommt.
    eprint!("\r{}\r", " ".repeat(20));

    eprintln!(
        "\n{}⚠  Shell-Befehl ausführen?{}\n  {}{command}{}",
        pal.yellow, pal.reset, pal.bold, pal.reset
    );
    eprint!(
        "{}  [j]a / [N]ein / [i]mmer ({prog}) / [d]auerhaft › {}",
        pal.yellow, pal.reset
    );
    let _ = std::io::stderr().flush();
    let mut ans = String::new();
    if std::io::stdin().read_line(&mut ans).is_err() {
        return false;
    }
    match ans.trim().to_lowercase().as_str() {
        "j" | "ja" | "y" | "yes" => true,
        "i" | "immer" | "a" | "always" => {
            let gemerkt = perms.lock().unwrap().erlaube_dauerhaft(command);
            eprintln!(
                "{}  ✓ »{gemerkt}« läuft in dieser Sitzung ohne Rückfrage (/permissions){}",
                pal.gray, pal.reset
            );
            true
        }
        "d" | "dauerhaft" => {
            eprintln!("  {}", dauerhaft_erlauben(command, perms, pal));
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_merkt_sich_das_programm() {
        let mut p = Permissions::default();
        assert!(p.fragt_nach("cargo test"), "frisch wird gefragt");

        assert_eq!(p.erlaube_dauerhaft("cargo test --all"), "cargo");
        // Dasselbe Programm mit anderen Argumenten fragt nicht mehr …
        assert!(!p.fragt_nach("cargo build"));
        assert!(!p.fragt_nach("  cargo   fmt  "), "Leerraum ist egal");
        // … ein anderes schon.
        assert!(p.fragt_nach("git push"));
    }

    #[test]
    fn permissions_alles_uebergeht_die_frage() {
        let p = Permissions {
            alles: true,
            ..Default::default()
        };
        assert!(!p.fragt_nach("rm -rf /"), "-y fragt grundsätzlich nicht");
    }

    #[test]
    fn permissions_programm_ist_das_erste_wort() {
        assert_eq!(Permissions::programm("  ls -la  "), "ls");
        assert_eq!(Permissions::programm(""), "");
        assert_eq!(Permissions::programm("git"), "git");
    }

    /// Ein freigegebenes erstes Wort deckt keine angehängten Befehle: jede
    /// Kette braucht jeden Teilbefehl, und „immer" merkt sich alle auf einmal.
    #[test]
    fn permissions_pruefen_jeden_teilbefehl_einer_kette() {
        let mut p = Permissions::default();
        p.erlaube_dauerhaft("cd sub");
        assert!(p.fragt_nach("cd sub && rm -rf ~"));
        assert!(p.fragt_nach("cd $(rm -rf ~)"));

        assert_eq!(
            p.erlaube_dauerhaft("cd sub && cargo test 2>&1 | tail -5"),
            "cd, cargo, tail"
        );
        assert!(!p.fragt_nach("cd other && cargo build | tail -1"));
        assert!(p.fragt_nach("cargo build && git push"));
    }

    /// Eine aus `AGENTKIT_ALLOW` befüllte `Permissions` lässt die gelisteten
    /// Programme ohne Rückfrage laufen. (Das Zerlegen der Liste selbst prüft
    /// `agent_framework_rs/tests/integration.rs` — dort liegt die Funktion.)
    #[test]
    fn permissions_mit_allow_liste_fragt_nicht_mehr_nach() {
        let p = Permissions {
            erlaubt: agentkit::config::allow_aus_liste("docker, git"),
            alles: false,
        };
        assert!(!p.fragt_nach("docker ps"));
        assert!(!p.fragt_nach("git push"));
        assert!(p.fragt_nach("curl https://example.com"));
    }
}
