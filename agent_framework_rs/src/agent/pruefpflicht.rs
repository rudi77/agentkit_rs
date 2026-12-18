//! Track the verification obligation for one agent run.
//!
//! The registry supplies each tool's role. Writes require a later check
//! before the agent can finish without a [`VERIFY_NUDGE`]. If there were
//! no writes, [`KEINE_AENDERUNG_NUDGE`] asks the agent to make that clear.
//! Delegated work and background results can also reopen the obligation.
//!
//! Even when reminders are disabled, the orchestrator reads the helper's
//! verification status via [`RunHandle`].

use super::{RunHandle, KEINE_AENDERUNG_NUDGE, MAX_VERIFY_NUDGES, VERIFY_NUDGE};
use crate::coding::{shell_fehlgeschlagen, shell_hat_verworfen, shell_ist_pruefung, STUMM_HINWEIS};
use crate::tools::{VerificationRole, VerificationRoles};
use serde_json::Value;

#[cfg(test)]
const SHELL_WERKZEUG: &str = "run_shell";

pub(super) struct Pruefpflicht {
    pub(super) roles: VerificationRoles,
    /// `verify_before_final`: dürfen Einwürfe kommen?
    aktiv: bool,
    /// Trägt `geprueft` für das `task`-Tool des Orchestrators.
    run: RunHandle,
    /// Seit der letzten Änderung lief kein Check, der die Pflicht einlöst.
    offen: bool,
    /// War der letzte Shell-Lauf seit der letzten Änderung grün (und nicht
    /// stumm)? Bremst die WIEDERHOLUNG von [`VERIFY_NUDGE`], siehe
    /// [`Pruefpflicht::einwurf`].
    gruen_seit_aenderung: bool,
    /// Eigene Schreibaufrufe in diesem Lauf (siehe [`KEINE_AENDERUNG_NUDGE`]).
    schreibvorgaenge: usize,
    verify_einwuerfe: u32,
    keine_aenderung_eingeworfen: bool,
}

impl Pruefpflicht {
    /// Frische Buchführung zu Beginn eines Laufs. Verwirft dabei die Signale,
    /// die ein voriger Lauf im [`RunHandle`] hinterlassen hat (Abbruch
    /// zwischen Delegation und Abfrage) — sie gehören nicht zu diesem Auftrag.
    pub(super) fn neu(aktiv: bool, run: RunHandle) -> Self {
        run.take_writer_delegated();
        run.take_sub_geprueft();
        run.set_geprueft(false);
        Self {
            roles: VerificationRoles::default(),
            aktiv,
            run,
            offen: false,
            gruen_seit_aenderung: false,
            schreibvorgaenge: 0,
            verify_einwuerfe: 0,
            keine_aenderung_eingeworfen: false,
        }
    }

    /// Ein Hintergrund-Sub-Agent hat sein Ergebnis gemeldet. Der Orchestrator
    /// sieht nicht, ob er Dateien angefasst hat, und ein Hintergrund-Agent
    /// kann das NACH dem letzten Check getan haben — also ist die Pflicht
    /// offen, unabhängig von seiner Rolle. Ein grüner Lauf davor bleibt
    /// stehen (anders als bei einer eigenen Änderung).
    pub(super) fn fremd_geaendert(&mut self) {
        self.offen = true;
    }

    pub(super) fn is_write(&self, name: &str) -> bool {
        self.roles.resolve(name) == VerificationRole::Write
    }

