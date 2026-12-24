//! Einen Auftrag antreiben: Worker-Thread, Ereignisschleife mit Spinner,
//! Token-Budget und Trace-Sink.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Instant;

use agentkit::strategy::{run_user_turn_with, TurnSource};
use agentkit::{new_cancel, Agent, AgentEvent, EventBus, EventData, TraceWriter, Usage, DONE};

use super::freigabe::{FREIGABE_LAEUFT, STDERR_ZEILE};
use super::pipe::book_run_usage;
use super::render::Renderer;
use super::terminal::eprintln;
use super::{Pal, CURRENT_CANCEL, INT_COUNT};

// ------------------------------------------------------------------ Ausführen

/// Treibt EINE Aufgabe auf einem Worker-Thread an und rendert die Events live. Gibt
/// `(Agent, finale Antwort, harter_Fehler)` zurück; `harter_Fehler` markiert einen
/// Modell-/Stream-Ausfall (ERROR-Event ohne Tool-Namen) für die Exit-Code-Abbildung.
///
/// Der Bus wandert per Move in den Worker — er darf NICHT im Aufrufer liegen
/// bleiben: die Subscriber-Sender hängen daran, und solange einer lebt, blockiert
/// `q.recv()` ewig. Panickt der Worker (z. B. ein Tool), fällt mit ihm der letzte
/// Sender, die Schleife endet, und der Lauf wird als Absturz gemeldet statt den
/// Prozess hängen zu lassen.
/// Wartezeichen auf stderr, solange der Agent noch nichts gemeldet hat.
///
/// Schreibt genau eine Zeile und räumt sie selbst wieder weg (`\r` + Leerzeichen),
/// damit nichts stehen bleibt, wenn der Trace loslegt. Auf stderr, weil der REPL
/// seine Ausgabe auf stdout schreibt — so kommen sich beide nicht ins Gehege.
/// Ohne Farbunterstützung (kein Terminal) bleibt der Spinner ganz aus.
struct Spinner {
    pal: Pal,
    frame: usize,
    sichtbar: bool,
}

