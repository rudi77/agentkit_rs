//! Rendering des gesamten Antigravity-CLI-Cockpits (Header, rahmenloser
//! Verlauf mit Willkommens-Banner, Live-Aktivität & Sub-Agenten, schwebende
//! Autocomplete-Popups, abgerundeter Prompt-Composer, Cockpit-Statuszeile und
//! interaktive Modals für Freigabe, MCP, Diff und Tastenkürzel).

use std::sync::atomic::Ordering;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};
use ratatui::Frame;

use crate::memory::one_line;

use super::autocomplete::{AutocompletePopup, PopupKind};
use super::input::{input_avail, InputLayout, INPUT_PREFIX_W};
use super::markdown::{note_line, render_diff_lines, welcome_lines};
use super::theme::{bold, fg, SPINNER, USAGE_TIPS};
use super::transcript::{row_ends, visible};
use super::{fmt_dauer, App, Overlay, AKTIV_MAX};

/// Maximale sichtbare Zeilen im schwebenden Autocomplete-Popup.
const POPUP_MAX_ROWS: usize = 8;

pub const APPROVAL_CHOICES: &[&str] = &["Run once", "Auto for this session and run", "Reject"];

/// Zeichnet einen kompletten Frame des Antigravity-Cockpits.
pub fn draw_app(app: &mut App, f: &mut Frame) {
    let area = f.area();
    if area.width < 12 || area.height < 6 {
        app.approval_armed = false;
        app.approval_sel = 0;
        return;
    }

    let input_lay = app.input.layout(input_avail(area.width));
    let input_h = if app.pending.is_some() {
        // Reserve room for the wrapped command above the choices.
        (area.height / 2).max(8).min(area.height.saturating_sub(4))
    } else {
        (input_lay.rows.len().min(8) as u16 + 2).min(area.height.saturating_sub(4))
    };

    let activity_h = activity_height(app);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),          // Schlanke Kopfzeile
            Constraint::Min(2),             // Rahmenloser Verlauf (inkl. Willkommen)
            Constraint::Length(activity_h), // Live-Spinner, Sub-Agenten, Tipp, Queue
            Constraint::Length(input_h),    // Abgerundeter Prompt-Composer / Freigabe
            Constraint::Length(1),          // Cockpit-Statuszeile (Fußzeile)
        ])
        .split(area);

    draw_header(app, f, chunks[0]);
    draw_transcript(app, f, chunks[1]);
    if activity_h > 0 {
        draw_activity(app, f, chunks[2]);
    }
    if app.pending.is_some() {
        draw_approval_card(app, f, chunks[3]);
    } else {
        draw_composer(app, f, chunks[3], input_lay);
    }
    draw_status_footer(app, f, chunks[4]);
    // Keyboard focus is on the approval card, even when an overlay was open.
    if app.pending.is_some() {
        return;
    }

    // Schwebendes Autocomplete-Popup direkt über dem Composer.
    if app.overlay.is_none() {
        if let Some(popup) = &app.popup {
            draw_autocomplete_popup(app, f, popup, chunks[3]);
        }
    }

    // Voll-/Zentral-Overlays (MCP, Diff, Hilfe) legen sich sauber über den Verlauf.
    // Scroll-Positionen werden beim Zeichnen direkt zurückgeklemmt, damit nach `End`
    // (`usize::MAX / 2`) sofort wieder nach oben gescrollt werden kann.
    if matches!(app.overlay, Some(Overlay::Mcp)) {
        draw_mcp_modal(app, f, area);
    } else if let Some(overlay) = app.overlay.as_mut() {
        let theme = app.theme;
        match overlay {
            Overlay::Mcp => {}
            Overlay::Diff {
                content,
                files,
                scroll,
            } => draw_diff_modal(&theme, f, area, content, *files, scroll),
            Overlay::Help { scroll } => {
                draw_help_modal(&theme, &app.extra_commands, f, area, scroll)
            }
        }
    }
}

/// Berechnet die benötigte Höhe der Live-Aktivitätszone direkt über dem Composer.
fn activity_height(app: &App) -> u16 {
    let mut h = 0u16;
    if app.is_busy() {
        h += 1; // Spinner-Zeile
        if !app.aktiv.is_empty() {
            h += 1 + app.aktiv.len().min(AKTIV_MAX) as u16; // "Sub-Agenten (N)" + Zeilen
        }
        if app.show_tips && app.running.is_some() {
            h += 1; // Rotierender Kurz-Tipp
        }
    }
    if !app.queue.is_empty() {
        h += 1; // Vorgemerkte Eingaben
    }
    h
}

// ------------------------------------------------------------------ Kopfzeile

