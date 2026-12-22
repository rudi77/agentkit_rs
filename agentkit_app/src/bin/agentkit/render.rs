//! Darstellung auf dem Terminal: die Spur eines Laufs, die gestreamte Antwort
//! als Markdown und die Benachrichtigung nach langen Läufen.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use agentkit::{printable_text, render_steps, AgentEvent, EventData};

use super::pipe::out_line;
use super::terminal::{self, eprintln};
use super::Pal;

// ---------------------------------------------------------- Benachrichtigung

/// Meldet sich, wenn ein langer Auftrag fertig ist oder eine Freigabe wartet —
/// damit man nebenher etwas anderes tun kann.
///
/// Zwei Wege, beide ohne zusätzliche Abhängigkeit:
/// die Terminal-Glocke (`\x07`, funktioniert überall) und die OSC-9-Sequenz,
/// die moderne Terminals (Windows Terminal, iTerm2, WezTerm, Kitty) in eine
/// Desktop-Benachrichtigung übersetzen. Terminals, die OSC 9 nicht kennen,
/// verschlucken die Sequenz stillschweigend.
///
/// Geht auf **stderr**: stdout gehört im Pipe-Modus der Antwort. Und nur, wenn
/// stderr ein Terminal ist — in einer Logdatei wären Steuerzeichen nur Müll.
pub(super) fn notify(text: &str, an: bool) {
    if !an || !std::io::stderr().is_terminal() {
        return;
    }
    eprint!("\x07\x1b]9;{text}\x07");
    let _ = std::io::stderr().flush();
}

/// Ab wann ein Lauf als „lang" gilt und eine Meldung rechtfertigt. Darunter
/// steht der Mensch ohnehin davor, und ein Piepsen wäre nur lästig.
pub(super) const NOTIFY_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

// ------------------------------------------------------- Markdown im Terminal

/// Zeilenweise Markdown-Auszeichnung mit ANSI-Codes.
///
/// Warum zeilenweise und nicht als Block: der REPL streamt die Antwort Token
/// für Token: ein Block ließe sich erst am Ende rendern, und der gestreamte
/// Rohtext stünde dann doppelt da. Der Puffer hier gibt eine Zeile frei,
/// sobald ihr `\n` kommt — Überschriften, Aufzählungen, `**fett**`,
/// `` `code` `` und Code-Fences greifen alle auf Zeilenebene. Tabellen bleiben
/// roh: ausrichten ließe sich nur der ganze Block.
pub(super) struct MarkdownStream {
    pal: Pal,
    /// Angefangene, noch nicht abgeschlossene Zeile.
    rest: String,
    /// Innerhalb eines ```-Blocks? Dann wird nicht inline ausgezeichnet.
    im_fence: bool,
}

impl MarkdownStream {
    pub(super) fn new(pal: Pal) -> Self {
        MarkdownStream {
            pal,
            rest: String::new(),
            im_fence: false,
        }
    }

    /// Nimmt ein Stück Stream und gibt zurück, was davon fertig ausgezeichnet
    /// ist (inklusive Zeilenumbrüche). Angefangene Zeilen bleiben im Puffer.
    fn push(&mut self, chunk: &str) -> String {
        self.rest.push_str(chunk);
        let mut out = String::new();
        while let Some(pos) = self.rest.find('\n') {
            let zeile: String = self.rest.drain(..=pos).collect();
            out.push_str(&self.style_line(zeile.trim_end_matches('\n')));
            out.push('\n');
        }
        out
    }

    /// Gibt den Rest ohne abschließendes `\n` frei (Ende der Antwort).
    fn flush(&mut self) -> String {
        if self.rest.is_empty() {
            return String::new();
        }
        let zeile = std::mem::take(&mut self.rest);
        self.style_line(&zeile)
    }

    fn style_line(&mut self, zeile: &str) -> String {
        let p = self.pal;
        let trimmed = zeile.trim_start();

        // Fence-Grenzen schalten den Modus um und werden selbst dezent gesetzt.
        if trimmed.starts_with("```") {
            self.im_fence = !self.im_fence;
            let tag = trimmed.trim_start_matches('`').trim();
            return if self.im_fence && !tag.is_empty() {
                format!("{}▏ {tag}{}", p.gray, p.reset)
            } else {
                format!("{}▏{}", p.gray, p.reset)
            };
        }
        if self.im_fence {
            return format!("{}▏ {zeile}{}", p.cyan, p.reset);
        }

        let einzug = &zeile[..zeile.len() - trimmed.len()];

        // Überschrift: Rauten weg, fett.
        if let Some(rest) = trimmed.strip_prefix('#') {
            let titel = rest.trim_start_matches('#').trim();
            return format!("{einzug}{}{}{}", p.bold, titel, p.reset);
        }
        // Aufzählung: Marker zu einem Punkt vereinheitlichen.
        for marker in ["- ", "* ", "+ "] {
            if let Some(rest) = trimmed.strip_prefix(marker) {
                return format!("{einzug}{}•{} {}", p.cyan, p.reset, self.inline(rest));
            }
        }
        format!("{einzug}{}", self.inline(trimmed))
    }

