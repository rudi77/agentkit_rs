//! The one way text reaches the terminal. Tool results, model answers and
//! agent names are untrusted: an escape sequence in them could clear the
//! screen, set the window title or hide lines.
//!
//! Modules that show such text import [`println`] and [`eprintln`] from here.
//! They shadow the macros of the standard library, so a new call site is
//! filtered as well.

use super::Pal;

/// `text` with every control character except newline and tab replaced by a
/// space. Only the complete colour codes of [`Pal`] pass; they change nothing
/// but the look of the text.
pub(super) fn printable(text: &str) -> String {
    let p = Pal::color();
    let own = [
        p.reset, p.bold, p.red, p.green, p.yellow, p.magenta, p.cyan, p.gray,
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('\x1b') {
        out.push_str(&agentkit::printable_text(&rest[..pos]));
        rest = &rest[pos..];
        // Without a known code only the escape character itself is dropped.
        let code = own.into_iter().find(|code| rest.starts_with(*code));
        out.push_str(code.unwrap_or(" "));
        rest = &rest[code.map_or(1, str::len)..];
    }
    out.push_str(&agentkit::printable_text(rest));
    out
}

/// Writes filtered text to stdout or stderr and flushes it.
pub(super) fn write(to_stderr: bool, text: &str) {
    use std::io::Write;

    let text = printable(text);
    #[cfg(test)]
    CAPTURED.with_borrow_mut(|c| c.push_str(&text));
    if to_stderr {
        eprint!("{text}");
    } else {
        print!("{text}");
        let _ = std::io::stdout().flush();
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// What [`write`] sent to the terminal in this test since the last call.
#[cfg(test)]
pub(super) fn take_captured() -> String {
    CAPTURED.take()
}

macro_rules! line_to_stdout {
    () => { $crate::terminal::write(false, "\n") };
    ($($arg:tt)*) => { $crate::terminal::write(false, &(format!($($arg)*) + "\n")) };
}

macro_rules! line_to_stderr {
    () => { $crate::terminal::write(true, "\n") };
    ($($arg:tt)*) => { $crate::terminal::write(true, &(format!($($arg)*) + "\n")) };
}

pub(super) use line_to_stderr as eprintln;
pub(super) use line_to_stdout as println;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_own_colour_codes_pass() {
        let p = Pal::color();
        assert_eq!(
            printable(&format!("{}a{}\tb\n", p.red, p.reset)),
            "\x1b[31ma\x1b[0m\tb\n"
        );
        assert_eq!(
            printable("a\x1b[2J\x1b]0;t\x07\x1b[8m\r\u{9b}b\x1b"),
            "a [2J ]0;t  [8m  b "
        );
    }

    /// A streamed chunk that ends inside a sequence cannot start one.
    #[test]
    fn a_split_sequence_stays_text() {
        assert_eq!(printable("\x1b[3") + &printable("1mred"), " [31mred");
        assert_eq!(printable("\x1b") + &printable("[2J"), " [2J");
    }
}
