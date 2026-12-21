//! Markdown-, Diff-, Code-, Tool-, Plan- und Kontext-Formatierung im
//! Antigravity-CLI-Design.
//!
//! Alle Funktionen hier sind rein (keine Terminal-I/O, kein App-Zustand) und
//! lassen sich isoliert gegen `Theme` testen.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::app::{fmt_count, fmt_pct, fmt_tokens};
use crate::memory::one_line;
use crate::ContextReport;

use super::autocomplete::BUILTIN_SLASH;
use super::theme::{bold, ctx_palette, fg, Theme};
use super::TuiCommand;

/// Kurze Tool-Argumente werden bis zu dieser Länge inline gezeigt, längere als
/// mehrzeiliger, eingerückter JSON-Block.
pub const INLINE_JSON_MAX: usize = 60;
/// Deckel für die Anzahl Zeilen, die ein einzelnes Tool-Ergebnis belegt.
pub const RESULT_MAX_LINES: usize = 30;
/// Raster-Maße der visuellen Belegungs-Anzeige (`/context`).
pub const CTX_ROWS: usize = 4;
pub const CTX_COLS: usize = 48;

/// Zustand eines Tool-Aufrufs in seiner Zeile des kompakten Verlaufs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Laeuft,
    Ok,
    Fehler,
    Abgebrochen,
}

// ----------------------------------------------------------------- Willkommen

/// Großes Block-Logo für breite Terminals (wie der Antigravity-CLI-Startbildschirm).
const LOGO_LINES: &[&str] = &[
    " ▄▄▄   ▄▄▄ ▄▄▄ ▄▄  ▄ ▄▄▄▄▄ ▄  ▄ ▄▄▄ ▄▄▄▄▄",
    "█   █ █    █   █ █ █   █   █▄▀   █    █  ",
    "█▀▀▀█ █ ▀█ █▀▀ █  ██   █   █ ▀▄  █    █  ",
    "▀   ▀  ▀▀▀ ▀▀▀ ▀   ▀   ▀   ▀  ▀ ▀▀▀   ▀  ",
];

/// Baut den breitenadaptiven Start-Banner im Stil der Google Antigravity CLI:
/// - Bei `AGENTKIT_HIDE_LOGO=1` / `AGY_CLI_HIDE_LOGO=1` oder schmalem Terminal
///   (`< 66` Spalten): kompakte 2-Zeilen-Kopfzeile.
/// - Sonst: farbiges Verlaufs-Logo + abgerundete Info-Karte (Modell, Workspace,
///   Git-Branch, Modus, Schnell-Tipps).
pub fn welcome_lines(
    model: &str,
    workspace_short: &str,
    branch: Option<&str>,
    mode_label: &str,
    width: u16,
    hide_logo: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let version = env!("CARGO_PKG_VERSION");
    let mut out = Vec::new();
    let ws_display = match branch {
        Some(b) => format!("{workspace_short} ({b})"),
        None => workspace_short.to_string(),
    };

    if hide_logo || width < 66 {
        out.push(Line::from(vec![
            Span::styled("  ✦ ", bold(theme.accent)),
            Span::styled("agentkit", bold(theme.text)),
            Span::styled(format!(" v{version}"), fg(theme.muted)),
            Span::styled("  ·  ", fg(theme.border)),
            Span::styled(model.to_string(), fg(theme.cyan)),
            Span::styled("  ·  ", fg(theme.border)),
            Span::styled(ws_display, fg(theme.text_dim)),
        ]));
        out.push(Line::from(vec![
            Span::raw("    "),
            Span::styled("/", bold(theme.cyan)),
            Span::styled(" Befehle  ", fg(theme.muted)),
            Span::styled("@", bold(theme.cyan)),
            Span::styled(" Dateien  ", fg(theme.muted)),
            Span::styled("!", bold(theme.warning)),
            Span::styled(" Shell  ", fg(theme.muted)),
            Span::styled("Shift+Tab", bold(theme.text_dim)),
            Span::styled(" Modus  ", fg(theme.muted)),
            Span::styled("?", bold(theme.text_dim)),
            Span::styled(" Hilfe", fg(theme.muted)),
        ]));
        return out;
    }

    out.push(Line::default());
    // Logo mit horizontalem Farbverlauf (Eisblau → Cyan → Indigo → Violett).
    for row in LOGO_LINES {
        let chars: Vec<char> = row.chars().collect();
        let total = chars.len().max(1);
        let mut spans = vec![Span::raw("  ")];
        for (i, ch) in chars.into_iter().enumerate() {
            if ch == ' ' {
                spans.push(Span::raw(" "));
            } else {
                spans.push(Span::styled(
                    ch.to_string(),
                    bold(theme.gradient_at(i, total)),
                ));
            }
        }
        out.push(Line::from(spans));
    }

    // Feine Akzentlinie unter dem Logo mit Versions-Tag.
    let bar_w = 41usize;
    let mut bar_spans = vec![Span::raw("  ")];
    for i in 0..bar_w {
        bar_spans.push(Span::styled("━", fg(theme.gradient_at(i, bar_w))));
    }
    bar_spans.push(Span::styled(format!("  v{version}"), fg(theme.muted)));
    out.push(Line::from(bar_spans));
    out.push(Line::default());

    // Abgerundete Info-Karte im Antigravity-Stil.
    let card_inner = (usize::from(width).saturating_sub(8)).clamp(52, 72);
    let top_rule = format!("  ╭{}╮", "─".repeat(card_inner));
    let bot_rule = format!("  ╰{}╯", "─".repeat(card_inner));
    let card_row = |label: &str, value: &str, val_color: Color| -> Line<'static> {
        let lbl = format!("  {label:<10} ");
        let max_val = card_inner.saturating_sub(lbl.chars().count() + 1);
        let val = one_line(value, max_val);
        let used = lbl.chars().count() + val.chars().count();
        let pad = card_inner.saturating_sub(used);
        Line::from(vec![
            Span::styled("  │", fg(theme.border)),
            Span::styled(lbl, fg(theme.muted)),
            Span::styled(val, fg(val_color)),
            Span::raw(" ".repeat(pad)),
            Span::styled("│", fg(theme.border)),
        ])
    };

    out.push(Line::from(Span::styled(top_rule, fg(theme.border))));
    out.push(card_row("Modell", model, theme.cyan));
    out.push(card_row("Workspace", &ws_display, theme.text));
    out.push(card_row("Modus", mode_label, theme.accent));
    out.push(card_row(
        "Eingabe",
        "/ Befehle · @ Dateien · ! Shell · ? Kürzel",
        theme.text_dim,
    ));
    out.push(Line::from(Span::styled(bot_rule, fg(theme.border))));
    out
}

