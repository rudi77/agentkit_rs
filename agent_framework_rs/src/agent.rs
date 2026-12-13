//! Der Agent — ein LLM in einer Schleife mit Tools.
//!
//! Derselbe Loop wie im Python-Port, streamend und event-basiert:
//!
//! ```text
//! solange das Modell ein Tool aufruft:
//!     Tool ausführen -> Ergebnis anhängen -> Modell erneut fragen
//! sonst:
//!     finale Antwort
//! ```
//!
//! Statt Pythons Generator (`run_iter`) reicht der Loop hier jedes [`AgentEvent`]
//! an eine `FnMut`-Senke. Darauf bauen [`Agent::run`] (sammelt die finale Antwort)
//! und [`Agent::run_on_bus`] (für Worker-Threads + mehrere Consumer) auf.
//!
//! ReAct vs. Plan-and-Execute steuert nur der System-Prompt — `strategy`.
//! Harness: max_steps, Retries, Fehlertoleranz, Compaction, kooperatives Abbrechen.

use crate::background::{render_finished, Background, Finished};
#[cfg(feature = "ctxman")]
use crate::context::ManagedContext;
use crate::events::*;
use crate::llm::{Chunk, ChunkStream, Llm};
use crate::memory::{
    count_tokens_text, kuerze_mitte, tool_call_complete, ShortTermMemory, ABGEBROCHEN_ERGEBNIS,
    TRUNCATE_LIMIT,
};
use crate::planning::Plan;
use crate::skills::Skills;
use crate::tools::ToolRegistry;
use crate::LongTermMemory;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const REACT_PREAMBLE: &str =
    "Arbeite nach dem ReAct-Muster: Überlege in kurzen Schritten, was als Nächstes \
sinnvoll ist, rufe dann ein Tool auf, beobachte das Ergebnis und entscheide den \
nächsten Schritt. Wenn du genug weißt, antworte final ohne weiteren Tool-Aufruf.";

pub const PLAN_PREAMBLE: &str =
    "Arbeite nach dem Muster Plan-and-Execute: Erstelle ZUERST einen kurzen, \
nummerierten Plan (1., 2., 3.) für die Aufgabe. Arbeite den Plan danach Schritt \
für Schritt mit Tools ab und nenne am Ende das Ergebnis.";

/// Wie oft [`VERIFY_NUDGE`] in EINEM Lauf kommen darf.
///
/// Einmal war zu wenig: nach dem ersten Einwurf durfte der Agent final
/// antworten, auch wenn sein Check weiterhin fehlschlug. Drei Anläufe geben
/// ihm eine echte Chance, den Fehler zu beheben, ohne dass ein Agent, der es
/// nicht schafft, endlos im Kreis läuft — irgendwann ist eine ehrliche
/// Teillösung besser als ein Lauf, der sein Schrittbudget verheizt.
pub const MAX_VERIFY_NUDGES: u32 = 3;

/// Einwurf vor der finalen Antwort, wenn Dateien geändert wurden und danach
/// kein ERFOLGREICHER Check lief (siehe [`AgentBuilder::verify_before_final`]).
///
/// Verlangt ausdrücklich einen Check, der den Fehler VORHER zeigt. Der frühere
/// Text ließ „einen tatsächlich ausgeführten Check" genügen — und das ist
/// wertlos, wenn der Check auch ohne die Änderung durchläuft.
///
/// Gemessen im SWE-bench-Lauf ctxfix-25: In 17 von 17 nicht gelösten Aufgaben
/// endete der Agent mit „I fixed … I verified it with …, which passed". In 22
/// von 25 Aufgaben gab es dabei KEINEN einzigen Check, der erst rot und dann
/// grün war — auch nicht in den drei gelösten. Die bestehenden Tests waren vor
/// und nach der Änderung grün; ihr Durchlaufen bewies nichts. (Bei SWE-bench
/// kommt erschwerend hinzu, dass die bewerteten Tests erst nach dem Lauf
/// eingespielt werden — der Agent kann sie gar nicht ausführen und muss sich
/// seinen Nachweis selbst bauen.)
pub const VERIFY_NUDGE: &str = "Halt: Du hast Dateien geändert, aber danach keinen \
Check ausgeführt, der etwas beweist. Ein Test, der auch ohne deine Änderung \
durchläuft, zeigt nicht, dass du das Problem gelöst hast. Mach es so: (1) Schreibe \
ein kurzes Prüfskript oder einen Test, der GENAU das im Auftrag beschriebene \
Fehlverhalten prüft. (2) Überzeuge dich, dass er den Fehler wirklich zeigt — \
notfalls, indem du deine Änderung kurz zurücknimmst und ihn rot siehst. (3) Führe \
ihn mit deiner Änderung aus; jetzt muss er grün sein. (4) Lass zusätzlich die \
bestehenden Tests des berührten Moduls laufen, damit du nichts kaputtgemacht hast. \
Gib die finale Antwort erst, wenn du diesen Weg gegangen bist, und schreibe dazu, \
was vorher fehlschlug und jetzt durchläuft. Verbleibende Schritte sind ausreichend; \
gib nicht vorzeitig auf.";

/// Einwurf, wenn ein Lauf ohne EINE EINZIGE Datei-Änderung enden will
/// (nur mit [`AgentBuilder::verify_before_final`], genau einmal je Lauf).
///
/// Der Anlass ist gemessen: In den Benchmark-Runden 2 und 3 endeten neun Läufe
/// mit `empty_patch` — leerer Arbeitsbaum bei zuversichtlicher Erfolgsmeldung.
/// Der Prototyp (`c-swarm/django-11019`) delegierte fünfmal an lesende Rollen,
/// niemand schrieb, und die Schlussantwort beschrieb eine Änderung in
/// `django/forms/widgets.py` im Detail, die es nicht gab. Die bestehende
/// Prüfpflicht griff dort nicht: Sie entsteht erst DURCH eine Änderung.
///
/// Der Text behauptet bewusst nicht, dass die Aufgabe eine Änderung verlangt —
/// Fragen und Analysen sind legitime Aufträge, und der Agent weiß besser als
/// diese Schranke, was seiner war. Er verlangt Belege statt Behauptungen und
/// deckt dabei den Fall mit ab, dass ein Sub-Agent geschrieben hat: dann steht
/// die Änderung in `git_status`, und der Agent kann sie nennen.
pub const KEINE_AENDERUNG_NUDGE: &str = "Halt: Du willst abschließen, ohne in diesem \
Lauf eine einzige Datei geändert zu haben. Zwei Möglichkeiten: (a) Der Auftrag \
verlangte gar keine Änderung — dann sag in deiner Antwort ausdrücklich, dass du \
nichts geändert hast, und beschreibe keine Änderung, die es nicht gibt. (b) Er \
verlangte eine — dann ist er nicht erledigt; setz die Änderung jetzt um. Hat ein \
Sub-Agent für dich geschrieben, prüfe es mit git_status/git_diff und nenne, was \
dort tatsächlich steht. Eine Antwort, die eine Änderung schildert, die im \
Arbeitsbaum nicht vorhanden ist, ist der schlechteste mögliche Ausgang.";

/// Ab so vielen selbst gelesenen Dateien in EINEM Lauf kommt [`DELEGATE_NUDGE`].
///
/// Vier, weil der Prompt selbst von „zwei, drei Dateien" spricht — und weil genau
/// vier `read_file` in einem einzigen Schritt der beobachtete Fall waren, der den
/// Kontext aufgebläht und danach das Rate-Limit ausgelöst hat.
const DELEGATE_READ_THRESHOLD: usize = 4;

/// Einmaliger Einwurf, wenn der Orchestrator zu viel selbst liest, statt die
/// Erkundung zu delegieren.
///
/// Warum ein Einwurf und nicht nur der System-Prompt: Der Prompt sagt es bereits
/// (siehe `coding.rs::coding_system`), aber Instruktionstreue ist modellabhängig
/// — in einem Live-Lauf hat ein Modell die Delegations-Anweisung schlicht
/// ignoriert. Der Einwurf greift unabhängig davon, genau wie [`VERIFY_NUDGE`].
/// Er kommt nur, wenn es das `task`-Tool wirklich gibt (Sub-Agenten und
/// Schwarm-Mitglieder haben es nie) — sonst wäre er eine Aufforderung zu einem
/// Werkzeug, das der Agent gar nicht hat.
pub const DELEGATE_NUDGE: &str = "Halt: Du hast jetzt mehrere Dateien selbst gelesen — \
ihr voller Inhalt bleibt für den Rest des Auftrags in deinem Kontext und verdrängt \
irgendwann das Wesentliche. Lies nicht weiter auf eigene Faust: delegiere die restliche \
Erkundung mit 'task' an einen 'explorer'-Sub-Agenten und lass dir nur die relevanten \
Stellen mit Pfad und Zeile zurückgeben. Selbst liest du danach höchstens noch das, was du \
für eine konkrete Änderung wirklich brauchst.";

/// Wie oft ein Modell-Call wiederholt wird, dessen Stream MITTEN in der
/// Übertragung abriss (Verbindungsaufbau-Fehler wiederholt schon
/// `stream_with_retry`).
///
/// Vorher beendete ein einziger Abriss den ganzen Lauf mit "(keine Antwort)" —
/// nach Stunden Arbeit genauso wie nach Sekunden. Wiederholen ist gefahrlos:
/// in diesem Schritt ist noch kein Tool gelaufen, der Verlauf ist unverändert.
const MAX_STREAM_ABRISSE: u32 = 2;

/// Einmaliger Einwurf, wenn eine Antwort OHNE Tool-Aufruf an der
/// Ausgabegrenze des Modells abgeschnitten wurde ([`Chunk::truncated`]) —
/// sonst ginge eine halbe Antwort als finale durch.
pub const ABGESCHNITTEN_NUDGE: &str = "Halt: Deine letzte Antwort wurde an der \
Ausgabegrenze des Modells abgeschnitten und ist unvollständig. Gib sie erneut — \
diesmal knapper.";

/// Weiches Ergebnis für einen Tool-Aufruf, dessen Argumente abgeschnitten sind.
///
/// Der typische Fall ist ein großes `write_file`: die Antwort endet an der
/// Ausgabegrenze mitten im Dateiinhalt. Vorher wurde daraus still `{}`, das
/// Tool meldete „path fehlt", und das Modell suchte den Fehler an der falschen
/// Stelle — oder schrieb denselben zu großen Aufruf noch einmal.
pub const ABGESCHNITTENER_AUFRUF: &str = "ERROR: Deine Antwort wurde an der \
Ausgabegrenze des Modells abgeschnitten — die Argumente dieses Tool-Aufrufs sind \
unvollständig, er wurde NICHT ausgeführt. Teile große Inhalte auf: schreibe eine lange \
Datei in mehreren Schritten (write_file mit dem Anfang, danach edit_file) statt in \
einem einzigen Aufruf.";

/// Ab so vielen identischen Tool-Aufrufen (gleicher Name, gleiche Argumente)
/// mit jedes Mal identischem Ergebnis kommt [`WIEDERHOLUNG_NUDGE`].
const WIEDERHOLUNG_SCHWELLE: usize = 3;

