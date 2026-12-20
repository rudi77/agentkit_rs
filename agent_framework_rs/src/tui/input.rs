//! Eingabepuffer, Prompt-Historie und plattformübergreifende Paste-Erkennung.
//!
//! Enthält den mehrzeiligen [`InputBuffer`] mit vertikalem Cursor, Wort-Sprüngen,
//! Readline-Kürzeln und Backslash-Fortsetzung (`\` + Enter), die [`PromptHistory`]
//! für `↑`/`↓` sowie die Windows-taugliche Paste-Heuristik [`coalesce_paste`].

use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Span;

/// Obergrenze für einen Event-Schwung — deckelt den Speicher. Ein größeres Paste
/// kommt dann als mehrere Schwünge an; [`PASTE_NACHLAUF`] zieht sie wieder zusammen.
pub const MAX_BURST: usize = 10_000;

/// Wie lange nach einem erkannten Einfügen weitere Tasten noch dazugehören.
pub const PASTE_NACHLAUF: Duration = Duration::from_millis(100);

/// Mindestzahl Tasten in einem Schwung mit Enter/Tab, damit er als Einfügen gilt.
pub const PASTE_MIN_MIT_ENTER: usize = 8;

/// Breite des Prompts `❯ ` bzw. des Einzugs der Folgezeilen im Eingabefeld.
/// Einzige Quelle der Feldgeometrie: `input_avail` und Cursor-x leiten sich hieraus ab.
pub const INPUT_PREFIX_W: usize = 2;

/// Sichtbreite des Eingabetexts bei Rahmenbreite `width`: Rahmen (2) + Innenrand (2) + Prompt (2).
pub fn input_avail(width: u16) -> usize {
    usize::from(width).saturating_sub(4 + INPUT_PREFIX_W)
}

/// Ein Event, das ein Zeichen erzeugt hat — im Gegensatz zum Loslassen einer
/// Taste, das die Windows-Konsole als eigenes Event liefert.
pub fn ist_tastendruck(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Ob `c` mit diesen Modifikatoren ein per AltGr getipptes ZEICHEN ist.
///
/// Die Windows-Konsole meldet AltGr als Ctrl+Alt. Auf einer deutschen Tastatur
/// liegen dort `\`, `@`, `{`, `[`, `|`, `~` und `€` — als Ctrl-Kürzel gedeutet
/// kämen sie nie im Eingabefeld an. Buchstaben und Ziffern bleiben ausgenommen.
pub fn ist_altgr_zeichen(c: char, mods: KeyModifiers) -> bool {
    mods.contains(KeyModifiers::CONTROL | KeyModifiers::ALT) && !c.is_ascii_alphanumeric()
}

/// Fasst einen Tasten-Schwung zu einem eingefügten Text zusammen, falls er ein
/// Paste war — sonst `None` (normale Tasten, einzeln abarbeiten).
pub fn coalesce_paste(keys: &[KeyEvent], nachlauf: bool) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    if keys.len() < 2 && !nachlauf {
        return None;
    }

    let mut text = String::with_capacity(keys.len());
    let mut hat_umbruch = false;
    let mut marker_gesehen = false;
    let mut i = 0;
    while i < keys.len() {
        let key = &keys[i];
        let altgr = matches!(key.code, KeyCode::Char(c) if ist_altgr_zeichen(c, key.modifiers));
        if !altgr
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return None;
        }
        match key.code {
            KeyCode::Char(c) => text.push(c),
            KeyCode::Enter => {
                text.push('\n');
                hat_umbruch = true;
            }
            KeyCode::Tab => {
                text.push('\t');
                hat_umbruch = true;
            }
            KeyCode::Esc => {
                if i + 1 == keys.len() {
                    if marker_gesehen || nachlauf {
                        i += 1;
                        continue;
                    }
                    return None;
                }
                let len = bracketed_paste_marker_len(&keys[i + 1..])?;
                marker_gesehen = true;
                i += 1 + len;
                continue;
            }
            _ => return None,
        }
        i += 1;
    }

    if hat_umbruch && keys.len() < PASTE_MIN_MIT_ENTER && !nachlauf {
        return None;
    }
    Some(text)
}

/// Prüft, ob `keys` mit den 5 Einzeltasten eines Bracketed-Paste-Markers
/// (`[200~` Start bzw. `[201~` Ende) beginnt, und gibt dessen Länge (5) zurück.
fn bracketed_paste_marker_len(keys: &[KeyEvent]) -> Option<usize> {
    const MARKER_START: &str = "[200~";
    const MARKER_END: &str = "[201~";
    if keys.len() < 5 {
        return None;
    }
    let kandidat: Option<String> = keys[..5]
        .iter()
        .map(|k| match k.code {
            KeyCode::Char(c) => Some(c),
            _ => None,
        })
        .collect();
    match kandidat.as_deref() {
        Some(MARKER_START) | Some(MARKER_END) => Some(5),
        _ => None,
    }
}