// ------------------------------------------------------------ Gesprächszeilen

/// Nutzer-Nachricht im Antigravity-Stil: vertikaler Eisblau-Balken `┃ ` +
/// subtil abgesetzte Fläche (auch mehrzeilig sauber eingerückt).
pub fn user_lines(task: &str, theme: &Theme) -> Vec<Line<'static>> {
    let text_style = Style::default()
        .fg(theme.text)
        .bg(theme.surface_user)
        .add_modifier(Modifier::BOLD);
    let bar_style = Style::default().fg(theme.accent).bg(theme.surface_user);

    let mut out = Vec::new();
    for (i, raw) in task.split('\n').enumerate() {
        let prefix = if i == 0 { "┃ ❯ " } else { "┃   " };
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(prefix, bar_style),
            Span::styled(format!("{raw} "), text_style),
        ]));
    }
    if out.is_empty() {
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("┃ ❯ ", bar_style),
        ]));
    }
    out
}

/// Dezente Hinweiszeile im Verlauf.
pub fn note_line(text: &str, color: Color) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(text.to_string(), fg(color).add_modifier(Modifier::ITALIC)),
    ])
}

/// The model's thinking in the detailed view (`Ctrl+O`): dimmed and italic,
/// first line marked with `∴`, the rest indented under it.
pub fn thinking_line(first: bool, theme: &Theme) -> Line<'static> {
    let style = fg(theme.muted).add_modifier(Modifier::DIM | Modifier::ITALIC);
    let prefix = if first { "  ∴ " } else { "    " };
    Line::from(vec![
        Span::styled(prefix, style),
        Span::styled(String::new(), style),
    ])
}

/// Schritt-Trenner im ausführlichen Verlauf (`Ctrl+O`).
pub fn step_line(step: usize, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(
            format!("── Schritt {step} ──────────────────────────"),
            fg(theme.muted).add_modifier(Modifier::DIM),
        ),
    ])
}

/// Fehlerzeile mit Korallrot-Akzent.
pub fn error_line(name: Option<&str>, error: &str, theme: &Theme) -> Line<'static> {
    let prefix = match name {
        Some(n) => format!("  ✗ {n}: "),
        None => "  ✗ ".to_string(),
    };
    Line::from(vec![
        Span::styled(prefix, bold(theme.error)),
        Span::styled(one_line(error, 300), fg(theme.error)),
    ])
}

/// Direkte Shell-Ausgabe (`! <cmd>`) als kompakte Karte im Verlauf.
pub fn shell_output_lines(
    cmd: &str,
    exit_code: Option<i32>,
    output: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let (badge, badge_col) = match exit_code {
        Some(0) => ("✓ 0".to_string(), theme.success),
        Some(c) => (format!("✗ {c}"), theme.error),
        None => ("✗ Fehler".to_string(), theme.error),
    };
    let mut out = vec![Line::from(vec![
        Span::raw("  "),
        Span::styled("$ ", bold(theme.warning)),
        Span::styled(cmd.to_string(), bold(theme.text)),
        Span::raw("  "),
        Span::styled(badge, bold(badge_col)),
    ])];
    let trimmed = output.trim_end();
    if trimmed.is_empty() {
        out.push(Line::from(vec![
            Span::styled("    ⎿ ", fg(theme.muted)),
            Span::styled("(keine Ausgabe)", fg(theme.muted)),
        ]));
    } else {
        for (i, line) in trimmed.lines().enumerate() {
            if i >= RESULT_MAX_LINES {
                let rest = trimmed.lines().count().saturating_sub(RESULT_MAX_LINES);
                out.push(Line::from(Span::styled(
                    format!("      … (+{rest} weitere Zeilen)"),
                    fg(theme.muted).add_modifier(Modifier::ITALIC),
                )));
                break;
            }
            let prefix = if i == 0 { "    ⎿ " } else { "      " };
            out.push(Line::from(vec![
                Span::styled(prefix, fg(theme.border)),
                Span::styled(one_line(line, 200), fg(theme.text_dim)),
            ]));
        }
    }
    out
}

// ------------------------------------------------------------- Tool-Darstellung

