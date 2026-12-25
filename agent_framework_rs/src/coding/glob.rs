//! Glob patterns for `glob_files` and `grep`.

/// Glob-Match (pathlib-Semantik): `**` matcht null+ Pfadsegmente, `*` beliebige
/// Zeichen innerhalb eines Segments, `?` genau ein Zeichen.
pub(super) fn glob_match(pattern: &str, path: &str) -> bool {
    let parts = pattern.split('/');
    let pat: Vec<&str> = parts.filter(|s| !matches!(*s, "" | ".")).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segs(&pat, &seg)
}

/// Segmentweiser Match, `**` matcht null oder mehr Segmente.
///
/// Iterativ mit Rücksprung zum ZULETZT gesehenen `**` statt Rekursion über alle
/// Teilungspunkte. Die rekursive Variante probierte je `**` jede Restlänge durch
/// und wurde bei mehreren Sternen kombinatorisch — ein vom Modell erfundenes
/// `**/**/**/*.rs` reichte, um `glob_files` über einem tiefen Baum festzufahren.
pub(super) fn match_segs(pat: &[&str], seg: &[&str]) -> bool {
    let (mut p, mut s) = (0, 0);
    // Position des letzten `**` im Muster und wie viel es aktuell schluckt.
    let (mut star, mut eaten) = (None, 0);
    while s < seg.len() {
        if p < pat.len() && pat[p] == "**" {
            star = Some(p);
            eaten = s;
            p += 1;
        } else if p < pat.len() && seg_match(pat[p], seg[s]) {
            p += 1;
            s += 1;
        } else if let Some(sp) = star {
            // Passt nicht: das letzte `**` ein Segment mehr schlucken lassen.
            p = sp + 1;
            eaten += 1;
            s = eaten;
        } else {
            return false;
        }
    }
    // Was vom Muster übrig ist, darf nur noch aus `**` bestehen.
    pat[p..].iter().all(|x| *x == "**")
}

/// Glob innerhalb EINES Pfadsegments: `*` = beliebig viele Zeichen, `?` = eines.
/// `[…]` is one character of a class, see [`char_class`]. As plain text it
/// matches too, because folders with names such as `[id]` exist.
pub(super) fn seg_match(pat: &str, s: &str) -> bool {
    seg_match_as(pat, s, false) || (pat.contains('[') && seg_match_as(pat, s, true))
}

/// [`seg_match`] with or without character classes. Iterativ mit demselben
/// Rücksprung-Verfahren wie [`match_segs`].
pub(super) fn seg_match_as(pat: &str, s: &str, classes: bool) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let c: Vec<char> = s.chars().collect();
    let (mut pi, mut ci) = (0, 0);
    let (mut star, mut eaten) = (None, 0);
    while ci < c.len() {
        let class = match p.get(pi) {
            Some('[') if classes => char_class(&p[pi..], c[ci]),
            _ => None,
        };
        if let Some((len, true)) = class {
            pi += len;
            ci += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            eaten = ci;
            pi += 1;
        } else if class.is_none() && pi < p.len() && (p[pi] == '?' || p[pi] == c[ci]) {
            pi += 1;
            ci += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            eaten += 1;
            ci = eaten;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|ch| *ch == '*')
}

/// The class at the start of `pat` as in Python's `fnmatch`: `[ab]`, `[a-z]`,
/// `[!ab]`; a `]` in first place belongs to it. Returns the length of its
/// spelling and whether `c` fits, `None` for a `[` that is never closed.
pub(super) fn char_class(pat: &[char], c: char) -> Option<(usize, bool)> {
    let negated = pat.get(1) == Some(&'!');
    let start = 1 + usize::from(negated);
    let end = start + 1 + pat.get(start + 1..)?.iter().position(|x| *x == ']')?;
    let (mut i, mut found) = (start, false);
    while i < end {
        if i + 2 < end && pat[i + 1] == '-' {
            found |= (pat[i]..=pat[i + 2]).contains(&c);
            i += 3;
        } else {
            found |= pat[i] == c;
            i += 1;
        }
    }
    Some((end + 1, found != negated))
}