fn draw_header(app: &App, f: &mut Frame, area: Rect) {
    let t = &app.theme;
    let spinner = SPINNER[app.tick % SPINNER.len()];

    let mut left: Vec<Span<'static>> = vec![
        Span::styled(" ✦ ", bold(t.accent)),
        Span::styled("agentkit", bold(t.text)),
        Span::styled("  ·  ", fg(t.border)),
        Span::styled(app.workspace_short.clone(), fg(t.text_dim)),
    ];
    if let Some(branch) = &app.git_branch {
        left.push(Span::styled(format!(" ({branch})"), fg(t.cyan)));
    }

    let mut right: Vec<Span<'static>> = Vec::new();
    match &app.running {
        Some(run) => {
            let wer = match app.aktiv.len() {
                0 => "Agent".to_string(),
                1 => "Agent + 1 Sub-Agent".to_string(),
                n => format!("Agent + {n} Sub-Agenten"),
            };
            let text = if run.cancel.load(Ordering::Relaxed) {
                format!("{spinner} bricht ab …")
            } else {
                format!(
                    "{spinner} {wer} · Schritt {} · {}",
                    run.step.max(1),
                    fmt_dauer(run.started)
                )
            };
            right.push(Span::styled(text, bold(t.warning)));
        }
        None if app.shell_running.is_some() => {
            let sh = app.shell_running.as_ref().unwrap();
            let text = if sh.cancel.load(Ordering::Relaxed) {
                format!("{spinner} bricht Shell ab …")
            } else {
                format!(
                    "{spinner} $ {} · {}",
                    one_line(&sh.cmd, 28),
                    fmt_dauer(sh.started)
                )
            };
            right.push(Span::styled(text, bold(t.warning)));
        }
        None if app.starting.is_some() => {
            right.push(Span::styled(
                format!("{spinner} startet …"),
                bold(t.warning),
            ));
        }
        None if app.mcp_retry.is_some() => {
            right.push(Span::styled(
                format!("{spinner} MCP retry …"),
                bold(t.warning),
            ));
        }
        None => {
            right.push(Span::styled("● bereit", fg(t.success)));
        }
    }

    if app.details {
        right.push(Span::styled("  ·  ", fg(t.border)));
        right.push(Span::styled("Details", bold(t.violet)));
    }
    if app.usage.total() > 0 {
        right.push(Span::styled("  ·  ", fg(t.border)));
        right.push(Span::styled(
            format!("{} Tok", crate::fmt_usage(&app.usage)),
            fg(t.muted),
        ));
    }
    if !app.hub.is_empty() {
        let on = app.hub.servers.iter().filter(|s| s.is_enabled()).count();
        right.push(Span::styled("  ·  ", fg(t.border)));
        right.push(Span::styled(
            format!("MCP {on}/{}", app.hub.servers.len()),
            fg(t.violet),
        ));
    }
    right.push(Span::raw(" "));

    let line = split_left_right(left, right, usize::from(area.width));
    f.render_widget(
        Paragraph::new(line).style(Style::default().bg(t.surface_header)),
        area,
    );
}

// ----------------------------------------------------------------- Transcript

/// Welcome banner lines (empty when hidden), followed by an empty line.
pub(super) fn banner_lines(app: &App, inner_w: u16) -> Vec<Line<'static>> {
    if !app.show_welcome {
        return Vec::new();
    }
    let mode_lbl = app.mode_short_label();
    let mut lines = welcome_lines(
        &app.model_label,
        &app.workspace_short,
        app.git_branch.as_deref(),
        &mode_lbl,
        inner_w,
        app.hide_logo,
        &app.theme,
    );
    lines.push(Line::default());
    lines
}

/// The visible part of the transcript: the lines that cover the viewport, the
/// rows of the first of them above the viewport, and the largest scroll offset.
pub(super) struct TranscriptView {
    pub lines: Vec<Line<'static>>,
    pub offset: u16,
    pub max_scroll: usize,
}

/// Clamps `app.scroll` to the welcome banner plus the transcript (or the
/// detail view) wrapped at `inner_w` and returns the lines that cover the
/// `inner_h` rows from there.
///
/// Only new or changed transcript lines are wrapped, and only the visible
/// lines are cloned and rendered (#314): a frame no longer costs time in
/// proportion to the whole scrollback, which is kept in full.
pub(super) fn transcript_view(app: &mut App, inner_w: u16, inner_h: u16) -> TranscriptView {
    let banner = banner_lines(app, inner_w);
    let banner_ends = row_ends(&banner, inner_w);
    let banner_rows = banner_ends.last().copied().unwrap_or(0);
    let source = if app.details {
        &mut app.detail_lines
    } else {
        &mut app.lines
    };
    let total_rows = banner_rows + source.layout(inner_w).last().copied().unwrap_or(0);
    let height = usize::from(inner_h);
    let max_scroll = total_rows.saturating_sub(height);
    app.last_viewport_h = height.max(1);
    app.scroll = if app.follow {
        max_scroll
    } else {
        app.scroll.min(max_scroll)
    };
    if app.scroll >= max_scroll {
        app.follow = true;
    }

    let (from, to) = (app.scroll, app.scroll + height);
    let source = if app.details {
        &app.detail_lines
    } else {
        &app.lines
    };
    let (b_start, b_offset, b_end) = visible(&banner_ends, from, to);
    let (t_start, t_offset, t_end) = visible(
        source.ends(),
        from.saturating_sub(banner_rows),
        to.saturating_sub(banner_rows),
    );
    let offset = if b_start < b_end { b_offset } else { t_offset };
    let mut lines = banner;
    lines.truncate(b_end);
    lines.drain(..b_start);
    lines.extend(source[t_start..t_end].iter().cloned());
    // Ratatui keeps the scroll offset and its row counter (up to offset +
    // height) in `u16`. The offset lies within the first visible line, so it
    // only overflows for one line taller than 65535 rows; that line then
    // shows from a clamped row.
    let limit = u16::MAX - inner_h;
    TranscriptView {
        lines,
        offset: u16::try_from(offset).map_or(limit, |o| o.min(limit)),
        max_scroll,
    }
}

