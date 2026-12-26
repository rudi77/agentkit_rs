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

mod bus_run;
mod open_stream;
mod pruefpflicht;
mod verlauf;

use crate::background::{render_finished, Background, Finished};
#[cfg(feature = "ctxman")]
use crate::context::ManagedContext;
use crate::events::*;
use crate::llm::{Chunk, ChunkStream, Llm, Message, MeteredReply, ModelUsage};
use crate::memory::{
    count_tokens_text, kuerze_mitte, kuerze_tool_call, tool_call_complete, unique_call_ids,
    ShortTermMemory, TRUNCATE_LIMIT,
};
use crate::planning::Plan;
use crate::skills::Skills;
use crate::tools::{track_call, Carrier, ShownImage, ToolRegistry};
use crate::LongTermMemory;
pub(crate) use bus_run::BusRun;
use open_stream::open_stream;
use pruefpflicht::Pruefpflicht;
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use verlauf::{Render, Verlauf};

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

/// Rückgabe eines abgebrochenen Laufs (Stop-Knopf). Die drei Sentinels sind
/// Vertrag: Frontends, agentkit-swarm und agentkit-work klassifizieren einen
/// Lauf an genau diesen Strings — der Wert ändert sich nie beiläufig.
pub(crate) const ABGEBROCHEN: &str = "(abgebrochen)";
/// Rückgabe eines Laufs, den ein Modell- oder Netzfehler beendet hat.
pub(crate) const KEINE_ANTWORT: &str = "(keine Antwort)";
/// Rückgabe eines Laufs, der sein Schrittbudget ohne finale Antwort aufgebraucht hat.
pub(crate) const MAX_STEPS_ERREICHT: &str = "(max_steps erreicht)";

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

/// The rate-limit gate of models without a [`Llm::rate_limit_key`]: until when
/// may nobody ask? Milliseconds since [`rate_limit_epoch`]; `0` = open.
static RATE_LIMIT_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// The rate-limit gate of one model, shared by everyone in the process who
/// talks to it.
///
/// Why shared and not per agent: sub-agents (`task`) and swarm members use the
/// same model and thus one quota. If each agent only waited for itself, the
/// others would keep hammering during its wait and keep the limit hot, a
/// thundering herd in which nobody gets through. Measured: three swarm members
/// or three sub-agents, each with its own retry, all ended with
/// "(keine Antwort)" and lost all the work they had already read.
///
/// Why per model and not per process: a fallback model has its own limit and
/// must not wait for the window of the overloaded one.
///
/// A registry here instead of a field on [`Llm`]: two instances for the same
/// model (an agent and its summary model) must find the same gate.
enum RateLimitGate {
    /// All models that name no key.
    Unnamed,
    Model(Arc<AtomicU64>),
}

/// By the hash of the key: an endpoint URL can carry credentials.
type Gates = HashMap<u64, Arc<AtomicU64>>;

impl RateLimitGate {
    fn of(key: Option<String>) -> Self {
        static GATES: Mutex<Option<Gates>> = Mutex::new(None);
        let Some(key) = key else {
            return RateLimitGate::Unnamed;
        };
        let mut gates = GATES.lock().unwrap_or_else(|e| e.into_inner());
        RateLimitGate::Model(Self::in_registry(
            gates.get_or_insert_with(HashMap::new),
            &key,
        ))
    }

    /// Drops the gates that no request holds and whose window is over.
    fn in_registry(gates: &mut Gates, key: &str) -> Arc<AtomicU64> {
        let now = rate_limit_epoch().elapsed().as_millis() as u64;
        gates.retain(|_, gate| Arc::get_mut(gate).is_none_or(|until| *until.get_mut() > now));
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        gates.entry(hash.finish()).or_default().clone()
    }

    fn until_ms(&self) -> &AtomicU64 {
        match self {
            RateLimitGate::Unnamed => &RATE_LIMIT_UNTIL_MS,
            RateLimitGate::Model(until) => until,
        }
    }

    /// The time left until the gate opens, `None` when it is open.
    fn remaining(&self) -> Option<Duration> {
        let until = self.until_ms().load(Ordering::SeqCst);
        if until == 0 {
            return None;
        }
        let now = rate_limit_epoch().elapsed().as_millis() as u64;
        (until > now).then(|| Duration::from_millis(until - now))
    }

    /// Closes the gate for `ms` milliseconds. `fetch_max`, so a shorter window
    /// does not shorten a longer one that is running.
    fn pause(&self, ms: u64) {
        let until = rate_limit_epoch().elapsed().as_millis() as u64 + ms;
        self.until_ms().fetch_max(until, Ordering::SeqCst);
    }
}

fn rate_limit_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

#[cfg(test)]
fn rate_limit_remaining() -> Option<Duration> {
    RateLimitGate::Unnamed.remaining()
}