impl Spinner {
    /// Wartezeit je Bild — auch die Auflösung, mit der auf Ereignisse gewartet wird.
    const INTERVAL: std::time::Duration = std::time::Duration::from_millis(120);
    const FRAMES: [&'static str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

    fn new(pal: Pal) -> Self {
        Spinner {
            pal,
            frame: 0,
            sichtbar: false,
        }
    }

    /// Aus, wenn stderr kein Terminal ist: in einer Datei oder Pipe wären die
    /// `\r`-Zeilen nur Müll.
    fn aktiv(&self) -> bool {
        std::io::stderr().is_terminal()
    }

    fn tick(&mut self) {
        if !self.aktiv() || FREIGABE_LAEUFT.load(Ordering::SeqCst) {
            return;
        }
        let _zeile = STDERR_ZEILE.lock().unwrap();
        // Zwischen der Prüfung oben und dem Lock kann `confirm_shell` die
        // Rückfrage begonnen haben — erneut prüfen, jetzt unter der Sperre.
        if FREIGABE_LAEUFT.load(Ordering::SeqCst) {
            return;
        }
        eprint!(
            "\r{}{} denkt nach …{}",
            self.pal.gray,
            Self::FRAMES[self.frame % Self::FRAMES.len()],
            self.pal.reset
        );
        let _ = std::io::stderr().flush();
        self.frame += 1;
        self.sichtbar = true;
    }

    fn clear(&mut self) {
        if !self.sichtbar {
            return;
        }
        if FREIGABE_LAEUFT.load(Ordering::SeqCst) {
            return;
        }
        let _zeile = STDERR_ZEILE.lock().unwrap();
        if FREIGABE_LAEUFT.load(Ordering::SeqCst) {
            return;
        }
        eprint!("\r{}\r", " ".repeat(20));
        let _ = std::io::stderr().flush();
        self.sichtbar = false;
    }
}

/// Hidden thinking must neither clear the spinner nor postpone its next
/// frame. The trace already receives every event directly from the bus.
fn next_display_event(
    events: &Receiver<AgentEvent>,
    stream_json: bool,
    deadline: Instant,
) -> Result<AgentEvent, RecvTimeoutError> {
    loop {
        let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
        if stream_json || event.etype != agentkit::THINKING_DELTA {
            return Ok(event);
        }
        // A busy queue can keep returning events even with a zero timeout.
        if Instant::now() >= deadline {
            return Err(RecvTimeoutError::Timeout);
        }
    }
}

/// Zählt dieses Event als HARTER Lauf-Fehler (Modell/Netz unerreichbar)?
///
/// Zwei Einschränkungen, beide nötig:
///
/// - **Nur der Orchestrator** (leere `source`) — genau wie beim `DONE` im Loop
///   darunter. Ein Schwarm-Mitglied oder Sub-Agent taggt seine Events mit seiner
///   ID; ein transienter 429 dort darf den ganzen Aufruf nicht kippen. Sonst
///   liefert [`classify_outcome`] Exit 2, BEVOR das (gültige) Ergebnis des
///   Orchestrators auf stdout geht — beobachtet bei einem Schwarm-Lauf, der per
///   Konsens abschloss und dessen Ergebnis trotzdem verworfen wurde.
/// - **Nur `name: None`** — das ist agentkits Abgrenzung von Modell-/Streamfehlern
///   gegen Tool-Fehler. Tool-Fehler sind weich, das Modell korrigiert sich selbst.
fn ist_harter_fehler(ev: &AgentEvent) -> bool {
    ev.source.is_empty() && matches!(&ev.data, EventData::Error { name: None, .. })
}

/// Der Trace-Sink dieses Prozesses. Den Kontext-Datensatz schreibt der Agent
/// selbst über den Bus ([`agentkit::CONTEXT_SNAPSHOT`]) — hier bleibt nur der
/// Schreiber, an dem der Bus hängt.
pub(super) struct TraceSink {
    pub(super) writer: Arc<TraceWriter>,
}

/// Öffnet den Trace-Sink für `--trace DIR`. Ein Fehler ist kein Abbruchgrund:
/// der Trace beobachtet nur, der Auftrag läuft auch ohne ihn.
pub(super) fn open_trace(dir: &str) -> Option<TraceSink> {
    match TraceWriter::create(Path::new(dir)) {
        Ok(w) => Some(TraceSink {
            writer: Arc::new(w),
        }),
        Err(e) => {
            eprintln!("[WARN] --trace nicht schreibbar ({dir}): {e}");
            None
        }
    }
}

/// Token-Budget eines Aufrufs (`--token-limit`). Geteilt, damit bei `--each`
/// alle parallelen Aufträge gegen DASSELBE Limit zählen.
pub(super) struct TokenBudget {
    limit: Option<u64>,
    pub(super) used: std::sync::atomic::AtomicU64,
}

impl TokenBudget {
    pub(super) fn new(limit: Option<u64>) -> Self {
        TokenBudget {
            limit,
            used: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Bucht Verbrauch; `true` genau bei dem Call, der das Limit überschreitet
    /// — gemeldet wird einmal, nicht bei jedem weiteren.
    fn book(&self, n: u64) -> bool {
        let vorher = self.used.fetch_add(n, Ordering::SeqCst);
        self.limit.is_some_and(|l| vorher <= l && vorher + n > l)
    }

    pub(super) fn exhausted(&self) -> bool {
        self.limit
            .is_some_and(|l| self.used.load(Ordering::SeqCst) > l)
    }
}

/// Runs on the worker once the prompt hooks accepted the prompt, before the
/// model is called.
pub(super) type OnAccepted = Box<dyn FnOnce() + Send>;

/// Publishes the last event of a run that panicked. The channel alone does not
/// end the display: a helper in the background may hold the bus open. As an
/// event it comes after everything the run itself has published.
struct DoneOnPanic(EventBus);

impl Drop for DoneOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.publish(AgentEvent::new(DONE, EventData::Done));
        }
    }
}