fn draw_transcript(app: &mut App, f: &mut Frame, area: Rect) {
    // 1 Spalte rechts für die dezente Scrollbar reservieren.
    let content_area = Rect {
        width: area.width.saturating_sub(1).max(1),
        ..area
    };
    let view = transcript_view(app, content_area.width, content_area.height);
    let max_scroll = view.max_scroll;
    f.render_widget(
        Paragraph::new(Text::from(view.lines))
            .wrap(Wrap { trim: false })
            .scroll((view.offset, 0)),
        content_area,
    );
    let t = &app.theme;

    // Dezente Scrollbar nur wenn der Inhalt höher als der Viewport ist.
    if max_scroll > 0 && area.width >= 4 {
        let mut sb_state = ScrollbarState::new(max_scroll).position(app.scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(fg(t.border))
            .thumb_style(fg(t.accent));
        f.render_stateful_widget(scrollbar, area, &mut sb_state);
    }

    // Schwebender Hinweis unten rechts, wenn nach oben gescrollt wurde.
    if !app.follow && app.scroll < max_scroll && area.height >= 3 && area.width >= 30 {
        let pill_txt = " ↓ Neuere Zeilen (End) ";
        let pill_w = pill_txt.chars().count() as u16;
        let pill_area = Rect {
            x: area.x + area.width.saturating_sub(pill_w + 2),
            y: area.y + area.height - 1,
            width: pill_w,
            height: 1,
        };
        f.render_widget(Clear, pill_area);
        f.render_widget(
            Paragraph::new(Span::styled(
                pill_txt,
                Style::default()
                    .fg(t.accent)
                    .bg(t.surface_popup)
                    .add_modifier(Modifier::BOLD),
            )),
            pill_area,
        );
    }
}

// ------------------------------------------------------------ Live-Aktivität

fn draw_activity(app: &App, f: &mut Frame, area: Rect) {
    let t = &app.theme;
    let spinner = SPINNER[app.tick % SPINNER.len()];
    let mut lines: Vec<Line<'static>> = Vec::new();

    if let Some(run) = &app.running {
        let status_txt = if run.cancel.load(Ordering::Relaxed) {
            format!("  {spinner} Breche laufenden Schritt ab …")
        } else {
            format!(
                "  {spinner} Arbeitet … · Schritt {} · {}",
                run.step.max(1),
                fmt_dauer(run.started)
            )
        };
        let left = vec![Span::styled(status_txt, bold(t.accent))];
        let right = vec![Span::styled("Esc abbrechen  ", fg(t.muted))];
        lines.push(split_left_right(left, right, usize::from(area.width)));
    } else if let Some(sh) = &app.shell_running {
        let status_txt = if sh.cancel.load(Ordering::Relaxed) {
            format!("  {spinner} Breche Shell-Befehl ab …")
        } else {
            format!(
                "  {spinner} $ {} · {}",
                one_line(&sh.cmd, 60),
                fmt_dauer(sh.started)
            )
        };
        let left = vec![Span::styled(status_txt, bold(t.warning))];
        let right = vec![Span::styled("Esc abbrechen  ", fg(t.muted))];
        lines.push(split_left_right(left, right, usize::from(area.width)));
    } else if app.starting.is_some() {
        lines.push(Line::from(Span::styled(
            format!("  {spinner} Initialisiere Agent & Werkzeuge …"),
            bold(t.accent),
        )));
    } else if let Some(retry) = &app.mcp_retry {
        let status_txt = if retry.cancelled {
            format!("  {spinner} MCP handshake finishes in the background …")
        } else {
            format!("  {spinner} Connecting MCP servers again …")
        };
        let left = vec![Span::styled(status_txt, bold(t.warning))];
        let right = vec![Span::styled("Esc cancel  ", fg(t.muted))];
        lines.push(split_left_right(left, right, usize::from(area.width)));
    }

    // Laufende Sub-Agenten / Schwarm-Mitglieder als ruhiger Baum.
    if !app.aktiv.is_empty() {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("Sub-Agenten ({})", app.aktiv.len()), bold(t.violet)),
        ]));
        let ab = app.aktiv.len().saturating_sub(AKTIV_MAX);
        let slice = &app.aktiv[ab..];
        for (idx, a) in slice.iter().enumerate() {
            let branch = if idx + 1 == slice.len() {
                "└─"
            } else {
                "├─"
            };
            lines.push(Line::from(vec![
                Span::styled(format!("    {branch} "), fg(t.border)),
                Span::styled(format!("{spinner} "), fg(t.warning)),
                Span::styled(one_line(&a.source, 28), bold(t.cyan)),
                Span::styled(
                    format!(
                        " · Schritt {} · {} Tools · {}  ",
                        a.step.max(1),
                        a.tools,
                        fmt_dauer(a.started)
                    ),
                    fg(t.muted),
                ),
                Span::styled(one_line(&a.zuletzt, 50), fg(t.text_dim)),
            ]));
        }
    }

    // Rotierender Tipp unter dem Spinner (wechselt alle ~8 Sekunden).
    if app.show_tips && app.running.is_some() && !USAGE_TIPS.is_empty() {
        let tip = USAGE_TIPS[(app.tick / 80) % USAGE_TIPS.len()];
        lines.push(Line::from(vec![
            Span::styled("    ↳ Tipp: ", fg(t.muted)),
            Span::styled(tip, fg(t.muted).add_modifier(Modifier::ITALIC)),
        ]));
    }

    // Type-ahead-Warteschlange anzeigen.
    if !app.queue.is_empty() {
        let first = app.queue.front().map(String::as_str).unwrap_or("");
        lines.push(Line::from(vec![
            Span::styled(
                format!("  ↳ Vorgemerkt ({}): ", app.queue.len()),
                bold(t.cyan),
            ),
            Span::styled(one_line(first, 72), fg(t.text_dim)),
        ]));
    }

    f.render_widget(Paragraph::new(lines), area);
}