#[cfg(test)]
fn rate_limit_pause(ms: u64) {
    RateLimitGate::Unnamed.pause(ms);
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
    // A stop pressed during the last step must not start another request.
    !stopped(cancel)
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
/// falsch. The same holds for a redirect (3xx), which is never followed. Gelesen wird das `"HTTP <code>"`, mit dem `llm.rs::describe_error`
/// jede Status-Antwort beginnt — derselbe String-Vertrag wie bei
/// [`retry_after_ms`], aus demselben Grund. Alles ohne dieses Präfix
/// (Netzfehler, fremde `Llm`-Implementierungen) gilt wie bisher als transient.
fn wiederholbar(error: &str) -> bool {
    let code = error
        .strip_prefix("HTTP ")
        .and_then(|rest| rest.get(..3))
        .and_then(|c| c.parse::<u16>().ok());
    !matches!(code, Some(c) if (300..500).contains(&c) && c != 408 && c != 429)
}

/// Match status codes and provider error kinds, never a word in the request
/// or in the free-form explanation of an unrelated failure.
fn overloaded(error: &str) -> bool {
    if let Some(status) = error.strip_prefix("HTTP ") {
        return matches!(status.split([' ', ':', ',']).next(), Some("429" | "529"));
    }
    let kind = error
        .strip_prefix("Fehler im Stream (")
        .or_else(|| error.strip_prefix("Anthropic-Fehler ("))
        .and_then(|s| s.split_once("): "))
        .map_or(error, |(kind, _)| kind);
    crate::llm::overload_kind(kind)
}

/// Did the connection itself fail (no HTTP spoken)?
///
/// Reads the `"Netzwerkfehler"` prefix that `llm.rs::describe_transport` puts
/// on every error without an HTTP status (connect, DNS, timeout) - the same
/// string contract as [`wiederholbar`] and [`retry_after_ms`]. Foreign `Llm`
/// implementations without that prefix keep the old behavior.
fn is_connect_error(error: &str) -> bool {
    error.starts_with("Netzwerkfehler")
}

/// Upper bound for a single pause after a connect error: the growing gap
/// should bridge an outage, not oversleep its end by minutes.
const CONNECT_PAUSE_MAX: Duration = Duration::from_secs(30);

/// Default base pause between retries; doubles per attempt. The agent's
/// [`Agent::retry_backoff_ms`] starts here, and the providers' non-streaming
/// `complete()` uses it as is (see `retry_request_to`).
pub(crate) const DEFAULT_RETRY_BACKOFF_MS: u64 = 500;

/// Sends one non-streaming provider request with the retry rules of the stream
/// path: at most three attempts, only errors [`wiederholbar`] accepts, the
/// provider's `Retry-After` over the doubled `backoff_ms`, and the rate-limit gate
/// of the model (`key`, see [`Llm::rate_limit_key`]) before every attempt. The gate is checked again after each
/// pause: another agent may have received a `Retry-After` meanwhile. A
/// `Retry-After` this request reports also locks all others on that model, as in
/// [`Agent::stream_with_retry`].
///
/// Why in the provider and not in the callers: compaction, fact extraction and
/// graph consolidation each make one `complete()` call and decide on their own
/// what a failure means (the loop pauses compaction after one). Retrying here,
/// below them, keeps one failed summary at three attempts instead of
/// multiplying attempts per layer. Two limits of that count: one attempt is one
/// `send` call, and a provider's `send` may issue its own fallback requests
/// inside it (after a matching 400 the OpenAI path repeats the request without
/// reasoning or over the Responses API), so three attempts can mean more HTTP
/// requests. And a context overflow after a failed
/// budget compaction triggers the loop's emergency compaction, which makes its
/// own summary call with its own three attempts.
///
/// `send` covers only opening the request: an error in a 200 body is final.
/// The stream path differs there: the loop retries a stream that breaks
/// mid-answer (`MAX_STREAM_ABRISSE`), because it can resend the whole request.
///
/// Unlike the stream path there is no stop button and no connect budget: the
/// callers block anyway and pass no [`Cancel`]. `backoff_ms == 0` = no waiting
/// at all, like `retry_backoff_ms == 0` (tests).
#[cfg(feature = "openai")]
pub(crate) fn retry_request_to<T>(
    key: Option<String>,
    backoff_ms: u64,
    mut send: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let gate = RateLimitGate::of(key);
    let mut last = String::new();
    for attempt in 0..3u32 {
        if backoff_ms > 0 {
            let mut wait = Duration::ZERO;
            if attempt > 0 {
                let backoff = backoff_ms.saturating_mul(1u64 << (attempt - 1));
                wait = match retry_after_ms(&last) {
                    // Beyond the cap further attempts are futile; no gate either.
                    Some(ms) if ms > RETRY_AFTER_MAX_MS => return Err(last),
                    Some(ms) => Duration::from_millis(ms.max(backoff)),
                    None => Duration::from_millis(backoff),
                };
            }
            if let Some(rest) = gate.remaining() {
                wait = wait.max(rest);
            }
            std::thread::sleep(wait);
            // Another agent may have closed the gate while this one slept.
            while let Some(rest) = gate.remaining() {
                std::thread::sleep(rest);
            }
        }
        match send() {
            Ok(value) => return Ok(value),
            Err(e) if !wiederholbar(&e) => return Err(e),
            Err(e) => {
                if let Some(ms) = retry_after_ms(&e).filter(|&ms| ms <= RETRY_AFTER_MAX_MS) {
                    gate.pause(ms);
                }
                last = e;
            }
        }
    }
    Err(last)
}

/// [`retry_request_to`] a model without a key.
#[cfg(all(test, feature = "openai"))]
fn retry_request<T>(backoff_ms: u64, send: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    retry_request_to(None, backoff_ms, send)
}

/// Does this error say the request was too big for the model's context window?
///
/// [`wiederholbar`] rightly refuses to retry it unchanged, but unlike a bad key
/// it can be fixed by shrinking the history. Same string contract as
/// [`wiederholbar`]: `llm.rs::describe_error` starts every status error with
/// `"HTTP <code>"` and keeps the start of the response body, and an error event
/// after the 200 starts with "Fehler im Stream (" or "Anthropic-Fehler (". The markers are the
/// ones the providers use: `context_length_exceeded` and "maximum context
/// length" (OpenAI, Azure), "context window" and "prompt is too long"
/// (Anthropic-style gateways). Anything else, including a foreign `Llm`
/// implementation with its own wording, is not recognised and ends the run as
/// before.
fn ist_kontext_ueberlauf(error: &str) -> bool {
    let refusals = [
        "HTTP 400",
        "HTTP 413",
        "Fehler im Stream (",
        "Anthropic-Fehler (",
    ];
    if !refusals.iter().any(|start| error.starts_with(start)) {
        return false;
    }
    let error = error.to_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "prompt is too long",
    ]
    .iter()
    .any(|marker| error.contains(marker))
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
    // Independent of the background lock, which is held while waiting for a helper.
    input: Mutex<RunInput>,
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

#[derive(Default)]
struct RunInput {
    cancel: Option<Cancel>,
    // None between runs and once the final step has taken its input.
    messages: Option<Vec<String>>,
}

impl RunInput {
    fn pending(&self) -> bool {
        self.messages.as_ref().is_some_and(|q| !q.is_empty())
    }
}

/// Ends a run that panicked. Its helpers in the background stop, as after any
/// other run. The bus is released: clones of the handle outlive the agent (in
/// its tools, in a frontend), and whoever reads the events of the run would
/// wait forever for the end of the stream.
struct EndOnPanic(RunHandle);

impl Drop for EndOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let background = self.0.inner.background.lock();
            background.unwrap_or_else(|e| e.into_inner()).stop();
            let mut bus = self.0.inner.bus.lock().unwrap_or_else(|e| e.into_inner());
            *bus = None;
        }
    }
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
        self.inner.input.lock().unwrap().cancel.clone()
    }

    fn set(&self, bus: Option<EventBus>, cancel: Option<Cancel>) {
        *self.inner.bus.lock().unwrap() = bus;
        self.inner.input.lock().unwrap().cancel = cancel;
    }

    /// Queue literal user text for this agent's next model step, in arrival
    /// order, after all current tool results. Helpers have their own handles.
    /// A successful enqueue can still be lost to cancellation or a model error.
    /// Returns an error for blank text, a full queue, or no remaining step.
    pub fn inject_user_message(&self, text: &str) -> Result<(), &'static str> {
        if text.trim().is_empty() {
            return Err("Enter a message first.");
        }
        let mut input = self.inner.input.lock().unwrap();
        if stopped(input.cancel.as_ref()) {
            return Err("The run was cancelled.");
        }
        let Some(messages) = input.messages.as_mut() else {
            return Err("No active run can accept a message.");
        };
        if messages.len() >= 64 {
            return Err("The current run's message queue is full.");
        }
        messages.push(text.to_owned());
        Ok(())
    }

    // Frontends open the queue before spawning the worker so that a second
    // prompt arriving immediately after the first cannot race worker startup.
    pub(crate) fn prepare_input(&self, cancel: Option<&Cancel>, steps: usize) {
        let mut input = self.inner.input.lock().unwrap();
        input.cancel = cancel.cloned();
        if steps == 0 {
            input.messages = None;
        } else {
            input.messages.get_or_insert_with(Vec::new);
        }
    }

    fn take_messages(&self, last_step: bool) -> Vec<String> {
        let mut input = self.inner.input.lock().unwrap();
        if last_step {
            input.messages.take().unwrap_or_default()
        } else {
            input
                .messages
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        }
    }

    // The final decision and closing the queue must be atomic with enqueue.
    fn finish_if_empty(&self) -> bool {
        let mut input = self.inner.input.lock().unwrap();
        if input.pending() {
            return false;
        }
        input.messages = None;
        true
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
    pub(crate) fn stop_background(&self) {
        self.inner.background.lock().unwrap().stop();
    }

    fn background_open(&self) -> bool {
        self.inner.background.lock().unwrap().has_open()
    }

    fn take_background(&self) -> Vec<Finished> {
        self.inner.background.lock().unwrap().take_finished()
    }

    /// User input can resume the loop while helpers are still working.
    fn wait_background(&self, cancel: Option<&Cancel>) -> Option<Vec<Finished>> {
        self.inner
            .background
            .lock()
            .unwrap()
            .wait_finished_until(cancel, || self.inner.input.lock().unwrap().pending())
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
        *self.inner.bus.lock().unwrap() = None;
        *self.inner.input.lock().unwrap() = RunInput::default();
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

/// Base label for a sub-agent, with whitespace normalized and the task
/// shortened to 24 characters. The event bus disambiguates collisions.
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

/// Receives the original text of each task passed to [`crate::run_with_strategy`]
/// and each delivered user correction. Optional context (such as graph recall)
/// prefixes that message, keeping the cached system prompt stable.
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
    /// The history. Replacing or editing it between runs is fine for the
    /// report of the context record (it recounts at the start of each run);
    /// to make the next record send the whole history again, use
    /// [`Agent::adopt_history`].
    pub memory: ShortTermMemory,
    /// Basis-Wartezeit (ms) zwischen Stream-Retries; verdoppelt sich pro Versuch
    /// (exponentieller Backoff gegen Rate-Limits/transiente Netzfehler). Tests
    /// setzen 0, damit Fehlerpfade nicht künstlich langsam werden.
    pub retry_backoff_ms: u64,
    /// How long a single model call keeps retrying while the connection itself
    /// fails (no HTTP status, e.g. a VPN switch). `Duration::ZERO` (default) =
    /// off: a connect failure is then retried like any other transient error,
    /// three attempts in total. Needs `retry_backoff_ms > 0`, like every wait.
    pub connect_retry_budget: Duration,
    /// Ask for verification after writes, up to three times per run.
    /// No reminder is sent on the final step. See [`MAX_VERIFY_NUDGES`].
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
    /// For frontends that run the turns themselves (ACP): a turn whose agents
    /// together report more tokens than this is stopped. The core does not
    /// read it.
    pub turn_token_limit: Option<u64>,
    /// The `user_prompt` and `stop` hooks of this agent's turns, run by
    /// [`crate::run_with_strategy`]. `None` = none; [`crate::build_coding_agent`]
    /// sets them when a hook file is loaded. Sub-agents, swarm members and
    /// work items keep `None`: they have no turns of a user.
    pub hooks: Option<crate::hooks::WorkspaceHooks>,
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
    /// Token counts of the first `tallied_messages` messages, for the report
    /// in the context record without ctxman. Starts over at the start of every
    /// run and whenever the record sends the whole history again.
    traced_tally: crate::app::HistoryTally,
    /// How many messages `traced_tally` holds.
    tallied_messages: usize,
    /// The agent's own `complete()` calls (compaction of `memory`) that are
    /// not on the bus yet, each with its usage if the provider reported one;
    /// see [`Agent::report_complete_calls`].
    complete_calls: Vec<Option<ModelUsage>>,
    pub(crate) prompt_images: crate::PromptImages,
    tool_images: crate::images::ToolImages,
}

/// The record of a step that ends before its model call was sent.
fn model_call_skipped(step: usize) -> AgentEvent {
    AgentEvent::structured(MODEL_CALL_SKIPPED, json!({ "step": step }), -1, "")
}

/// Wraps the model for a compaction of `memory` and records every
/// `complete()` call made through it with its usage, so the agent can emit it
/// as `model_call` and `token_usage`. Streams pass through: their usage
/// already arrives in chunks.
struct UsageMeter<'a> {
    llm: &'a dyn Llm,
    seen: Mutex<Vec<Option<ModelUsage>>>,
}