/// Die EINE Zeile eines Tool-Aufrufs im kompakten Verlauf:
/// `  Marker name kurzargumente → ergebnis`.
pub fn tool_line(
    status: ToolStatus,
    name: &str,
    kurz: &str,
    ergebnis: Option<&str>,
    theme: &Theme,
) -> Line<'static> {
    let (marker, farbe) = match status {
        ToolStatus::Laeuft => ("⏺", theme.warning),
        ToolStatus::Ok => ("✓", theme.success),
        ToolStatus::Fehler => ("✗", theme.error),
        ToolStatus::Abgebrochen => ("⨯", theme.muted),
    };
    let mut spans = vec![
        Span::styled(format!("  {marker} "), fg(farbe)),
        Span::styled(name.to_string(), bold(theme.text_dim)),
    ];
    if !kurz.is_empty() {
        spans.push(Span::styled(format!(" {kurz}"), fg(theme.text_dim)));
    }
    if let Some(e) = ergebnis {
        let farbe = match status {
            ToolStatus::Fehler => theme.error,
            _ => theme.muted,
        };
        spans.push(Span::styled(format!(" → {e}"), fg(farbe)));
    }
    Line::from(spans)
}

/// Tool-Argumente als ein kurzes Stück Text: ein einzelnes Argument nur als
/// Wert (`read_file src/a.rs`), mehrere als `schlüssel=wert`.
pub fn args_kurz(args: &Value) -> String {
    let wert = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let text = match args {
        Value::Null => String::new(),
        Value::Object(m) if m.len() == 1 => m.values().map(wert).collect(),
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| format!("{k}={}", one_line(&wert(v), 40)))
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    };
    one_line(&text, 100)
}

/// Ein Tool-Ergebnis als ein kurzes Stück Text: die erste nicht-leere Zeile
/// plus die Zahl der übrigen.
pub fn ergebnis_kurz(result: &str) -> String {
    let mut zeilen = result.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(erste) = zeilen.next() else {
        return "(leer)".to_string();
    };
    let kurz = one_line(erste, 80);
    match zeilen.count() {
        0 => kurz,
        n => format!("{kurz} (+{n} Zeilen)"),
    }
}

/// Ausführliche Tool-Call-Zeilen (`Ctrl+O`): kurze Argumente inline, lange als
/// eingerückter JSON-Block mit Syntax-Highlighting.
pub fn toolcall_lines(name: &str, args: &Value, source: &str, theme: &Theme) -> Vec<Line<'static>> {
    let mut head: Vec<Span<'static>> = vec![Span::raw("  ")];
    if !source.is_empty() {
        let label = source.split(':').next().unwrap_or(source);
        head.push(Span::styled(format!("[{label}] "), fg(theme.muted)));
    }
    head.push(Span::styled("● ", fg(theme.warning)));
    head.push(Span::styled(name.to_string(), bold(theme.accent)));

    let empty_args =
        matches!(args, Value::Null) || matches!(args, Value::Object(m) if m.is_empty());
    if empty_args {
        head.push(Span::styled("()", fg(theme.muted)));
        return vec![Line::from(head)];
    }

    let compact = highlight_json(args, false, theme);
    let compact_len: usize = compact.first().map_or(0, |l| {
        l.spans.iter().map(|s| s.content.chars().count()).sum()
    });

    if compact_len <= INLINE_JSON_MAX {
        head.push(Span::styled("(", fg(theme.muted)));
        if let Some(first) = compact.into_iter().next() {
            head.extend(first.spans);
        }
        head.push(Span::styled(")", fg(theme.muted)));
        return vec![Line::from(head)];
    }

    head.push(Span::styled("(", fg(theme.muted)));
    let mut out = vec![Line::from(head)];
    out.extend(indent_lines(highlight_json(args, true, theme), "    "));
    out.push(Line::from(Span::styled("  )", fg(theme.muted))));
    out
}

/// Ausführliche Tool-Ergebnis-Zeilen (`Ctrl+O`): JSON gehighlightet, Unified Diff
/// farbig markiert, mehrzeiliger Text sauber unter `⎿` eingerückt.
pub fn toolresult_lines(name: &str, result: &str, theme: &Theme) -> Vec<Line<'static>> {
    let prefix = || {
        vec![
            Span::styled("    ⎿ ", fg(theme.border)),
            Span::styled(format!("{name}: "), fg(theme.muted)),
        ]
    };
    let trimmed = result.trim();

    if looks_like_json(trimmed) {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let mut body = highlight_json(&v, true, theme).into_iter();
            let mut head = prefix();
            if let Some(first) = body.next() {
                head.extend(first.spans);
            }
            let mut out = vec![Line::from(head)];
            out.extend(indent_lines(body.collect(), "      "));
            return cap_lines(out, theme);
        }
    }

    if trimmed.contains('\n') {
        let is_diff = looks_like_diff(trimmed);
        let mut out = Vec::new();
        for (i, raw) in trimmed.lines().enumerate() {
            let seg = if is_diff {
                diff_span(&one_line(raw, 200), theme)
            } else {
                Span::styled(one_line(raw, 200), fg(theme.text_dim))
            };
            if i == 0 {
                let mut head = prefix();
                head.push(seg);
                out.push(Line::from(head));
            } else {
                out.push(Line::from(vec![Span::raw("      "), seg]));
            }
        }
        return cap_lines(out, theme);
    }

    let mut head = prefix();
    head.push(Span::styled(one_line(trimmed, 200), fg(theme.text_dim)));
    vec![Line::from(head)]
}