// ------------------------------------------------------------ Prompt-Composer

fn draw_composer(app: &App, f: &mut Frame, area: Rect, lay: InputLayout) {
    let t = &app.theme;
    let InputLayout {
        rows,
        cursor_row,
        cursor_col,
    } = lay;

    let raw_text = app.input.text();
    let is_shell = raw_text.starts_with('!');
    let is_slash = raw_text.starts_with('/');

    let border_col = if is_shell {
        t.warning
    } else if is_slash {
        t.cyan
    } else if app.plan_mode {
        t.violet
    } else if app.running.is_some() || app.shell_running.is_some() || app.mcp_retry.is_some() {
        t.border
    } else {
        t.border_active
    };

    let (glyph, glyph_col) = if is_shell {
        ("! ", t.warning)
    } else if is_slash {
        ("❯ ", t.cyan)
    } else if app.plan_mode {
        ("◆ ", t.violet)
    } else {
        ("❯ ", t.accent)
    };

    let visible = usize::from(area.height).saturating_sub(2).max(1);
    let offset = cursor_row.saturating_sub(visible - 1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows.len());
    if app.input.is_empty() {
        let placeholder = if app.pending_plan.is_some() {
            "Plan freigeben: [1] auto · [2] mit Rückfrage · [n] verwerfen · oder Feedback …"
        } else if app.plan_mode_changed() {
            "Plan mode changed · Enter queue next task · Esc cancel"
        } else if app.running.is_some() {
            "F4 send to current run · Enter queue next task · Esc cancel"
        } else if app.is_busy() {
            "Enter queue next task · Esc cancel"
        } else if app.plan_mode {
            "Aufgabe zum Planen beschreiben (Shift+Tab verlässt Plan-Modus) …"
        } else {
            "Frage stellen, / für Befehle, @ für Dateien, ! für Shell …"
        };
        lines.push(Line::from(vec![
            Span::styled(glyph, bold(glyph_col)),
            Span::styled(placeholder, fg(t.muted).add_modifier(Modifier::ITALIC)),
        ]));
    } else {
        for (i, row) in rows.into_iter().enumerate() {
            let prefix = if i == 0 { glyph } else { "  " };
            let text_col = if is_shell { t.warning } else { t.text };
            lines.push(Line::from(vec![
                Span::styled(prefix, bold(glyph_col)),
                Span::styled(row, fg(text_col)),
            ]));
        }
    }

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(fg(border_col));

    // Dezenter Titel nur in Sonderzuständen — im Leerlauf bleibt der Rahmen
    // vollkommen ruhig wie in der Antigravity CLI.
    if is_shell {
        block = block.title(Span::styled(" Shell-Direktausführung ", bold(t.warning)));
    } else if app.running.is_some() && !app.queue.is_empty() {
        block = block.title(Span::styled(
            format!(" {} vorgemerkt ", app.queue.len()),
            fg(t.cyan),
        ));
    } else if app.pending_plan.is_some() {
        block = block.title(Span::styled(" Plan wartet auf Freigabe ", bold(t.violet)));
    }

    if !app.images.is_empty() {
        block = block.title(Span::styled(
            format!(" Images: {} · /image clear ", app.images.len()),
            bold(t.cyan),
        ));
    }
    let input = Paragraph::new(Text::from(lines))
        .scroll((offset as u16, 0))
        .block(block);
    f.render_widget(input, area);

    // Cursor nur anzeigen, wenn kein Modal den Fokus hält.
    if app.overlay.is_none() {
        let cx = (area.x + 2 + (INPUT_PREFIX_W + cursor_col) as u16)
            .min(area.x + area.width.saturating_sub(3));
        let cy =
            (area.y + 1 + (cursor_row - offset) as u16).min(area.y + area.height.saturating_sub(2));
        f.set_cursor_position((cx, cy));
    }
}

// ------------------------------------------------------------ Freigabe-Karte