/// Einmaliger Einwurf gegen eine Schleife: ein Aufruf, der dreimal dasselbe
/// liefert, liefert auch beim vierten Mal nichts Neues — kostet aber jedes Mal
/// einen Schritt und Kontext. Ein geändertes Ergebnis (z. B. ein Test nach
/// einer Änderung) setzt die Zählung zurück.
pub const WIEDERHOLUNG_NUDGE: &str = "Halt: Du hast denselben Tool-Aufruf jetzt \
mehrfach mit identischen Argumenten gemacht und jedes Mal dasselbe Ergebnis bekommen. \
Eine weitere Wiederholung bringt nichts Neues. Überlege, was dir das Ergebnis sagt, \
und wechsle den Ansatz.";

/// Strategie = nur ein anderes System-Prompt-Preamble.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    React,
    Plan,
    Plain,
}

impl Strategy {
    fn preamble(self) -> &'static str {
        match self {
            Strategy::React => REACT_PREAMBLE,
            Strategy::Plan => PLAN_PREAMBLE,
            Strategy::Plain => "",
        }
    }
}

/// Wie viele Nachrichten die Kompaktierung im Original behält. Ein Wert für
/// beide Auslöser (Token-Budget im Loop und `/compact`), damit die manuelle
/// Verdichtung sich genauso verhält wie die automatische.
const COMPACT_KEEP_LAST: usize = 4;

/// So viele neue Nachrichten müssen nach einem Kompaktierungs-Versuch
/// hinzukommen, bevor der Loop den nächsten startet.
///
/// Ohne diese Pause kompaktierte ein Lauf, dessen behaltene Nachrichten allein
/// schon über dem Budget liegen, in JEDEM Schritt: gemessen 7 Zusammenfassungs-
/// Calls in 9 Schritten (Budget 8000, Tool-Ergebnisse à 16 000 Zeichen) — jeder
/// kostet einen Modell-Call und fasst fast nur die vorige Zusammenfassung
/// erneut zusammen. Mit der Pause sind es 2. Das Doppelte des behaltenen
/// Schwanzes, damit eine Kompaktierung mehr Neues als Altes zu verdichten hat.
const COMPACT_PAUSE: usize = 2 * COMPACT_KEEP_LAST;

/// Obergrenze für ein befolgtes `Retry-After`. Länger zu warten hilft einem
/// interaktiven Lauf nicht mehr — dann lieber schnell scheitern und den Fehler
/// zeigen, statt den Nutzer minutenlang vor einem stummen Terminal zu lassen.
const RETRY_AFTER_MAX_MS: u64 = 60_000;

/// Prozessweite Rate-Limit-Sperre: bis wann darf NIEMAND anfragen?
///
/// Millisekunden seit [`rate_limit_epoch`]; `0` = keine Sperre.
///
/// Warum prozessweit und nicht je Agent: Sub-Agenten (`task`) und
/// Schwarm-Mitglieder teilen sich EIN `Arc<dyn Llm>` und damit eine
/// Deployment-Quota. Wartete jeder Agent nur für sich, hämmerten die übrigen
/// während seiner Wartezeit weiter und hielten das Limit heiß — ein Thundering
/// Herd, in dem niemand durchkommt. Gemessen: drei Schwarm-Mitglieder bzw. drei
/// Sub-Agenten, jeder mit eigenem Retry, endeten alle mit "(keine Antwort)" und
/// verwarfen dabei ihre ganze bereits gelesene Arbeit.
///
/// Ein `static` statt eines Feldes auf [`Llm`]: der Trait ist die Naht zu jeder
/// Provider-Implementierung, ein Zustandsfeld dort müsste durch alle. Praktisch
/// spricht ein Prozess ohnehin mit einem Deployment.
static RATE_LIMIT_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn rate_limit_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Restliche Sperrzeit, oder `None` wenn frei.
fn rate_limit_remaining() -> Option<Duration> {
    let bis = RATE_LIMIT_UNTIL_MS.load(Ordering::SeqCst);
    if bis == 0 {
        return None;
    }
    let jetzt = rate_limit_epoch().elapsed().as_millis() as u64;
    (bis > jetzt).then(|| Duration::from_millis(bis - jetzt))
}

/// Sperrt alle Agenten für `ms` Millisekunden. `fetch_max`, damit eine kürzere
/// Meldung eine laufende längere Sperre nicht verkürzt.
fn rate_limit_pause(ms: u64) {
    let bis = rate_limit_epoch().elapsed().as_millis() as u64 + ms;
    RATE_LIMIT_UNTIL_MS.fetch_max(bis, Ordering::SeqCst);
}

/// Wartet `dauer` ab, prüft dabei im 50-ms-Takt den Stop-Knopf.
/// `false` = abgebrochen.
fn warte_abbrechbar(dauer: Duration, cancel: Option<&Cancel>) -> bool {
    let mut geschlafen = Duration::ZERO;
    while geschlafen < dauer {
        if stopped(cancel) {
            return false;
        }
        let schritt = (dauer - geschlafen).min(Duration::from_millis(50));
        std::thread::sleep(schritt);
        geschlafen += schritt;
    }
    true
}

/// Die vom Provider genannte Wartezeit aus einer Fehlermeldung, in Millisekunden.
///
/// Der Provider-Adapter schreibt bei 429 ein `", Retry-After: <n>s"` in den
/// Fehlertext (`llm.rs::describe_error`) — dieser String ist der Vertrag, den
/// hier gelesen wird. Absichtlich kein typisierter Fehler: `Llm::stream` liefert
/// `Result<_, String>`, ein Fehler-Enum müsste durch JEDE `Llm`-Implementierung
/// und hätte heute genau einen Nutzer. Dieselbe Konvention wie bei agentkits
/// übrigen Sentinel-Strings; bricht der Vertrag, fällt der Retry lediglich auf
/// den exponentiellen Backoff zurück (und `retry_after_wird_geparst` schlägt an).
fn retry_after_ms(error: &str) -> Option<u64> {
    let rest = error.split_once("Retry-After: ")?.1;
    let zahl: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let sekunden: f64 = zahl.parse().ok()?;
    if !sekunden.is_finite() || sekunden <= 0.0 {
        return None;
    }
    Some((sekunden * 1000.0).ceil() as u64)
}

/// Lohnt ein weiterer Versuch nach diesem Fehler beim Stream-Aufbau?
///
/// Nein nur bei einem HTTP-4xx außer 408 (Timeout) und 429 (Rate-Limit): ein
/// falscher Key, ein unbekanntes Modell oder ein zu großer Kontext bleiben
/// falsch. Gelesen wird das `"HTTP <code>"`, mit dem `llm.rs::describe_error`
/// jede Status-Antwort beginnt — derselbe String-Vertrag wie bei
/// [`retry_after_ms`], aus demselben Grund. Alles ohne dieses Präfix
/// (Netzfehler, fremde `Llm`-Implementierungen) gilt wie bisher als transient.
fn wiederholbar(error: &str) -> bool {
    let code = error
        .strip_prefix("HTTP ")
        .and_then(|rest| rest.get(..3))
        .and_then(|c| c.parse::<u16>().ok());
    !matches!(code, Some(c) if (400..500).contains(&c) && c != 408 && c != 429)
}

/// Kooperativer Stop-Knopf (Pendant zu Pythons `threading.Event`).
pub type Cancel = Arc<AtomicBool>;

/// Neuen, nicht gesetzten Stop-Knopf anlegen.
pub fn new_cancel() -> Cancel {
    Arc::new(AtomicBool::new(false))
}

/// Liest den Stop-Knopf: `true`, sobald der Abbruch angefordert wurde. Zentrale
/// Stelle für alle Cancel-Checks (Loop, Tool-Ausführung, Shell-Watcher), damit
/// das Memory-Ordering nicht zwischen den Stellen auseinanderläuft.
pub(crate) fn stopped(cancel: Option<&Cancel>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Geteilter Lauf-Kontext eines Agenten: der aktive [`EventBus`] und Stop-Knopf des
/// gerade laufenden Auftrags. Pendant zu Pythons `agent._bus`/`agent._cancel`.
///
/// Tools (z. B. das `task`-Tool aus `roles.rs`) halten einen Klon dieses Handles und
/// lesen zur Laufzeit den aktiven Bus aus, um Sub-Agent-Events in denselben Strom zu
/// leiten. `Arc`-geteilt, damit der Agent und seine Tools dieselbe Sicht teilen —
/// anders als die `ToolRegistry`, die beim Klonen kopiert wird.
#[derive(Clone, Default)]
pub struct RunHandle {
    inner: Arc<RunCtx>,
}

#[derive(Default)]
struct RunCtx {
    bus: Mutex<Option<EventBus>>,
    cancel: Mutex<Option<Cancel>>,
    /// Mailbox der Hintergrund-Sub-Agenten des laufenden Auftrags.
    background: Mutex<Background>,
    /// Seit der letzten Abfrage wurde an eine Rolle delegiert, die schreiben
    /// kann (siehe [`RunHandle::note_writer_delegated`]).
    writer_delegated: AtomicBool,
    /// Dieser Lauf hat nach seiner letzten eigenen Änderung einen Testrunner
    /// grün gesehen. Der Lauf schreibt das über sich selbst; gelesen wird es
    /// vom `task`-Tool, wenn der Lauf ein Sub-Agent war.
    geprueft: AtomicBool,
    /// Ein Sub-Agent dieses Laufs endete geprüft (siehe
    /// [`RunHandle::note_sub_geprueft`]).
    sub_geprueft: AtomicBool,
}

impl RunHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Der aktive EventBus des laufenden Auftrags (oder `None` ohne Bus-Lauf).
    pub fn bus(&self) -> Option<EventBus> {
        self.inner.bus.lock().unwrap().clone()
    }

    /// Der Stop-Knopf des laufenden Auftrags (oder `None`).
    pub fn cancel(&self) -> Option<Cancel> {
        self.inner.cancel.lock().unwrap().clone()
    }

    fn set(&self, bus: Option<EventBus>, cancel: Option<Cancel>) {
        *self.inner.bus.lock().unwrap() = bus;
        *self.inner.cancel.lock().unwrap() = cancel;
    }

    /// Das `task`-Tool meldet eine Delegation an eine Rolle MIT Schreibzugriff.
    ///
    /// Nur sie setzt die Prüfpflicht (`verify_before_final`) neu. Vorher tat das
    /// jeder `task`-Aufruf, auch der an `explorer`, `reviewer` oder `tester` —
    /// und weil der Prompt vor dem Abschluss IMMER einen `reviewer` verlangt,
    /// war die Pflicht beim Abschluss stets offen: der Einwurf kam, der Agent
    /// wiederholte Nachweis und Review, und das Review setzte die Pflicht
    /// erneut. Gemessen 2026-11-21: `polyglot_rust_acronym` war nach 8 Schritten
    /// gelöst und lief danach 35 weitere.
    pub(crate) fn note_writer_delegated(&self) {
        self.inner.writer_delegated.store(true, Ordering::SeqCst);
    }

    fn take_writer_delegated(&self) -> bool {
        self.inner.writer_delegated.swap(false, Ordering::SeqCst)
    }

    fn set_geprueft(&self, geprueft: bool) {
        self.inner.geprueft.store(geprueft, Ordering::SeqCst);
    }

    /// Hat der zuletzt über diesen Handle gelaufene Agent nach seiner letzten
    /// eigenen Änderung einen Testrunner grün gesehen?
    pub(crate) fn geprueft(&self) -> bool {
        self.inner.geprueft.load(Ordering::SeqCst)
    }

    /// Das `task`-Tool meldet: ein Sub-Agent hat einen Testrunner grün gesehen.
    ///
    /// Das löst die Prüfpflicht des Orchestrators ein — der Sub-Agent arbeitet
    /// im selben Workspace, sein Testlauf prüft also denselben Stand. Vorher
    /// zählte nur ein eigener `run_shell`, während der Prompt lange Testläufe
    /// ausdrücklich an den `tester` schickt. Gemessen 2026-11-21 (64
    /// Polyglot-Aufgaben, `-s plan`): in 22 von 24 Läufen mit verweigertem
    /// Abschluss hatte nach der letzten Änderung der `tester` geprüft.
    pub(crate) fn note_sub_geprueft(&self) {
        self.inner.sub_geprueft.store(true, Ordering::SeqCst);
    }

    fn take_sub_geprueft(&self) -> bool {
        self.inner.sub_geprueft.swap(false, Ordering::SeqCst)
    }

    /// Startet `work` als Hintergrund-Sub-Agent dieses Laufs; gibt seine ID zurück.
    /// Das Ergebnis spielt der Agent-Loop später selbst ein (siehe `drive_inner`).
    pub(crate) fn spawn_background<F>(&self, kind: &str, work: F) -> String
    where
        F: FnOnce(Cancel) -> String + Send + 'static,
    {
        self.inner.background.lock().unwrap().spawn(kind, work)
    }

    /// Frische Mailbox zu Beginn jedes Laufs. Ein Sub-Agent, der einen
    /// abgebrochenen Lauf überlebt, schreibt danach in die verworfene — sein
    /// Ergebnis gehört zu einem Auftrag, den es nicht mehr gibt.
    fn reset_background(&self) {
        *self.inner.background.lock().unwrap() = Background::default();
    }

    /// Hält die Hintergrund-Sub-Agenten dieses Laufs an (siehe [`Background::stop`]).
    fn stop_background(&self) {
        self.inner.background.lock().unwrap().stop();
    }

    fn background_open(&self) -> bool {
        self.inner.background.lock().unwrap().has_open()
    }

    fn take_background(&self) -> Vec<Finished> {
        self.inner.background.lock().unwrap().take_finished()
    }

    /// Blockiert bis mindestens ein Hintergrund-Ergebnis da ist (`None` bei Stopp).
    /// Die Sperre hält nur den Mailbox-Zustand; gestartet wird währenddessen
    /// nichts, weil der Loop ja gerade wartet statt Tools auszuführen.
    fn wait_background(&self, cancel: Option<&Cancel>) -> Option<Vec<Finished>> {
        self.inner.background.lock().unwrap().wait_finished(cancel)
    }

    /// Gibt den Lauf-Kontext explizit frei (Bus und Stop-Knopf).
    ///
    /// Normalerweise unnötig — der nächste Lauf überschreibt beides ohnehin
    /// (siehe `drive`). Gebraucht, wenn ein Aufrufer nach dem Laufende
    /// BLOCKIEREND auf das Ende seines Bus-Abonnements wartet (so treibt
    /// agentkit-work `plan_execute`): solange der Handle den zuletzt aktiven
    /// Bus hält, lebt dessen Sender weiter und `recv()` meldet nie
    /// `Disconnected` (siehe die Warnung an [`EventBus::subscribe`]).
    pub fn release(&self) {
        self.set(None, None);
    }
}

