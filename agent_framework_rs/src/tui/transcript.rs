//! Transcript lines with a wrap cache per width.
//!
//! The transcript grows without bound. Wrapping all of it on every frame (to
//! count rows and to find the visible part) cost about 120 ms per frame at
//! 10,000 lines (#314). [`Transcript`] keeps the running row count of every
//! line for the last width, so a frame wraps only the lines that are new or
//! changed since the previous frame, plus the few lines that are visible.
//!
//! Every write goes through the methods below, which drop the cached rows from
//! the first changed line on. Reading goes through `Deref<Target = [Line]>`;
//! there is no `DerefMut`, so the cache cannot go stale behind its back.

use std::ops::Deref;

use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

#[derive(Default)]
pub(crate) struct Transcript {
    lines: Vec<Line<'static>>,
    /// Width the cached rows were wrapped for.
    width: u16,
    /// `ends[i]` = wrapped rows of `lines[..=i]` at `width`. Covers a prefix
    /// of `lines`; the rest is wrapped on the next [`Transcript::layout`].
    ends: Vec<usize>,
}

impl Transcript {
    pub(crate) fn push(&mut self, line: Line<'static>) {
        self.lines.push(line);
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.lines.truncate(len);
        self.ends.truncate(len);
    }

    /// Puts `new` in the place of the lines `range`.
    pub(crate) fn replace(&mut self, range: std::ops::Range<usize>, new: Vec<Line<'static>>) {
        self.ends.truncate(range.start);
        self.lines.splice(range, new);
    }

    pub(crate) fn clear(&mut self) {
        self.truncate(0);
    }

    pub(crate) fn get_mut(&mut self, i: usize) -> Option<&mut Line<'static>> {
        self.ends.truncate(i);
        self.lines.get_mut(i)
    }

    pub(crate) fn last_mut(&mut self) -> Option<&mut Line<'static>> {
        self.get_mut(self.lines.len().checked_sub(1)?)
    }

    /// Wraps the lines that have no cached row count at `width` yet (all of
    /// them after a width change) and returns the running row counts.
    pub(crate) fn layout(&mut self, width: u16) -> &[usize] {
        if width != self.width {
            self.width = width;
            self.ends.clear();
        }
        let mut total = self.ends.last().copied().unwrap_or(0);
        for line in &self.lines[self.ends.len()..] {
            total += line_rows(line, width);
            self.ends.push(total);
        }
        &self.ends
    }

    /// The running row counts of the last [`Transcript::layout`].
    pub(crate) fn ends(&self) -> &[usize] {
        &self.ends
    }
}

impl Deref for Transcript {
    type Target = [Line<'static>];

    fn deref(&self) -> &Self::Target {
        &self.lines
    }
}

impl Extend<Line<'static>> for Transcript {
    fn extend<T: IntoIterator<Item = Line<'static>>>(&mut self, iter: T) {
        self.lines.extend(iter);
    }
}

impl FromIterator<Line<'static>> for Transcript {
    fn from_iter<T: IntoIterator<Item = Line<'static>>>(iter: T) -> Self {
        Transcript {
            lines: iter.into_iter().collect(),
            ..Transcript::default()
        }
    }
}

/// Rows one line takes when wrapped at `width`, exactly as the transcript
/// paragraph wraps it: a line wraps independently of its neighbours, so the
/// rows of a paragraph are the sum of the rows of its lines.
pub(crate) fn line_rows(line: &Line<'static>, width: u16) -> usize {
    Paragraph::new(line.clone())
        .wrap(Wrap { trim: false })
        .line_count(width)
}