impl<'a> UsageMeter<'a> {
    fn new(llm: &'a dyn Llm) -> Self {
        UsageMeter {
            llm,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn into_calls(self) -> Vec<Option<ModelUsage>> {
        self.seen.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

impl Llm for UsageMeter<'_> {
    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.complete_with_usage(messages, tools).0
    }

    fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
        let (reply, usage) = crate::llm::complete_labelled(self.llm, messages, tools);
        let count = usage.as_ref().map(|(_, count)| *count);
        // Also for a failed reply: the provider billed it.
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(usage);
        (reply, count)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        self.llm.stream(messages, tools)
    }

    fn label_override(&self) -> Option<String> {
        self.llm.label_override()
    }

    fn cache_identity(&self) -> Option<String> {
        self.llm.cache_identity()
    }

    fn rate_limit_key(&self) -> Option<String> {
        self.llm.rate_limit_key()
    }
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

    /// Attach images to the first task in this turn, including subsequent
    /// model requests and strategy phases. Only text enters saved history.
    pub fn with_prompt_images<T>(
        &mut self,
        images: crate::PromptImages,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.prompt_images, images);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self)));
        self.prompt_images = previous;
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    pub(crate) fn with_turn_context<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        match self.turn_context.as_ref().and_then(|context| context(text)) {
            Some(prefix) => format!("{prefix}\n\n{text}").into(),
            None => text.into(),
        }
    }

    /// Übernimmt einen geladenen Verlauf (`--session`) als neuen Zustand.
    ///
    /// Nicht einfach `agent.memory = …`: mit aktivem ctxman ist `memory` nur
    /// der Spiegel, und ein frischer `--ctx`-Zustand kennt den geladenen
    /// Verlauf noch nicht — das Modell begänne bei null, obwohl das Frontend
    /// die Historie anzeigt. Hier wird beides zusammen gesetzt, damit Spiegel
    /// und Kontext nicht auseinanderlaufen. A context resumed from a snapshot
    /// of exactly this history stays as it is; one of another history is
    /// rebuilt ([`crate::ManagedContext::replay`]).
    pub fn adopt_history(&mut self, memory: ShortTermMemory) {
        // A new history: the next context record sends all of it.
        self.traced_messages = 0;
        self.verlauf().uebernehmen(memory);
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
        // Eigener Griff aufs Modell: die Sicht auf den Verlauf borgt `self` ganz.
        let llm = Arc::clone(&self.llm);
        let meter = UsageMeter::new(llm.as_ref());
        let compacted = self.verlauf().verdichten_jetzt(&meter, hint);
        // No event sink here: the next run emits it (see `complete_calls`).
        self.complete_calls.extend(meter.into_calls());
        if compacted {
            self.tools.context_reset();
            // Only unmanaged compaction rewrites the history. With ctxman
            // the next record can still send just the new messages.
            if !self.context_managed() {
                self.traced_messages = 0;
            }
        }
        compacted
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

    /// Vergisst die Unterhaltung (`/reset`): Kurzzeitgedächtnis leer, der
    /// System-Prompt bleibt — und mit aktivem ctxman dessen Kontext ebenso.
    ///
    /// Hier und nicht in jedem Frontend, aus demselben Grund wie
    /// [`Agent::rewind_to_turn`]: nur `Agent` kennt beide Seiten. Ein Reset
    /// allein auf `memory` ließe das Modell den ganzen alten Verlauf weiter
    /// sehen.
    pub fn reset_conversation(&mut self) -> Result<(), String> {
        self.traced_messages = 0;
        self.tools.context_reset();
        self.verlauf().zuruecksetzen()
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
                self.tools.context_reset();
                if self.verlauf().neu_aufbauen().is_err() {
                    return RewindOutcome::ContextManaged;
                }
                RewindOutcome::Done(entfernt)
            }
            None => RewindOutcome::NoSuchTurn,
        }
    }

    /// Die Historie als eine Fassade über `memory` und — mit Feature `ctxman`
    /// — den verwalteten Kontext (siehe [`verlauf`]). Jedes Schreiben in den
    /// Verlauf geht hierüber, damit keine der beiden Senken vergessen wird.
    fn verlauf(&mut self) -> Verlauf<'_> {
        Verlauf {
            memory: &mut self.memory,
            #[cfg(feature = "ctxman")]
            context: self.context.as_ref(),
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
            self.verlauf()
                .add_user(&render_finished(&f.id, &f.kind, &result));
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

    /// Beendet den Lauf wegen des Stop-Knopfs: schließt die `offen`en
    /// Tool-Aufrufe mit einem Platzhalter ab, meldet CANCELLED mit `wo` und
    /// liefert [`ABGEBROCHEN`].
    ///
    /// Die eine Stelle, die das Abbruch-Ereignis baut. OB abgebrochen ist,
    /// entscheidet der Aufrufer — die Wartestelle etwa reagiert auf das Ende
    /// des Wartens, nicht auf die Flagge. Erst die Platzhalter, dann das
    /// Ereignis: wer beim CANCELLED den Verlauf ansieht, findet ihn schon
    /// geschlossen.
    fn abbrechen<F>(&mut self, wo: String, offen: &[Value], on_event: &mut F) -> String
    where
        F: FnMut(AgentEvent),
    {
        self.verlauf().aufrufe_abschliessen(offen);
        on_event(AgentEvent::new(
            CANCELLED,
            EventData::Cancelled { where_: wo },
        ));
        ABGEBROCHEN.to_string()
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
        self.drive(task, cancel, None, Instant::now(), on_event)
    }

    /// Gemeinsamer Kern. `bus` (falls vorhanden) wird neben dem Stop-Knopf in den
    /// geteilten [`RunHandle`] geschrieben, damit Tools wie `task` Sub-Agent-Events
    /// in denselben Strom leiten können.
    fn drive<F>(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        bus: Option<EventBus>,
        started: Instant,
        mut on_event: F,
    ) -> String
    where
        F: FnMut(AgentEvent),
    {
        let _end = EndOnPanic(self.run.clone());
        let result = self.drive_inner(task, cancel, bus, |ev| {
            on_event(if ev.etype == FINAL {
                ev.with_duration(started.elapsed())
            } else {
                ev
            })
        });
        self.run.inner.input.lock().unwrap().messages = None;
        // Usage of calls after the last step's report (e.g. fact extraction
        // after the final answer) still belongs to this run.
        self.report_complete_calls(&mut on_event);
        // Wer jetzt noch im Hintergrund läuft, wird nicht mehr gelesen — ein
        // regulär beendeter Lauf hat vorher auf alle gewartet, übrig bleiben nur
        // die eines Abbruchs, Fehlers oder erschöpften Budgets.
        self.run.stop_background();
        // Kontext-Snapshot NACH jedem Lauf sichern (auch nach Abbruch/Fehler) —
        // damit ein Neustart genau dort weitermacht.
        let _ = self.verlauf().speichern();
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
        self.run.set(bus, cancel.cloned());
        self.run.prepare_input(cancel, self.max_steps);
        self.run.reset_background();
        // `memory` is a public field: between runs anyone may have rewritten
        // it. One full count per run keeps the report of the context record
        // right; within the run the history only grows or is rewritten here.
        self.tallied_messages = 0;
        let mut pruefpflicht = Pruefpflicht::neu(self.verify_before_final, self.run.clone());
        pruefpflicht.roles = self.tools.verification.clone();

        let task = if task.is_empty() && !self.prompt_images.is_empty() {
            "[Image prompt]"
        } else {
            task
        };
        self.prompt_images.bind(task);
        self.tool_images.clear();
        self.verlauf().begin_run();
        self.verlauf().add_user(task);
        self.tools.user_turn_started();

        let mut abgeschnitten_nudged = false;
        let mut stand = Laufstand::neu(&self.tools);

        for step in 1..=self.max_steps {
            if stopped(cancel) {
                return self.abbrechen(format!("vor Schritt {step}"), &[], &mut on_event);
            }

            // Inzwischen fertige Hintergrund-Sub-Agenten einspielen — an der
            // Schrittgrenze, also nach den `tool`-Nachrichten des letzten Zugs.
            if self.hintergrund_melden(self.run.take_background(), &mut on_event) {
                pruefpflicht.fremd_geaendert();
            }
            let messages = self.run.take_messages(step == self.max_steps);
            stand.new_user_messages = messages.len();
            for text in messages {
                if stopped(cancel) {
                    return self.abbrechen("during message delivery".into(), &[], &mut on_event);
                }
                // Check corrections on the worker, before recall or either history sees them.
                if let Some(Err(reason)) = self.hooks.as_ref().map(|h| h.user_prompt(&text, cancel))
                {
                    // A plan driver needs the flag to distinguish cancellation from quoted text.
                    if let Some(cancel) = cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    return self.abbrechen(reason, &[], &mut on_event);
                }
                let composed = self.with_turn_context(&text);
                self.verlauf().add_user(&composed);
                on_event(AgentEvent::structured(
                    USER_MESSAGE,
                    json!({"text": text}),
                    -1,
                    "",
                ));
            }
            if stopped(cancel) {
                return self.abbrechen("before the model step".into(), &[], &mut on_event);
            }

            // 1) Modell fragen. Ein Fehler beendet den Lauf (das ERROR ist schon
            //    gemeldet); die Antwort steht danach bereits im Verlauf.
            let ModellAntwort {
                content,
                tool_calls,
                truncated,
                abgebrochen,
            } = match self.modell_zug(task, step, cancel, &mut stand, &mut on_event) {
                Ok(antwort) => antwort,
                Err(ergebnis) => return ergebnis,
            };
            if abgebrochen {
                return self.abbrechen("mitten im Stream".to_string(), &tool_calls, &mut on_event);
            }

            // A tool-free answer is provisional while more input is pending.
            if tool_calls.is_empty() {
                // A waiting message cannot serve as the final answer when
                // there is no step left to process the background results.
                if self.run.background_open() && step == self.max_steps {
                    break;
                }
                if self.run.background_open() {
                    let Some(fertig) = self.run.wait_background(cancel) else {
                        return self.abbrechen(
                            "beim Warten auf Hintergrund-Sub-Agenten".to_string(),
                            &[],
                            &mut on_event,
                        );
                    };
                    if self.hintergrund_melden(fertig, &mut on_event) {
                        pruefpflicht.fremd_geaendert();
                    }
                    continue;
                }
                if self.run.inner.input.lock().unwrap().pending() {
                    continue;
                }
                if truncated && !abgeschnitten_nudged && step < self.max_steps {
                    abgeschnitten_nudged = true;
                    self.verlauf().add_user(ABGESCHNITTEN_NUDGE);
                    continue;
                }
                // Prüfpflicht (verify_before_final): nach Änderungen erst ein
                // Check, ohne jede Änderung erst eine Nachfrage — siehe
                // [`pruefpflicht`].
                if let Some(einwurf) = pruefpflicht.einwurf(step < self.max_steps) {
                    self.verlauf().add_user(einwurf);
                    continue;
                }
                if !self.run.finish_if_empty() {
                    continue;
                }
                let text = content.unwrap_or_default();
                on_event(AgentEvent::new(FINAL, EventData::Final(text.clone())));
                return text;
            }
            if stopped(cancel) {
                return self.abbrechen("vor Tool-Aufruf".to_string(), &tool_calls, &mut on_event);
            }

            // 3) Tools ausführen.
            let aufrufe = aufrufe_parsen(&tool_calls, truncated);
            self.tool_zug(&aufrufe, &mut stand, &mut pruefpflicht, &mut on_event);
        }

        let msg = MAX_STEPS_ERREICHT.to_string();
        on_event(AgentEvent::new(FINAL, EventData::Final(msg.clone())));
        msg
    }

    /// Harness: Kontext klein halten, bevor das Modell gefragt wird.
    ///
    /// Mit ManagedContext übernimmt ctxman das (Watermarks/GC beim Rendern) —
    /// die naive Compaction bleibt dann aus. Maßgeblich ist die Schätzung ODER
    /// die gemessene Größe, je nachdem, was größer ist: Zeichen/4 unterschätzt
    /// Code deutlich. Der Auftrag dieses Laufs bleibt dabei wörtlich erhalten.
    fn kontext_klein_halten(&mut self, task: &str, stand: &mut Laufstand) {
        let gemessen_verlauf = (stand.gemessen as usize).saturating_sub(stand.schema_tokens);
        if !self.context_managed()
            && self.memory.messages.len() >= stand.naechste_kompaktierung
            && self.memory.tokens().max(gemessen_verlauf) > self.token_budget
        {
            self.kompaktieren(task, stand);
        }
    }

    /// Emits every finished `complete()` call (compaction, fact extraction)
    /// as a [`MODEL_CALL`] record, so a consumer can count the calls of a
    /// provider that reports no usage. Reported usage follows as
    /// `token_usage`, the same event a stream emits, so totals and
    /// `--usage-file` count both.
    fn report_complete_calls<F: FnMut(AgentEvent)>(&mut self, on_event: &mut F) {
        let mut calls = std::mem::take(&mut self.complete_calls);
        calls.extend(self.verlauf().take_ctx_calls());
        for usage in calls {
            on_event(AgentEvent::structured(
                MODEL_CALL,
                json!({"usage_reported": usage.is_some()}),
                -1,
                "",
            ));
            if let Some(u) = usage {
                on_event(AgentEvent::token_usage(u));
            }
        }
    }

    /// One compaction attempt, shared by the budget check and the emergency
    /// path after a context overflow. `true` = the history was rewritten.
    fn kompaktieren(&mut self, task: &str, stand: &mut Laufstand) -> bool {
        let meter = UsageMeter::new(self.llm.as_ref());
        // Both normal and overflow compaction must keep every correction and
        // every tool result verbatim until the model has seen this step's
        // entire batch.
        let unseen = self.memory.unseen().unwrap_or(stand.new_user_messages);
        let keep = COMPACT_KEEP_LAST.max(unseen);
        let verdichtet = self
            .memory
            .compact_keeping_task(&meter, keep, None, Some(task));
        self.complete_calls.extend(meter.into_calls());
        if verdichtet {
            self.history_rewritten(stand);
        }
        // Also after a failure: a summary call that has just failed fails again
        // in the next step.
        stand.naechste_kompaktierung = self.memory.messages.len() + COMPACT_PAUSE;
        verdichtet
    }

    fn history_rewritten(&mut self, stand: &mut Laufstand) {
        stand.gemessen = 0;
        self.tools.context_reset();
        // The next context record has to send the whole history. The length
        // alone is not reliable: if the compacted history grows past its old
        // length before the next record, the viewer would append to the wrong
        // state.
        self.traced_messages = 0;
    }

    /// Der Modell-Zug eines Schritts: Kontext klein halten, STEP melden,
    /// rendern, das Modell fragen, die Antwort in den Verlauf schreiben.
    ///
    /// `Err` carries the final failure or cancellation sentinel after the
    /// corresponding event. A mid-stream cancellation returns `Ok` with
    /// `abgebrochen` set and the incomplete tool call already removed.
    fn modell_zug<F>(
        &mut self,
        task: &str,
        step: usize,
        cancel: Option<&Cancel>,
        stand: &mut Laufstand,
        on_event: &mut F,
    ) -> Result<ModellAntwort, String>
    where
        F: FnMut(AgentEvent),
    {
        self.kontext_klein_halten(task, stand);

        on_event(AgentEvent::new(STEP, EventData::Step { step }));

        // Provider-Messages: rendert ctxman (falls aktiv), sonst die rohe Historie.
        let ctx_messages: Option<Vec<Value>> = match self.verlauf().render() {
            Render::Roh => None,
            Render::Verwaltet(m) => Some(m),
            // Die GC kann gerade nichts mehr freigeben — typisch für Helfer
            // mit kleinem Budget, deren statischer Teil (System-Prompt,
            // Tool-Schemas) es schon fast füllt. Das Budget ist eine
            // selbst gesetzte Grenze, nicht das Fenster des Modells: dieser
            // Schritt fragt deshalb mit dem ungekürzten Verlauf, statt den
            // Lauf mit „(keine Antwort)" zu beenden. Ist auch der dem
            // Modell zu groß, meldet es das selbst.
            Render::UeberBudget(e) => {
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
            Render::Fehler(e) => {
                on_event(AgentEvent::new(
                    ERROR,
                    EventData::Error {
                        name: None,
                        error: format!("ctxman-Render fehlgeschlagen: {e}"),
                    },
                ));
                on_event(model_call_skipped(step));
                return Err(KEINE_ANTWORT.to_string());
            }
        };

        // Was die Kontextverwaltung beim Rendern entschieden hat (GC,
        // Watermark), und danach der Kontext, mit dem dieser Schritt das
        // Modell fragt. Erst NACH dem Render: der GC hat dann schon gewirkt,
        // der Datensatz zeigt also genau den Stand, den das Modell sieht.
        let events = self.verlauf().take_ctx_events();
        if !events.is_empty() {
            on_event(AgentEvent::structured(
                CTX_EVENTS,
                json!({ "step": step, "events": events }),
                -1,
                "",
            ));
        }
        // Before this step's tools run: what the model saw, and what is gone.
        // A request with the raw history also shows what the managed context
        // dropped.
        let left = self.verlauf().take_left_carriers();
        if ctx_messages.is_some() {
            self.tools.step_started(&left);
        } else {
            self.tools.full_history_step_started(&left);
        }
        self.report_complete_calls(on_event);
        on_event(self.context_snapshot_event(-1, "", Some(step)));
        // A listener may press stop on that usage (`--token-limit`): then no
        // further billable request goes out.
        if stopped(cancel) {
            on_event(model_call_skipped(step));
            return Err(self.abbrechen("before the model call".into(), &[], on_event));
        }

        let request_messages: &[Value] = ctx_messages.as_deref().unwrap_or(&self.memory.messages);
        let mut stream = StepStream::new(&self.llm);
        let mut antwort = self.modell_fragen(&mut stream, request_messages, cancel, on_event);
        // The model refused the request as too big: compact once,
        // ignoring the pause and the budget check, and ask again. Not with
        // ctxman: its GC owns the size of the history, and `request_messages`
        // is then not `self.memory.messages`. Not after the first text of
        // an answer: the user has read it already. The compaction keeps
        // the results of the last step; if they are too big themselves, they
        // are shortened in a second try.
        for shorten in [false, true] {
            let ueberlauf = matches!(&antwort, Err((e, text))
                if text.as_deref().unwrap_or("").is_empty() && ist_kontext_ueberlauf(e));
            if !ueberlauf || self.context_managed() || stopped(cancel) {
                break;
            }
            if !shorten {
                if !self.kompaktieren(task, stand) {
                    continue;
                }
            } else if self.memory.shorten_last_results(self.token_budget) {
                self.history_rewritten(stand);
            } else {
                break;
            }
            self.report_complete_calls(on_event);
            // The summary is a blocking model call. Stop may have been pressed
            // while it was in flight, before the next request can be sent.
            if stopped(cancel) {
                return Err(self.abbrechen("during emergency compaction".into(), &[], on_event));
            }
            antwort = self.modell_fragen(&mut stream, &self.memory.messages, cancel, on_event);
        }
        // Within the step, so that the task is in the history only once and
        // corrections, the mode and the stop button keep their meaning. The
        // images of the prompt may be fine if the model opened others itself.
        for from_tools in [true, false] {
            let Err((e, None)) = &antwort else { break };
            if stopped(cancel) {
                break;
            }
            let dropped = if from_tools {
                self.tool_images.give_up(e)
            } else {
                self.prompt_images.give_up(e)
            };
            if !dropped {
                continue;
            }
            on_event(AgentEvent::structured(
                crate::events::IMAGES_DROPPED,
                json!({}),
                -1,
                "",
            ));
            let messages = ctx_messages.as_deref().unwrap_or(&self.memory.messages);
            antwort = self.modell_fragen(&mut stream, messages, cancel, on_event);
        }
        let antwort = match antwort {
            Ok(antwort) => antwort,
            Err((e, teiltext)) => {
                // Was der Nutzer schon gelesen hat, bleibt im Verlauf — als
                // Text, nie als Ergebnis: der Lauf endet trotzdem mit dem
                // Fehler. So kann die nächste Eingabe daran anknüpfen, statt
                // dass die Antwort spurlos fehlt.
                if let Some(text) = teiltext.filter(|t| !t.is_empty()) {
                    self.verlauf().add_assistant(Some(&text), &[]);
                }
                // Before the error: it ends the step for a consumer that
                // counts model calls while the run goes on.
                if !stream.sent {
                    on_event(model_call_skipped(step));
                }
                on_event(AgentEvent::new(
                    ERROR,
                    EventData::Error {
                        name: None,
                        error: self.event_error(&e).into_owned(),
                    },
                ));
                return Err(KEINE_ANTWORT.to_string());
            }
        };
        let Antwort {
            content,
            mut tool_calls,
            truncated,
            input_tokens,
        } = antwort;
        if let Some(n) = input_tokens {
            stand.gemessen = n;
        }
        // Ein Abbruch mitten im Stream lässt den letzten Tool-Aufruf mit
        // halben Argumenten zurück. Der gehört nicht in den Verlauf — der
        // bereits gestreamte Text dagegen schon.
        let abgebrochen = stopped(cancel);
        if abgebrochen {
            tool_calls.retain(tool_call_complete);
        }
        unique_call_ids(&mut tool_calls, &mut self.verlauf().call_ids());
        let gespeichert: Vec<Value> = tool_calls.iter().map(kuerze_tool_call).collect();
        self.verlauf()
            .add_assistant(content.as_deref(), &gespeichert);
        Ok(ModellAntwort {
            content,
            tool_calls,
            truncated,
            abgebrochen,
        })
    }

    /// The error for events, without provider details that could echo an image.
    fn event_error<'a>(&self, error: &'a str) -> std::borrow::Cow<'a, str> {
        self.tool_images
            .event_error(self.prompt_images.event_error(error))
    }

    /// Stream one answer. A setup failure has no partial text. A broken
    /// stream carries the text already shown, even when it is empty.
    /// Once any chunk arrives, all retries stay on that model for this step.
    fn modell_fragen<F>(
        &self,
        stream: &mut StepStream,
        messages: &[Value],
        cancel: Option<&Cancel>,
        on_event: &mut F,
    ) -> Result<Antwort, (String, Option<String>)>
    where
        F: FnMut(AgentEvent),
    {
        let messages = self
            .tool_images
            .request(self.prompt_images.request(messages));
        loop {
            let can_switch = !stream.started && stream.remaining.len() > 0;
            let versuch = self
                .stream_with_retry(
                    &stream.model,
                    can_switch,
                    &messages,
                    &mut stream.sent,
                    cancel,
                    on_event,
                )
                .map_err(|e| (e, None))
                .and_then(|s| {
                    let label = stream.label.as_deref();
                    consume_stream(label, s, &mut stream.started, || stopped(cancel), on_event)
                        .map_err(|(e, text)| (e, Some(text)))
                });
            match versuch {
                Ok(a) => return Ok(a),
                Err((e, teiltext)) => {
                    if !stream.started && overloaded(&e) && !stopped(cancel) {
                        if let Some((label, next)) = stream.remaining.next() {
                            stream.model = next.stream_snapshot().unwrap_or(next);
                            stream.label = Some(label.clone());
                            stream.disconnects = 0;
                            on_event(AgentEvent::structured(
                                MODEL_FALLBACK,
                                json!({"model": label}),
                                -1,
                                "",
                            ));
                            if stopped(cancel) {
                                return Err((e, teiltext));
                            }
                            continue;
                        }
                    }
                    let nochmal = teiltext.is_some()
                        && stream.disconnects < MAX_STREAM_ABRISSE
                        && !e.contains("refusal")
                        && !e.contains("content_filter")
                        // Sent unchanged, it would be too big again.
                        && !ist_kontext_ueberlauf(&e)
                        && warte_abbrechbar(
                            Duration::from_millis(
                                self.retry_backoff_ms
                                    .saturating_mul(1u64 << stream.disconnects),
                            ),
                            cancel,
                        );
                    if !nochmal {
                        return Err((e, teiltext));
                    }
                    stream.disconnects += 1;
                }
            }
        }
    }

    /// Der Tool-Zug eines Schritts: die Aufrufe melden, ausführen und ihre
    /// Ergebnisse in den Verlauf schreiben.
    ///
    /// Die Einwürfe zu Delegation und Wiederholung kommen erst NACH den
    /// Tool-Ergebnissen: die `tool`-Nachrichten müssen lückenlos auf ihren
    /// Assistant-Zug folgen, erst danach darf eine User-Nachricht kommen. Je
    /// einmal pro Lauf — ein wiederholter Einwurf wäre Nörgeln und würde selbst
    /// Kontext kosten.
    fn tool_zug<F>(
        &mut self,
        aufrufe: &[Aufruf],
        stand: &mut Laufstand,
        pruefpflicht: &mut Pruefpflicht,
        on_event: &mut F,
    ) where
        F: FnMut(AgentEvent),
    {
        for aufruf in aufrufe {
            on_event(
                AgentEvent::new(
                    TOOL_CALL,
                    EventData::ToolCall {
                        name: aufruf.name.clone(),
                        args: aufruf.args.clone(),
                    },
                )
                .with_call_id(aufruf.id.clone()),
            );
        }

        // Nicht ausgeführte Aufrufe (kaputte Argumente) zählen nicht.
        let ausgefuehrt = || {
            aufrufe
                .iter()
                .filter(|a| a.fehler.is_none())
                .map(|a| a.name.as_str())
        };
        let schrieb_selbst = pruefpflicht.vor_ausfuehrung(ausgefuehrt());
        // Nur `read_file` zählt: grep/glob liefern Treffer-Listen,
        // `read_file` schaufelt ganze Dateien in den Kontext — das war der
        // beobachtete Auslöser.
        stand.dateien_gelesen += ausgefuehrt().filter(|n| *n == "read_file").count();

        // Keep the original batch semantics for built-ins. When a custom
        // role is used, only a serial check after the last write counts.
        let roles = &pruefpflicht.roles;
        let custom = schrieb_selbst && ausgefuehrt().any(|name| roles.is_active_override(name));
        let checks_from = if !custom {
            0
        } else if self.parallel_tools {
            aufrufe.len()
        } else {
            aufrufe
                .iter()
                .rposition(|a| a.fehler.is_none() && pruefpflicht.is_write(&a.name))
                .map_or(0, |i| i + 1)
        };
        let results = self.execute_tools(aufrufe);
        pruefpflicht.nach_delegation(schrieb_selbst);
        let mut wiederholt = false;

        for (i, (aufruf, (result, err, duration, carrier, image))) in
            aufrufe.iter().zip(results).enumerate()
        {
            let Aufruf { id, name, args, .. } = aufruf;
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
            if i >= checks_from {
                pruefpflicht.werkzeug_ergebnis(name, args, &result);
            }
            wiederholt |= stand.wiederholung_zaehlen(name, args, &result);
            // Anfang UND Ende behalten: bei Test- und Build-Ausgaben steht das
            // Entscheidende am Schluss.
            let full = result;
            let result = kuerze_mitte(&full, TRUNCATE_LIMIT);
            // Text added behind a note (a hook's feedback) can push it into the
            // part that is left out.
            let carrier = carrier.and_then(|c| {
                if c.survives(&full, &result) {
                    return Some(c.id);
                }
                self.tools.carrier_cut(c.id);
                None
            });
            on_event(
                AgentEvent::new(
                    TOOL_RESULT,
                    EventData::ToolResult {
                        name: name.clone(),
                        result: result.clone(),
                    },
                )
                .with_call_id(id.clone())
                .with_duration(duration),
            );
            self.verlauf().add_tool_result(id, name, &result, carrier);
            if let Some(image) = image {
                self.tool_images.add(id, image);
            }
        }

        if stand.kann_delegieren
            && !stand.delegate_nudged
            && stand.dateien_gelesen >= DELEGATE_READ_THRESHOLD
        {
            stand.delegate_nudged = true;
            self.verlauf().add_user(DELEGATE_NUDGE);
        }
        if wiederholt && !stand.wiederholung_nudged {
            stand.wiederholung_nudged = true;
            self.verlauf().add_user(WIEDERHOLUNG_NUDGE);
        }
    }

    /// Return results in call order. Measure inside each worker because
    /// publishing waits for the entire batch, even for serial execution.
    fn execute_tools(&self, aufrufe: &[Aufruf]) -> Vec<ToolOutcome> {
        let tools = &self.tools;
        let cancel = self.run.cancel();
        // An order-sensitive tool in the batch makes the whole batch run in
        // call order (see `ToolRegistry::declare_sequential`).
        let parallel = self.parallel_tools
            && aufrufe.len() > 1
            && !aufrufe.iter().any(|a| tools.is_sequential(&a.name));
        let run_one = |aufruf: &Aufruf| {
            // Skipped calls still need a result for each call ID.
            if let Some(f) = &aufruf.fehler {
                return (f.clone(), None, Duration::ZERO, None, None);
            }
            if stopped(cancel.as_ref()) {
                return (
                    "ERROR: abgebrochen — nicht mehr ausgeführt.".to_string(),
                    None,
                    Duration::ZERO,
                    None,
                    None,
                );
            }
            let args = aufruf.args.clone();
            let call = || track_call(|| tools.call(&aufruf.name, args));
            let started = Instant::now();
            let (result, carrier, image) = if parallel {
                // Preserve the worker's elapsed time without exposing its
                // panic payload. Serial panics still unwind the caller.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(call))
                    .unwrap_or_else(|_| (Err("Tool panicked".into()), None, None))
            } else {
                call()
            };
            let elapsed = started.elapsed();
            match result {
                Ok(s) => (s, None, elapsed, carrier, image),
                Err(e) => (format!("ERROR: {e}"), Some(e), elapsed, carrier, image),
            }
        };

        if parallel {
            std::thread::scope(|scope| {
                let handles: Vec<_> = aufrufe
                    .iter()
                    .map(|aufruf| scope.spawn(|| run_one(aufruf)))
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect()
            })
        } else {
            aufrufe.iter().map(run_one).collect()
        }
    }

    /// Retry on transient errors while opening the stream - with exponential
    /// backoff (`retry_backoff_ms`, doubled per attempt) against rate limits (429)
    /// and short network blips. A provider `Retry-After` wins over it (see
    /// [`retry_after_ms`]). Waiting happens in small steps so the stop button
    /// works meanwhile. With `retry_backoff_ms > 0` the rate-limit gate of
    /// `model` is checked before every attempt and again after each pause, as in
    /// `retry_request_to`: another agent may have received a `Retry-After`
    /// meanwhile. `retry_backoff_ms == 0` skips all waiting, the gate included.
    ///
    /// With [`Agent::connect_retry_budget`] set, a connect error (see
    /// [`is_connect_error`]) does not count against the three attempts: it is
    /// retried with a growing gap (at most [`CONNECT_PAUSE_MAX`]) until the total
    /// time since the first such error is used up. Every pause reports a
    /// `structured` event with `kind` [`CONNECT_RETRY`].
    ///
    /// `sent` becomes `true` with the first request; a stop while waiting for
    /// the gate leaves it as it is.
    fn stream_with_retry<F: FnMut(AgentEvent)>(
        &self,
        model: &Arc<dyn Llm>,
        can_switch: bool,
        messages: &[Value],
        sent: &mut bool,
        cancel: Option<&Cancel>,
        on_event: &mut F,
    ) -> Result<ChunkStream, String> {
        let tools = self.tools.schemas();
        let gate = RateLimitGate::of(model.rate_limit_key());
        let mut last = "stream fehlgeschlagen".to_string();
        // Attempts used up by a reply from the provider (or a foreign error);
        // connect errors do not count here while the connect budget is on.
        let mut attempt = 0u32;
        let mut outage_since: Option<Instant> = None;
        let mut connect_failures = 0u32;
        while attempt < 3 {
            // `retry_backoff_ms == 0` still means "do not wait at all" - the tests
            // rely on it, and neither a `Retry-After` nor the shared gate
            // may undo it.
            if self.retry_backoff_ms > 0 {
                // A connect pause replaces the local backoff, but another agent
                // may have received a Retry-After while we were asleep.
                let after_connect = outage_since.filter(|_| is_connect_error(&last));
                let mut warten = Duration::ZERO;
                if attempt > 0 && after_connect.is_none() {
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
                // The model's gate counts before EVERY attempt, the first
                // included: if another agent just got a 429 from it, wait here
                // instead of joining in. The MAXIMUM, not the sum: both times
                // describe the same window.
                if let Some(rest) = gate.remaining() {
                    warten = warten.max(rest);
                }
                if let Some(since) = after_connect {
                    warten = warten.min(self.connect_retry_budget.saturating_sub(since.elapsed()));
                }
                if !warten.is_zero() && !warte_abbrechbar(warten, cancel) {
                    return Err(last);
                }
                // Another agent may have closed the gate while this one slept:
                // wait again while it is active, same stop button and connect
                // budget as the pause above.
                while let Some(mut rest) = gate.remaining() {
                    if let Some(since) = after_connect {
                        rest = rest.min(self.connect_retry_budget.saturating_sub(since.elapsed()));
                    }
                    if rest.is_zero() {
                        break;
                    }
                    if !warte_abbrechbar(rest, cancel) {
                        return Err(last);
                    }
                }
                // The last pause can use up the entire budget. Starting a new
                // connection here would add another full transport timeout.
                if after_connect.is_some_and(|since| since.elapsed() >= self.connect_retry_budget) {
                    return Err(last);
                }
            }
            *sent = true;
            match open_stream(model, messages, tools, cancel) {
                Ok(s) => return Ok(s),
                // Ein 401 oder 400 ist beim nächsten Versuch dasselbe — warten
                // verzögert nur die Fehlermeldung.
                Err(e) if !wiederholbar(&e) => return Err(e),
                Err(e) => {
                    // A window worth waiting for counts for ALL agents on this
                    // model, or the others would run into it right now.
                    if let Some(ms) = retry_after_ms(&e) {
                        if ms <= RETRY_AFTER_MAX_MS {
                            gate.pause(ms);
                        }
                    }
                    if can_switch && overloaded(&e) {
                        return Err(e);
                    }
                    last = e;
                    if !self.connect_retry_budget.is_zero()
                        && self.retry_backoff_ms > 0
                        && is_connect_error(&last)
                    {
                        let since = *outage_since.get_or_insert_with(Instant::now);
                        connect_failures += 1;
                        let remaining = self.connect_retry_budget.saturating_sub(since.elapsed());
                        if remaining.is_zero() {
                            return Err(last);
                        }
                        let growing = self
                            .retry_backoff_ms
                            .saturating_mul(1u64 << (connect_failures - 1).min(10));
                        let pause = Duration::from_millis(growing)
                            .min(CONNECT_PAUSE_MAX)
                            .min(remaining);
                        on_event(AgentEvent::structured(
                            CONNECT_RETRY,
                            json!({
                                "failures": connect_failures,
                                "wait_ms": pause.as_millis() as u64,
                                "elapsed_ms": since.elapsed().as_millis() as u64,
                                "budget_ms": self.connect_retry_budget.as_millis() as u64,
                                "error": self.event_error(&last),
                            }),
                            -1,
                            "",
                        ));
                        if !warte_abbrechbar(pause, cancel) {
                            return Err(last);
                        }
                        continue;
                    }
                    attempt += 1;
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

    /// Publish this run under `source`, ending with a context snapshot and
    /// `done` even on cancellation or model failure. A traced bus also receives
    /// a configuration record at the start and an outcome before `done`.
    pub fn run_on_bus(
        &mut self,
        task: &str,
        bus: &EventBus,
        task_id: i64,
        cancel: Option<&Cancel>,
        source: &str,
    ) -> String {
        let strategy = crate::RunStrategy::Direct(self.strategy);
        BusRun::start(self, bus, task_id, source, strategy).drive(self, task, cancel)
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
        // Without ctxman the report counts only the messages that are new
        // since the previous record of this run; the older ones are in the
        // tally. With ctxman the report comes from its segments instead.
        if !self.context_managed() {
            if ab == 0 || self.tallied_messages > gesamt {
                self.tallied_messages = 0;
            }
            if self.tallied_messages == 0 {
                self.traced_tally = Default::default();
            }
            self.traced_tally
                .add(&self.memory.messages[self.tallied_messages..]);
            self.tallied_messages = gesamt;
        }
        let mut payload = json!({
            "messages_from": ab,
            "messages_total": gesamt,
            "messages": &self.memory.messages[ab..],
            "report": crate::app::context_report_counted(self, &self.traced_tally),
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
        if let Some(details) = self.verlauf().segment_details() {
            payload["ctx"] = details;
        }
        AgentEvent::structured(CONTEXT_SNAPSHOT, payload, task_id, source)
    }

    /// Run this fresh agent for a `task` call and return its final answer.
    /// Without a bus, only the answer is visible and cancellation still works.
    /// With a bus, [`Agent::run_on_bus`] publishes all events for this
    /// invocation under one unique source, including the final snapshot.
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
                let source = bus.reserve_subagent_source(subagent_source(name, task));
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

/// Emergency compaction changes the prompt, but continues the same answer.
struct StepStream {
    model: Arc<dyn Llm>,
    /// Names the usage of `model`: the label of the router, or the one the
    /// fallback list gives. Fixed with the model, whatever `/model` does.
    label: Option<String>,
    remaining: std::vec::IntoIter<(String, Arc<dyn Llm>)>,
    started: bool,
    /// A request was handed to a model; otherwise the step is no model call.
    sent: bool,
    disconnects: u32,
}

impl StepStream {
    fn new(primary: &Arc<dyn Llm>) -> Self {
        let model = primary.stream_snapshot().unwrap_or_else(|| primary.clone());
        Self {
            remaining: model.stream_fallbacks().into_iter(),
            label: model.trace_label(),
            model,
            started: false,
            sent: false,
            disconnects: 0,
        }
    }
}

/// Was ein Lauf über seine Schritte hinweg mitführt. Jeder Lauf beginnt
/// frisch (`drive_inner`).
struct Laufstand {
    new_user_messages: usize,
    /// Vom Provider gemessene Prompt-Größe des letzten Calls (0 = unbekannt
    /// bzw. seit der letzten Kompaktierung nicht neu gemessen).
    gemessen: u64,
    /// Ab dieser Verlaufslänge darf wieder kompaktiert werden (siehe
    /// [`COMPACT_PAUSE`]); 0 = der erste Versuch ist immer frei.
    naechste_kompaktierung: usize,
    /// Größe der Tool-Schemas. Sie stecken in `gemessen`, lassen sich aber
    /// durch keine Kompaktierung verkleinern — sie werden abgezogen, sonst
    /// verdichtete ein Agent mit vielen (MCP-)Tools in jedem Schritt.
    schema_tokens: usize,
    /// Delegations-Einwurf: nur sinnvoll, wenn es auch ein `task`-Tool gibt.
    /// Kein eigener Schalter — die Registry weiß es bereits, und ein Sub-Agent
    /// (der `task` nie hat) soll den Einwurf nie sehen.
    kann_delegieren: bool,
    dateien_gelesen: usize,
    delegate_nudged: bool,
    /// Each (tool, arguments) pair tracks its last result hash and repeat count.
    wiederholungen: HashMap<(String, String), (u64, usize)>,
    wiederholung_nudged: bool,
}

/// Whether `task` still has the role that [`DELEGATE_NUDGE`] names;
/// `--agents-only` removes it. A tool without a list of roles counts as yes.
fn offers_explorer(tools: &ToolRegistry) -> bool {
    let mut schemas = tools.schemas().into_iter().flatten();
    let task = schemas.find(|s| s["function"]["name"] == "task");
    let roles = task.and_then(|t| {
        t["function"]["parameters"]["properties"]["subagent_type"]["enum"].as_array()
    });
    roles.is_none_or(|names| names.iter().any(|n| n == "explorer"))
}

impl Laufstand {
    fn neu(tools: &ToolRegistry) -> Self {
        Laufstand {
            new_user_messages: 0,
            gemessen: 0,
            naechste_kompaktierung: 0,
            schema_tokens: tools
                .schemas()
                .map(|s| count_tokens_text(&serde_json::to_string(s).unwrap_or_default()))
                .unwrap_or(0),
            kann_delegieren: tools.has("task") && offers_explorer(tools),
            dateien_gelesen: 0,
            delegate_nudged: false,
            wiederholungen: HashMap::new(),
            wiederholung_nudged: false,
        }
    }

    /// Returns `true` once the same call has produced the same result
    /// [`WIEDERHOLUNG_SCHWELLE`] times. Other calls leave this count alone.
    /// A different result for this call starts a new count at one.
    fn wiederholung_zaehlen(&mut self, name: &str, args: &Value, result: &str) -> bool {
        let hash = inhalt_hash(result);
        let zaehler = self
            .wiederholungen
            .entry((name.to_string(), args.to_string()))
            .or_insert((hash, 0));
        if zaehler.0 == hash {
            zaehler.1 += 1;
        } else {
            *zaehler = (hash, 1);
        }
        zaehler.1 >= WIEDERHOLUNG_SCHWELLE
    }
}

/// Result text, raw error, duration, what a carrier result carries (see
/// [`crate::tools::carrier_id`]) and the image shown with it.
type ToolOutcome = (
    String,
    Option<String>,
    Duration,
    Option<Carrier>,
    Option<ShownImage>,
);

/// Ein Tool-Aufruf des Modells, fertig zum Ausführen. Vom Tool-Call-Value
/// bleibt nur die id (für das Pairing mit der `tool`-Nachricht).
struct Aufruf {
    id: String,
    name: String,
    args: Value,
    /// Gesetzt bei kaputten Argumenten: der Aufruf wird nicht ausgeführt, das
    /// ist sein (weiches) Ergebnis.
    fehler: Option<String>,
}

/// Macht aus den tool_calls einer Antwort ausführbare [`Aufruf`]e.
/// `truncated`: die Antwort wurde an der Ausgabegrenze abgeschnitten — dann
/// sind kaputte Argumente die Folge davon und keine JSON-Schlamperei. The last
/// call without any arguments may have been cut before the first one.
fn aufrufe_parsen(tool_calls: &[Value], truncated: bool) -> Vec<Aufruf> {
    tool_calls
        .iter()
        .enumerate()
        .map(|(i, tc)| {
            let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
            let cut = truncated && i + 1 == tool_calls.len() && args_str == "{}";
            // Nicht still durch `{}` ersetzen: das Tool meldete dann ein
            // fehlendes Pflichtfeld, und das Modell suchte den Fehler an der
            // falschen Stelle.
            let (args, fehler) = match serde_json::from_str::<Value>(args_str) {
                Ok(v) if !cut => (v, None),
                Ok(_) => (json!({}), Some(ABGESCHNITTENER_AUFRUF.to_string())),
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
            Aufruf {
                id: tc["id"].as_str().unwrap_or("").to_string(),
                name: tc["function"]["name"].as_str().unwrap_or("").to_string(),
                args,
                fehler,
            }
        })
        .collect()
}

/// Ergebnis eines Modell-Zugs (siehe [`Agent::modell_zug`]); steht bereits im
/// Verlauf.
struct ModellAntwort {
    content: Option<String>,
    tool_calls: Vec<Value>,
    /// An der Ausgabegrenze abgeschnitten ([`Chunk::truncated`]).
    truncated: bool,
    /// Der Stop-Knopf war nach dem Stream gedrückt.
    abgebrochen: bool,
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

/// Emit thinking and answer deltas in stream order and assemble tool calls by index.
/// Only answer text contributes to the reply or to the partial text on error.
///
/// A broken stream returns the error and partial text so the caller can retry.
/// Incomplete calls must never run. A cooperative stop ends the stream normally.
fn consume_stream<F: FnMut(AgentEvent)>(
    label: Option<&str>,
    stream: ChunkStream,
    started: &mut bool,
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
    let mut last_usage = None;
    let mut error = None;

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
            Err(e) => {
                error = Some(e);
                break;
            }
        };
        *started = true;
        truncated |= abgeschnitten;
        // Some servers repeat the running total in every chunk.
        last_usage = usage.or(last_usage);
        // Shown, never kept: the history holds only the answer. Providers
        // that must see their thinking again keep it in their adapter.
        if let Some(thinking) = delta.thinking.filter(|t| !t.is_empty()) {
            on_event(AgentEvent::new(
                THINKING_DELTA,
                EventData::thinking_delta(thinking),
            ));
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

    // The tokens of a stopped or broken call are paid for as well.
    if let Some(usage) = last_usage {
        on_event(AgentEvent::token_usage((label.map(str::to_string), usage)));
    }
    if let Some(e) = error {
        return Err((e, content));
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
        input_tokens: last_usage.map(|usage| usage.input_tokens),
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
    connect_retry_budget: Duration,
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
            retry_backoff_ms: DEFAULT_RETRY_BACKOFF_MS,
            connect_retry_budget: Duration::ZERO,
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
    /// Total time one model call may keep retrying a failing connection
    /// (see [`Agent::connect_retry_budget`]). Provider replies keep their own,
    /// shorter retry; `Duration::ZERO` (default) keeps today's behavior.
    pub fn connect_retry_budget(mut self, budget: Duration) -> Self {
        self.connect_retry_budget = budget;
        self
    }
    /// Prompt for verification after writes. Disabled by default.
    /// See [`ToolRegistry::declare_verification`] for custom tools.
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
            connect_retry_budget: self.connect_retry_budget,
            verify_before_final: self.verify_before_final,
            #[cfg(feature = "ctxman")]
            context: self.context,
            memory,
            turn_context: None,
            on_session_end: None,
            turn_token_limit: None,
            hooks: None,
            run: self.run_handle.unwrap_or_default(),
            traced_messages: 0,
            traced_tools: 0,
            traced_tally: Default::default(),
            tallied_messages: 0,
            complete_calls: Vec::new(),
            prompt_images: crate::PromptImages::default(),
            tool_images: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_input_resumes_the_parent_before_a_background_result() {
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![
            vec![Chunk::text("waiting")],
            vec![Chunk::text("updated")],
            vec![Chunk::text("done")],
        ]));
        let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
        let run = agent.run_handle();
        let (release, gate) = std::sync::mpsc::channel();
        let mut gate = Some(gate);
        agent.run_with_events("start", None, |ev| match ev.data {
            EventData::Step { step: 1 } => {
                let gate = gate.take().unwrap();
                run.spawn_background("helper", move |_| {
                    let _ = gate.recv_timeout(Duration::from_secs(5));
                    "helper result".into()
                });
            }
            EventData::TextDelta(text) if text == "waiting" => {
                run.inject_user_message("change course").unwrap();
            }
            EventData::Step { step: 2 } => release.send(()).unwrap(),
            _ => {}
        });
        let seen = llm.seen_messages.lock().unwrap();
        assert_eq!(seen[1].last().unwrap()["content"], "change course");
        assert!(seen[2].last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("helper result"));
    }

    /// Serializes the tests that close the process-wide rate-limit gate: run
    /// in parallel, one test's window disturbs the other's timing assertions.
    static GATE_TESTS: Mutex<()> = Mutex::new(());

    /// Held by a gate test. Waits for an open gate when taken and again when
    /// dropped, so a window closed by a helper thread late in one test does
    /// not reach the next one.
    struct GateTestGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    fn wait_for_open_gate() {
        while let Some(rest) = rate_limit_remaining() {
            std::thread::sleep(rest);
        }
    }

    impl Drop for GateTestGuard {
        fn drop(&mut self) {
            // Helper threads close the gate about 10 ms into a test; give a
            // late one a moment before waiting the window out.
            std::thread::sleep(Duration::from_millis(20));
            wait_for_open_gate();
        }
    }

    fn gate_tests_lock() -> GateTestGuard {
        let guard = GATE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        wait_for_open_gate();
        GateTestGuard(guard)
    }

    #[test]
    fn custom_tools_require_a_successful_check_after_a_write() {
        use crate::tools::VerificationRole;

        let mut tools = ToolRegistry::new();
        tools.add("patch", "", json!({}), |_| Ok("saved".into()));
        tools.add("lint", "", json!({}), |args| {
            if args["ok"] == true {
                Ok("clean".into())
            } else {
                Ok("ERROR: lint".into())
            }
        });
        tools.declare_verification("patch", VerificationRole::Write);
        tools.declare_verification("lint", VerificationRole::Check);
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![
            vec![Chunk::tool(0, "a", "patch", "{}")],
            vec![Chunk::tool(0, "b", "lint", "{}")],
            vec![Chunk::text("premature")],
            vec![Chunk::tool(0, "c", "lint", r#"{"ok":true}"#)],
            vec![Chunk::text("verified")],
        ]));
        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .verify_before_final(true)
            .build();
        assert_eq!(agent.run("fix"), "verified");
        let seen = llm.seen_messages.lock().unwrap();
        assert_eq!(seen[3].last().unwrap()["content"], VERIFY_NUDGE);
    }

    #[test]
    fn custom_roles_require_ordered_checks_but_builtin_batches_keep_their_defaults() {
        use crate::tools::VerificationRole;

        let mut tools = ToolRegistry::new();
        tools.add("patch", "", json!({}), |_| Ok("saved".into()));
        tools.add("write_file", "", json!({}), |_| Ok("saved".into()));
        tools.add("lint", "", json!({}), |_| Ok("clean".into()));
        tools.add("run_shell", "", json!({}), |_| Ok("exit=0\nok".into()));
        tools.declare_verification("patch", VerificationRole::Write);
        tools.declare_verification("lint", VerificationRole::Check);
        for (first, second, parallel, expected) in [
            ("lint", "patch", false, false),
            ("patch", "lint", false, true),
            ("patch", "lint", true, false),
            ("patch", "run_shell", true, false),
            ("write_file", "lint", true, false),
            // Registered but unused overrides must not change these batches.
            ("write_file", "run_shell", true, true),
            ("run_shell", "write_file", false, true),
        ] {
            let args = r#"{"command":"cargo test"}"#;
            let calls = vec![
                Chunk::tool(0, "a", first, args),
                Chunk::tool(1, "b", second, args),
            ];
            let turns = vec![calls, vec![Chunk::text("done")]];
            let llm = Arc::new(crate::testing::FakeLlm::new(turns));
            let mut agent = Agent::builder(llm)
                .tools(tools.clone())
                .parallel_tools(parallel)
                .build();
            agent.run("fix");
            assert_eq!(agent.run_handle().geprueft(), expected);
        }
    }

    #[test]
    fn blocked_shell_alias_cannot_verify_a_change() {
        let mut tools = ToolRegistry::new();
        tools.add("exec", "", json!({}), |_| Ok("exit=0\nok".into()));
        tools.declare_verification("exec", crate::tools::VerificationRole::Shell);
        let args = r#"{"command":"cargo test"}"#;
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![
            vec![Chunk::tool(0, "a", "exec", args)],
            vec![Chunk::text("done")],
        ]));
        let mut agent = Agent::builder(llm)
            .tools(tools.dry_run_blocking(|_| true))
            .build();
        agent.run("check");
        assert!(!agent.run_handle().geprueft());
    }

    #[test]
    fn sequential_tool_runs_its_batch_in_call_order() {
        use std::sync::Mutex;

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tools = ToolRegistry::new();
        let slow_order = order.clone();
        tools.add("slow", "", json!({}), move |_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            slow_order.lock().unwrap().push("slow");
            Ok("ok".into())
        });
        let fast_order = order.clone();
        tools.add("fast", "", json!({}), move |_| {
            fast_order.lock().unwrap().push("fast");
            Ok("ok".into())
        });
        for (sequential, expected) in [(false, ["fast", "slow"]), (true, ["slow", "fast"])] {
            let mut tools = tools.clone();
            if sequential {
                tools.declare_sequential("fast");
            }
            order.lock().unwrap().clear();
            let llm = Arc::new(crate::testing::FakeLlm::new(vec![
                vec![
                    Chunk::tool(0, "a", "slow", "{}"),
                    Chunk::tool(1, "b", "fast", "{}"),
                ],
                vec![Chunk::text("done")],
            ]));
            let mut agent = Agent::builder(llm)
                .tools(tools)
                .parallel_tools(true)
                .build();
            agent.run("go");
            assert_eq!(*order.lock().unwrap(), expected, "sequential={sequential}");
        }
    }

    #[test]
    fn parallel_tool_panic_preserves_call_ids_and_completes_the_run() {
        let mut tools = ToolRegistry::new();
        tools.add("broken", "", json!({}), |_| panic!("private details"));
        tools.add("healthy", "", json!({}), |_| Ok("ok".into()));
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![
            vec![
                Chunk::tool(0, "a", "broken", "{}"),
                Chunk::tool(1, "b", "healthy", "{}"),
            ],
            vec![Chunk::text("finished")],
        ]));
        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .parallel_tools(true)
            .build();
        let bus = EventBus::new();
        let events = bus.subscribe();
        assert_eq!(agent.run_on_bus("run", &bus, 1, None, ""), "finished");

        let events: Vec<_> = events
            .try_iter()
            .filter(|ev| matches!(ev.etype, ERROR | TOOL_RESULT | DONE))
            .map(|ev| (ev.etype, ev.call_id))
            .collect();
        assert_eq!(
            events,
            [
                (ERROR, "a".into()),
                (TOOL_RESULT, "a".into()),
                (TOOL_RESULT, "b".into()),
                (DONE, String::new()),
            ]
        );
        let seen = llm.seen_messages.lock().unwrap();
        let results: Vec<_> = seen[1].iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_call_id"], "a");
        assert_eq!(results[0]["content"], "ERROR: Tool panicked");
        assert_eq!(results[1]["tool_call_id"], "b");
        assert_eq!(results[1]["content"], "ok");
    }

    /// A clone of the run handle, as the tools keep it, does not hold the event
    /// stream open after a crash.
    #[test]
    fn a_panic_that_ends_the_run_ends_its_event_stream() {
        let mut tools = ToolRegistry::new();
        tools.add("broken", "", json!({}), |_| panic!("test"));
        let call = vec![Chunk::tool(0, "a", "broken", "{}")];
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![call]));
        let mut agent = Agent::builder(llm).tools(tools).build();
        let held = agent.run_handle();
        let bus = EventBus::new();
        let events = bus.subscribe();
        let worker = std::thread::spawn(move || agent.run_on_bus("run", &bus, 1, None, ""));
        assert!(worker.join().is_err());
        assert!(held.inner.background.lock().unwrap().is_stopped());
        loop {
            match events.try_recv() {
                Ok(_) => {}
                Err(end) => {
                    assert_eq!(end, std::sync::mpsc::TryRecvError::Disconnected);
                    break;
                }
            }
        }
    }

    #[test]
    fn parallel_tasks_with_the_same_prefix_keep_distinct_contexts() {
        let bus = EventBus::new();
        let events = bus.subscribe();
        let run = RunHandle::new();
        run.set(Some(bus), None);
        let mut tools = ToolRegistry::new();
        let replies = vec![vec![Chunk::text("ok")]; 4];
        crate::add_task_tool(
            &mut tools,
            crate::TaskToolConfig {
                run: run.clone(),
                llm: Arc::new(crate::testing::FakeLlm::new(replies)),
                coding: crate::CodingTools::new(".", false),
                roles: crate::builtin_roles(),
                mcp: Arc::new(crate::McpHub::empty()),
                dry_run: false,
                helper_ctx_budget: None,
            },
        );
        let tools = &tools;
        std::thread::scope(|scope| {
            for i in 0..4 {
                scope.spawn(move || {
                    let args = json!({
                        "prompt": format!("Read only the repository file {i}"),
                        "subagent_type": "explorer",
                        "run_in_background": i < 2,
                    });
                    tools.call("task", args).unwrap();
                });
            }
        });
        while run.background_open() {
            run.wait_background(None).unwrap();
        }

        let mut snapshots = HashMap::new();
        let mut completed = Vec::new();
        for event in events.try_iter() {
            assert!(event.source.starts_with("explorer:"));
            match event.data {
                EventData::Structured { kind, .. } if kind == CONTEXT_SNAPSHOT => {
                    *snapshots.entry(event.source).or_insert(0) += 1;
                }
                EventData::Done => completed.push(event.source),
                _ => {}
            }
        }
        assert_eq!(completed.len(), 4);
        for source in completed {
            // One model step and the final snapshot for each helper.
            assert_eq!(snapshots.remove(&source), Some(2));
        }
        assert!(snapshots.is_empty());
    }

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

    #[test]
    fn cancellation_during_emergency_compaction_stops_the_retry() {
        use crate::llm::Message;

        struct StopOnSummary(Cancel);

        impl Llm for StopOnSummary {
            fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
                self.0.store(true, Ordering::Relaxed);
                Ok(Message {
                    content: Some("summary".into()),
                    tool_calls: Vec::new(),
                })
            }

            fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
                assert!(!self.0.load(Ordering::Relaxed), "retried after stop");
                Err("HTTP 400: context_length_exceeded".into())
            }
        }

        let cancel = new_cancel();
        let mut agent = Agent::builder(Arc::new(StopOnSummary(cancel.clone())))
            .retry_backoff_ms(0)
            .build();
        for _ in 0..COMPACT_KEEP_LAST {
            agent.memory.add_user("previous");
        }
        let result = agent.run_with_events("next", Some(&cancel), |_| {});
        assert_eq!(result, ABGEBROCHEN);
    }

    /// The overflow detector reads the same `"HTTP <code>"` prefix as
    /// [`wiederholbar`], plus a marker from the kept start of the body.
    #[test]
    fn kontext_ueberlauf_wird_erkannt() {
        for ueberlauf in [
            "HTTP 400: {\"error\":{\"code\":\"context_length_exceeded\"}}",
            "HTTP 400: This model's maximum context length is 128000 tokens",
            "HTTP 400: prompt is too long: 250000 tokens > 200000 maximum",
            "HTTP 413: exceeds the context window",
        ] {
            assert!(ist_kontext_ueberlauf(ueberlauf), "{ueberlauf}");
        }
        for anderes in [
            "HTTP 400: unknown parameter 'foo'",
            "HTTP 401: context_length_exceeded",
            "HTTP 429 (Rate-Limit), Retry-After: 30s: context window",
            "Netzwerkfehler: context_length_exceeded",
        ] {
            assert!(!ist_kontext_ueberlauf(anderes), "{anderes}");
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
        let _gate = gate_tests_lock();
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

    /// Calls `retry_request` with scripted results and counts the attempts.
    #[cfg(feature = "openai")]
    fn scripted_request(backoff_ms: u64, results: &[&str]) -> (Result<String, String>, usize) {
        let mut attempts = 0;
        let result = retry_request(backoff_ms, || {
            let r = results[attempts];
            attempts += 1;
            match r.strip_prefix("ok:") {
                Some(value) => Ok(value.to_string()),
                None => Err(r.to_string()),
            }
        });
        (result, attempts)
    }

    /// Non-streaming requests use the stream path's retry classes: transient
    /// errors up to three attempts, a final 4xx at once.
    #[cfg(feature = "openai")]
    #[test]
    fn retry_request_retries_only_transient_errors() {
        let (result, attempts) =
            scripted_request(0, &["HTTP 503: busy", "Netzwerkfehler: reset", "ok:answer"]);
        assert_eq!((result.as_deref(), attempts), (Ok("answer"), 3));

        let (result, attempts) = scripted_request(0, &["HTTP 401: bad key", "ok:never"]);
        assert_eq!(
            (result.unwrap_err().as_str(), attempts),
            ("HTTP 401: bad key", 1)
        );

        let (result, attempts) =
            scripted_request(0, &["HTTP 500: a", "HTTP 502: b", "HTTP 503: c"]);
        assert_eq!((result.unwrap_err().as_str(), attempts), ("HTTP 503: c", 3));
    }

    /// A gate stays as long as a request holds it or its window runs.
    #[test]
    fn the_gate_registry_forgets_finished_models() {
        let mut gates = Gates::new();
        let held = RateLimitGate::in_registry(&mut gates, "held");
        let closed = RateLimitGate::Model(RateLimitGate::in_registry(&mut gates, "closed"));
        closed.pause(60_000);
        drop(closed);
        drop(RateLimitGate::in_registry(&mut gates, "done"));

        let again = RateLimitGate::in_registry(&mut gates, "held");
        assert!(Arc::ptr_eq(&held, &again));
        assert_eq!(gates.len(), 2);
        let closed = RateLimitGate::Model(RateLimitGate::in_registry(&mut gates, "closed"));
        assert!(closed.remaining().is_some());
    }

    /// The gate is shared both ways. Another (simulated) request closes it
    /// before the first attempt: this request waits. Another request closes it
    /// during this request's backoff: the check after the pause catches it.
    /// This request's own `Retry-After` closes it for the others. A window
    /// beyond the cap ends at once. Tiny windows: the gate is process-wide.
    #[cfg(feature = "openai")]
    #[test]
    fn retry_request_shares_the_rate_limit_gate() {
        let _gate = gate_tests_lock();
        // Closed by someone else before the first attempt.
        rate_limit_pause(60);
        let start = Instant::now();
        let (result, attempts) = scripted_request(1, &["ok:answer"]);
        assert_eq!((result.as_deref(), attempts), (Ok("answer"), 1));
        assert!(
            start.elapsed() >= Duration::from_millis(55),
            "{:?}",
            start.elapsed()
        );

        // Closed by someone else while this request sleeps its 150 ms backoff.
        // The long backoff leaves the helper thread room to be scheduled late.
        let mut sent: Vec<Instant> = Vec::new();
        let result = retry_request(150, || {
            sent.push(Instant::now());
            if sent.len() == 1 {
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(10));
                    rate_limit_pause(300);
                });
                Err("HTTP 503: busy".to_string())
            } else {
                Ok("answer".to_string())
            }
        });
        assert_eq!(result.as_deref(), Ok("answer"));
        let gap = sent[1] - sent[0];
        assert!(gap >= Duration::from_millis(250), "{gap:?}");

        // This request's own Retry-After is seen by another thread.
        let seen = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            rate_limit_remaining().is_some()
        });
        let (result, attempts) = scripted_request(
            1,
            &[
                "HTTP 429 (Rate-Limit), Retry-After: 0.08s: slow down",
                "ok:answer",
            ],
        );
        assert_eq!((result.as_deref(), attempts), (Ok("answer"), 2));
        assert!(seen.join().unwrap(), "gate not visible to other requests");

        let (result, attempts) = scripted_request(
            1,
            &["HTTP 429 (Rate-Limit), Retry-After: 300s: x", "ok:never"],
        );
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    /// A stop pressed during the last sleep step of a wait still counts: the
    /// caller must not start another provider request afterwards.
    #[test]
    fn a_stop_during_the_last_wait_step_is_seen() {
        let cancel = new_cancel();
        let setter = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                cancel.store(true, Ordering::Relaxed);
            })
        };
        // One 40 ms step: the stop arrives while it sleeps.
        assert!(!warte_abbrechbar(Duration::from_millis(40), Some(&cancel)));
        setter.join().unwrap();
    }

    /// The stream path re-checks the shared gate after its backoff, like
    /// `retry_request`: another agent closes the gate while this one sleeps its
    /// 150 ms backoff, so the second attempt waits for the gate instead of
    /// sending at once. Small window: the gate is process-wide.
    #[test]
    fn stream_with_retry_rechecks_the_gate_after_its_backoff() {
        let _gate = gate_tests_lock();
        use crate::llm::Message;

        struct GateDuringBackoff {
            sent: Mutex<Vec<Instant>>,
            inner: crate::testing::FakeLlm,
        }

        impl Llm for GateDuringBackoff {
            fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<Message, String> {
                self.inner.complete(m, t)
            }

            fn stream(&self, m: &[Value], t: Option<&[Value]>) -> Result<ChunkStream, String> {
                let mut sent = self.sent.lock().unwrap();
                sent.push(Instant::now());
                if sent.len() == 1 {
                    std::thread::spawn(|| {
                        std::thread::sleep(Duration::from_millis(10));
                        rate_limit_pause(300);
                    });
                    return Err("HTTP 503: busy".to_string());
                }
                self.inner.stream(m, t)
            }
        }

        let llm = Arc::new(GateDuringBackoff {
            sent: Mutex::new(Vec::new()),
            inner: crate::testing::FakeLlm::new(vec![vec![Chunk::text("answer")]]),
        });
        let mut agent = Agent::builder(llm.clone()).retry_backoff_ms(150).build();

        assert_eq!(agent.run("hi"), "answer");
        let sent = llm.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let gap = sent[1] - sent[0];
        assert!(gap >= Duration::from_millis(250), "{gap:?}");
    }
}