fn draw_approval_card(app: &mut App, f: &mut Frame, area: Rect) {
    let t = &app.theme;
    let Some((cmd, _)) = &app.pending else {
        return;
    };
    if area.height < 6 || area.width < 42 {
        app.approval_armed = false;
        app.approval_sel = 0;
        f.render_widget(Paragraph::new("Resize to review or Esc to reject"), area);
        return;
    }
    let hint = if app.approval_armed {
        " Enter confirm · ↑↓ select · Esc reject "
    } else {
        " ↑ Run once · ↓ Auto · Esc reject "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            " ⚠ Shell-Freigabe erforderlich ",
            bold(t.warning),
        ))
        .title_bottom(Span::styled(hint, fg(t.muted)))
        .border_style(fg(t.warning))
        .style(Style::default().bg(t.surface_popup));

    // Keep the choices visible while paging through the wrapped command.
    let inner = block.inner(area);
    let height = inner.height.saturating_sub(APPROVAL_CHOICES.len() as u16);
    let command = Paragraph::new(crate::visible_text(cmd))
        .style(fg(t.text).bg(t.surface_code))
        .wrap(Wrap { trim: false });
    let rows = command.line_count(inner.width);
    let pages = rows.div_ceil(usize::from(height)).max(1);
    app.approval_page = app.approval_page.min((pages - 1) as u16);
    let block = if pages > 1 {
        let page = usize::from(app.approval_page) + 1;
        block.title_top(Line::from(format!(" PgUp/PgDn {page}/{pages} ")).right_aligned())
    } else {
        block
    };
    f.render_widget(block, area);
    let offset = app.approval_page.saturating_mul(height);
    f.render_widget(
        command.scroll((offset, 0)),
        Rect::new(inner.x, inner.y, inner.width, height),
    );
    for (idx, label) in APPROVAL_CHOICES.iter().enumerate() {
        let selected = app.approval_armed && idx == app.approval_sel;
        let line = if selected {
            Line::styled(format!(" ❯ {label}"), bold(t.accent).bg(t.surface_select))
        } else {
            Line::styled(format!("   {label}"), fg(t.text_dim))
        };
        let y = inner.y + height + idx as u16;
        f.render_widget(line, Rect::new(inner.x, y, inner.width, 1));
    }
}

// ---------------------------------------------------------- Cockpit-Fußzeile

fn draw_status_footer(app: &App, f: &mut Frame, area: Rect) {
    let t = &app.theme;
    let ask = app.approval_mode.load(Ordering::Relaxed);

    let mut left: Vec<Span<'static>> = vec![Span::raw(" ")];
    if app.plan_mode {
        let label = if app.plan_mode_changed() {
            "◆ Plan next turn"
        } else {
            "◆ Plan"
        };
        left.push(Span::styled(label, bold(t.violet)));
        if app.pending_plan.is_some() {
            left.push(Span::styled(" (Freigabe)", fg(t.warning)));
        }
    } else if ask {
        left.push(Span::styled("▸ Nachfragen", bold(t.accent)));
        if app.allow_anzahl > 0 {
            left.push(Span::styled(
                format!(" (+{} allow)", app.allow_anzahl),
                fg(t.muted),
            ));
        }
    } else {
        left.push(Span::styled("⚡ Auto", bold(t.warning)));
    }

    left.push(Span::styled("  ·  ", fg(t.border)));
    left.push(Span::styled(app.model_label.clone(), fg(t.cyan)));

    if let Some((used, budget)) = app.ctx_usage {
        if let Some(pct) = used.saturating_mul(100).checked_div(budget) {
            let ctx_col = if pct >= 85 {
                t.error
            } else if pct >= 60 {
                t.warning
            } else {
                t.success
            };
            left.push(Span::styled("  ·  ", fg(t.border)));
            left.push(Span::styled(format!("⛁ {pct}%"), fg(ctx_col)));
        }
    }

    if let Some((msg, _)) = &app.toast {
        left.push(Span::styled("  ·  ", fg(t.border)));
        left.push(Span::styled(msg.clone(), bold(t.warning)));
    }

    let right = if app.pending.is_some() {
        vec![
            Span::styled("↑↓", t.key_badge()),
            Span::styled(" wählen  ", fg(t.muted)),
            Span::styled("Enter", t.key_badge()),
            Span::styled(" bestätigen  ", fg(t.muted)),
            Span::styled("Esc", t.key_badge()),
            Span::styled(" ablehnen ", fg(t.muted)),
        ]
    } else if matches!(app.overlay, Some(Overlay::Mcp)) {
        if app.mcp_tool_sel.is_some() {
            vec![
                Span::styled("↑↓", t.key_badge()),
                Span::styled(" wählen  ", fg(t.muted)),
                Span::styled("Space/Enter", t.key_badge()),
                Span::styled(" an/aus  ", fg(t.muted)),
                Span::styled("Esc/←", t.key_badge()),
                Span::styled(" zurück ", fg(t.muted)),
            ]
        } else {
            vec![
                Span::styled("↑↓", t.key_badge()),
                Span::styled(" wählen  ", fg(t.muted)),
                Span::styled("Space", t.key_badge()),
                Span::styled(" an/aus  ", fg(t.muted)),
                Span::styled("Enter/→", t.key_badge()),
                Span::styled(" Tools  ", fg(t.muted)),
                Span::styled("Esc", t.key_badge()),
                Span::styled(" schließen ", fg(t.muted)),
            ]
        }
    } else if matches!(app.overlay, Some(Overlay::Diff { .. })) {
        vec![
            Span::styled("↑↓/PgUp/PgDn", t.key_badge()),
            Span::styled(" scrollen  ", fg(t.muted)),
            Span::styled("r", t.key_badge()),
            Span::styled(" neu laden  ", fg(t.muted)),
            Span::styled("Esc", t.key_badge()),
            Span::styled(" schließen ", fg(t.muted)),
        ]
    } else if matches!(app.overlay, Some(Overlay::Help { .. })) {
        vec![
            Span::styled("↑↓", t.key_badge()),
            Span::styled(" scrollen  ", fg(t.muted)),
            Span::styled("Esc/?", t.key_badge()),
            Span::styled(" schließen ", fg(t.muted)),
        ]
    } else if app.popup.is_some() {
        vec![
            Span::styled("↑↓", t.key_badge()),
            Span::styled(" wählen  ", fg(t.muted)),
            Span::styled("Tab/Enter", t.key_badge()),
            Span::styled(" übernehmen  ", fg(t.muted)),
            Span::styled("Esc", t.key_badge()),
            Span::styled(" schließen ", fg(t.muted)),
        ]
    } else {
        vec![
            Span::styled("Shift+Tab", t.key_badge()),
            Span::styled(" Modus  ", fg(t.muted)),
            Span::styled("Ctrl+O", t.key_badge()),
            Span::styled(
                if app.details {
                    " kompakt  "
                } else {
                    " Details  "
                },
                fg(t.muted),
            ),
            Span::styled("Ctrl+R", t.key_badge()),
            Span::styled(" Diff  ", fg(t.muted)),
            Span::styled("?", t.key_badge()),
            Span::styled(" Hilfe ", fg(t.muted)),
        ]
    };

    let line = split_left_right(left, right, usize::from(area.width));
    f.render_widget(Paragraph::new(line), area);
}