/// Mehrzeiliger Eingabepuffer mit Cursor (Zeichen-Index `0..=len`).
/// Bricht hart an der Feldbreite um, damit die Cursorposition exakt bleibt.
#[derive(Default)]
pub struct InputBuffer {
    pub chars: Vec<char>,
    pub cursor: usize,
}

/// Ergebnis von [`InputBuffer::layout`]: Anzeigezeilen + Cursorposition darin.
pub struct InputLayout {
    pub rows: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
}

impl InputBuffer {
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn has_newline(&self) -> bool {
        self.chars.contains(&'\n')
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    /// Ersetzt den gesamten Inhalt und setzt den Cursor ans Ende.
    pub fn set_text(&mut self, s: &str) {
        self.chars = s.chars().collect();
        self.cursor = self.chars.len();
    }

    pub fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        let n = s.chars().count();
        self.chars.splice(self.cursor..self.cursor, s.chars());
        self.cursor += n;
    }

    /// Ersetzt den Zeichenbereich `start..end` durch `replacement` und setzt den
    /// Cursor direkt hinter den eingefügten Text (genutzt von `/` und `@` Popups).
    pub fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        let start = start.min(self.chars.len());
        let end = end.min(self.chars.len()).max(start);
        let n = replacement.chars().count();
        self.chars.splice(start..end, replacement.chars());
        self.cursor = start + n;
    }

    /// Text vor dem Cursor als String (für Autovervollständigung).
    pub fn text_before_cursor(&self) -> String {
        self.chars[..self.cursor].iter().collect()
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }

    /// Wort nach links springen (`Ctrl+←` / `Alt+B`).
    pub fn word_left(&mut self) {
        let mut pos = self.cursor;
        while pos > 0 && self.chars[pos - 1].is_whitespace() {
            pos -= 1;
        }
        while pos > 0 && !self.chars[pos - 1].is_whitespace() {
            pos -= 1;
        }
        self.cursor = pos;
    }

    /// Wort nach rechts springen (`Ctrl+→` / `Alt+F`).
    pub fn word_right(&mut self) {
        let len = self.chars.len();
        let mut pos = self.cursor;
        while pos < len && !self.chars[pos].is_whitespace() {
            pos += 1;
        }
        while pos < len && self.chars[pos].is_whitespace() {
            pos += 1;
        }
        self.cursor = pos;
    }

    /// Bewegt den Cursor in einer mehrzeiligen Eingabe eine logische Zeile hoch.
    /// Gibt `false` zurück, wenn der Cursor bereits in der ersten Zeile steht.
    pub fn move_up_line(&mut self) -> bool {
        let cur_start = self.line_start();
        if cur_start == 0 {
            return false;
        }
        let col = self.cursor - cur_start;
        let prev_end = cur_start - 1; // Position des '\n' vor dieser Zeile
        let prev_start = self.chars[..prev_end]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1);
        let prev_len = prev_end - prev_start;
        self.cursor = prev_start + col.min(prev_len);
        true
    }

    /// Bewegt den Cursor in einer mehrzeiligen Eingabe eine logische Zeile runter.
    /// Gibt `false` zurück, wenn der Cursor bereits in der letzten Zeile steht.
    pub fn move_down_line(&mut self) -> bool {
        let cur_start = self.line_start();
        let col = self.cursor - cur_start;
        let Some(rel_nl) = self.chars[self.cursor..].iter().position(|&c| c == '\n') else {
            return false;
        };
        let next_start = self.cursor + rel_nl + 1;
        let next_len = self.chars[next_start..]
            .iter()
            .position(|&c| c == '\n')
            .unwrap_or(self.chars.len() - next_start);
        self.cursor = next_start + col.min(next_len);
        true
    }

    /// Anfang der aktuellen logischen Zeile (nach dem letzten `\n` vor dem Cursor).
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    /// Ende der aktuellen logischen Zeile (vor dem nächsten `\n`).
    pub fn end_of_line(&mut self) {
        self.cursor = self.line_end();
    }

    pub fn line_start(&self) -> usize {
        self.chars[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    pub fn line_end(&self) -> usize {
        self.chars[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.chars.len(), |i| self.cursor + i)
    }

    /// Ctrl-W: löscht rückwärts erst Leerraum, dann das Wort davor.
    pub fn delete_word_back(&mut self) {
        let mut start = self.cursor;
        while start > 0 && self.chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !self.chars[start - 1].is_whitespace() {
            start -= 1;
        }
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Ctrl-U: löscht vom Zeilenanfang bis zum Cursor.
    pub fn kill_line_start(&mut self) {
        let start = self.line_start();
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Ctrl-K: löscht vom Cursor bis zum Ende der aktuellen logischen Zeile
    /// (steht der Cursor auf `\n`, wird der Umbruch selbst gelöscht).
    pub fn kill_line_end(&mut self) {
        let end = self.line_end();
        if end > self.cursor {
            self.chars.drain(self.cursor..end);
        } else if self.cursor < self.chars.len() && self.chars[self.cursor] == '\n' {
            self.chars.remove(self.cursor);
        }
    }

    /// Antigravity-CLI-Fortsetzung: steht unmittelbar vor dem Cursor ein `\` am
    /// Ende der Zeile, ersetzt Enter den Backslash durch einen Zeilenumbruch.
    pub fn consume_trailing_backslash(&mut self) -> bool {
        if self.cursor > 0 && self.chars[self.cursor - 1] == '\\' {
            self.chars[self.cursor - 1] = '\n';
            true
        } else {
            false
        }
    }

    /// Hard-wraps the text at `avail` terminal columns (a wide CJK or emoji
    /// character takes two). A logical line that fills the width exactly gets an
    /// empty continuation row — the cursor must be able to stand there (index ==
    /// line length), otherwise it would point at nothing. `cursor_col` counts
    /// columns, not chars.
    pub fn layout(&self, avail: usize) -> InputLayout {
        let avail = avail.max(1);
        let mut rows: Vec<String> = Vec::new();
        let (mut cursor_row, mut cursor_col) = (0, 0);
        let mut start = 0;
        for line in self.chars.split(|&c| c == '\n') {
            let mut row = String::new();
            let mut row_w = 0;
            // Match the terminal renderer: accents and joined emoji belong to
            // the same cell(s) as their base, even at the right margin.
            let span = Span::raw(line.iter().collect::<String>());
            let mut index = start;
            for glyph in span.styled_graphemes(ratatui::style::Style::default()) {
                let w = Span::raw(glyph.symbol).width();
                if row_w > 0 && row_w + w > avail {
                    rows.push(std::mem::take(&mut row));
                    row_w = 0;
                }
                let next = index + glyph.symbol.chars().count();
                if (index..next).contains(&self.cursor) {
                    cursor_row = rows.len();
                    cursor_col = row_w;
                }
                index = next;
                row.push_str(glyph.symbol);
                row_w += w;
                if row_w >= avail {
                    rows.push(std::mem::take(&mut row));
                    row_w = 0;
                }
            }
            if self.cursor == index {
                cursor_row = rows.len();
                cursor_col = row_w;
            }
            rows.push(row);
            start += line.len() + 1;
        }
        InputLayout {
            rows,
            cursor_row,
            cursor_col,
        }
    }
}

/// Verlauf abgeschickter Prompts für `↑`/`↓`-Navigation (inkl. Sicherung des
/// aktuellen Entwurfs beim Blättern).
#[derive(Default)]
pub struct PromptHistory {
    entries: Vec<String>,
    /// Aktuelle Position beim Blättern (`None` = am frischen Entwurf).
    pos: Option<usize>,
    /// Gesicherter Entwurf, der vor dem ersten `↑` im Eingabefeld stand.
    draft: String,
}

/// Maximale Anzahl gespeicherter Prompts im Verlauf.
const HISTORY_MAX: usize = 200;

impl PromptHistory {
    /// Merkt einen abgeschickten Prompt vor (aufeinanderfolgende Duplikate werden
    /// nicht doppelt abgelegt) und setzt den Blätter-Zeiger zurück.
    pub fn push(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) != Some(trimmed) {
            self.entries.push(trimmed.to_string());
            if self.entries.len() > HISTORY_MAX {
                self.entries.remove(0);
            }
        }
        self.reset_nav();
    }

    /// Beendet das Blättern (z. B. nach normalem Tippen).
    pub fn reset_nav(&mut self) {
        self.pos = None;
        self.draft.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_browsing(&self) -> bool {
        self.pos.is_some()
    }

    /// Einen Schritt zurück in ältere Eingaben (`↑`). Gibt den neuen Text zurück,
    /// oder `None`, wenn kein älterer Eintrag existiert.
    pub fn prev(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let next_pos = match self.pos {
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(i) => i - 1,
        };
        self.pos = Some(next_pos);
        Some(self.entries[next_pos].clone())
    }

    /// Einen Schritt vorwärts Richtung Entwurf (`↓`). Gibt den Text zurück oder
    /// `None`, wenn gar nicht geblättert wurde.
    pub fn next(&mut self) -> Option<String> {
        let i = self.pos?;
        if i + 1 < self.entries.len() {
            self.pos = Some(i + 1);
            Some(self.entries[i + 1].clone())
        } else {
            self.pos = None;
            Some(std::mem::take(&mut self.draft))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_keeps_combining_marks_and_joined_emoji_on_their_base_row() {
        let mut input = InputBuffer::default();
        for glyph in ["e\u{301}", "👩\u{200d}💻"] {
            input.set_text(&format!("{glyph}x"));
            let layout = input.layout(Span::raw(glyph).width());
            assert_eq!(layout.rows[0], glyph);
            assert_eq!(layout.rows[1], "x");
            assert_eq!(layout.cursor_row, layout.rows.len() - 1);
        }
    }
}