    /// Bucht die Aufrufe eines Zugs, BEVOR sie laufen; liefert, ob darunter
    /// ein eigener Schreibaufruf war. `namen` sind nur die Aufrufe, die
    /// wirklich ausgeführt werden (kaputte Argumente zählen nicht).
    ///
    /// Eine Änderung setzt die Pflicht. EINGELÖST wird sie erst in
    /// [`Pruefpflicht::werkzeug_ergebnis`], wenn das Ergebnis des Shell-Laufs
    /// vorliegt — hier ist nur der Aufruf bekannt, nicht sein Ausgang, und ein
    /// fehlgeschlagener Check verifiziert nichts.
    pub(super) fn vor_ausfuehrung<'a>(&mut self, namen: impl IntoIterator<Item = &'a str>) -> bool {
        let mut schrieb_selbst = false;
        for name in namen {
            if self.is_write(name) {
                self.offen = true;
                self.gruen_seit_aenderung = false;
                schrieb_selbst = true;
                self.run.set_geprueft(false);
                self.schreibvorgaenge += 1;
            }
        }
        schrieb_selbst
    }

    /// Nimmt nach der Ausführung eines Zugs die Signale aus `task`-Aufrufen auf
    /// (siehe [`RunHandle::note_writer_delegated`] und
    /// [`RunHandle::note_sub_geprueft`]).
    ///
    /// Delegieren an eine SCHREIBENDE Rolle zählt wie selbst schreiben: der
    /// Orchestrator sieht nicht, ob sein Sub-Agent Dateien angefasst hat. Im
    /// Benchmark-Lauf 2026-08-08 endete `django-11019` mit fünf Delegationen,
    /// leerem `git diff` und einer detaillierten Erfolgsmeldung. Eine Rolle
    /// ohne Schreibwerkzeug kann das nicht — sie setzt die Pflicht deshalb
    /// nicht; den Abschluss ganz ohne Änderung fängt [`KEINE_AENDERUNG_NUDGE`].
    /// Läuft VOR der Auswertung der Ergebnisse, damit ein grüner Check im
    /// selben Zug die Pflicht einlöst.
    pub(super) fn nach_delegation(&mut self, schrieb_selbst: bool) {
        let sub_schrieb = self.run.take_writer_delegated();
        let sub_pruefte = self.run.take_sub_geprueft();
        if sub_schrieb {
            self.offen = true;
            self.gruen_seit_aenderung = false;
        } else if sub_pruefte && !schrieb_selbst {
            // Der Testlauf eines Sub-Agenten prüft denselben Arbeitsbaum. Nicht,
            // wenn im selben Zug selbst geschrieben wurde: die Aufrufe laufen
            // nebenläufig, der Test kann den Stand VOR der Änderung gesehen haben.
            self.offen = false;
            self.gruen_seit_aenderung = true;
        }
    }

    /// Dedicated checks report their own success. Shell tools additionally
    /// need a plausible test command and can invalidate a previous check.
    pub(super) fn werkzeug_ergebnis(&mut self, name: &str, args: &Value, result: &str) {
        if result.starts_with("[dry-run]") {
            return;
        }
        match self.roles.resolve(name) {
            VerificationRole::Check => {
                let success = !result.trim().is_empty() && !shell_fehlgeschlagen(result);
                self.gruen_seit_aenderung = success;
                if success {
                    self.offen = false;
                    self.run.set_geprueft(true);
                }
                return;
            }
            VerificationRole::Shell => {}
            _ => return,
        }
        let fehlgeschlagen = shell_fehlgeschlagen(result);
        // Stumm zählt nicht als grün: `python3 foo_test.py` ohne
        // `unittest.main()` führt nichts aus und endet mit Exit 0.
        if fehlgeschlagen {
            self.gruen_seit_aenderung = false;
        } else if !result.contains(STUMM_HINWEIS) {
            self.gruen_seit_aenderung = true;
        }
        // Eingelöst ist die Pflicht, sobald ein Shell-Lauf NICHT nachweislich
        // fehlgeschlagen ist. Vorher genügte der bloße Aufruf — ein roter Test
        // hob die Pflicht damit genauso auf wie ein grüner, und der Agent durfte
        // final antworten, während sein eigener Check fehlschlug.
        //
        // Und es muss plausibel eine PRÜFUNG gewesen sein. Vorher zählte jedes
        // `exit=0`, also auch ein `ls`: im Benchmark-Lauf 2026-08-08 endeten
        // Läufe mit detaillierter Erfolgsmeldung und leerem `git diff`, ohne
        // dass der Einwurf je kam.
        let kommando = args.get("command").and_then(Value::as_str).unwrap_or("");
        if !fehlgeschlagen && shell_ist_pruefung(kommando) {
            self.offen = false;
            self.run.set_geprueft(true);
        }
        // …ein Zurücksetzen des Arbeitsbaums stellt sie aber sofort wieder her:
        // der Stand auf der Platte ist danach ein anderer als der, den der
        // Agent zuletzt geprüft hat — womöglich ohne seinen Patch.
        if shell_hat_verworfen(result) {
            self.offen = true;
            self.gruen_seit_aenderung = false;
            self.run.set_geprueft(false);
        }
    }

    /// Der Einwurf, der vor einer finalen Antwort jetzt fällig ist — und
    /// gebucht als gekommen. `None` heißt: der Lauf darf enden. Im letzten
    /// Schritt (`schritt_frei == false`) kommt keiner, es gäbe niemanden, der
    /// ihn liest.
    pub(super) fn einwurf(&mut self, schritt_frei: bool) -> Option<&'static str> {
        // Wiederholt wird [`VERIFY_NUDGE`] nur, solange seit der letzten
        // Änderung kein grüner Lauf da ist — dafür gibt es die weiteren
        // Anläufe ([`MAX_VERIFY_NUDGES`]). Liegt einer vor, hat der Agent
        // getan, was der Einwurf verlangt; ihn erneut zurückzuschicken hieße,
        // einen Nachweis zu fordern, den diese Buchführung nicht erkennen kann
        // (ein eigenes Prüfskript steht auf keiner Testrunner-Liste). Gemessen
        // 2026-11-21: 16 von 64 Läufen bekamen alle drei Einwürfe und machten
        // die Arbeit viermal.
        if self.aktiv
            && self.offen
            && self.verify_einwuerfe < MAX_VERIFY_NUDGES
            && (self.verify_einwuerfe == 0 || !self.gruen_seit_aenderung)
            && schritt_frei
        {
            self.verify_einwuerfe += 1;
            return Some(VERIFY_NUDGE);
        }
        // Abschluss OHNE eine einzige Datei-Änderung. Der Einwurf kommt genau
        // einmal und fragt nur nach — er behauptet nicht, dass die Aufgabe eine
        // Änderung verlangt (Fragen und Analysen sind legitime Aufträge).
        if self.aktiv
            && self.schreibvorgaenge == 0
            && !self.keine_aenderung_eingeworfen
            && schritt_frei
        {
            self.keine_aenderung_eingeworfen = true;
            return Some(KEINE_AENDERUNG_NUDGE);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pflicht(aktiv: bool) -> (Pruefpflicht, RunHandle) {
        let run = RunHandle::new();
        (Pruefpflicht::neu(aktiv, run.clone()), run)
    }

    fn shell(p: &mut Pruefpflicht, kommando: &str, ergebnis: &str) {
        p.werkzeug_ergebnis(SHELL_WERKZEUG, &json!({ "command": kommando }), ergebnis);
    }

    #[test]
    fn nur_schreibende_werkzeuge_zaehlen_als_eigene_aenderung() {
        let faelle: &[(&[&str], bool)] = &[
            (&[], false),
            (&["read_file", "grep", "run_shell", "task"], false),
            (&["write_file"], true),
            (&["read_file", "edit_file"], true),
        ];
        for (namen, erwartet) in faelle {
            let (mut p, _) = pflicht(true);
            assert_eq!(
                p.vor_ausfuehrung(namen.iter().copied()),
                *erwartet,
                "{namen:?}"
            );
            assert_eq!(p.offen, *erwartet, "{namen:?}");
            assert_eq!(p.schreibvorgaenge > 0, *erwartet, "{namen:?}");
        }
    }

    #[test]
    fn ohne_aenderung_kommt_genau_einmal_der_keine_aenderung_einwurf() {
        let (mut p, _) = pflicht(true);
        assert_eq!(p.einwurf(true), Some(KEINE_AENDERUNG_NUDGE));
        assert_eq!(p.einwurf(true), None);
    }

    #[test]
    fn ausgeschaltet_oder_im_letzten_schritt_kommt_kein_einwurf() {
        let (mut aus, _) = pflicht(false);
        aus.vor_ausfuehrung(["write_file"]);
        assert_eq!(aus.einwurf(true), None);
        let (mut aus, _) = pflicht(false);
        assert_eq!(aus.einwurf(true), None);

        let (mut an, _) = pflicht(true);
        an.vor_ausfuehrung(["write_file"]);
        assert_eq!(an.einwurf(false), None);
        assert_eq!(an.verify_einwuerfe, 0, "nicht gekommen heißt nicht gezählt");
    }

    #[test]
    fn ohne_gruenen_lauf_kommt_der_pruef_einwurf_hoechstens_dreimal() {
        let (mut p, _) = pflicht(true);
        p.vor_ausfuehrung(["edit_file"]);
        for _ in 0..MAX_VERIFY_NUDGES {
            assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
        }
        // Geschrieben wurde: auch der andere Einwurf ist nicht fällig.
        assert_eq!(p.einwurf(true), None);
    }

    /// (Kommando, Ergebnis) eines Shell-Laufs nach einer Änderung und dem
    /// ersten Einwurf -> ist die Pflicht danach offen, kommt der Einwurf wieder?
    #[test]
    fn shell_ergebnisse_nach_einer_aenderung() {
        let stumm = format!("exit=0\n{STUMM_HINWEIS}");
        let faelle: &[(&str, &str, bool, bool)] = &[
            // grüner Testrunner: eingelöst
            ("pytest -q", "exit=0\n3 passed", false, false),
            // roter Testrunner: offen, Wiederholung
            ("pytest -q", "exit=1\n1 failed", true, true),
            // grün, aber keine Prüfung: offen, die Wiederholung bremst er
            ("ls", "exit=0\na.txt", true, false),
            // stumm: weder Prüfung noch grün
            ("python3 foo_test.py", &stumm, true, true),
            // ein Tool-Fehler zählt als fehlgeschlagen
            ("pytest -q", "ERROR: Zeitüberschreitung", true, true),
        ];
        for (kommando, ergebnis, offen, wieder) in faelle {
            let (mut p, _) = pflicht(true);
            p.vor_ausfuehrung(["write_file"]);
            assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
            shell(&mut p, kommando, ergebnis);
            assert_eq!(p.offen, *offen, "{kommando}: offen");
            let erwartet = wieder.then_some(VERIFY_NUDGE);
            assert_eq!(p.einwurf(true), erwartet, "{kommando}: Einwurf");
        }
    }

    #[test]
    fn nur_die_shell_wird_ausgewertet() {
        let (mut p, _) = pflicht(true);
        p.vor_ausfuehrung(["write_file"]);
        p.werkzeug_ergebnis("read_file", &json!({ "command": "pytest" }), "exit=0\nok");
        assert!(p.offen);
        assert!(!p.gruen_seit_aenderung);
    }

    #[test]
    fn geprueft_folgt_eigener_aenderung_und_eigenem_check() {
        let (mut p, run) = pflicht(true);
        assert!(!run.geprueft());
        shell(&mut p, "cargo test", "exit=0\nok");
        assert!(run.geprueft());
        p.vor_ausfuehrung(["edit_file"]);
        assert!(!run.geprueft());
        shell(&mut p, "cargo test", "exit=101\nFAILED");
        assert!(!run.geprueft());
    }

    #[test]
    fn die_buchfuehrung_laeuft_auch_ohne_schalter() {
        // `geprueft` liest das `task`-Tool eines Orchestrators, auch wenn der
        // Sub-Agent selbst keine Einwürfe bekommt.
        let (mut p, run) = pflicht(false);
        p.vor_ausfuehrung(["write_file"]);
        shell(&mut p, "pytest", "exit=0\nok");
        assert!(run.geprueft());
        assert!(!p.offen);
    }

    #[test]
    fn signale_aus_der_delegation() {
        // (Sub-Agent schrieb, Sub-Agent prüfte, selbst geschrieben) -> offen danach
        let faelle = [
            (false, false, false, false),
            (true, false, false, true),
            (true, true, false, true),
            (false, true, false, false),
            (false, true, true, true),
        ];
        for (schrieb, pruefte, selbst, offen) in faelle {
            let (mut p, run) = pflicht(true);
            if selbst {
                p.vor_ausfuehrung(["write_file"]);
            }
            if schrieb {
                run.note_writer_delegated();
            }
            if pruefte {
                run.note_sub_geprueft();
            }
            p.nach_delegation(selbst);
            assert_eq!(p.offen, offen, "{schrieb} {pruefte} {selbst}");
            // Die Signale sind verbraucht.
            p.nach_delegation(selbst);
            assert_eq!(p.offen, offen, "{schrieb} {pruefte} {selbst}: zweimal");
        }
    }

    #[test]
    fn ein_gepruefter_sub_agent_bremst_die_wiederholung() {
        let (mut p, run) = pflicht(true);
        p.fremd_geaendert();
        assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
        p.fremd_geaendert();
        run.note_sub_geprueft();
        p.nach_delegation(false);
        assert!(!p.offen);
        assert!(p.gruen_seit_aenderung);
        p.fremd_geaendert();
        // Wieder offen, aber der grüne Lauf von vorhin bleibt stehen: kein
        // zweiter Prüf-Einwurf — fällig ist nur die Nachfrage, weil der Lauf
        // selbst nichts geschrieben hat.
        assert_eq!(p.einwurf(true), Some(KEINE_AENDERUNG_NUDGE));
    }

    #[test]
    fn fremde_aenderung_oeffnet_die_pflicht_und_zaehlt_nicht_als_eigene() {
        let (mut p, _) = pflicht(true);
        p.fremd_geaendert();
        assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
        assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
        assert_eq!(p.einwurf(true), Some(VERIFY_NUDGE));
        // Keine eigene Änderung: danach fragt der andere Einwurf nach.
        assert_eq!(p.einwurf(true), Some(KEINE_AENDERUNG_NUDGE));
    }

    #[test]
    fn ein_neuer_lauf_verwirft_reste_des_vorigen() {
        let run = RunHandle::new();
        run.note_writer_delegated();
        run.note_sub_geprueft();
        run.set_geprueft(true);
        let mut p = Pruefpflicht::neu(true, run.clone());
        assert!(!run.geprueft());
        p.nach_delegation(false);
        assert!(!p.offen);
        assert!(!p.gruen_seit_aenderung);
    }
}