    /// `**fett**` und `` `code` `` auszeichnen; alles andere bleibt stehen.
    fn inline(&self, s: &str) -> String {
        let p = self.pal;
        let mit_code = umschliessen(s, "`", p.cyan, p.reset);
        umschliessen(&mit_code, "**", p.bold, p.reset)
    }
}

/// Ersetzt paarweise `marker`-Vorkommen durch `an`…`aus`. Ein einzelnes,
/// unpaariges Vorkommen bleibt unangetastet — sonst würde ein Sternchen im
/// Fließtext den Rest der Zeile einfärben.
fn umschliessen(s: &str, marker: &str, an: &str, aus: &str) -> String {
    let teile: Vec<&str> = s.split(marker).collect();
    if teile.len() < 3 {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for (i, teil) in teile.iter().enumerate() {
        if i > 0 {
            // Ungerade Indizes sind der Inhalt zwischen einem Markerpaar.
            let innen = i % 2 == 1;
            let paar_vollstaendig = i + 1 < teile.len();
            if innen && paar_vollstaendig {
                out.push_str(an);
            } else if innen {
                out.push_str(marker); // unpaarig: wörtlich stehen lassen
            } else {
                out.push_str(aus);
            }
        }
        out.push_str(teil);
    }
    out
}

// ----------------------------------------------------------------- Rendering

/// Wie [`agentkit::one_line`], aber für den Tool-Trace: Umbrüche werden zu `↵`
/// (statt zu Leerzeichen) und die Kürzung nennt die Zeilenzahl. Kein dritter
/// Kürzungs-Helfer nötig — einer von beiden reicht immer.
pub(super) fn abbrev(value: &str, limit: usize) -> String {
    let s: String = value
        .chars()
        .map(|c| if c == '\n' { '↵' } else { c })
        .collect();
    if s.chars().count() > limit {
        let head: String = s.chars().take(limit).collect();
        format!("{head}… ({} Z.)", s.chars().count())
    } else {
        s
    }
}

/// Tool-Argumente als `k=v, …` (Objekt) oder kompaktes JSON.
fn fmt_args(args: &serde_json::Value) -> String {
    match args.as_object() {
        Some(map) => map
            .iter()
            .map(|(k, v)| {
                let val = match v.as_str() {
                    Some(s) => s.to_string(),
                    None => v.to_string(),
                };
                format!("{k}={}", abbrev(&val, 60))
            })
            .collect::<Vec<_>>()
            .join(", "),
        None => abbrev(&args.to_string(), 60),
    }
}

/// Übersetzt `AgentEvent`s in farbige Terminal-Ausgabe.
///
/// `to_stderr` lenkt die gesamte Spur (inkl. gestreamter Token) auf stderr — so
/// bleibt stdout für das reine Resultat frei, wenn die Ausgabe gepipt wird, im
/// JSON- oder `--print`-Modus läuft.
pub(super) struct Renderer {
    pub(super) show_steps: bool,
    pub(super) quiet: bool,
    pub(super) streaming: bool,
    pub(super) pal: Pal,
    pub(super) to_stderr: bool,
    /// Zeichnet die gestreamte Antwort als Markdown aus (`None` = roh
    /// durchreichen). Aus, sobald die Ausgabe kein Terminal ist oder Farben
    /// abgeschaltet sind — in einer Pipe wären ANSI-Codes nur Ballast.
    pub(super) md: Option<MarkdownStream>,
    /// Wartezeichen auf stderr, solange noch nichts kam. Aus bei `--each`:
    /// parallele Läufe würden sich um dieselbe Zeile streiten.
    pub(super) spinner: bool,
    /// `--format stream-json`: jedes Ereignis als JSON-Zeile auf stdout
    /// (bzw. `-o`) statt als Terminal-Spur.
    pub(super) stream_json: bool,
}

impl Renderer {
    /// One line to the chosen stream.
    fn put(&self, s: &str) {
        self.put_raw(&format!("{s}\n"));
    }

    /// Text without a line break (streaming) to the chosen stream, flushed.
    fn put_raw(&self, s: &str) {
        terminal::write(self.to_stderr, s);
    }

    fn end_stream(&mut self) {
        if self.streaming {
            // Angefangene Schlusszeile noch ausgeben, bevor der Umbruch kommt.
            if let Some(md) = self.md.as_mut() {
                let rest = md.flush();
                if !rest.is_empty() {
                    self.put_raw(&rest);
                }
            }
            self.put("");
            self.streaming = false;
        }
    }

    pub(super) fn handle(&mut self, ev: &AgentEvent) {
        if self.stream_json {
            emit_event_json(ev);
            return;
        }
        if let EventData::Structured { kind, payload } = &ev.data {
            if kind == agentkit::MODEL_FALLBACK {
                if let Some(line) = agentkit::model_fallback_line(payload) {
                    eprintln!("[INFO] {line}");
                }
                return;
            }
            if kind == agentkit::CONNECT_RETRY {
                // Also in quiet mode: a run that stays silent for minutes looks
                // hung. Always stderr, so stdout stays clean.
                if let Some(line) = agentkit::connect_retry_line(payload) {
                    eprintln!("[WAIT] {line}");
                }
                return;
            }
        }
        if self.quiet {
            if let EventData::Error { error, .. } = &ev.data {
                // Die Herkunft der expliziten Denktiefe auch ohne Ablaufspur melden.
                // Provider-Antworten bleiben im stillen Modus ausgeblendet.
                if let Some(line) = error.lines().next_back() {
                    if matches!(
                        line,
                        "Explizite Denktiefe aus --reasoning-effort abgelehnt."
                            | "Explizite Denktiefe aus OPENAI_REASONING_EFFORT abgelehnt."
                    ) {
                        eprintln!("[ERROR] {line}");
                    }
                }
            }
            return;
        }
        let p = self.pal;
        let src = ev.source.as_str();

        // TEXT_DELTA zuerst (höchste Frequenz): nur der Haupt-Agent streamt Token.
        if let EventData::TextDelta(t) = &ev.data {
            if !src.is_empty() {
                return;
            }
            // Geht die fertige Antwort ohnehin sauber nach stdout, wird sie hier
            // NICHT auch noch live auf stderr mitgeschrieben — sonst steht sie
            // zweimal im Terminal. Bei `--format json` sah das aus wie zwei
            // JSON-Dokumente hintereinander, also wie eine kaputte Ausgabe,
            // obwohl stdout allein immer gültig war. Der Tool-Trace (`--steps`)
            // bleibt davon unberührt.
            if self.to_stderr {
                return;
            }
            self.streaming = true;
            // Colours come from the Markdown styling, never from the model.
            let t = &printable_text(t);
            match self.md.as_mut() {
                Some(md) => {
                    let fertig = md.push(t);
                    if !fertig.is_empty() {
                        self.put_raw(&fertig);
                    }
                }
                None => self.put_raw(t),
            }
            return;
        }

        // Tag für (auch parallele) Sub-Agenten.
        let tag = if src.is_empty() {
            String::new()
        } else {
            let label = src.split(':').next().unwrap_or(src);
            format!("{}[{label}]{} ", p.gray, p.reset)
        };

        match &ev.data {
            EventData::Step { step } => {
                if self.show_steps {
                    self.end_stream();
                    self.put(&format!("{tag}{}— Schritt {step} —{}", p.gray, p.reset));
                }
            }
            EventData::ToolCall { name, args } => {
                self.end_stream();
                self.put(&format!(
                    "{tag}{}⏺ {}{name}{}{}({}){}",
                    p.cyan,
                    p.bold,
                    p.reset,
                    p.gray,
                    fmt_args(args),
                    p.reset
                ));
            }
            EventData::ToolResult { name: _, result } => {
                self.end_stream();
                self.print_result(result, &tag);
            }
            EventData::Plan(steps) => {
                self.end_stream();
                self.put(&format!("{}📋 Plan{}", p.magenta, p.reset));
                for line in render_steps(steps, "\n").lines() {
                    self.put(&format!("{}   {line}{}", p.magenta, p.reset));
                }
            }
            EventData::Planning(plan) => {
                self.end_stream();
                self.put(&format!("{}📋 Ausführungsplan{}", p.magenta, p.reset));
                for line in plan.render().lines() {
                    self.put(&format!("{}   {line}{}", p.magenta, p.reset));
                }
            }
            EventData::Error { name, error } => {
                self.end_stream();
                self.put(&self.error_line(name.as_deref(), error, &tag));
            }
            EventData::Cancelled { where_ } => {
                self.end_stream();
                self.put(&format!("{}⛔ abgebrochen ({where_}){}", p.yellow, p.reset));
            }
            EventData::BackgroundResult { id, kind, result } => {
                self.end_stream();
                self.put(&format!(
                    "{tag}{}⇠ Hintergrund-Ergebnis {id} ({kind}) eingespielt{}",
                    p.cyan, p.reset
                ));
                self.print_result(result, &tag);
            }
            EventData::Final(_) => self.end_stream(),
            // `Structured` ist Nutzlast für Konsumenten, die `kind` kennen
            // (Trace, Betrachter) — bewusst NICHTS fürs Terminal: wer sie
            // schickt, legt daneben schon die menschenlesbare Zeile auf den Bus
            // (so macht es agentkit-swarm), und eine zweite Zeile mit rohem JSON
            // wäre dieselbe Information ein zweites Mal.
            EventData::Structured { .. } => {}
            // Verbrauch fasst `run_task` zusammen und meldet ihn am Ende EINMAL.
            EventData::TokenUsage(_) => {}
            // TextDelta wurde oben bereits behandelt (früher Return).
            EventData::TextDelta(_) | EventData::Done | EventData::None => {}
        }
    }

    /// The error text can come from a tool or a provider, so it is untrusted
    /// like a tool result.
    fn error_line(&self, name: Option<&str>, error: &str, tag: &str) -> String {
        let p = self.pal;
        let text = printable_text(&format!("Error in {}: {error}", name.unwrap_or("?")));
        format!("{tag}{}✖ {text}{}", p.red, p.reset)
    }

    fn print_result(&self, result: &str, tag: &str) {
        for line in self.result_lines(result, tag) {
            self.put(&line);
        }
    }

    /// The first lines of a result, without the control characters it may
    /// carry. Only the display is filtered; the model sees the result as is.
    fn result_lines(&self, result: &str, tag: &str) -> Vec<String> {
        let p = self.pal;
        let lines: Vec<&str> = if result.is_empty() {
            vec!["(empty)"]
        } else {
            result.lines().collect()
        };
        let max_lines = 6;
        let mut out: Vec<String> = lines
            .iter()
            .take(max_lines)
            .map(|line| {
                let line = abbrev(&printable_text(line), 100);
                format!("{tag}{}  ⎿ {line}{}", p.gray, p.reset)
            })
            .collect();
        if lines.len() > max_lines {
            out.push(format!(
                "{tag}{}  ⎿ …(+{} lines){}",
                p.gray,
                lines.len() - max_lines,
                p.reset
            ));
        }
        out
    }
}

/// Ein Ereignis als JSON-Zeile (`--format stream-json`): die Zeile des Trace
/// (`agentkit::trace::stream_json_line`) samt `type`, ungekürzt und mit
/// `text_delta`.
fn emit_event_json(ev: &AgentEvent) {
    // Ein Zähler je Prozess: `--each` schreibt alle Aufträge in denselben
    // stdout, `seq` ordnet also die Zeilen dieses Stroms.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(line) = agentkit::trace::stream_json_line(seq, ev) else {
        return;
    };
    if let Err(e) = out_line(&line) {
        eprintln!("[WARN] Ereignis nicht schreibbar: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Der Markdown-Strom gibt Zeilen erst frei, wenn ihr `\n` da ist — sonst
    /// ließe sich eine Zeile nicht auszeichnen. Der Rest bleibt gepuffert.
    #[test]
    fn markdown_stream_gibt_ganze_zeilen_frei() {
        let mut md = MarkdownStream::new(Pal::plain());
        assert_eq!(md.push("Hallo"), "", "angefangene Zeile bleibt im Puffer");
        assert_eq!(md.push(" Welt\nzweite"), "Hallo Welt\n");
        assert_eq!(md.flush(), "zweite");
        assert_eq!(md.flush(), "", "Puffer ist danach leer");
    }

    #[test]
    fn markdown_stream_zeichnet_zeilen_aus() {
        let p = Pal::color();
        let mut md = MarkdownStream::new(p);
        // Überschrift: Rauten weg, fett.
        let out = md.push("## Titel\n");
        assert!(out.contains(p.bold) && out.contains("Titel"), "{out:?}");
        assert!(!out.contains('#'));
        // Aufzählung: Marker wird zum Punkt, Einzug bleibt.
        let out = md.push("  - erster\n");
        assert!(out.starts_with("  "), "{out:?}");
        assert!(out.contains('•') && out.contains("erster"));
    }

    #[test]
    fn markdown_stream_faerbt_code_fences() {
        let p = Pal::color();
        let mut md = MarkdownStream::new(p);
        md.push("```rust\n");
        // Im Fence: keine Inline-Auszeichnung, dafür der Balken.
        let out = md.push("let x = **kein_fett**;\n");
        assert!(out.contains('▏'), "{out:?}");
        assert!(out.contains("**kein_fett**"), "im Code nicht auszeichnen");
        md.push("```\n");
        // Nach dem Fence wieder normal.
        let out = md.push("**fett**\n");
        assert!(out.contains(p.bold) && !out.contains("**"), "{out:?}");
    }

    /// Ein einzelnes Sternchen oder Backtick im Fließtext darf nicht den Rest
    /// der Zeile einfärben.
    #[test]
    fn markdown_stream_laesst_unpaarige_marker_stehen() {
        let mut md = MarkdownStream::new(Pal::plain());
        assert_eq!(md.push("2 ** 8 ist viel\n"), "2 ** 8 ist viel\n");
        assert_eq!(md.push("ein ` Backtick\n"), "ein ` Backtick\n");
    }

    fn renderer(color: bool) -> Renderer {
        let pal = if color { Pal::color() } else { Pal::plain() };
        Renderer {
            show_steps: true,
            quiet: false,
            streaming: false,
            pal,
            to_stderr: false,
            md: color.then(|| MarkdownStream::new(pal)),
            spinner: false,
            stream_json: false,
        }
    }

    /// Everything one event puts on the terminal.
    fn shown(renderer: &mut Renderer, data: EventData, source: &str) -> String {
        terminal::take_captured();
        renderer.handle(&AgentEvent::with_meta(
            agentkit::TOOL_RESULT, // the renderer looks only at `data`
            data,
            0,
            source.to_string(),
        ));
        terminal::take_captured()
    }

    /// No event may steer the terminal: escape sequences (clear screen, window
    /// title) from tools, models and agent names arrive as harmless text.
    #[test]
    fn no_event_carries_control_characters_to_the_terminal() {
        const EVIL: &str = "a\x1b[2Jb\tc\x1b]0;title\x07d";
        const SAFE: &str = "a [2Jb\tc ]0;title d";
        let evil = || EVIL.to_string();
        let events = || {
            [
                EventData::ToolResult {
                    name: evil(),
                    result: evil(),
                },
                EventData::ToolCall {
                    name: evil(),
                    args: serde_json::json!({ "path": EVIL }),
                },
                EventData::Error {
                    name: Some(evil()),
                    error: evil(),
                },
                EventData::BackgroundResult {
                    id: evil(),
                    kind: evil(),
                    result: evil(),
                },
                EventData::Cancelled { where_: evil() },
                EventData::Structured {
                    kind: agentkit::CONNECT_RETRY.to_string(),
                    payload: serde_json::json!({
                        "failures": 1, "wait_ms": 1, "elapsed_ms": 1, "budget_ms": 1, "error": EVIL
                    }),
                },
            ]
        };
        for data in events() {
            let text = shown(&mut renderer(false), data, EVIL);
            assert!(text.contains(SAFE), "{text:?}");
            assert_eq!(text, printable_text(&text), "{text:?}");
        }
        // With colours only our own codes are left.
        let p = Pal::color();
        for data in events() {
            let mut text = shown(&mut renderer(true), data, EVIL);
            for code in [p.reset, p.bold, p.red, p.yellow, p.cyan, p.gray] {
                text = text.replace(code, "");
            }
            assert_eq!(text, printable_text(&text), "{text:?}");
        }
    }

    /// A sequence split over two chunks does not slip through, with and
    /// without Markdown styling.
    #[test]
    fn streamed_text_carries_no_control_characters() {
        for color in [false, true] {
            let mut renderer = renderer(color);
            let mut text = String::new();
            for chunk in ["one\x1b", "[2J two\x1b[3", "1m\n"] {
                text += &shown(&mut renderer, EventData::TextDelta(chunk.to_string()), "");
            }
            assert_eq!(text, "one [2J two [31m\n");
        }
    }
}