/// Deckelt eine Zeilenliste auf [`RESULT_MAX_LINES`] und hängt einen Hinweis an.
fn cap_lines(mut lines: Vec<Line<'static>>, theme: &Theme) -> Vec<Line<'static>> {
    if lines.len() > RESULT_MAX_LINES {
        let extra = lines.len() - RESULT_MAX_LINES;
        lines.truncate(RESULT_MAX_LINES);
        lines.push(Line::from(Span::styled(
            format!("      … ({extra} weitere Zeilen)"),
            fg(theme.muted).add_modifier(Modifier::ITALIC),
        )));
    }
    lines
}

// ------------------------------------------------------------------ Plan-Zeilen

/// Der Plan als eine Fortschrittszeile im kompakten Verlauf.
pub fn plan_fortschritt_line(steps: &[crate::planning::Step], theme: &Theme) -> Line<'static> {
    let fertig = steps.iter().filter(|s| s.status == "done").count();
    let mut text = format!("◆ Plan {fertig}/{}", steps.len());
    if let Some(s) = steps.iter().find(|s| s.status == "in_progress") {
        text.push_str(&format!(" · {}", one_line(&s.step, 80)));
    }
    Line::from(vec![Span::raw("  "), Span::styled(text, fg(theme.violet))])
}

/// Plan als mehrzeilige Checkliste mit farbigen Status-Symbolen.
pub fn plan_lines(rendered: &str, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for (i, raw) in rendered.lines().enumerate() {
        let mut spans = vec![if i == 0 {
            Span::styled("  ◆ ", bold(theme.violet))
        } else {
            Span::raw("    ")
        }];
        spans.extend(style_plan_line(raw, theme));
        out.push(Line::from(spans));
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "  ◆ (kein Plan)",
            fg(theme.violet),
        )));
    }
    out
}

fn style_plan_line(raw: &str, theme: &Theme) -> Vec<Span<'static>> {
    let (mark, rest, col, txt_col) = if let Some(r) = raw.strip_prefix("[x] ") {
        ("✓ ", r, theme.success, theme.text_dim)
    } else if let Some(r) = raw.strip_prefix("[~] ") {
        ("◐ ", r, theme.warning, theme.text)
    } else if let Some(r) = raw.strip_prefix("[ ] ") {
        ("○ ", r, theme.muted, theme.text_dim)
    } else {
        return vec![Span::styled(raw.to_string(), fg(theme.violet))];
    };
    vec![
        Span::styled(mark.to_string(), bold(col)),
        Span::styled(rest.to_string(), fg(txt_col)),
    ]
}

// ------------------------------------------------------------------ Hilfe-Text

/// Kompakte Befehls- und Tastenkürzel-Liste für `/help` im Transcript.
pub fn help_lines(
    extra_commands: &[TuiCommand],
    prompt_commands: &[crate::PromptCommand],
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled("  ✦ ", bold(theme.accent)),
        Span::styled("Befehle", bold(theme.text)),
    ])];
    for spec in BUILTIN_SLASH {
        let cmd_str = if spec.args.is_empty() {
            format!("/{}", spec.name)
        } else {
            format!("/{} {}", spec.name, spec.args)
        };
        out.push(Line::from(vec![
            Span::styled(format!("    {cmd_str:<26} "), fg(theme.cyan)),
            Span::styled(spec.desc.to_string(), fg(theme.text_dim)),
        ]));
    }
    for cmd in extra_commands {
        out.push(Line::from(vec![
            Span::styled(format!("    /{:<25} ", cmd.name), fg(theme.cyan)),
            Span::styled(cmd.help.clone(), fg(theme.text_dim)),
        ]));
    }
    if !prompt_commands.is_empty() {
        out.push(Line::from(vec![
            Span::styled("  ✦ ", bold(theme.accent)),
            Span::styled("Custom commands (send their prompt)", bold(theme.text)),
        ]));
    }
    for cmd in prompt_commands {
        out.push(Line::from(vec![
            Span::styled(format!("    /{:<25} ", cmd.name), fg(theme.cyan)),
            Span::styled(cmd.help.clone(), fg(theme.text_dim)),
        ]));
    }
    out.push(Line::default());
    out.push(note_line(
        "F4 send to current run · Enter submit or queue next task · Shift+Tab mode · Ctrl+O details · Ctrl+R diff · F2 MCP · Ctrl+G editor · Ctrl+J/Shift+Enter new line · ? shortcuts · Ctrl+D twice to quit",
        theme.muted,
    ));
    out
}

// --------------------------------------------------------- /context-Anzeige

/// Eine Zeile je Nachricht: Index, Rolle, geschätzte Tokens und Anfang des Inhalts.
pub fn nachrichten_zeilen(messages: &[Value], theme: &Theme) -> Vec<Line<'static>> {
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let rolle = m["role"].as_str().unwrap_or("?");
            let farbe = match rolle {
                "system" => theme.violet,
                "user" => theme.success,
                "assistant" => theme.cyan,
                "tool" => theme.warning,
                _ => theme.text_dim,
            };
            let inhalt = m["content"].as_str().unwrap_or("");
            let text = match m["tool_calls"].as_array() {
                Some(calls) if !calls.is_empty() => {
                    let namen: Vec<&str> = calls
                        .iter()
                        .map(|c| c["function"]["name"].as_str().unwrap_or("?"))
                        .collect();
                    format!("→ {}  {inhalt}", namen.join(", "))
                }
                _ => inhalt.to_string(),
            };
            let tokens = crate::count_tokens_text(&text.chars().take(80_000).collect::<String>());
            Line::from(vec![
                Span::styled(format!("   {i:>3}  "), fg(theme.muted)),
                Span::styled(format!("{rolle:<9}"), fg(farbe)),
                Span::styled(format!("{:>8}  ", fmt_tokens(tokens)), fg(theme.text_dim)),
                Span::styled(einzeilig(&text, 90), fg(theme.text)),
            ])
        })
        .collect()
}