/// Run a live or cached turn. A rejected prompt returns its reason in `Err`.
/// `--each` supplies a shared cancel flag. Other runs install their own for Ctrl-C.
/// The last flag records any model fallback, including in a helper whose
/// output may have contributed to the answer.
///
/// No agent comes back when the run crashed: it is lost with the worker, and
/// with it the history. Whoever saves a session must leave the file alone then.
pub(super) fn run_task(
    agent: Agent,
    (task, images, on_accepted): (&str, agentkit::PromptImages, OnAccepted),
    renderer: &mut Renderer,
    trace: Option<&TraceSink>,
    source: TurnSource,
    budget: &TokenBudget,
    cancel: Option<&agentkit::Cancel>,
) -> (Option<Agent>, Result<String, String>, bool, Usage, bool) {
    // Der Mitschnitt hängt am BUS, nicht an dieser Schleife: so landen auch
    // Nachzügler eines Sub-Agenten im Trace, die nach dem Abschluss-DONE
    // kommen und die Anzeige hier nicht mehr sieht.
    let bus = match trace {
        Some(sink) => EventBus::with_trace(sink.writer.clone()),
        None => EventBus::new(),
    };
    let q = bus.subscribe();
    let eigener_knopf = cancel.is_none();
    let cancel = cancel.cloned().unwrap_or_else(new_cancel);
    if eigener_knopf {
        *CURRENT_CANCEL.lock().unwrap() = Some(cancel.clone());
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let task_owned = task.to_string();
    let cancel_worker = cancel.clone();
    let mut agent = agent;
    std::thread::spawn(move || {
        let _done = DoneOnPanic(bus.clone());
        let final_ = agent.with_prompt_images(images, |agent| {
            run_user_turn_with(
                agent,
                &task_owned,
                &bus,
                -1,
                Some(&cancel_worker),
                source,
                on_accepted,
            )
        });
        let _ = tx.send((agent, final_));
    });

    // Only the root DONE ends the display. Keep the spinner on the same
    // thread as the renderer so they never write over each other.
    let mut hard_error = false;
    let mut used_fallback = false;
    // Summe über ALLE Agenten dieses Auftrags (Sub-Agenten, Schwarm) — bezahlt
    // wird jeder Call, also zählt auch jeder gegen `--token-limit`.
    let mut usage = Usage::default();
    let mut spinner = Spinner::new(renderer.pal);
    loop {
        let ev = match next_display_event(
            &q,
            renderer.stream_json,
            Instant::now() + Spinner::INTERVAL,
        ) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => {
                if renderer.spinner {
                    spinner.tick();
                }
                continue;
            }
            Err(_) => break,
        };
        spinner.clear();
        if ev.etype == DONE && ev.source.is_empty() {
            break;
        }
        if ist_harter_fehler(&ev) {
            hard_error = true;
        }
        if matches!(&ev.data, EventData::Structured { kind, .. } if kind == agentkit::MODEL_FALLBACK)
        {
            used_fallback = true;
        }
        if let EventData::TokenUsage(u) = &ev.data {
            usage.add(u);
            book_run_usage(ev.model.as_deref(), u);
            // Der Stop-Knopf, nicht ein eigener Abbruchweg: der Lauf endet
            // kooperativ wie bei Ctrl-C und liefert "(abgebrochen)" (Exit 1).
            // Gemeldet wird nur beim Überschreiten, nicht bei jedem weiteren
            // Call eines noch auslaufenden Sub-Agenten.
            if budget.book(u.total()) {
                spinner.clear();
                eprintln!(
                    "[WARN] Token-Limit {} überschritten ({} Tokens) — Lauf wird abgebrochen.",
                    agentkit::fmt_tokens(budget.limit.unwrap_or(0) as usize),
                    agentkit::fmt_tokens(budget.used.load(Ordering::SeqCst) as usize)
                );
            }
            if budget.exhausted() {
                cancel.store(true, Ordering::SeqCst);
            }
        }
        // Unter derselben Sperre wie der Spinner: der Tool-Call wird publiziert,
        // BEVOR das Tool läuft — die `⏺ run_shell(…)`-Zeile landet also genau in
        // dem Moment hier, in dem `confirm_shell` im Worker-Thread schon fragt.
        // Ohne die Sperre schriebe sie über die Auswahlzeile der Rückfrage.
        let _zeile = STDERR_ZEILE.lock().unwrap();
        renderer.handle(&ev);
    }
    spinner.clear();
    // Kein Ergebnis heißt: der Worker ist gestorben (die Panik-Meldung steht schon
    // auf stderr). Als abgebrochenen Lauf melden -> Exit 1, nicht als API-Fehler.
    let (agent, final_) = match rx.recv() {
        Ok((agent, final_)) => (Some(agent), final_),
        Err(_) => {
            eprintln!("[ERROR] Der Agenten-Thread ist abgestürzt — Lauf abgebrochen.");
            (None, Ok("(abgebrochen)".to_string()))
        }
    };
    if eigener_knopf {
        *CURRENT_CANCEL.lock().unwrap() = None;
        // Zähler zurücksetzen: ein einzelnes Ctrl-C während des Laufs soll nach
        // Lauf-Ende nicht als "erstes von zwei" weiterzählen und den nächsten
        // Ctrl-C am Prompt sofort beenden lassen.
        INT_COUNT.store(0, Ordering::SeqCst);
    }
    (agent, final_, hard_error, usage, used_fallback)
}