/// Ergebnis von [`Agent::rewind_to_turn`].
#[derive(Debug, PartialEq, Eq)]
pub enum RewindOutcome {
    /// Verlauf gekürzt; so viele Nachrichten sind weggefallen.
    Done(usize),
    /// Diesen Zug gibt es nicht (Züge sind 1-basiert).
    NoSuchTurn,
    /// Der Verlauf ist gekürzt, der verwaltete Kontext (ctxman) ließ sich
    /// aber nicht neu aufbauen — siehe [`Agent::rewind_to_turn`].
    ContextManaged,
}

/// content + tool_calls -> serialisierbares Assistant-Dict für die Historie.
pub fn to_assistant_dict(content: Option<&str>, tool_calls: &[Value]) -> Value {
    let mut d = json!({"role": "assistant", "content": content.unwrap_or("")});
    if !tool_calls.is_empty() {
        d["tool_calls"] = json!(tool_calls);
    }
    d
}

/// Quelle/Label eines als Tool laufenden Sub-Agenten: `"<name>:<Auftrag>"`, wobei
/// der Auftrag auf eine Zeile normalisiert und auf 24 Zeichen gekürzt wird. So
/// bleiben (auch parallel laufende) Sub-Agenten im Event-Strom unterscheidbar.
pub fn subagent_source(name: &str, task: &str) -> String {
    let label: String = task
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(24)
        .collect();
    format!("{name}:{label}")
}

/// Liefert zu einem Auftrag des Nutzers einen Text, der ihm vorangestellt wird
/// — oder `None`.
///
/// Die Naht für Frontends, die dem Modell vor jedem Zug etwas mitgeben wollen,
/// das der Kern nicht kennt (heute: der Recall aus dem Wissensgraphen). Bewusst
/// vor der NUTZER-NACHRICHT und nicht im System-Prompt: der bleibt damit über
/// die ganze Sitzung byte-gleich, und der Prompt-Cache-Präfix hält.
///
/// Ausgewertet wird sie in [`crate::run_with_strategy`], also einmal je
/// Auftrag — nicht je Schritt, und nicht für Sub-Agenten.
pub type TurnContext = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Bekommt jeden Fakt, den das Kontext-Management beim Verdichten festhält
/// (Text und Art) — zusätzlich zur Fakten-Datei. Die Naht für Frontends, die
/// diese Fakten noch woanders brauchen (die Executable: im Wissensgraphen).
/// Ohne Feature `ctxman` ruft sie niemand auf.
pub type FactListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Läuft, wenn eine interaktive Sitzung endet, mit dem Agenten in seinem
/// Schlusszustand (siehe [`crate::tui::TuiConfig::on_exit`]).
pub type SessionEndFn = Arc<dyn Fn(&Agent) + Send + Sync>;

pub struct Agent {
    llm: Arc<dyn Llm>,
    pub tools: ToolRegistry,
    pub strategy: Strategy,
    pub max_steps: usize,
    pub token_budget: usize,
    pub parallel_tools: bool,
    pub memory: ShortTermMemory,
    /// Basis-Wartezeit (ms) zwischen Stream-Retries; verdoppelt sich pro Versuch
    /// (exponentieller Backoff gegen Rate-Limits/transiente Netzfehler). Tests
    /// setzen 0, damit Fehlerpfade nicht künstlich langsam werden.
    pub retry_backoff_ms: u64,
    /// Selbstverifikation: Will das Modell nach Datei-Änderungen (write_file/edit_file)
    /// abschließen, ohne danach einen Check (run_shell) ausgeführt zu haben, wird
    /// einmalig [`VERIFY_NUDGE`] injiziert und der Loop fortgesetzt statt beendet.
    pub verify_before_final: bool,
    /// Optionaler ctxman-Kontext (Feature `ctxman`): ist er gesetzt, rendert ER die
    /// Provider-Messages (Watermarks/GC/Externalisierung statt naiver Compaction);
    /// `memory` läuft als Spiegel für Frontends (`/reset`, Token-Anzeige) weiter.
    #[cfg(feature = "ctxman")]
    pub context: Option<ManagedContext>,
    /// Was ein Frontend jedem Auftrag des Nutzers voranstellt — siehe
    /// [`TurnContext`]. `None` = nichts (das Verhalten des Python-Originals).
    pub turn_context: Option<TurnContext>,
    /// Läuft, wenn die Sitzung dieses Agenten endet — für Frontends, die
    /// mehrere Sitzungen halten und selbst nicht wissen, was am Ende einer
    /// jeden zu tun ist (ACP: der Editor schließt die Verbindung). Der Kern
    /// ruft sie nie von sich aus auf.
    pub on_session_end: Option<SessionEndFn>,
    /// Geteilter Lauf-Kontext (aktiver Bus/Cancel) — von Tools wie `task` gelesen.
    run: RunHandle,
    /// Wie viele Nachrichten schon als Kontext-Datensatz auf dem Bus lagen
    /// ([`Agent::run_on_bus`]). Nur der Zuwachs wird geschickt: der Kontext eines
    /// langen Gesprächs ginge sonst nach jedem Zug vollständig erneut in den
    /// Trace.
    traced_messages: usize,
    /// Fingerabdruck der Tool-Schemas im letzten Kontext-Datensatz. Die Schemas
    /// gehen nur mit, wenn er sich ändert (erster Datensatz, `/mcp on|off`) —
    /// sie sind oft der größte feste Posten und blieben sonst in jedem Schritt
    /// erneut im Trace stehen.
    traced_tools: u64,
}

impl Agent {
    /// Schnellkonstruktor: ReAct-Agent mit Tools, ohne Extras.
    pub fn new(llm: Arc<dyn Llm>, tools: ToolRegistry) -> Self {
        AgentBuilder::new(llm).tools(tools).build()
    }

    pub fn builder(llm: Arc<dyn Llm>) -> AgentBuilder {
        AgentBuilder::new(llm)
    }

    /// Klon des geteilten Lauf-Kontexts. Tools (z. B. das `task`-Tool), die VOR dem
    /// Build in dieselbe Registry registriert werden, halten diesen Klon und lesen
    /// daraus zur Laufzeit den aktiven Bus/Stop-Knopf.
    pub fn run_handle(&self) -> RunHandle {
        self.run.clone()
    }