/// One row per saved session of the project (`/sessions`), newest first.
pub fn session_lines(sessions: &[crate::SessionInfo], theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled("  ✦ ", bold(theme.accent)),
        Span::styled("Sessions of this project", bold(theme.text)),
    ])];
    for (n, s) in sessions.iter().enumerate() {
        let turns = if s.turns == 1 { "turn " } else { "turns" };
        out.push(Line::from(vec![
            Span::styled(format!("   {:>3}  ", n + 1), fg(theme.muted)),
            Span::styled(
                format!("{:<14} ", crate::relatives_alter(s.modified)),
                fg(theme.text_dim),
            ),
            Span::styled(format!("{:>3} {turns}  ", s.turns), fg(theme.cyan)),
            Span::styled(s.title.clone(), fg(theme.text)),
        ]));
    }
    out
}

/// One row per user turn of the conversation (`/rewind`, `/fork`): the
/// 1-based turn number and the start of the user message.
pub fn turn_lines(turn_texts: &[String], theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled("  ✦ ", bold(theme.accent)),
        Span::styled("Turns", bold(theme.text)),
    ])];
    for (n, text) in turn_texts.iter().enumerate() {
        out.push(Line::from(vec![
            Span::styled(format!("   {:>3}  ", n + 1), fg(theme.cyan)),
            Span::styled(einzeilig(text, 90), fg(theme.text)),
        ]));
    }
    out
}

/// Kürzt Text auf eine Zeile: Zeilenumbrüche werden zu „⏎", zu langes gekappt.
pub fn einzeilig(text: &str, max: usize) -> String {
    let flach: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { '⏎' } else { c })
        .collect();
    if flach.chars().count() <= max {
        return flach;
    }
    flach
        .chars()
        .take(max.saturating_sub(1))
        .collect::<String>()
        + "…"
}

/// Der Belegungs-Report eines fremden Agenten (Sub-Agent / Schwarm-Mitglied).
pub fn bericht_zeilen(report: &Value, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled("  ⛁ Kontext ", bold(theme.text)),
        Span::styled(
            format!(
                "— {} von {} Tokens belegt",
                fmt_tokens(report["total"].as_u64().unwrap_or(0) as usize),
                fmt_tokens(report["budget"].as_u64().unwrap_or(0) as usize),
            ),
            fg(theme.text_dim),
        ),
    ])];
    for seg in report["segments"].as_array().into_iter().flatten() {
        out.push(Line::from(vec![
            Span::styled(
                format!("     {:<20}", seg["label"].as_str().unwrap_or("?")),
                fg(theme.text),
            ),
            Span::styled(
                format!(
                    "{:>9} Tokens  · {}",
                    fmt_tokens(seg["tokens"].as_u64().unwrap_or(0) as usize),
                    fmt_count(seg["count"].as_u64().unwrap_or(0) as usize),
                ),
                fg(theme.text_dim),
            ),
        ]));
    }
    out
}

/// Rendert den [`ContextReport`] als farbiges Belegungs-Raster samt Legende.
pub fn context_lines(r: &ContextReport, theme: &Theme) -> Vec<Line<'static>> {
    let palette = ctx_palette(theme);
    let mut out = Vec::new();
    let scale = r.budget.max(r.total).max(1);

    out.push(Line::from(vec![
        Span::styled("  ⛁ Kontext ", bold(theme.text)),
        Span::styled(
            format!(
                "— {} von {} Tokens belegt ({})",
                fmt_tokens(r.total),
                fmt_tokens(r.budget),
                fmt_pct(r.total, r.budget),
            ),
            fg(theme.text_dim),
        ),
        Span::styled(
            if r.managed {
                "  ·  Verwaltung: ctxman"
            } else {
                "  ·  Schätzung: Zeichen/4"
            },
            fg(theme.muted),
        ),
    ]));
    out.push(Line::from(""));

    let cells_total = CTX_ROWS * CTX_COLS;
    let mut flat: Vec<Option<Color>> = Vec::with_capacity(cells_total);
    for (i, seg) in r.segments.iter().enumerate() {
        if seg.tokens == 0 {
            continue;
        }
        let cells = ((seg.tokens * cells_total + scale / 2) / scale).max(1);
        let color = palette[i % palette.len()];
        flat.extend(std::iter::repeat(Some(color)).take(cells));
    }
    flat.truncate(cells_total);
    flat.resize(cells_total, None);
    for row in flat.chunks(CTX_COLS) {
        let mut spans = vec![Span::raw("   ")];
        for cell in row {
            spans.push(match cell {
                Some(c) => Span::styled("█", fg(*c)),
                None => Span::styled("░", fg(theme.border)),
            });
        }
        out.push(Line::from(spans));
    }
    out.push(Line::from(""));

    let width = r
        .segments
        .iter()
        .map(|s| s.label.chars().count())
        .max()
        .unwrap_or(0)
        .max("frei".len());
    for (i, seg) in r.segments.iter().enumerate() {
        let color = palette[i % palette.len()];
        let mut spans = vec![
            Span::raw("   "),
            Span::styled("█ ", fg(color)),
            Span::styled(format!("{:<width$}", seg.label), fg(theme.text)),
            Span::styled(
                format!(
                    "  {:>9} Tokens  ({:>7})",
                    fmt_tokens(seg.tokens),
                    fmt_pct(seg.tokens, scale)
                ),
                fg(theme.text_dim),
            ),
            Span::styled(format!("  · {}", fmt_count(seg.count)), fg(theme.muted)),
        ];
        if let Some(note) = &seg.note {
            spans.push(Span::styled(format!("  · {note}"), fg(theme.muted)));
        }
        out.push(Line::from(spans));
    }

    if r.total <= r.budget {
        let free = r.budget - r.total;
        out.push(Line::from(vec![
            Span::raw("   "),
            Span::styled("░ ", fg(theme.muted)),
            Span::styled(format!("{:<width$}", "frei"), fg(theme.muted)),
            Span::styled(
                format!(
                    "  {:>9} Tokens  ({:>7})",
                    fmt_tokens(free),
                    fmt_pct(free, scale)
                ),
                fg(theme.muted),
            ),
        ]));
    } else {
        out.push(Line::from(vec![
            Span::raw("   "),
            Span::styled(
                format!(
                    "⚠ Budget um {} Tokens überschritten — Kompaktierung steht an.",
                    fmt_tokens(r.total - r.budget)
                ),
                fg(theme.error),
            ),
        ]));
    }
    out
}