/// Placeholder for the REPL while its agent works on the worker thread.
pub(super) fn build_dummy() -> Agent {
    Agent::builder(agentkit::demo::build_llm(true).0).build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_thinking_keeps_the_spinner_deadline_and_json_gets_every_delta() {
        let bus = EventBus::new();
        let terminal = bus.subscribe();
        let json = bus.subscribe();
        let thought = AgentEvent::new(
            agentkit::THINKING_DELTA,
            EventData::thinking_delta("hm".into()),
        );
        let answer = AgentEvent::new(agentkit::TEXT_DELTA, EventData::TextDelta("ok".into()));
        bus.publish(thought.clone());
        bus.publish(thought.clone());
        bus.publish(answer.clone());

        assert_eq!(
            next_display_event(&terminal, false, Instant::now()),
            Err(RecvTimeoutError::Timeout)
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        assert_eq!(
            next_display_event(&terminal, false, deadline),
            Ok(answer.clone())
        );
        for expected in [thought.clone(), thought, answer] {
            assert_eq!(next_display_event(&json, true, deadline), Ok(expected));
        }
    }

    /// Das gemeinsame Token-Budget meldet das Überschreiten genau einmal.
    #[test]
    fn token_budget_meldet_ueberschreiten_einmal() {
        let b = TokenBudget::new(Some(25));
        assert!(!b.book(15));
        assert!(!b.exhausted());
        assert!(b.book(15), "30 > 25 — jetzt");
        assert!(b.exhausted());
        assert!(!b.book(15), "nicht noch einmal");
        let ohne = TokenBudget::new(None);
        assert!(!ohne.book(1_000_000) && !ohne.exhausted());
    }

    /// Ein transienter Modellfehler in einem Schwarm-Mitglied oder Sub-Agenten
    /// darf den Lauf des Orchestrators nicht als API-Fehler abstempeln — sonst
    /// verwirft `classify_outcome` ein gültiges Ergebnis (Exit 2, leeres stdout).
    #[test]
    fn nur_orchestrator_fehler_zaehlen_als_harter_fehler() {
        let fehler = || EventData::Error {
            name: None,
            error: "HTTP 429 (Rate-Limit), Retry-After: 30s".to_string(),
        };

        // Orchestrator (leere source) -> harter Fehler.
        assert!(ist_harter_fehler(&AgentEvent::new(
            agentkit::ERROR,
            fehler()
        )));

        // Schwarm-Mitglied bzw. Sub-Agent -> NICHT.
        for quelle in ["architektur", "explorer:Suche die Tests"] {
            let ev = AgentEvent::with_meta(agentkit::ERROR, fehler(), 1, quelle.to_string());
            assert!(!ist_harter_fehler(&ev), "source '{quelle}' kippte den Lauf");
        }

        // Tool-Fehler sind weich, auch beim Orchestrator.
        let weich = AgentEvent::new(
            agentkit::ERROR,
            EventData::Error {
                name: Some("read_file".to_string()),
                error: "nicht gefunden".to_string(),
            },
        );
        assert!(!ist_harter_fehler(&weich));
    }
}