    /// Übernimmt einen geladenen Verlauf (`--session`) als neuen Zustand.
    ///
    /// Nicht einfach `agent.memory = …`: mit aktivem ctxman ist `memory` nur
    /// der Spiegel, und ein frischer `--ctx`-Zustand kennt den geladenen
    /// Verlauf noch nicht — das Modell begänne bei null, obwohl das Frontend
    /// die Historie anzeigt. Hier wird beides zusammen gesetzt, damit Spiegel
    /// und Kontext nicht auseinanderlaufen. Ein aus dem Snapshot fortgesetzter
    /// Kontext hat den Verlauf bereits; dort wird nichts nachgespielt.
    pub fn adopt_history(&mut self, memory: ShortTermMemory) {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            ctx.replay(&memory.messages);
        }
        self.memory = memory;
    }

    /// Kompaktiert den Kontext auf Kommando (`/compact`), statt zu warten, bis
    /// das Token-Budget bzw. die Watermark erreicht ist. `hint` lenkt die
    /// Zusammenfassung („behalte die API-Details") — mit ctxman wirkungslos,
    /// dessen Compaction hat keinen Hinweis-Eingang.
    ///
    /// Gibt zurück, ob sich etwas geändert hat. Wie beim Rewind liegt die
    /// Entscheidung hier, weil nur `Agent` weiß, wer den Kontext führt: mit
    /// ctxman dessen GC, sonst die naive Zusammenfassung über `memory`.
    pub fn compact_now(&mut self, hint: Option<&str>) -> bool {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            return ctx.compact_now();
        }
        self.memory
            .compact_with_hint(self.llm.as_ref(), COMPACT_KEEP_LAST, hint)
    }

    /// Verwaltet ctxman den Kontext (`--ctx`)? Dann rendert **er** die
    /// Provider-Messages und `memory` ist nur ein Spiegel für die Frontends.
    /// Die eine Stelle, die diese Frage beantwortet — ohne `#[cfg]` beim
    /// Aufrufer (ohne Feature `ctxman` ist es konstant `false`).
    pub fn context_managed(&self) -> bool {
        #[cfg(feature = "ctxman")]
        {
            self.context.is_some()
        }
        #[cfg(not(feature = "ctxman"))]
        {
            false
        }
    }

    /// Würde ein Rewind gerade gelingen? Gleiche Prüfung wie
    /// [`Agent::rewind_to_turn`], nur ohne etwas zu ändern — damit ein Frontend
    /// vor einer Fork-Sicherung wissen kann, ob der Schnitt danach klappt.
    pub fn rewind_check(&self) -> RewindOutcome {
        RewindOutcome::Done(0)
    }

    /// Vergisst die Unterhaltung (`/reset`): Kurzzeitgedächtnis leer, der
    /// System-Prompt bleibt — und mit aktivem ctxman dessen Kontext ebenso.
    ///
    /// Hier und nicht in jedem Frontend, aus demselben Grund wie
    /// [`Agent::rewind_to_turn`]: nur `Agent` kennt beide Seiten. Ein Reset
    /// allein auf `memory` ließe das Modell den ganzen alten Verlauf weiter
    /// sehen.
    pub fn reset_conversation(&mut self) -> Result<(), String> {
        let system = self
            .memory
            .messages
            .iter()
            .find(|m| m["role"] == "system")
            .and_then(|m| m["content"].as_str())
            .map(str::to_string);
        self.memory = ShortTermMemory::new(system.as_deref());
        self.traced_messages = 0;
        #[cfg(feature = "ctxman")]
        if let Some(context) = &self.context {
            context.reset()?;
        }
        Ok(())
    }

    /// Schneidet den Gesprächsverlauf vor Zug `turn` ab (1-basiert) — die
    /// Agenten-Ebene von [`ShortTermMemory::rewind_to_turn`], für `/rewind`
    /// und `/fork` in jedem Frontend.
    ///
    /// Warum hier und nicht direkt auf `memory`: mit aktivem ctxman rendert
    /// **dieser** die Provider-Messages und `memory` ist nur ein Spiegel.
    /// Ein Rewind allein auf dem Spiegel kürzt nichts, was das Modell sieht —
    /// er würde nur eine mitlaufende Session-Datei von der Wahrheit
    /// abtrennen. ctxman hat keine Kürzungs-API; der verwaltete Kontext wird
    /// deshalb aus dem gekürzten Spiegel neu aufgebaut
    /// ([`crate::ManagedContext::rebuild_from`]). Nur `Agent` kennt beide
    /// Seiten; das Wissen gehört deshalb hierher und nicht in jedes Frontend.
    ///
    /// [`RewindOutcome::ContextManaged`] heißt jetzt: der Spiegel ist gekürzt,
    /// der Neuaufbau des verwalteten Kontexts aber gescheitert (Platte voll,
    /// Zustandsverzeichnis weg).
    pub fn rewind_to_turn(&mut self, turn: usize) -> RewindOutcome {
        match self.memory.rewind_to_turn(turn) {
            Some(entfernt) => {
                self.traced_messages = 0;
                #[cfg(feature = "ctxman")]
                if let Some(context) = &self.context {
                    if context.rebuild_from(&self.memory.messages).is_err() {
                        return RewindOutcome::ContextManaged;
                    }
                }
                RewindOutcome::Done(entfernt)
            }
            None => RewindOutcome::NoSuchTurn,
        }
    }

    /// Hängt einen Einwurf des Harness (eine User-Nachricht) an Verlauf und
    /// ctxman-Kontext an.
    fn einwerfen(&mut self, text: &str) {
        self.memory.add_user(text);
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            ctx.add_user(text);
        }
    }

    /// Gibt jedem dieser (wegen eines Abbruchs nie ausgeführten) Tool-Aufrufe ein
    /// Platzhalter-Ergebnis. Ohne das bliebe eine Assistant-Nachricht mit
    /// `tool_calls` ohne `tool`-Antworten im Verlauf, und der Provider lehnte
    /// jede Folgeanfrage der Sitzung mit HTTP 400 ab.
    fn aufrufe_abschliessen(&mut self, tool_calls: &[Value]) {
        for tc in tool_calls {
            let id = tc["id"].as_str().unwrap_or("");
            self.memory
                .add(json!({"role": "tool", "tool_call_id": id, "content": ABGEBROCHEN_ERGEBNIS}));
            #[cfg(feature = "ctxman")]
            if let Some(ctx) = &self.context {
                let name = tc["function"]["name"].as_str().unwrap_or("");
                ctx.add_tool_result(id, name, ABGEBROCHEN_ERGEBNIS);
            }
        }
    }

    /// Spielt fertige Hintergrund-Sub-Agenten als je eine Nachricht ein; `true`,
    /// wenn mindestens einer dabei war.
    ///
    /// Der Aufrufer setzt danach die Prüfpflicht (`verify_before_final`) — aus
    /// demselben Grund, aus dem der `task`-Aufruf an eine schreibende Rolle sie
    /// setzt: der Orchestrator sieht nicht, ob der Sub-Agent Dateien angefasst
    /// hat, und ein Hintergrund-Agent kann das NACH dem letzten Check getan
    /// haben. Hier gilt das (noch) unabhängig von der Rolle.
    fn hintergrund_melden<F>(&mut self, fertig: Vec<Finished>, on_event: &mut F) -> bool
    where
        F: FnMut(AgentEvent),
    {
        for f in &fertig {
            let result = kuerze_mitte(&f.result, TRUNCATE_LIMIT);
            self.einwerfen(&render_finished(&f.id, &f.kind, &result));
            on_event(AgentEvent::new(
                BACKGROUND_RESULT,
                EventData::BackgroundResult {
                    id: f.id.clone(),
                    kind: f.kind.clone(),
                    result,
                },
            ));
        }
        !fertig.is_empty()
    }

    fn build_system(system: Option<&str>, strategy: Strategy) -> Option<String> {
        let parts: Vec<&str> = [strategy.preamble(), system.unwrap_or("")]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    // ----------------------------------------------------------------- core

    /// Arbeitet einen Auftrag ab und reicht jedes [`AgentEvent`] an `on_event`.
    /// Gibt die finale Antwort zurück. Gemeinsamer Kern aller Komfortmethoden
    /// (entspricht Pythons `run_iter` + `_drive` in einem).
    pub fn run_with_events<F>(&mut self, task: &str, cancel: Option<&Cancel>, on_event: F) -> String
    where
        F: FnMut(AgentEvent),
    {
        self.drive(task, cancel, None, on_event)
    }

    /// Gemeinsamer Kern. `bus` (falls vorhanden) wird neben dem Stop-Knopf in den
    /// geteilten [`RunHandle`] geschrieben, damit Tools wie `task` Sub-Agent-Events
    /// in denselben Strom leiten können.
    fn drive<F>(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        bus: Option<EventBus>,
        on_event: F,
    ) -> String
    where
        F: FnMut(AgentEvent),
    {
        let result = self.drive_inner(task, cancel, bus, on_event);
        // Wer jetzt noch im Hintergrund läuft, wird nicht mehr gelesen — ein
        // regulär beendeter Lauf hat vorher auf alle gewartet, übrig bleiben nur
        // die eines Abbruchs, Fehlers oder erschöpften Budgets.
        self.run.stop_background();
        // Kontext-Snapshot NACH jedem Lauf sichern (auch nach Abbruch/Fehler) —
        // damit ein Neustart genau dort weitermacht.
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            let _ = ctx.save();
        }
        result
    }

    fn drive_inner<F>(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        bus: Option<EventBus>,
        mut on_event: F,
    ) -> String
    where
        F: FnMut(AgentEvent),
    {
        // Aktiven Lauf-Kontext veröffentlichen (für Tools wie `task`). Wird zu Beginn
        // jedes Laufs überschrieben; ein explizites Zurücksetzen ist unnötig, da Tools
        // nur INNERHALB dieses Laufs ausgeführt werden (nie zwischen Läufen).
        self.run.set(bus, cancel.cloned());
        self.run.reset_background();
        // Ein Rest aus dem vorigen Lauf (Abbruch zwischen Delegation und Abfrage)
        // gehört nicht zu diesem Auftrag.
        self.run.take_writer_delegated();
        self.run.take_sub_geprueft();
        self.run.set_geprueft(false);

        self.memory.add_user(task);
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            ctx.add_user(task);
        }
        #[cfg(feature = "ctxman")]
        let ctx_active = self.context.is_some();
        #[cfg(not(feature = "ctxman"))]
        let ctx_active = false;

        // Selbstverifikation (verify_before_final): Dateiänderungen seit dem letzten
        // ausgeführten Check? Der Nudge wird höchstens einmal pro Lauf injiziert.
        let mut unverified_changes = false;
        let mut verify_nudges = 0u32;
        // War der letzte Shell-Lauf seit der letzten Änderung grün (und nicht
        // stumm)? Bremst die WIEDERHOLUNG des Einwurfs, siehe dort.
        let mut gruen_seit_aenderung = false;
        // Hat in diesem Lauf ÜBERHAUPT jemand geschrieben? Siehe [`KEINE_AENDERUNG_NUDGE`].
        let mut writes_total = 0usize;
        let mut keine_aenderung_nudges = 0u32;

        // Delegations-Einwurf: nur sinnvoll, wenn es auch ein `task`-Tool gibt.
        // Kein eigener Schalter — die Registry weiß es bereits, und ein Sub-Agent
        // (der `task` nie hat) soll den Einwurf nie sehen.
        let kann_delegieren = self.tools.has("task");
        let mut dateien_gelesen = 0usize;
        let mut delegate_nudged = false;

        let mut abgeschnitten_nudged = false;
        // (Tool, Argumente) -> (Hash des letzten Ergebnisses, wie oft in Folge gleich).
        let mut wiederholungen: HashMap<(String, String), (u64, usize)> = HashMap::new();
        let mut wiederholung_nudged = false;

        // Vom Provider gemessene Prompt-Größe des letzten Calls (0 = unbekannt
        // bzw. seit der letzten Kompaktierung nicht neu gemessen). Die Tool-
        // Schemas stecken darin, lassen sich aber durch keine Kompaktierung
        // verkleinern — sie werden abgezogen, sonst verdichtete ein Agent mit
        // vielen (MCP-)Tools in jedem Schritt.
        let mut gemessen: u64 = 0;
        // Ab dieser Verlaufslänge darf wieder kompaktiert werden (siehe
        // [`COMPACT_PAUSE`]); 0 = der erste Versuch ist immer frei.
        let mut naechste_kompaktierung = 0usize;
        let schema_tokens = self
            .tools
            .schemas()
            .map(|s| count_tokens_text(&serde_json::to_string(s).unwrap_or_default()))
            .unwrap_or(0);

        for step in 1..=self.max_steps {
            if stopped(cancel) {
                on_event(AgentEvent::new(
                    CANCELLED,
                    EventData::Cancelled {
                        where_: format!("vor Schritt {step}"),
                    },
                ));
                return "(abgebrochen)".to_string();
            }

            // Inzwischen fertige Hintergrund-Sub-Agenten einspielen — an der
            // Schrittgrenze, also nach den `tool`-Nachrichten des letzten Zugs.
            if self.hintergrund_melden(self.run.take_background(), &mut on_event) {
                unverified_changes = true;
            }

            // Harness: Kontext klein halten. Mit ManagedContext übernimmt ctxman das
            // (Watermarks/GC beim Rendern) — die naive Compaction bleibt dann aus.
            // Maßgeblich ist die Schätzung ODER die gemessene Größe, je nachdem,
            // was größer ist: Zeichen/4 unterschätzt Code deutlich. Der Auftrag
            // dieses Laufs bleibt dabei wörtlich erhalten.
            let gemessen_verlauf = (gemessen as usize).saturating_sub(schema_tokens);
            if !ctx_active
                && self.memory.messages.len() >= naechste_kompaktierung
                && self.memory.tokens().max(gemessen_verlauf) > self.token_budget
            {
                if self.memory.compact_keeping_task(
                    self.llm.as_ref(),
                    COMPACT_KEEP_LAST,
                    None,
                    Some(task),
                ) {
                    gemessen = 0;
                    // Der Verlauf ist umgeschrieben: der nächste Kontext-Datensatz
                    // muss ihn ganz schicken. Auf die Länge allein ist kein Verlass —
                    // wächst der verdichtete Verlauf vor dem nächsten Datensatz wieder
                    // über die alte Länge, hängte der Betrachter sonst an Falsches an.
                    self.traced_messages = 0;
                }
                // Auch nach einem Fehlschlag: ein Zusammenfassungs-Call, der
                // gerade gescheitert ist, scheitert im nächsten Schritt wieder.
                naechste_kompaktierung = self.memory.messages.len() + COMPACT_PAUSE;
            }

            on_event(AgentEvent::new(STEP, EventData::Step { step }));

            // Provider-Messages: rendert ctxman (falls aktiv), sonst die rohe Historie.
            #[cfg(feature = "ctxman")]
            let ctx_messages: Option<Vec<Value>> = match self.context.as_ref().map(|c| c.render()) {
                None => None,
                Some(Ok(m)) => Some(m),
                // Die GC kann gerade nichts mehr freigeben — typisch für Helfer
                // mit kleinem Budget, deren statischer Teil (System-Prompt,
                // Tool-Schemas) es schon fast füllt. Das Budget ist eine
                // selbst gesetzte Grenze, nicht das Fenster des Modells: dieser
                // Schritt fragt deshalb mit dem ungekürzten Verlauf, statt den
                // Lauf mit „(keine Antwort)" zu beenden. Ist auch der dem
                // Modell zu groß, meldet es das selbst.
                Some(Err(crate::context::RenderError::OverBudget(e))) => {
                    on_event(AgentEvent::structured(
                        CTX_EVENTS,
                        json!({ "step": step, "events": [{
                            "event_type": "render_over_budget",
                            "payload": { "detail": e },
                        }] }),
                        -1,
                        "",
                    ));
                    None
                }
                Some(Err(e)) => {
                    on_event(AgentEvent::new(
                        ERROR,
                        EventData::Error {
                            name: None,
                            error: format!("ctxman-Render fehlgeschlagen: {e}"),
                        },
                    ));
                    return "(keine Antwort)".to_string();
                }
            };
            #[cfg(not(feature = "ctxman"))]
            let ctx_messages: Option<Vec<Value>> = None;

            // Was die Kontextverwaltung beim Rendern entschieden hat (GC,
            // Watermark), und danach der Kontext, mit dem dieser Schritt das
            // Modell fragt. Erst NACH dem Render: der GC hat dann schon gewirkt,
            // der Datensatz zeigt also genau den Stand, den das Modell sieht.
            #[cfg(feature = "ctxman")]
            if let Some(ctx) = &self.context {
                let events = ctx.take_events();
                if !events.is_empty() {
                    on_event(AgentEvent::structured(
                        CTX_EVENTS,
                        json!({ "step": step, "events": events }),
                        -1,
                        "",
                    ));
                }
            }
            on_event(self.context_snapshot_event(-1, "", Some(step)));

            let request_messages: &[Value] =
                ctx_messages.as_deref().unwrap_or(&self.memory.messages);

            // 1) Modell streamen; Text-Deltas als Events; tool_calls rekonstruieren.
            //    Sowohl ein fehlgeschlagener Verbindungsaufbau als auch ein mitten
            //    im Stream abgerissener Strom enden hier: ERROR-Event + Abbruch des
            //    Laufs. Beides ist ein Modell-/Netzfehler, kein Ergebnis. Ein Abriss
            //    MITTEN im Stream wird vorher bis zu [`MAX_STREAM_ABRISSE`]-mal
            //    wiederholt; eine Ablehnung (refusal) oder ein Inhaltsfilter
            //    (content_filter) wäre beim nächsten Versuch dieselbe und geht
            //    sofort durch. `teiltext` ist `Some` ⇔ der Fehler kam MITTEN im
            //    Stream; es trägt den bis dahin gestreamten Text.
            let mut abrisse = 0u32;
            let antwort = loop {
                let versuch = self
                    .stream_with_retry(request_messages, cancel)
                    .map_err(|e| (e, None))
                    .and_then(|s| {
                        consume_stream(s, || stopped(cancel), &mut on_event)
                            .map_err(|(e, text)| (e, Some(text)))
                    });
                match versuch {
                    Ok(a) => break a,
                    Err((e, teiltext)) => {
                        let nochmal = teiltext.is_some()
                            && abrisse < MAX_STREAM_ABRISSE
                            && !e.contains("refusal")
                            && !e.contains("content_filter")
                            && warte_abbrechbar(
                                Duration::from_millis(
                                    self.retry_backoff_ms.saturating_mul(1u64 << abrisse),
                                ),
                                cancel,
                            );
                        if nochmal {
                            abrisse += 1;
                            continue;
                        }
                        // Was der Nutzer schon gelesen hat, bleibt im Verlauf —
                        // als Text, nie als Ergebnis: der Lauf endet trotzdem
                        // mit dem Fehler. So kann die nächste Eingabe daran
                        // anknüpfen, statt dass die Antwort spurlos fehlt.
                        if let Some(text) = teiltext.filter(|t| !t.is_empty()) {
                            self.memory.add(to_assistant_dict(Some(&text), &[]));
                            #[cfg(feature = "ctxman")]
                            if let Some(ctx) = &self.context {
                                ctx.add_assistant(Some(&text), &[]);
                            }
                        }
                        on_event(AgentEvent::new(
                            ERROR,
                            EventData::Error {
                                name: None,
                                error: e,
                            },
                        ));
                        return "(keine Antwort)".to_string();
                    }
                }
            };
            let Antwort {
                content,
                mut tool_calls,
                truncated,
                input_tokens,
            } = antwort;
            if let Some(n) = input_tokens {
                gemessen = n;
            }
            // Ein Abbruch mitten im Stream lässt den letzten Tool-Aufruf mit
            // halben Argumenten zurück. Der gehört nicht in den Verlauf — der
            // bereits gestreamte Text dagegen schon.
            let abgebrochen = stopped(cancel);
            if abgebrochen {
                tool_calls.retain(tool_call_complete);
            }
            self.memory
                .add(to_assistant_dict(content.as_deref(), &tool_calls));
            #[cfg(feature = "ctxman")]
            if let Some(ctx) = &self.context {
                ctx.add_assistant(content.as_deref(), &tool_calls);
            }

            if abgebrochen {
                self.aufrufe_abschliessen(&tool_calls);
                on_event(AgentEvent::new(
                    CANCELLED,
                    EventData::Cancelled {
                        where_: "mitten im Stream".to_string(),
                    },
                ));
                return "(abgebrochen)".to_string();
            }

            // 2) Keine Tools mehr -> fertig. Ausnahme: verify_before_final verlangt
            //    nach Datei-Änderungen erst einen ausgeführten Check — der Einwurf
            //    kommt als User-Nachricht, der Loop läuft weiter (einmal pro Lauf).
            if tool_calls.is_empty() {
                // Zugende ohne Tool, aber Hintergrund-Sub-Agenten laufen noch: das
                // Modell kann ohne ihr Ergebnis nicht weiter (sonst hätte es ein
                // Tool gerufen). Also warten statt fertig melden — das Ergebnis
                // kommt als Nachricht, und der Loop macht mit dem nächsten Schritt
                // weiter.
                //
                // Ohne freien Schritt gäbe es niemanden, der das Ergebnis liest —
                // und die Zwischenmeldung („ich warte …") ist keine Antwort. Das
                // Budget ist erschöpft; die Sub-Agenten hält `drive` danach an.
                if self.run.background_open() && step == self.max_steps {
                    break;
                }
                if self.run.background_open() {
                    let Some(fertig) = self.run.wait_background(cancel) else {
                        on_event(AgentEvent::new(
                            CANCELLED,
                            EventData::Cancelled {
                                where_: "beim Warten auf Hintergrund-Sub-Agenten".to_string(),
                            },
                        ));
                        return "(abgebrochen)".to_string();
                    };
                    self.hintergrund_melden(fertig, &mut on_event);
                    unverified_changes = true;
                    continue;
                }
                if truncated && !abgeschnitten_nudged && step < self.max_steps {
                    abgeschnitten_nudged = true;
                    self.einwerfen(ABGESCHNITTEN_NUDGE);
                    continue;
                }
                // Wiederholt wird der Einwurf nur, solange seit der letzten
                // Änderung kein grüner Lauf da ist — dafür gibt es die weiteren
                // Anläufe ([`MAX_VERIFY_NUDGES`]). Liegt einer vor, hat der Agent
                // getan, was der Einwurf verlangt; ihn erneut zurückzuschicken
                // hieße, einen Nachweis zu fordern, den diese Buchführung nicht
                // erkennen kann (ein eigenes Prüfskript steht auf keiner
                // Testrunner-Liste). Gemessen 2026-11-21: 16 von 64 Läufen
                // bekamen alle drei Einwürfe und machten die Arbeit viermal.
                if self.verify_before_final
                    && unverified_changes
                    && verify_nudges < MAX_VERIFY_NUDGES
                    && (verify_nudges == 0 || !gruen_seit_aenderung)
                    && step < self.max_steps
                {
                    verify_nudges += 1;
                    self.einwerfen(VERIFY_NUDGE);
                    continue;
                }
                // Abschluss OHNE eine einzige Datei-Änderung. Der Einwurf kommt
                // genau einmal und fragt nur nach — er behauptet nicht, dass die
                // Aufgabe eine Änderung verlangt (Fragen und Analysen sind
                // legitime Aufträge). Siehe [`KEINE_AENDERUNG_NUDGE`].
                if self.verify_before_final
                    && writes_total == 0
                    && keine_aenderung_nudges == 0
                    && step < self.max_steps
                {
                    keine_aenderung_nudges += 1;
                    self.einwerfen(KEINE_AENDERUNG_NUDGE);
                    continue;
                }
                let text = content.unwrap_or_default();
                on_event(AgentEvent::new(FINAL, EventData::Final(text.clone())));
                return text;
            }
            if stopped(cancel) {
                self.aufrufe_abschliessen(&tool_calls);
                on_event(AgentEvent::new(
                    CANCELLED,
                    EventData::Cancelled {
                        where_: "vor Tool-Aufruf".to_string(),
                    },
                ));
                return "(abgebrochen)".to_string();
            }

            // 3) Tools ausführen — mehrere Tool-Calls (optional) nebenläufig,
            //    Reihenfolge bleibt erhalten (tool-Nachrichten zu ihren IDs).
            //    Wir behalten nur die tool_call-id (für das Pairing), nicht den
            //    ganzen Tool-Call-Value.
            let mut parsed: Vec<(String, String, Value)> = Vec::with_capacity(tool_calls.len());
            // Je Aufruf: kaputte Argumente -> weiches Ergebnis statt Ausführung.
            let mut arg_fehler: Vec<Option<String>> = Vec::with_capacity(tool_calls.len());
            for tc in &tool_calls {
                let id = tc["id"].as_str().unwrap_or("").to_string();
                let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                // Nicht still durch `{}` ersetzen: das Tool meldete dann ein
                // fehlendes Pflichtfeld, und das Modell suchte den Fehler an der
                // falschen Stelle.
                let (args, fehler) = match serde_json::from_str::<Value>(args_str) {
                    Ok(v) => (v, None),
                    Err(_) if truncated => (json!({}), Some(ABGESCHNITTENER_AUFRUF.to_string())),
                    Err(e) => (
                        json!({}),
                        Some(format!(
                            "ERROR: Die Argumente dieses Tool-Aufrufs sind kein gültiges \
                             JSON ({e}); er wurde NICHT ausgeführt. Wiederhole ihn mit \
                             gültigem JSON."
                        )),
                    ),
                };
                arg_fehler.push(fehler);
                on_event(
                    AgentEvent::new(
                        TOOL_CALL,
                        EventData::ToolCall {
                            name: name.clone(),
                            args: args.clone(),
                        },
                    )
                    .with_call_id(id.clone()),
                );
                parsed.push((id, name, args));
            }

            // Buchführung für verify_before_final: Änderung setzt die Pflicht.
            // EINGELÖST wird sie erst weiter unten, wenn das Ergebnis des
            // Shell-Laufs vorliegt — hier ist nur der Aufruf bekannt, nicht
            // sein Ausgang, und ein fehlgeschlagener Check verifiziert nichts.
            // Nicht ausgeführte Aufrufe (kaputte Argumente) zählen nicht.
            let mut schrieb_selbst = false;
            for ((_, name, _), fehler) in parsed.iter().zip(&arg_fehler) {
                if fehler.is_some() {
                    continue;
                }
                match name.as_str() {
                    "write_file" | "edit_file" => {
                        unverified_changes = true;
                        gruen_seit_aenderung = false;
                        schrieb_selbst = true;
                        self.run.set_geprueft(false);
                        writes_total += 1;
                    }
                    // Nur `read_file` zählt: grep/glob liefern Treffer-Listen,
                    // `read_file` schaufelt ganze Dateien in den Kontext — das
                    // war der beobachtete Auslöser.
                    "read_file" => dateien_gelesen += 1,
                    _ => {}
                }
            }

            let results = self.execute_tools(&parsed, &arg_fehler);
            // Delegieren an eine SCHREIBENDE Rolle zählt wie selbst schreiben:
            // der Orchestrator sieht nicht, ob sein Sub-Agent Dateien angefasst
            // hat. Im Benchmark-Lauf 2026-08-08 endete `django-11019` mit fünf
            // Delegationen, leerem `git diff` und einer detaillierten
            // Erfolgsmeldung. Eine Rolle ohne Schreibwerkzeug kann das nicht —
            // sie setzt die Pflicht deshalb nicht (Begründung und Messung an
            // [`RunHandle::note_writer_delegated`]); den Abschluss ganz ohne
            // Änderung fängt [`KEINE_AENDERUNG_NUDGE`]. Steht VOR der Auswertung
            // der Ergebnisse, damit ein grüner Check im selben Zug die Pflicht
            // wie bisher einlöst.
            let sub_schrieb = self.run.take_writer_delegated();
            let sub_pruefte = self.run.take_sub_geprueft();
            if sub_schrieb {
                unverified_changes = true;
                gruen_seit_aenderung = false;
            } else if sub_pruefte && !schrieb_selbst {
                // Der Testlauf eines Sub-Agenten prüft denselben Arbeitsbaum
                // (siehe [`RunHandle::note_sub_geprueft`]). Nicht, wenn im selben
                // Zug selbst geschrieben wurde: die Aufrufe laufen nebenläufig,
                // der Test kann den Stand VOR der Änderung gesehen haben.
                unverified_changes = false;
                gruen_seit_aenderung = true;
            }
            let mut wiederholt = false;

            for ((id, name, args), (result, err)) in parsed.iter().zip(results) {
                if let Some(error) = err {
                    on_event(
                        AgentEvent::new(
                            ERROR,
                            EventData::Error {
                                name: Some(name.clone()),
                                error,
                            },
                        )
                        .with_call_id(id.clone()),
                    );
                }
                // Die Prüfpflicht ist eingelöst, sobald ein Shell-Lauf NICHT
                // nachweislich fehlgeschlagen ist. Vorher genügte der bloße
                // Aufruf — ein roter Test hob die Pflicht damit genauso auf wie
                // ein grüner, und der Agent durfte final antworten, während sein
                // eigener Check fehlschlug.
                //
                // Und es muss plausibel eine PRÜFUNG gewesen sein. Vorher zählte
                // jedes `exit=0`, also auch ein `ls`: im Benchmark-Lauf
                // 2026-08-08 endeten Läufe mit detaillierter Erfolgsmeldung und
                // leerem `git diff`, ohne dass der Einwurf je kam.
                let kommando = args.get("command").and_then(Value::as_str).unwrap_or("");
                let fehlgeschlagen = crate::coding::shell_fehlgeschlagen(&result);
                if name == "run_shell" {
                    // Stumm zählt nicht als grün: `python3 foo_test.py` ohne
                    // `unittest.main()` führt nichts aus und endet mit Exit 0.
                    if fehlgeschlagen {
                        gruen_seit_aenderung = false;
                    } else if !result.contains(crate::coding::STUMM_HINWEIS) {
                        gruen_seit_aenderung = true;
                    }
                }
                if name == "run_shell"
                    && !fehlgeschlagen
                    && crate::coding::shell_ist_pruefung(kommando)
                {
                    unverified_changes = false;
                    self.run.set_geprueft(true);
                }
                // …ein Zurücksetzen des Arbeitsbaums stellt sie aber sofort wieder
                // her: der Stand auf der Platte ist danach ein anderer als der,
                // den der Agent zuletzt geprüft hat — womöglich ohne seinen Patch.
                if name == "run_shell" && crate::coding::shell_hat_verworfen(&result) {
                    unverified_changes = true;
                    gruen_seit_aenderung = false;
                    self.run.set_geprueft(false);
                }
                let schluessel = (name.clone(), args.to_string());
                let hash = inhalt_hash(&result);
                let zaehler = wiederholungen.entry(schluessel).or_insert((hash, 0));
                if zaehler.0 == hash {
                    zaehler.1 += 1;
                } else {
                    *zaehler = (hash, 1);
                }
                wiederholt |= zaehler.1 >= WIEDERHOLUNG_SCHWELLE;
                // Anfang UND Ende behalten: bei Test- und Build-Ausgaben steht das
                // Entscheidende am Schluss.
                let result = kuerze_mitte(&result, TRUNCATE_LIMIT);
                on_event(
                    AgentEvent::new(
                        TOOL_RESULT,
                        EventData::ToolResult {
                            name: name.clone(),
                            result: result.clone(),
                        },
                    )
                    .with_call_id(id.clone()),
                );
                self.memory
                    .add(json!({"role": "tool", "tool_call_id": id, "content": result}));
                #[cfg(feature = "ctxman")]
                if let Some(ctx) = &self.context {
                    ctx.add_tool_result(id, name, &result);
                }
            }

            // Delegations-Einwurf NACH den Tool-Ergebnissen: die `tool`-Nachrichten
            // müssen lückenlos auf ihren Assistant-Zug folgen, erst danach darf eine
            // User-Nachricht kommen. Einmal pro Lauf — ein wiederholter Einwurf wäre
            // Nörgeln und würde selbst Kontext kosten.
            if kann_delegieren && !delegate_nudged && dateien_gelesen >= DELEGATE_READ_THRESHOLD {
                delegate_nudged = true;
                self.einwerfen(DELEGATE_NUDGE);
            }
            if wiederholt && !wiederholung_nudged {
                wiederholung_nudged = true;
                self.einwerfen(WIEDERHOLUNG_NUDGE);
            }
        }

        let msg = "(max_steps erreicht)".to_string();
        on_event(AgentEvent::new(FINAL, EventData::Final(msg.clone())));
        msg
    }

    /// Führt die geparsten `(id, name, args)`-Tool-Calls aus -> Liste von
    /// (result, error). Bei >1 Call und `parallel_tools` nebenläufig
    /// (Reihenfolge erhalten).
    ///
    /// `arg_fehler[i]` gesetzt heißt: Aufruf `i` wird nicht ausgeführt, sein
    /// Ergebnis ist dieser Text (weich, ohne ERROR-Event — wie ein unbekanntes
    /// Tool).
    fn execute_tools(
        &self,
        parsed: &[(String, String, Value)],
        arg_fehler: &[Option<String>],
    ) -> Vec<(String, Option<String>)> {
        let tools = &self.tools;
        let cancel = self.run.cancel();
        // Unbekanntes Tool -> `Ok("ERROR: …")` (weicher Fehler, kein ERROR-Event);
        // ein fehlgeschlagener Tool-Aufruf -> `Err` (löst zusätzlich ERROR aus).
        // Nach einem Abbruch werden ausstehende Tools nicht mehr gestartet — als
        // weiches Ergebnis, damit jede tool_call-id ein Resultat behält.
        let run_one = |name: &str, args: &Value, fehler: &Option<String>| {
            if let Some(f) = fehler {
                return (f.clone(), None);
            }
            if stopped(cancel.as_ref()) {
                return (
                    "ERROR: abgebrochen — nicht mehr ausgeführt.".to_string(),
                    None,
                );
            }
            match tools.call(name, args.clone()) {
                Ok(s) => (s, None),
                Err(e) => (format!("ERROR: {e}"), Some(e)),
            }
        };

        if self.parallel_tools && parsed.len() > 1 {
            std::thread::scope(|scope| {
                let handles: Vec<_> = parsed
                    .iter()
                    .zip(arg_fehler)
                    .map(|((_, name, args), fehler)| scope.spawn(|| run_one(name, args, fehler)))
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        } else {
            parsed
                .iter()
                .zip(arg_fehler)
                .map(|((_, name, args), fehler)| run_one(name, args, fehler))
                .collect()
        }
    }

    /// Retry bei transienten Fehlern beim Aufbau des Streams — mit exponentiellem
    /// Backoff (`retry_backoff_ms`, verdoppelt pro Versuch) gegen Rate-Limits (429)
    /// und kurze Netz-Aussetzer. Nennt der Provider ein `Retry-After`, gewinnt
    /// dieses (siehe [`retry_after_ms`]). Das Warten läuft in kleinen Schritten,
    /// damit der Stop-Knopf auch währenddessen greift.
    fn stream_with_retry(
        &self,
        messages: &[Value],
        cancel: Option<&Cancel>,
    ) -> Result<ChunkStream, String> {
        let tools = self.tools.schemas();
        let mut last = "stream fehlgeschlagen".to_string();
        for attempt in 0..3u32 {
            // `retry_backoff_ms == 0` heißt weiterhin "gar nicht warten" — darauf
            // beruhen die Tests, und weder ein `Retry-After` noch die prozessweite
            // Sperre dürfen das aushebeln.
            if self.retry_backoff_ms > 0 {
                let mut warten = Duration::ZERO;
                if attempt > 0 {
                    let backoff = self.retry_backoff_ms.saturating_mul(1u64 << (attempt - 1));
                    warten = match retry_after_ms(&last) {
                        // Ein Fenster jenseits der Obergrenze: weitere Versuche
                        // wären garantiert vergeblich, also sofort mit dem Fehler
                        // raus. Bewusst OHNE Sperre für alle — so lange soll kein
                        // anderer Agent blockiert werden.
                        Some(ms) if ms > RETRY_AFTER_MAX_MS => return Err(last),
                        // Ein genanntes Fenster schlägt den eigenen Backoff: bei
                        // 429 nennt Azure typischerweise 30 s, während 500 ms/1 s
                        // noch im selben Fenster landen.
                        Some(ms) => Duration::from_millis(ms.max(backoff)),
                        None => Duration::from_millis(backoff),
                    };
                }
                // Die prozessweite Sperre gilt vor JEDEM Versuch, auch dem ersten:
                // hat ein anderer Agent gerade ein 429 kassiert, wird hier gewartet
                // statt mitzuhämmern. Das MAXIMUM statt der Summe — beide Zeiten
                // beschreiben dasselbe Fenster, nacheinander gewartet wäre es
                // doppelt.
                if let Some(rest) = rate_limit_remaining() {
                    warten = warten.max(rest);
                }
                if !warten.is_zero() && !warte_abbrechbar(warten, cancel) {
                    return Err(last);
                }
            }
            match self.llm.stream(messages, tools) {
                Ok(s) => return Ok(s),
                // Ein 401 oder 400 ist beim nächsten Versuch dasselbe — warten
                // verzögert nur die Fehlermeldung.
                Err(e) if !wiederholbar(&e) => return Err(e),
                Err(e) => {
                    // Nennt der Provider ein befolgbares Fenster, gilt es für ALLE
                    // Agenten — sonst laufen die übrigen genau jetzt hinein.
                    if let Some(ms) = retry_after_ms(&e) {
                        if ms <= RETRY_AFTER_MAX_MS {
                            rate_limit_pause(ms);
                        }
                    }
                    last = e;
                }
            }
        }
        Err(last)
    }

    // ------------------------------------------------------------- bequem

    /// Arbeitet den Auftrag ab und gibt die finale Antwort als String zurück.
    pub fn run(&mut self, task: &str) -> String {
        self.run_with_events(task, None, |_| {})
    }

    /// Wie [`run`], aber mit Live-Event-Callback und optionalem Stop-Knopf.
    pub fn run_cb<F: FnMut(AgentEvent)>(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        on_event: F,
    ) -> String {
        self.run_with_events(task, cancel, on_event)
    }

    /// Arbeitet den Auftrag ab, publiziert jedes Event (mit `source`-Tag) auf einen
    /// EventBus und schließt mit einem DONE-Event. Gibt die finale Antwort zurück.
    /// Ideal für Worker-Threads, mehrere Consumer und Sub-Agent-Forwarding.
    pub fn run_on_bus(
        &mut self,
        task: &str,
        bus: &EventBus,
        task_id: i64,
        cancel: Option<&Cancel>,
        source: &str,
    ) -> String {
        let final_answer = {
            let publish_bus = bus.clone();
            let source = source.to_string();
            self.drive(task, cancel, Some(bus.clone()), move |mut ev| {
                ev.task_id = task_id;
                ev.source = source.clone();
                publish_bus.publish(ev);
            })
        };
        // Der Kontext dieses Agenten, bevor DONE die Zuhörer entlässt.
        bus.publish(self.context_snapshot_event(task_id, source, None));
        bus.publish(AgentEvent::with_meta(
            DONE,
            EventData::Done,
            task_id,
            source.to_string(),
        ));
        final_answer
    }

    /// Was am Ende dieses Laufs im Kontext stand — als strukturierter Datensatz
    /// für Konsumenten, die ihn deuten können (Trace, TUI, Betrachter).
    ///
    /// Hier und nicht im Frontend, weil hier ALLE Agenten vorbeikommen: der
    /// Haupt-Agent, jeder Sub-Agent des `task`-Tools, jedes Schwarm-Mitglied,
    /// jeder Work-Item-Versuch. Vorher schrieb nur die CLI den Datensatz, und
    /// nur für den Haupt-Agenten — der Kontext eines Sub-Agenten war nirgends
    /// zu sehen, obwohl gerade dort das Debuggen weh tut (er verschwindet mit
    /// dem Tool-Aufruf, der ihn erzeugt hat).
    ///
    /// Geschickt wird nur der ZUWACHS seit dem letzten Datensatz; wer den Trace
    /// liest, hängt an `messages_from` an. Ein Kontext ohne neue Nachrichten
    /// (Lauf ohne Fortschritt) schickt eine leere Liste — der Report darin ist
    /// trotzdem aktuell.
    ///
    /// `step` ist gesetzt für den Datensatz VOR einem Modell-Call (einer je
    /// Schritt, aus `drive_inner`), `None` für den abschließenden. Erst die
    /// Datensätze je Schritt machen sichtbar, wie sich der Kontext WÄHREND
    /// eines Laufs entwickelt — wann er wächst, wann Verdichtung oder GC ihn
    /// wieder schrumpfen lassen. Mit ctxman tragen sie zusätzlich jedes
    /// Segment einzeln (`ctx`, siehe [`ManagedContext::segment_details`]).
    fn context_snapshot_event(
        &mut self,
        task_id: i64,
        source: &str,
        step: Option<usize>,
    ) -> AgentEvent {
        let gesamt = self.memory.messages.len();
        // Kürzer als vermerkt heißt: der Verlauf wurde beschnitten (Compaction,
        // /rewind). Dann lieber alles neu schicken als eine falsche Position.
        let ab = if gesamt >= self.traced_messages {
            self.traced_messages
        } else {
            0
        };
        self.traced_messages = gesamt;
        let mut payload = json!({
            "messages_from": ab,
            "messages_total": gesamt,
            "messages": &self.memory.messages[ab..],
            "report": crate::context_report(self),
        });
        if let Some(step) = step {
            payload["step"] = json!(step);
        }
        // Die Tool-Schemas — was das Modell an Werkzeugen angeboten bekommt —
        // nur bei Änderung; wer liest, nimmt den letzten Stand davor.
        let schemas = self.tools.schemas().unwrap_or(&[]);
        let fingerabdruck = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            serde_json::to_string(schemas)
                .unwrap_or_default()
                .hash(&mut h);
            h.finish()
        };
        if fingerabdruck != self.traced_tools {
            self.traced_tools = fingerabdruck;
            payload["tools"] = json!(schemas);
        }
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            payload["ctx"] = ctx.segment_details();
        }
        AgentEvent::structured(CONTEXT_SNAPSHOT, payload, task_id, source)
    }

    /// Führt DIESEN (frisch gebauten) Agenten als **Sub-Agent** für `task` aus und
    /// gibt seine finale Antwort zurück — das gemeinsame „ein Agent als Tool"-Verhalten
    /// hinter `add_subagent` und dem `task`-Tool. Ein Sub-Agent ist kein eigener Typ,
    /// sondern ein ganz normaler [`Agent`]; nur der Aufrufweg unterscheidet sich:
    ///
    /// - ohne `bus`: wie [`Agent::run`] — der Aufrufer sieht nur das Ergebnis —,
    ///   aber MIT `cancel`: sonst wäre ein Sub-Agent ohne Bus nicht anhaltbar.
    /// - mit `bus`: [`Agent::run_on_bus`] mit `source = subagent_source(name, task)`,
    ///   damit die Events des Sub-Agenten live (und bei Parallelität unterscheidbar)
    ///   im selben Strom landen.
    pub fn run_as_subagent(
        &mut self,
        task: &str,
        name: &str,
        bus: Option<&EventBus>,
        cancel: Option<&Cancel>,
    ) -> String {
        match bus {
            None => self.run_with_events(task, cancel, |_| {}),
            Some(bus) => {
                let source = subagent_source(name, task);
                self.run_on_bus(task, bus, -1, cancel, &source)
            }
        }
    }
}