// --------------------------------------------------------- JSON & Diff-Styling

struct JsonFmt {
    pretty: bool,
    lines: Vec<Line<'static>>,
    cur: Vec<Span<'static>>,
    theme: Theme,
}

impl JsonFmt {
    fn new(pretty: bool, theme: &Theme) -> Self {
        JsonFmt {
            pretty,
            lines: Vec::new(),
            cur: Vec::new(),
            theme: *theme,
        }
    }

    fn span(&mut self, text: impl Into<String>, style: Style) {
        self.cur.push(Span::styled(text.into(), style));
    }

    fn newline(&mut self, depth: usize) {
        if !self.pretty {
            return;
        }
        let done = std::mem::take(&mut self.cur);
        self.lines.push(Line::from(done));
        if depth > 0 {
            self.cur.push(Span::raw("  ".repeat(depth)));
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        if !self.cur.is_empty() || self.lines.is_empty() {
            let last = std::mem::take(&mut self.cur);
            self.lines.push(Line::from(last));
        }
        self.lines
    }
}

/// Highlightet einen JSON-Wert: `pretty=false` → eine kompakte farbige Zeile,
/// `pretty=true` → mehrere eingerückte Zeilen.
pub fn highlight_json(v: &Value, pretty: bool, theme: &Theme) -> Vec<Line<'static>> {
    let mut f = JsonFmt::new(pretty, theme);
    emit_json(v, &mut f, 0);
    f.finish()
}

fn emit_json(v: &Value, f: &mut JsonFmt, depth: usize) {
    let punct = fg(f.theme.muted);
    match v {
        Value::Object(map) => {
            if map.is_empty() {
                f.span("{}", punct);
                return;
            }
            f.span("{", punct);
            let n = map.len();
            for (i, (k, val)) in map.iter().enumerate() {
                f.newline(depth + 1);
                f.span(format!("\"{}\"", escape_json_str(k)), fg(f.theme.cyan));
                f.span(if f.pretty { ": " } else { ":" }, punct);
                emit_json(val, f, depth + 1);
                if i + 1 < n {
                    f.span(",", punct);
                }
            }
            f.newline(depth);
            f.span("}", punct);
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                f.span("[]", punct);
                return;
            }
            f.span("[", punct);
            let n = arr.len();
            for (i, val) in arr.iter().enumerate() {
                f.newline(depth + 1);
                emit_json(val, f, depth + 1);
                if i + 1 < n {
                    f.span(",", punct);
                }
            }
            f.newline(depth);
            f.span("]", punct);
        }
        Value::String(s) => f.span(format!("\"{}\"", escape_json_str(s)), fg(f.theme.success)),
        Value::Number(num) => f.span(num.to_string(), fg(f.theme.warning)),
        Value::Bool(b) => f.span(b.to_string(), fg(f.theme.violet)),
        Value::Null => f.span("null", fg(f.theme.violet)),
    }
}

fn escape_json_str(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
    quoted
        .get(1..quoted.len().saturating_sub(1))
        .unwrap_or(s)
        .to_string()
}

pub fn looks_like_json(s: &str) -> bool {
    let b = s.as_bytes();
    matches!(b.first(), Some(b'{') | Some(b'[')) && matches!(b.last(), Some(b'}') | Some(b']'))
}

fn looks_like_diff(s: &str) -> bool {
    s.contains("\ndiff --git ")
        || s.starts_with("diff --git ")
        || (s.contains("\n@@ ") && (s.contains("\n--- ") || s.contains("\n+++ ")))
}

/// Färbt eine Zeile eines Unified Diffs (genutzt in Code-Blöcken, Tool-Ausgaben
/// und dem `/diff`-Overlay).
pub fn diff_span(line: &str, theme: &Theme) -> Span<'static> {
    if line.starts_with("diff --git ") || line.starts_with("# ") {
        Span::styled(line.to_string(), bold(theme.accent))
    } else if line.starts_with("@@") {
        Span::styled(line.to_string(), fg(theme.cyan))
    } else if line.starts_with("+++") || line.starts_with("---") {
        Span::styled(line.to_string(), bold(theme.text_dim))
    } else if line.starts_with('+') {
        Span::styled(line.to_string(), fg(theme.success))
    } else if line.starts_with('-') {
        Span::styled(line.to_string(), fg(theme.error))
    } else {
        Span::styled(line.to_string(), fg(theme.text_dim))
    }
}

/// Färbt einen gesamten Diff-Text zeilenweise für das `/diff`-Overlay.
pub fn render_diff_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    text.lines()
        .map(|l| Line::from(vec![Span::raw(" "), diff_span(l, theme)]))
        .collect()
}

fn indent_lines(lines: Vec<Line<'static>>, pad: &str) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut l| {
            let mut spans = Vec::with_capacity(l.spans.len() + 1);
            spans.push(Span::raw(pad.to_string()));
            spans.append(&mut l.spans);
            Line::from(spans)
        })
        .collect()
}

// ------------------------------------------------------------ Markdown-Block