// -------------------------------------------------- Schwebendes Autocomplete

fn draw_autocomplete_popup(
    app: &App,
    f: &mut Frame,
    popup: &AutocompletePopup,
    composer_area: Rect,
) {
    let t = &app.theme;
    let total = popup.items.len();
    if total == 0 || composer_area.y < 3 {
        return;
    }

    let visible = total.min(POPUP_MAX_ROWS);
    let height = (visible as u16 + 2).min(composer_area.y);
    let width = composer_area.width.min(92);
    let area = Rect {
        x: composer_area.x,
        y: composer_area.y.saturating_sub(height),
        width,
        height,
    };

    let scroll = if popup.selected >= visible {
        popup.selected + 1 - visible
    } else {
        0
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible);
    for (idx, item) in popup.items.iter().enumerate().skip(scroll).take(visible) {
        let selected = idx == popup.selected;
        let bg = if selected {
            t.surface_select
        } else {
            t.surface_popup
        };
        let ptr = if selected { "› " } else { "  " };
        let label_col = if popup.kind == PopupKind::Slash {
            t.cyan
        } else {
            t.accent
        };

        let mut head = item.label.clone();
        if !item.hint.is_empty() && popup.kind == PopupKind::Slash {
            head.push(' ');
            head.push_str(&item.hint);
        }
        let col_w = 28usize.min(usize::from(width) / 2);
        let head_padded = format!("{:<w$}", one_line(&head, col_w), w = col_w);
        let desc_max = usize::from(width).saturating_sub(col_w + 6);
        let desc_txt = if !item.desc.is_empty() {
            one_line(&item.desc, desc_max)
        } else {
            item.hint.clone()
        };

        let row_len = 2 + head_padded.chars().count() + 1 + desc_txt.chars().count();
        let fill = usize::from(width).saturating_sub(2 + row_len);

        lines.push(Line::from(vec![
            Span::styled(ptr, Style::default().fg(t.accent).bg(bg)),
            Span::styled(
                head_padded,
                Style::default()
                    .fg(label_col)
                    .bg(bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                desc_txt,
                Style::default()
                    .fg(if selected { t.text } else { t.text_dim })
                    .bg(bg),
            ),
            Span::styled(" ".repeat(fill), Style::default().bg(bg)),
        ]));
    }

    let title = match popup.kind {
        PopupKind::Slash if popup.query.is_empty() => format!(" Befehle ({total}) "),
        PopupKind::Slash => format!(" Befehle · /{} ({total}) ", popup.query),
        PopupKind::Mention if popup.query.is_empty() => format!(" Dateien im Workspace ({total}) "),
        PopupKind::Mention => format!(" Dateien · @{} ({total}) ", popup.query),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(title, bold(t.accent)))
        .border_style(fg(t.border_active))
        .style(Style::default().bg(t.surface_popup));

    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

// --------------------------------------------------------------- Modal: MCP

fn draw_mcp_modal(app: &App, f: &mut Frame, full: Rect) {
    let t = &app.theme;
    let area = centered_rect(full, 82, 74);
    f.render_widget(Clear, area);

    match app.mcp_tool_sel {
        Some(sel) => draw_mcp_tools_inner(app, f, area, sel, t),
        None => draw_mcp_servers_inner(app, f, area, t),
    }
}

/// Draws the list of an MCP panel so far scrolled down that the `selected`
/// lines are visible, or the first of them if they do not all fit.
pub(super) fn draw_mcp_list(
    f: &mut Frame,
    area: Rect,
    block: Block,
    lines: Vec<Line<'static>>,
    selected: std::ops::Range<usize>,
) {
    let inner = block.inner(area);
    let ends = super::transcript::row_ends(&lines[..selected.end], inner.width);
    let rows = |lines: usize| lines.checked_sub(1).map_or(0, |last| ends[last]);
    let offset = rows(selected.end)
        .saturating_sub(usize::from(inner.height))
        .min(rows(selected.start));
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0))
            .block(block),
        area,
    );
}