/// Fingerabdruck eines Tool-Ergebnisses für die Wiederholungs-Erkennung.
fn inhalt_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Eine vollständig empfangene Modell-Antwort (siehe [`consume_stream`]).
struct Antwort {
    content: Option<String>,
    tool_calls: Vec<Value>,
    /// An der Ausgabegrenze abgeschnitten ([`Chunk::truncated`]).
    truncated: bool,
    /// Vom Provider gemessene Prompt-Größe dieses Calls, falls gemeldet.
    input_tokens: Option<u64>,
}

/// Konsumiert den Streaming-Iterator: ruft `on_event` für jedes Token (TEXT_DELTA)
/// und setzt fragmentierte tool_call-Deltas pro `index` wieder zusammen.
///
/// `Err` ⇔ der Stream brach mittendrin ab — mit der Fehlermeldung und dem bis
/// dahin gestreamten Text. Eine [`Antwort`] wird daraus bewusst nicht: eine
/// halbe Antwort als fertige auszugeben (mit Exit 0) ist schlimmer, als den
/// Schritt als Fehler zu melden; halbe Tool-Aufrufe fallen ganz weg. Ein
/// Abbruch über `should_stop` ist dagegen ein reguläres Ende.
fn consume_stream<F: FnMut(AgentEvent)>(
    stream: ChunkStream,
    mut should_stop: impl FnMut() -> bool,
    on_event: &mut F,
) -> Result<Antwort, (String, String)> {
    // Ein tool_call wird pro `index` aus mehreren Deltas zusammengesetzt.
    #[derive(Default)]
    struct Slot {
        id: Option<String>,
        name: Option<String>,
        args: Vec<String>,
    }
    let mut content = String::new();
    let mut tool_calls: BTreeMap<usize, Slot> = BTreeMap::new();
    let mut truncated = false;
    let mut input_tokens = None;

    for chunk in stream {
        if should_stop() {
            break;
        }
        let Chunk {
            delta,
            usage,
            truncated: abgeschnitten,
        } = match chunk {
            Ok(chunk) => chunk,
            Err(e) => return Err((e, content)),
        };
        truncated |= abgeschnitten;
        if let Some(usage) = usage {
            input_tokens = Some(usage.input_tokens);
            on_event(AgentEvent::new(TOKEN_USAGE, EventData::TokenUsage(usage)));
        }
        if let Some(text) = delta.content {
            if !text.is_empty() {
                content.push_str(&text);
                on_event(AgentEvent::new(TEXT_DELTA, EventData::TextDelta(text)));
            }
        }
        for tc in delta.tool_calls {
            let slot = tool_calls.entry(tc.index).or_default();
            if tc.id.is_some() {
                slot.id = tc.id;
            }
            if tc.name.is_some() {
                slot.name = tc.name;
            }
            if let Some(args) = tc.arguments {
                slot.args.push(args);
            }
        }
    }

    let calls: Vec<Value> = tool_calls
        .into_values()
        .map(|slot| {
            let joined = slot.args.concat();
            let arguments = if joined.is_empty() {
                "{}".to_string()
            } else {
                joined
            };
            json!({
                "id": slot.id,
                "type": "function",
                "function": {"name": slot.name, "arguments": arguments},
            })
        })
        .collect();

    // `String::new().concat()` wäre "" gewesen — der Leer-Sonderfall entfällt.
    Ok(Antwort {
        content: Some(content),
        tool_calls: calls,
        truncated,
        input_tokens,
    })
}