/// Rendert einen mehrzeiligen Markdown-Text: Code-Fences (JSON & Diff
/// gehighlightet), Tabellen, Trennlinien, Überschriften, Listen, Zitate,
/// Inline-Formatierung (`**fett**`, `*kursiv*`, `` `code` ``).
pub fn render_markdown_block(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    let raw: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let line = raw[i];
        let trimmed = line.trim_start();

        // Code-Fence: ```lang … ``` (schließende Fence optional beim Streaming).
        if let Some(lang) = trimmed.strip_prefix("```") {
            let lang = lang.trim().to_string();
            let mut body: Vec<&str> = Vec::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < raw.len() {
                if raw[j].trim_start().starts_with("```") {
                    closed = true;
                    break;
                }
                body.push(raw[j]);
                j += 1;
            }
            out.extend(render_code_block(&lang, &body, theme));
            i = if closed { j + 1 } else { j };
            continue;
        }

        // Horizontale Trennlinie: --- / *** / ___
        if is_horizontal_rule(trimmed) {
            out.push(Line::from(Span::styled(
                "────────────────────────────────────────",
                fg(theme.border),
            )));
            i += 1;
            continue;
        }

        // Tabelle: Kopfzeile mit '|' plus Trennzeile (|---|---|) darunter.
        if line.contains('|') && i + 1 < raw.len() && is_table_separator(raw[i + 1]) {
            let mut rows: Vec<&str> = vec![line];
            let mut j = i + 2;
            while j < raw.len() && raw[j].contains('|') && !raw[j].trim().is_empty() {
                rows.push(raw[j]);
                j += 1;
            }
            out.extend(render_table(&rows, theme));
            i = j;
            continue;
        }

        out.push(Line::from(style_markdown_spans(line, theme)));
        i += 1;
    }
    if out.is_empty() {
        out.push(Line::from(Span::raw(String::new())));
    }
    out
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let clean: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    clean.len() >= 3
        && (clean.chars().all(|c| c == '-')
            || clean.chars().all(|c| c == '*')
            || clean.chars().all(|c| c == '_'))
}

/// Rendert einen Code-Block mit Randbalken `▏ ` und optionalem Sprach-Label.
fn render_code_block(lang: &str, body: &[&str], theme: &Theme) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    if !lang.is_empty() {
        out.push(Line::from(vec![
            Span::styled("╭─ ", fg(theme.border)),
            Span::styled(
                format!(" {lang} "),
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.surface_code)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ──────────────────", fg(theme.border)),
        ]));
    }
    let joined = body.join("\n");
    let is_json =
        lang.eq_ignore_ascii_case("json") || (lang.is_empty() && looks_like_json(joined.trim()));
    if is_json {
        if let Ok(v) = serde_json::from_str::<Value>(joined.trim()) {
            out.extend(bar_lines(highlight_json(&v, true, theme), theme));
            return out;
        }
    }
    let is_diff = lang.eq_ignore_ascii_case("diff") || looks_like_diff(&joined);
    for l in body {
        let content = if is_diff {
            diff_span(l, theme)
        } else {
            Span::styled((*l).to_string(), fg(theme.cyan).bg(theme.surface_code))
        };
        out.push(Line::from(vec![
            Span::styled("▏ ", fg(theme.border)),
            content,
        ]));
    }
    out
}

fn bar_lines(lines: Vec<Line<'static>>, theme: &Theme) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut l| {
            let mut spans = vec![Span::styled("▏ ", fg(theme.border))];
            spans.append(&mut l.spans);
            Line::from(spans)
        })
        .collect()
}

/// Trennzeile einer Markdown-Tabelle, z. B. `|---|:--:|---|`.
pub fn is_table_separator(s: &str) -> bool {
    let t = s.trim();
    t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn split_row(s: &str) -> Vec<(&str, usize)> {
    let t = s.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    // Measure each cell once using the same terminal widths as the renderer.
    t.split('|')
        .map(str::trim)
        .map(|cell| (cell, Span::raw(cell).width()))
        .collect()
}

/// Align Markdown table borders and cells by terminal column.
fn render_table(rows: &[&str], theme: &Theme) -> Vec<Line<'static>> {
    let cells: Vec<_> = rows.iter().map(|r| split_row(r)).collect();
    let cols = cells.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return Vec::new();
    }
    let mut width = vec![0usize; cols];
    for row in &cells {
        for (c, &(_, used)) in row.iter().enumerate() {
            width[c] = width[c].max(used);
        }
    }

    let border = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::from(left);
        for (c, w) in width.iter().enumerate() {
            s.push_str(&"─".repeat(w + 2));
            s.push_str(if c + 1 < cols { mid } else { right });
        }
        Line::from(Span::styled(s, fg(theme.border)))
    };

    let data_row = |row: &[(&str, usize)], header: bool| -> Line<'static> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        spans.push(Span::styled("│", fg(theme.border)));
        for (c, w) in width.iter().enumerate() {
            let (raw, used) = row.get(c).copied().unwrap_or_default();
            let padded = format!(" {raw}{:pad$} ", "", pad = w - used);
            let style = if header {
                bold(theme.accent)
            } else if c == 0 {
                fg(theme.text)
            } else {
                fg(theme.text_dim)
            };
            spans.push(Span::styled(padded, style));
            spans.push(Span::styled("│", fg(theme.border)));
        }
        Line::from(spans)
    };

    let mut out = vec![border("┌", "┬", "┐")];
    if let Some(head) = cells.first() {
        out.push(data_row(head, true));
        out.push(border("├", "┼", "┤"));
    }
    for row in cells.iter().skip(1) {
        out.push(data_row(row, false));
    }
    out.push(border("└", "┴", "┘"));
    out
}