/// Running row counts of `lines` at `width` (the uncached form, for the few
/// lines of the welcome banner).
pub(crate) fn row_ends(lines: &[Line<'static>], width: u16) -> Vec<usize> {
    let mut total = 0;
    lines
        .iter()
        .map(|line| {
            total += line_rows(line, width);
            total
        })
        .collect()
}

/// The lines that cover the rows `from..to`, given their running row counts
/// `ends`: `(first line, rows of the first line above `from`, end of lines)`.
/// Empty (`start == end`) when no line reaches into the range.
pub(crate) fn visible(ends: &[usize], from: usize, to: usize) -> (usize, usize, usize) {
    let start = ends.partition_point(|&e| e <= from);
    if start == ends.len() || from >= to {
        return (start, 0, start);
    }
    let before = if start == 0 { 0 } else { ends[start - 1] };
    let end = (ends.partition_point(|&e| e < to) + 1).min(ends.len());
    (start, from - before, end)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::text::{Span, Text};
    use ratatui::widgets::Widget;

    use super::super::render::{banner_lines, transcript_view};
    use super::super::App;
    use super::*;
    use crate::{Agent, McpHub, ToolRegistry};

    fn app() -> App {
        let agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        let (_tx, approval_rx) = mpsc::channel();
        App::new(
            agent,
            "test".to_string(),
            Arc::new(AtomicBool::new(true)),
            approval_rx,
            Arc::new(McpHub::empty()),
            ToolRegistry::new(),
        )
    }

    /// Mixed transcript content: long lines that wrap, short ones, empty ones,
    /// several spans, wide characters.
    fn line(i: usize) -> Line<'static> {
        match i % 5 {
            0 => Line::raw(format!("{i}: {}", "lorem ipsum dolor ".repeat(i % 13))),
            1 => Line::default(),
            2 => Line::from(vec![
                Span::raw(format!("  ● run_shell({i}) ")),
                Span::raw("\u{4f60}\u{597d} ".repeat(i % 7)),
            ]),
            3 => Line::raw("x".repeat(i % 97)),
            _ => Line::raw(format!("- item {i}")),
        }
    }

    fn render(lines: Vec<Line<'static>>, offset: u16, w: u16, h: u16) -> Buffer {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((offset, 0))
            .render(area, &mut buf);
        buf
    }

    /// The window of `transcript_view` shows exactly the rows the whole
    /// paragraph (banner plus transcript) shows at the same scroll offset.
    /// The expected scroll position is derived from the state before the call,
    /// not read back from `app.scroll`, so a wrong clamp in `transcript_view`
    /// cannot hide itself.
    fn assert_window_matches_full(app: &mut App, w: u16, h: u16) {
        let (follow, requested) = (app.follow, app.scroll);
        let mut all = banner_lines(app, w);
        let source = if app.details {
            &app.detail_lines
        } else {
            &app.lines
        };
        all.extend(source.iter().cloned());
        let full = Paragraph::new(Text::from(all.clone())).wrap(Wrap { trim: false });
        let max_scroll = full.line_count(w).saturating_sub(usize::from(h));
        let expected = if follow {
            max_scroll
        } else {
            requested.min(max_scroll)
        };
        let view = transcript_view(app, w, h);
        assert_eq!(view.max_scroll, max_scroll);
        assert_eq!(app.scroll, expected, "requested scroll {requested}");
        let scroll = u16::try_from(expected).expect("test transcript fits in u16 rows");
        assert_eq!(
            render(view.lines, view.offset, w, h),
            render(all, scroll, w, h),
            "scroll {} of {}",
            app.scroll,
            view.max_scroll
        );
    }

    #[test]
    fn layout_matches_a_fresh_wrap_after_every_kind_of_change() {
        let mut t: Transcript = (0..40).map(line).collect();
        let check = |t: &mut Transcript, w: u16| {
            let fresh = row_ends(t, w);
            assert_eq!(t.layout(w), fresh.as_slice());
        };
        check(&mut t, 30);
        t.push(line(41));
        t.extend((42..50).map(line));
        check(&mut t, 30);
        *t.get_mut(3).unwrap() = Line::raw("y".repeat(200));
        check(&mut t, 30);
        t.truncate(20);
        t.extend((60..70).map(line));
        check(&mut t, 30);
        check(&mut t, 17);
        check(&mut t, 30);
        t.clear();
        assert!(t.layout(30).is_empty());
        t.push(Line::default());
        check(&mut t, 30);
    }

    #[test]
    fn visible_picks_the_lines_that_cover_the_rows() {
        // Rows per line: 2, 1, 3, 1 -> ends 2, 3, 6, 7.
        let ends = [2, 3, 6, 7];
        assert_eq!(visible(&ends, 0, 2), (0, 0, 1));
        assert_eq!(visible(&ends, 1, 3), (0, 1, 2));
        assert_eq!(visible(&ends, 4, 5), (2, 1, 3));
        assert_eq!(visible(&ends, 3, 100), (2, 0, 4));
        assert_eq!(visible(&ends, 7, 9), (4, 0, 4));
        assert_eq!(visible(&ends, 2, 2), (1, 0, 1));
        assert_eq!(visible(&[], 0, 5), (0, 0, 0));
    }

    #[test]
    fn window_matches_the_whole_paragraph_at_every_scroll_position() {
        let mut app = app();
        app.show_welcome = true;
        app.lines = (0..300).map(line).collect();
        let (w, h) = (37, 9);
        app.follow = true;
        assert_window_matches_full(&mut app, w, h);
        let max = app.scroll;
        // Inside the banner, across its end, inside long lines, at the tail.
        for scroll in (0..=max).step_by(7).chain([1, max - 1, max]) {
            app.follow = false;
            app.scroll = scroll;
            assert_window_matches_full(&mut app, w, h);
        }
        // Taller than the whole transcript: nothing to scroll.
        let mut small = self::app();
        small.lines = (0..3).map(line).collect();
        assert_window_matches_full(&mut small, w, 200);
    }

    #[test]
    fn window_follows_streaming_edits_resizes_and_the_detail_view() {
        let mut app = app();
        app.show_welcome = false;
        for i in 0..50 {
            app.push(line(i));
        }
        app.follow = true;
        assert_window_matches_full(&mut app, 40, 10);
        // A streaming answer rewrites its block on every delta.
        for k in 0..30 {
            app.stream_text(&format!("word{k} {}\n", "abc ".repeat(k % 11)));
            assert_window_matches_full(&mut app, 40, 10);
        }
        app.end_assistant();
        // A tool line replaced in place (status update) with a longer one.
        let i = 10;
        *app.lines.get_mut(i).unwrap() = Line::raw("z".repeat(130));
        app.follow = false;
        app.scroll = 5;
        assert_window_matches_full(&mut app, 40, 10);
        // Narrower terminal: everything rewraps.
        assert_window_matches_full(&mut app, 23, 7);
        app.details = true;
        assert_window_matches_full(&mut app, 23, 7);
        app.lines.clear();
        app.detail_lines.clear();
        app.details = false;
        assert_window_matches_full(&mut app, 23, 7);
    }

    #[test]
    fn streaming_thinking_rewraps_the_last_detail_line() {
        let mut app = app();
        app.show_welcome = false;
        app.details = true;
        app.follow = true;
        app.stream_thinking("first line\nshort");
        assert_window_matches_full(&mut app, 20, 2);
        app.stream_thinking(&" more".repeat(12));
        assert_window_matches_full(&mut app, 20, 2);
    }

    #[test]
    fn a_frame_rewraps_only_new_lines() {
        let mut app = app();
        app.lines = (0..1_000).map(line).collect();
        transcript_view(&mut app, 50, 10);
        assert_eq!(app.lines.ends().len(), 1_000);
        // Poison the cached count of an old line: if a frame rewrapped the
        // whole transcript, the poisoned value would be gone.
        app.lines.ends[0] += 1_000_000;
        app.push(line(1_000));
        transcript_view(&mut app, 50, 10);
        assert!(app.lines.ends()[0] >= 1_000_000);
        assert_eq!(app.lines.ends().len(), 1_001);
    }

    // ------------------------------------------------ frame time (#314)

    /// A transcript of about `n` lines built the way a session builds it:
    /// streamed markdown answers (20 lines, every fourth one wraps) and a tool
    /// line after each.
    fn session(n: usize) -> App {
        let mut app = app();
        let mut i = 0;
        while app.lines.len() < n {
            let mut text = String::new();
            for k in 0..20 {
                if k % 4 == 0 {
                    let filler = "lorem ipsum dolor sit amet ".repeat(8);
                    text.push_str(&format!("Line {i}-{k}: {filler} **bold** and `code`\n"));
                } else {
                    text.push_str(&format!("- item {i}-{k} short text\n"));
                }
            }
            app.stream_text(&text);
            app.end_assistant();
            app.push(Line::raw(format!("  ● run_shell(cargo test {i})")));
            i += 1;
        }
        app
    }

    fn percentile(samples: &mut [Duration], p: f64) -> Duration {
        samples.sort();
        samples[((samples.len() - 1) as f64 * p).round() as usize]
    }

    /// The transcript part of a frame before #314 (the removed
    /// `transcript_lines` and `skip_hidden_lines`), kept only to time it:
    /// clone banner and transcript, wrap all of it to count rows, follow the
    /// tail, and past the `u16` limit clone again and wrap the leading lines
    /// once more to drop the hidden ones.
    fn previous_transcript_frame(app: &App, area: Rect) {
        let all = || {
            let mut lines = banner_lines(app, area.width);
            lines.extend(app.lines.iter().cloned());
            lines
        };
        let transcript = Paragraph::new(Text::from(all())).wrap(Wrap { trim: false });
        let scroll = transcript
            .line_count(area.width)
            .saturating_sub(usize::from(area.height));
        let limit = u16::MAX - area.height;
        let mut buf = Buffer::empty(area);
        match u16::try_from(scroll) {
            Ok(scroll) if scroll <= limit => {
                transcript.scroll((scroll, 0)).render(area, &mut buf);
            }
            _ => {
                let mut tail = all();
                let (mut remaining, mut skip) = (scroll, 0);
                for line in &tail {
                    if remaining <= usize::from(limit) {
                        break;
                    }
                    let rows = line_rows(line, area.width);
                    if rows > remaining {
                        break;
                    }
                    remaining -= rows;
                    skip += 1;
                }
                tail.drain(..skip);
                let scroll = u16::try_from(remaining).map_or(limit, |r| r.min(limit));
                Paragraph::new(Text::from(tail))
                    .wrap(Wrap { trim: false })
                    .scroll((scroll, 0))
                    .render(area, &mut buf);
            }
        }
    }

    /// Frame time of the TUI at 1k/10k/50k transcript lines (#314).
    ///
    /// `cargo test --release --no-default-features --features tui --lib
    /// frame_time -- --ignored --nocapture`
    ///
    /// Scenarios at 120x40, all on the same transcript of `lines` lines:
    /// `idle` = redraw without a change (spinner tick), `scrolled` = idle
    /// redraw with the view in the middle of the scrollback, `previous` = the
    /// transcript part of every frame before the cache (see
    /// [`previous_transcript_frame`]). Then `stream` = one token appended to a
    /// 200-line answer that is streaming at the end of the transcript, then a
    /// redraw.
    #[test]
    #[ignore = "measurement, run in release with --nocapture"]
    fn frame_time() {
        const FRAMES: usize = 40;
        let (w, h) = (120u16, 40u16);
        eprintln!("frame time p50 / p95 in ms, {w}x{h}, {FRAMES} frames");
        eprintln!(
            "{:>7} {:>17} {:>17} {:>17} {:>17}",
            "lines", "idle", "scrolled", "previous", "stream"
        );
        for n in [1_000usize, 10_000, 50_000] {
            let mut app = session(n);
            let lines = app.lines.len();
            let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut frame = |app: &mut App| {
                let start = Instant::now();
                term.draw(|f| app.draw(f)).unwrap();
                start.elapsed()
            };
            frame(&mut app);
            let mut idle: Vec<Duration> = (0..FRAMES).map(|_| frame(&mut app)).collect();

            let tail = app.scroll;
            app.follow = false;
            app.scroll = tail / 2;
            let mut scrolled: Vec<Duration> = (0..FRAMES).map(|_| frame(&mut app)).collect();
            app.follow = true;

            let area = Rect::new(0, 0, w - 1, h - 6);
            let mut previous: Vec<Duration> = (0..FRAMES.min(10))
                .map(|_| {
                    let start = Instant::now();
                    previous_transcript_frame(&app, area);
                    start.elapsed()
                })
                .collect();

            for k in 0..200 {
                app.stream_text(&format!("streamed line {k} {}\n", "word ".repeat(10)));
            }
            frame(&mut app);
            let mut stream: Vec<Duration> = (0..FRAMES)
                .map(|k| {
                    let start = Instant::now();
                    app.stream_text(&format!("tok{k} "));
                    start.elapsed() + frame(&mut app)
                })
                .collect();
            app.end_assistant();

            let ms = |s: &mut Vec<Duration>| {
                format!(
                    "{:>7.2} / {:>7.2}",
                    percentile(s, 0.5).as_secs_f64() * 1e3,
                    percentile(s, 0.95).as_secs_f64() * 1e3
                )
            };
            eprintln!(
                "{:>7} {} {} {} {}",
                lines,
                ms(&mut idle),
                ms(&mut scrolled),
                ms(&mut previous),
                ms(&mut stream)
            );
            if n == 10_000 {
                let ms = |d: Duration| d.as_secs_f64() * 1e3;
                let worst = percentile(&mut stream, 0.95).max(percentile(&mut idle, 0.95));
                eprintln!(
                    "decision rule (#314), 16 ms at 10k lines: previous transcript p95 \
                     {:.2} ms, cached frame p95 {:.2} ms",
                    ms(percentile(&mut previous, 0.95)),
                    ms(worst)
                );
            }
        }
    }
}