/// Builder für alle optionalen Bausteine (Plan, Memory, Skills, …).
pub struct AgentBuilder {
    llm: Arc<dyn Llm>,
    tools: ToolRegistry,
    system: Option<String>,
    strategy: Strategy,
    max_steps: usize,
    token_budget: usize,
    parallel_tools: bool,
    retry_backoff_ms: u64,
    verify_before_final: bool,
    plan: Option<Plan>,
    long_term: Option<LongTermMemory>,
    skills: Option<Skills>,
    memory: Option<ShortTermMemory>,
    run_handle: Option<RunHandle>,
    #[cfg(feature = "ctxman")]
    context: Option<ManagedContext>,
}

impl AgentBuilder {
    pub fn new(llm: Arc<dyn Llm>) -> Self {
        AgentBuilder {
            llm,
            tools: ToolRegistry::new(),
            system: None,
            strategy: Strategy::React,
            max_steps: 12,
            token_budget: 8000,
            parallel_tools: true,
            retry_backoff_ms: 500,
            verify_before_final: false,
            plan: None,
            long_term: None,
            skills: None,
            memory: None,
            run_handle: None,
            #[cfg(feature = "ctxman")]
            context: None,
        }
    }

    pub fn tools(mut self, tools: ToolRegistry) -> Self {
        self.tools = tools;
        self
    }
    pub fn system(mut self, system: &str) -> Self {
        self.system = Some(system.to_string());
        self
    }
    pub fn strategy(mut self, strategy: Strategy) -> Self {
        self.strategy = strategy;
        self
    }
    pub fn max_steps(mut self, n: usize) -> Self {
        self.max_steps = n;
        self
    }
    pub fn token_budget(mut self, n: usize) -> Self {
        self.token_budget = n;
        self
    }
    pub fn parallel_tools(mut self, on: bool) -> Self {
        self.parallel_tools = on;
        self
    }
    /// Basis-Wartezeit (ms) zwischen Stream-Retries (0 = kein Backoff, z. B. in Tests).
    pub fn retry_backoff_ms(mut self, ms: u64) -> Self {
        self.retry_backoff_ms = ms;
        self
    }
    /// Selbstverifikation vor der finalen Antwort: Nach write_file/edit_file ohne
    /// anschließenden run_shell-Check wird statt des Abschlusses einmalig
    /// [`VERIFY_NUDGE`] injiziert. Default: aus (Verhalten wie bisher).
    pub fn verify_before_final(mut self, on: bool) -> Self {
        self.verify_before_final = on;
        self
    }
    pub fn plan(mut self, plan: Plan) -> Self {
        self.plan = Some(plan);
        self
    }
    pub fn long_term(mut self, ltm: LongTermMemory) -> Self {
        self.long_term = Some(ltm);
        self
    }
    pub fn skills(mut self, skills: Skills) -> Self {
        self.skills = Some(skills);
        self
    }
    pub fn memory(mut self, memory: ShortTermMemory) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Setzt einen vorab erzeugten [`RunHandle`]. Nötig, wenn ein Tool (z. B. `task`)
    /// VOR dem Build registriert wird und denselben Lauf-Kontext lesen soll wie der
    /// fertige Agent. Ohne Angabe wird ein frischer Handle erzeugt.
    pub fn run_handle(mut self, handle: RunHandle) -> Self {
        self.run_handle = Some(handle);
        self
    }