fn draw_mcp_servers_inner(app: &App, f: &mut Frame, area: Rect, t: &super::theme::Theme) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selection = 0..0;
    if app.hub.is_empty() {
        lines.push(note_line(
            "Keine MCP-Server. Lege eine .mcp.json an oder starte mit --mcp-config <datei>.",
            t.muted,
        ));
    }
    for (i, s) in app.hub.servers.iter().enumerate() {
        let (dot, col) = if s.is_enabled() {
            ("●", t.success)
        } else if s.is_connected() {
            ("○", t.text_dim)
        } else {
            ("✗", t.error)
        };
        let detail = match s.last_error() {
            Some(e) => format!("not connected: {}", one_line(&e, 60)),
            None => {
                let (aktiv, angeboten) = (s.active_tool_count(), s.tool_count());
                let gefiltert = if aktiv < angeboten {
                    " (gefiltert)"
                } else {
                    ""
                };
                format!(
                    "{}{gefiltert} · mcp__{}__*",
                    crate::mcp::tool_count_label(aktiv, angeboten),
                    s.name()
                )
            }
        };
        let selected = i == app.mcp_sel;
        let bg = if selected {
            t.surface_select
        } else {
            t.surface_popup
        };
        let ptr = if selected { " › " } else { "   " };
        let first = lines.len();
        lines.push(Line::from(vec![
            Span::styled(ptr, Style::default().fg(t.accent).bg(bg)),
            Span::styled(format!("{dot} "), Style::default().fg(col).bg(bg)),
            Span::styled(
                format!("{:<20} ", s.name()),
                Style::default()
                    .fg(if selected { t.text } else { col })
                    .bg(bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(detail, Style::default().fg(t.muted).bg(bg)),
        ]));
        let unbekannt = s.unknown_tools();
        if !unbekannt.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("       unbekannt in 'tools': {}", unbekannt.join(", ")),
                fg(t.warning),
            )));
        }
        if selected {
            selection = first..lines.len();
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::uniform(1))
        .title(Span::styled(" ✦ MCP-Server ", bold(t.violet)))
        .title_bottom(Line::from(Span::styled(
            " Space on/off · Enter/→ tools · r retry · Esc close ",
            fg(t.muted),
        )))
        .border_style(fg(t.violet))
        .style(Style::default().bg(t.surface_popup));
    draw_mcp_list(f, area, block, lines, selection);
}

fn draw_mcp_tools_inner(app: &App, f: &mut Frame, area: Rect, sel: usize, t: &super::theme::Theme) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selection = 0..0;
    let titel = match app.hub.servers.get(app.mcp_sel) {
        Some(server) => {
            let tools = server.tool_names();
            if tools.is_empty() {
                lines.push(note_line("Dieser Server bietet keine Tools an.", t.muted));
            }
            for (i, tool) in tools.iter().enumerate() {
                let (dot, col) = if server.is_tool_enabled(tool) {
                    ("●", t.success)
                } else {
                    ("○", t.muted)
                };
                let selected = i == sel;
                let bg = if selected {
                    t.surface_select
                } else {
                    t.surface_popup
                };
                let ptr = if selected { " › " } else { "   " };
                lines.push(Line::from(vec![
                    Span::styled(ptr, Style::default().fg(t.accent).bg(bg)),
                    Span::styled(format!("{dot} "), Style::default().fg(col).bg(bg)),
                    Span::styled(
                        tool.clone(),
                        Style::default()
                            .fg(if selected { t.text } else { col })
                            .bg(bg)
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                ]));
                if selected {
                    selection = lines.len() - 1..lines.len();
                }
            }
            format!(" ✦ MCP '{}' · Tools ", server.name())
        }
        None => " ✦ MCP-Tools ".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::uniform(1))
        .title(Span::styled(titel, bold(t.violet)))
        .title_bottom(Line::from(Span::styled(
            " Space/Enter an/aus · Esc/← zurück ",
            fg(t.muted),
        )))
        .border_style(fg(t.violet))
        .style(Style::default().bg(t.surface_popup));
    draw_mcp_list(f, area, block, lines, selection);
}

// -------------------------------------------------------------- Modal: Diff

fn draw_diff_modal(
    t: &super::theme::Theme,
    f: &mut Frame,
    full: Rect,
    content: &str,
    files: usize,
    scroll: &mut usize,
) {
    let area = centered_rect(full, 90, 84);
    f.render_widget(Clear, area);

    let title = if files == 0 {
        " ✦ Git Diff · keine Änderungen ".to_string()
    } else if files == 1 {
        " ✦ Git Diff · 1 geänderte Datei ".to_string()
    } else {
        format!(" ✦ Git Diff · {files} geänderte Dateien ")
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(title, bold(t.accent)))
        .title_bottom(Line::from(Span::styled(
            " ↑↓ / j k / PgUp PgDn scrollen · r aktualisieren · Esc schließen ",
            fg(t.muted),
        )))
        .border_style(fg(t.accent))
        .style(Style::default().bg(t.surface_popup));

    let inner_h = area.height.saturating_sub(2) as usize;
    let max_scroll = content.lines().count().saturating_sub(inner_h);
    *scroll = (*scroll).min(max_scroll);
    let clamped = *scroll;

    // Only the lines in view: `Paragraph::scroll` ends at 65,535, and a large
    // diff need not be formatted for every frame.
    let visible = content.lines().skip(clamped).take(inner_h);
    let visible = visible.collect::<Vec<_>>().join("\n");
    let para = Paragraph::new(Text::from(render_diff_lines(&visible, t))).block(block);
    f.render_widget(para, area);

    if max_scroll > 0 {
        let mut sb = ScrollbarState::new(max_scroll).position(clamped);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(fg(t.accent))
            .track_style(fg(t.border));
        f.render_stateful_widget(scrollbar, area, &mut sb);
    }
}

// -------------------------------------------------------------- Modal: Hilfe