// ------------------------------------------------------------- Markdown-Zeile

/// Stylt EINE Zeile Markdown: Überschriften, Zitate, Aufzählungen, nummerierte
/// Listen sowie inline `**fett**`, `*kursiv*` und `` `code` ``.
pub fn style_markdown_spans(line: &str, theme: &Theme) -> Vec<Span<'static>> {
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];

    let mut spans: Vec<Span<'static>> = Vec::new();
    if !indent.is_empty() {
        spans.push(Span::raw(indent.to_string()));
    }

    if rest.starts_with('#') {
        let hashes = rest.chars().take_while(|&c| c == '#').count();
        let title = rest.trim_start_matches('#').trim_start();
        let col = match hashes {
            1 => theme.accent,
            2 => theme.violet,
            _ => theme.cyan,
        };
        spans.push(Span::styled(title.to_string(), bold(col)));
        return spans;
    }
    if let Some(q) = rest.strip_prefix("> ") {
        spans.push(Span::styled("┃ ", fg(theme.border)));
        spans.extend(style_inline(
            q,
            fg(theme.text_dim).add_modifier(Modifier::ITALIC),
            theme,
        ));
        return spans;
    }
    if let Some(item) = strip_bullet(rest) {
        spans.push(Span::styled("• ", fg(theme.accent)));
        spans.extend(style_inline(item, fg(theme.text), theme));
        return spans;
    }
    if let Some((num, item)) = strip_ordered(rest) {
        spans.push(Span::styled(format!("{num}. "), bold(theme.accent)));
        spans.extend(style_inline(item, fg(theme.text), theme));
        return spans;
    }
    spans.extend(style_inline(rest, fg(theme.text), theme));
    spans
}

fn strip_bullet(s: &str) -> Option<&str> {
    ["- ", "* ", "+ "].iter().find_map(|m| s.strip_prefix(m))
}

fn strip_ordered(s: &str) -> Option<(u32, &str)> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 3 {
        return None;
    }
    let after = &s[digits.len()..];
    let rest = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?;
    Some((digits.parse().ok()?, rest))
}

/// Zerlegt inline-Markdown (`**fett**`, `*kursiv*`, `` `code` ``) in Spans.
pub fn style_inline(text: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        // **fett**
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            if let Some(end) = find_close(&chars, i + 2, &['*', '*']) {
                flush_span(&mut buf, &mut spans, base);
                let inner: String = chars[i + 2..end].iter().collect();
                spans.push(Span::styled(inner, base.add_modifier(Modifier::BOLD)));
                i = end + 2;
                continue;
            }
        }
        // `code`
        if chars[i] == '`' {
            if let Some(end) = find_close(&chars, i + 1, &['`']) {
                flush_span(&mut buf, &mut spans, base);
                let inner: String = chars[i + 1..end].iter().collect();
                spans.push(Span::styled(
                    inner,
                    Style::default().fg(theme.cyan).bg(theme.surface_code),
                ));
                i = end + 1;
                continue;
            }
        }
        // *kursiv* (nicht gefolgt von Leerzeichen)
        if chars[i] == '*'
            && chars
                .get(i + 1)
                .is_some_and(|c| !c.is_whitespace() && *c != '*')
        {
            if let Some(end) = find_close(&chars, i + 1, &['*']) {
                flush_span(&mut buf, &mut spans, base);
                let inner: String = chars[i + 1..end].iter().collect();
                spans.push(Span::styled(inner, base.add_modifier(Modifier::ITALIC)));
                i = end + 1;
                continue;
            }
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush_span(&mut buf, &mut spans, base);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn flush_span(buf: &mut String, spans: &mut Vec<Span<'static>>, base: Style) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), base));
    }
}

fn find_close(chars: &[char], start: usize, delim: &[char]) -> Option<usize> {
    let mut i = start;
    while i + delim.len() <= chars.len() {
        if &chars[i..i + delim.len()] == delim && i > start {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_cells_expand_the_table_and_align_the_header() {
        let md = "| A | B |\n|---|---|\n| 界 | 😀 |";
        let lines = render_markdown_block(md, &Theme::default());
        assert_eq!(lines[0].spans[0].content, "┌────┬────┐");
        assert_eq!(lines[1].spans[1].content, " A  ");
        assert!(lines.iter().all(|line| line.width() == 11));
    }

    #[test]
    fn combining_marks_and_missing_cells_preserve_column_widths() {
        let md = "| AB | C |\n|---|---|\n| e\u{301} |";
        let lines = render_markdown_block(md, &Theme::default());
        assert_eq!(lines[3].spans[1].content, " e\u{301}  ");
        assert_eq!(lines[3].spans[3].content, "   ");
        assert!(lines.iter().all(|line| line.width() == 10));
    }

    #[test]
    fn session_and_turn_lists_show_one_row_per_entry() {
        let theme = Theme::default();
        let text = |lines: &[Line]| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };

        let sessions = vec![crate::SessionInfo {
            path: "a.json".into(),
            modified: std::time::SystemTime::now(),
            turns: 1,
            title: "fix the build".to_string(),
        }];
        let rows = text(&session_lines(&sessions, &theme));
        assert_eq!(rows.len(), 2);
        assert!(rows[1].contains("1 turn") && rows[1].contains("fix the build"));

        let turns = vec!["first\nline two".to_string(), "second".to_string()];
        let rows = text(&turn_lines(&turns, &theme));
        assert_eq!(rows.len(), 3);
        assert!(rows[1].contains("1  first⏎line two"), "{}", rows[1]);
        assert!(rows[2].contains("2  second"));
    }
}