    /// Aktiviert ctxman als Context-Manager (Feature `ctxman`): registriert das
    /// `expand_context_ref`-Tool, setzt den System-Prompt als Static-Region und
    /// lässt den Loop die Provider-Messages von ctxman rendern.
    #[cfg(feature = "ctxman")]
    pub fn managed_context(mut self, ctx: ManagedContext) -> Self {
        self.context = Some(ctx);
        self
    }

    pub fn build(mut self) -> Agent {
        // Optionaler Plan / Langzeitgedächtnis / Skills als Tools einklinken.
        if let Some(plan) = &self.plan {
            plan.register_tool(&mut self.tools);
        }
        if let Some(ltm) = &self.long_term {
            ltm.register_tools(&mut self.tools);
        }
        if let Some(skills) = &self.skills {
            skills.register(&mut self.tools);
        }
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = &self.context {
            ctx.register_tool(&mut self.tools);
        }

        let system_prompt = Agent::build_system(self.system.as_deref(), self.strategy);
        // ManagedContext: der System-Prompt IST die Static-Region (Epoch-Bump nur,
        // wenn er sich gegenüber einem geladenen Snapshot geändert hat).
        #[cfg(feature = "ctxman")]
        if let (Some(ctx), Some(sp)) = (&self.context, system_prompt.as_deref()) {
            let _ = ctx.set_system(sp);
        }
        let memory = match self.memory {
            None => ShortTermMemory::new(system_prompt.as_deref()),
            Some(mut mem) => {
                if let Some(sp) = system_prompt {
                    let has_system = mem
                        .messages
                        .iter()
                        .any(|m| m.get("role").and_then(Value::as_str) == Some("system"));
                    if !has_system {
                        mem.messages
                            .insert(0, json!({"role": "system", "content": sp}));
                    }
                }
                mem
            }
        };

        Agent {
            llm: self.llm,
            tools: self.tools,
            strategy: self.strategy,
            max_steps: self.max_steps,
            token_budget: self.token_budget,
            parallel_tools: self.parallel_tools,
            retry_backoff_ms: self.retry_backoff_ms,
            verify_before_final: self.verify_before_final,
            #[cfg(feature = "ctxman")]
            context: self.context,
            memory,
            turn_context: None,
            on_session_end: None,
            run: self.run_handle.unwrap_or_default(),
            traced_messages: 0,
            traced_tools: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinnt den String-Vertrag zwischen `llm.rs::describe_error` und
    /// [`retry_after_ms`]. Ohne diesen Test würde eine Umformulierung der
    /// Fehlermeldung den Retry stillschweigend auf den (viel zu kurzen)
    /// exponentiellen Backoff zurückfallen lassen.
    #[test]
    fn retry_after_wird_geparst() {
        // Exakt das Format aus `describe_error` bei einem Azure-429.
        let azure = "HTTP 429 (Rate-Limit), Retry-After: 30s: {\"error\":{\"code\":\
                     \"rate_limit_exceeded\"}}";
        assert_eq!(retry_after_ms(azure), Some(30_000));

        assert_eq!(retry_after_ms("… Retry-After: 1s: …"), Some(1_000));
        // Gebrochene Sekunden werden aufgerundet — lieber etwas zu lang warten.
        assert_eq!(retry_after_ms("… Retry-After: 0.5s: …"), Some(500));
        assert_eq!(retry_after_ms("… Retry-After: 2.5s: …"), Some(2_500));

        // Ohne Hinweis (oder mit unbrauchbarem) bleibt es beim Backoff.
        assert_eq!(
            retry_after_ms("HTTP 500 (Server-Fehler, transient): …"),
            None
        );
        assert_eq!(retry_after_ms("Netzwerkfehler: timeout"), None);
        assert_eq!(retry_after_ms("… Retry-After: 0s: …"), None);
        assert_eq!(retry_after_ms("… Retry-After: bald: …"), None);
    }

    /// Pinnt den zweiten String-Vertrag mit `llm.rs::describe_error`: das
    /// Statuspräfix, an dem [`wiederholbar`] endgültige Fehler erkennt.
    #[test]
    fn nur_endgueltige_http_fehler_sind_nicht_wiederholbar() {
        for endgueltig in [
            "HTTP 400: context_length_exceeded",
            "HTTP 401: invalid api key",
            "HTTP 404: model not found",
        ] {
            assert!(!wiederholbar(endgueltig), "{endgueltig}");
        }
        for transient in [
            "HTTP 429 (Rate-Limit), Retry-After: 30s: …",
            "HTTP 408: timeout",
            "HTTP 500 (Server-Fehler, transient): …",
            "HTTP 529 (Server-Fehler, transient): overloaded",
            "Netzwerkfehler: timeout",
            "irgendein Fehler einer fremden Llm-Implementierung",
        ] {
            assert!(wiederholbar(transient), "{transient}");
        }
    }

    /// Die prozessweite Sperre darf nur wachsen: meldet ein zweiter Agent ein
    /// kürzeres Fenster, verkürzt das die laufende Sperre nicht — sonst liefe die
    /// Herde vor Ablauf des längsten gemeldeten Fensters wieder los.
    ///
    /// Bewusst mit winzigen Werten: der Zähler ist prozessweit, eine lange Sperre
    /// hier würde die übrigen Tests ausbremsen.
    #[test]
    fn rate_limit_sperre_waechst_nur() {
        rate_limit_pause(50);
        let nach_50 = RATE_LIMIT_UNTIL_MS.load(Ordering::SeqCst);
        assert!(rate_limit_remaining().is_some_and(|d| d <= Duration::from_millis(50)));

        rate_limit_pause(1);
        assert_eq!(
            RATE_LIMIT_UNTIL_MS.load(Ordering::SeqCst),
            nach_50,
            "kürzeres Fenster hat die laufende Sperre verkürzt"
        );
    }

    /// Die Obergrenze muss über dem üblichen Azure-Fenster (30 s) liegen, sonst
    /// bricht der Retry genau den Fall ab, für den er gebaut wurde.
    #[test]
    fn obergrenze_deckt_das_uebliche_azure_fenster() {
        assert!(retry_after_ms("… Retry-After: 30s: …").unwrap() <= RETRY_AFTER_MAX_MS);
        assert!(retry_after_ms("… Retry-After: 300s: …").unwrap() > RETRY_AFTER_MAX_MS);
    }
}
