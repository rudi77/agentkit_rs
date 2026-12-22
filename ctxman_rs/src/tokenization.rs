//! Pluggable Token-Zählung (Spec §8). Exakte Zählung ist nicht kritisch — Watermarks sind
//! Verhältniswerte — daher genügt eine konservative Approximation; provider-genaue Tokenizer
//! sind eigene Implementierungen (Feature `tiktoken`).

/// Bildet einen Content-String auf die geschätzte Anzahl Tokens ab (Port von `ITokenCounter`).
pub trait TokenCounter: Send + Sync {
    /// Schätzt die Token-Anzahl des übergebenen Inhalts.
    fn count(&self, content: &str) -> u32;
}

/// Konservative Default-Heuristik (Spec §8): ~4 Zeichen pro Token, aufgerundet. Liefert für
/// nicht-leeren Inhalt stets ≥ 1, für leeren Inhalt 0. Zählt UTF-16-Code-Units wie
/// `string.Length` im C#-Original (`HeuristicTokenCounter.cs`) — für ASCII identisch mit
/// Byte-/Zeichen-Zählung.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenCounter;

impl TokenCounter for HeuristicTokenCounter {
    fn count(&self, content: &str) -> u32 {
        let units = content.encode_utf16().count();
        // ceil(units / 4); für units > 0 immer ≥ 1.
        units.div_ceil(4) as u32
    }
}

/// Counts tokens with o200k_base or cl100k_base. The count is exact when
/// ASCII spaces after non-whitespace occur at least every 768 bytes.
/// Longer gaps may need a cut inside a token and change the count.
#[cfg(feature = "tiktoken")]
pub struct TiktokenCounter {
    bpe: tiktoken_rs::CoreBPE,
}

#[cfg(feature = "tiktoken")]
impl TiktokenCounter {
    /// o200k_base (GPT-4o-Familie) — sinnvoller Default für moderne Modelle.
    pub fn o200k() -> Self {
        TiktokenCounter {
            bpe: tiktoken_rs::o200k_base().expect("eingebettete o200k_base-Daten sind gültig"),
        }
    }

    /// cl100k_base (GPT-3.5/4-Familie).
    pub fn cl100k() -> Self {
        TiktokenCounter {
            bpe: tiktoken_rs::cl100k_base().expect("eingebettete cl100k_base-Daten sind gültig"),
        }
    }
}

// A multiple of both the three-digit groups and the 128-space token.
#[cfg(feature = "tiktoken")]
const CHUNK_BYTES: usize = 768;

#[cfg(feature = "tiktoken")]
fn split_token_chunk(text: &str) -> (&str, &str) {
    if text.len() <= CHUNK_BYTES {
        return (text, "");
    }

    // Limit both the regex stack and the quadratic work of merging byte pairs.
    let mut end = CHUNK_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // Both patterns can include a space only at the start of a piece or
    // after other whitespace. A cut before such a leading space is exact.
    let mut cut = end;
    for ch in text[..end].chars().rev() {
        if text.as_bytes()[cut] == b' ' && !ch.is_whitespace() {
            return text.split_at(cut);
        }
        cut -= ch.len_utf8();
    }
    text.split_at(end)
}

#[cfg(feature = "tiktoken")]
impl TokenCounter for TiktokenCounter {
    fn count(&self, mut content: &str) -> u32 {
        let mut total = 0;
        let mut previous = "";
        let mut count = 0;
        while !content.is_empty() {
            let (chunk, rest) = split_token_chunk(content);
            // A long run often repeats the same chunk thousands of times.
            if chunk != previous {
                count = self.bpe.encode_ordinary(chunk).len();
                previous = chunk;
            }
            total += count;
            content = rest;
        }
        total as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leerer_inhalt_ist_null_tokens() {
        assert_eq!(HeuristicTokenCounter.count(""), 0);
    }

    #[test]
    fn nicht_leer_ist_mindestens_ein_token() {
        assert_eq!(HeuristicTokenCounter.count("a"), 1);
        assert_eq!(HeuristicTokenCounter.count("abcd"), 1);
        assert_eq!(HeuristicTokenCounter.count("abcde"), 2);
    }

    #[cfg(feature = "tiktoken")]
    #[test]
    fn tiktoken_zaehlt_echte_tokens() {
        let counter = TiktokenCounter::o200k();
        assert!(counter.count("Hello world") >= 2);
        assert_eq!(counter.count(""), 0);
    }

    #[test]
    fn zaehlt_utf16_code_units_wie_csharp() {
        // "𝄞" (U+1D11E) ist in UTF-16 ein Surrogate-Paar (2 Units) — C# string.Length = 2.
        assert_eq!(HeuristicTokenCounter.count("𝄞"), 1); // ceil(2/4) = 1
        assert_eq!(HeuristicTokenCounter.count("𝄞𝄞𝄞"), 2); // ceil(6/4) = 2
    }

    #[cfg(feature = "tiktoken")]
    #[test]
    fn counts_a_mib_without_word_breaks() {
        const MIB: usize = 1 << 20;
        for (counter, bangs, newlines) in [
            (TiktokenCounter::o200k(), 16, 16),
            (TiktokenCounter::cl100k(), 8, 32),
        ] {
            for (pattern, bytes_per_token) in [
                ("ä", 4),
                ("a", 8),
                ("!", bangs),
                ("7", 3),
                (" ", 128),
                ("\n", newlines),
                (" \t\r\n", 2),
            ] {
                let text = pattern.repeat(MIB / pattern.len());
                assert_eq!(
                    counter.count(&text) as usize,
                    MIB.div_ceil(bytes_per_token),
                    "{pattern:?}"
                );
            }
        }
    }

    #[cfg(feature = "tiktoken")]
    #[test]
    fn ordinary_text_matches_whole_input() {
        for counter in [TiktokenCounter::o200k(), TiktokenCounter::cl100k()] {
            for sample in [
                "The wind has dropped.  We can sail home before dark. ",
                "fn add(x: u32, y: u32) -> u32 {\r\n    x + y\r\n}\r\n",
                "**Bold** and [a link](https://example.org/a/b) with `inline code` | ",
                "Grüße aus 東京 😊 — café\u{301}\t 中文\u{a0}  Ελληνικά! ",
                "I'M sure we'll see what they've built. Don't you think so?\r\n",
            ] {
                let text = sample.repeat(4 * CHUNK_BYTES / sample.len() + 1);
                assert_eq!(
                    counter.count(&text) as usize,
                    counter.bpe.encode_ordinary(&text).len(),
                    "{sample:?}"
                );
            }
        }
    }

    #[cfg(feature = "tiktoken")]
    #[test]
    fn hard_cuts_keep_whole_chars_and_limit_count_drift() {
        const CUTS: usize = 3;
        for counter in [TiktokenCounter::o200k(), TiktokenCounter::cl100k()] {
            for pattern in [
                "a",
                "ä",
                "文",
                "🦀",
                "!",
                "7",
                " ",
                "\n",
                "\r\n",
                " \t\r\n",
                "abcdefghijklmnopq",
            ] {
                // The prefix moves the first cut inside multibyte chars, where
                // slicing at the byte limit would panic. Each run needs three hard cuts.
                let run = pattern.repeat((CUTS * CHUNK_BYTES + 17) / pattern.len());
                let text = format!("b{run}z");
                // Four tokens per cut is an empirical bound for these runs.
                let exact = counter.bpe.encode_ordinary(&text).len();
                let delta = exact.abs_diff(counter.count(&text) as usize);
                assert!(delta <= 4 * CUTS, "{pattern:?} changed by {delta}");
            }
        }
    }
}