fn draw_help_modal(
    t: &super::theme::Theme,
    extra_commands: &[super::TuiCommand],
    f: &mut Frame,
    full: Rect,
    scroll: &mut usize,
) {
    let area = centered_rect(full, 84, 80);
    f.render_widget(Clear, area);

    let sec = |title: &str| -> Line<'static> {
        Line::from(vec![
            Span::styled("  ▸ ", bold(t.accent)),
            Span::styled(title.to_string(), bold(t.text)),
        ])
    };
    let row = |key: &str, desc: &str| -> Line<'static> {
        Line::from(vec![
            Span::styled(format!("    {key:<22} "), bold(t.cyan)),
            Span::styled(desc.to_string(), fg(t.text_dim)),
        ])
    };

    let mut lines: Vec<Line<'static>> = vec![
        sec("Eingabe & Komposition"),
        row("Enter", "Submit a task or queue it for the next turn"),
        row("F4", "Send to the current run if Plan mode still matches"),
        row(
            "Shift+Enter / Ctrl+J",
            "Neue Zeile einfügen (auch Alt+Enter oder \\ + Enter)",
        ),
        row(
            "/  ·  @  ·  !",
            "Befehls-Popup · Datei-Auswahl · Direkte Shell",
        ),
        row(
            "↑ / ↓",
            "Prompt-Historie (oder Zeilenwechsel bei Mehrzeiler)",
        ),
        row("Ctrl+G", "Aktuelle Eingabe im externen $EDITOR öffnen"),
        row("Ctrl+A / Ctrl+E", "Zeilenanfang / Zeilenende"),
        row(
            "Ctrl+W / Ctrl+U / Ctrl+K",
            "Wort löschen / bis Anfang / bis Ende löschen",
        ),
        row("Ctrl+← / Ctrl+→", "Wortweise springen"),
        Line::default(),
        sec("Modi, Ansicht & Panels"),
        row(
            "Shift+Tab / Ctrl+Tab",
            "Modus wechseln: Nachfragen → Auto → Plan",
        ),
        row(
            "Ctrl+O / F3",
            "Show or hide tool details and model thinking",
        ),
        row("Ctrl+R / /diff", "Farbige Git-Diff-Ansicht öffnen"),
        row(
            "Ctrl+P",
            "Open the command list (with an empty input field)",
        ),
        row("F2 / /mcp", "Switch MCP servers and single tools on or off"),
        row(
            "/mcp retry [name]",
            "Connect MCP servers that failed again (panel: r)",
        ),
        row("Ctrl+L", "Bildschirm neu zeichnen & ans Ende springen"),
        row("?  /  /keybindings", "Diese Übersicht öffnen"),
        Line::default(),
        sec("Navigation & Sitzung"),
        row(
            "PgUp / PgDn / Mausrad",
            "Verlauf seitenweise / flüssig scrollen",
        ),
        row("Shift+↑ / Shift+↓", "Verlauf zeilenweise scrollen"),
        row(
            "Home / End",
            "Anfang / Ende des Verlaufs (bei leerer Eingabe)",
        ),
        row(
            "Esc",
            "Popup/Modal schließen, Lauf abbrechen oder Eingabe leeren",
        ),
        row("Ctrl+D Ctrl+D / /exit", "TUI sauber beenden"),
        row("Ctrl+C", "Lauf abbrechen / Eingabe leeren / beenden"),
    ];

    lines.push(Line::default());
    lines.push(sec("Slash-Befehle"));
    for spec in super::autocomplete::BUILTIN_SLASH {
        let name = if spec.args.is_empty() {
            format!("/{}", spec.name)
        } else {
            format!("/{} {}", spec.name, spec.args)
        };
        lines.push(row(&name, spec.desc));
    }
    for cmd in extra_commands {
        lines.push(row(&format!("/{}", cmd.name), &cmd.help));
    }

    let inner_h = area.height.saturating_sub(4) as usize;
    let max_scroll = lines.len().saturating_sub(inner_h);
    *scroll = (*scroll).min(max_scroll);
    let clamped = *scroll;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::vertical(1))
        .title(Span::styled(" ✦ Tastenkürzel & Befehle ", bold(t.accent)))
        .title_bottom(Line::from(Span::styled(
            " ↑↓ / PgUp PgDn scrollen · Esc / ? schließen ",
            fg(t.muted),
        )))
        .border_style(fg(t.accent))
        .style(Style::default().bg(t.surface_popup));

    f.render_widget(
        Paragraph::new(Text::from(lines))
            .scroll((clamped as u16, 0))
            .block(block),
        area,
    );
}

// ---------------------------------------------------------------- Layout-Helfer

/// Zentriertes Rechteck als Prozentanteil der Gesamtfläche.
fn centered_rect(area: Rect, pct_x: u16, pct_y: u16) -> Rect {
    let w = (area.width.saturating_mul(pct_x) / 100)
        .max(32)
        .min(area.width);
    let h = (area.height.saturating_mul(pct_y) / 100)
        .max(10)
        .min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

/// Setzt linke und rechte Spans mit flexiblem Abstand dazwischen auf `width`.
fn split_left_right(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let lw: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let rw: usize = right.iter().map(|s| s.content.chars().count()).sum();
    if lw + rw < width {
        left.push(Span::raw(" ".repeat(width - lw - rw)));
        left.extend(right);
    } else if lw + 2 < width {
        left.push(Span::raw("  "));
        left.extend(right);
    }
    Line::from(left)
}
