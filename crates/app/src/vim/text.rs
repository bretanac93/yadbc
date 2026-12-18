//! Motions, text objects, and finding lines and words in plain text by byte offset.

use std::ops::Range;

use super::{Kind, Parse};

pub(super) fn motion(toks: &[&str], n: usize, explicit: bool, text: &str, cur: usize) -> Parse<(usize, Kind)> {
    use Kind::*;
    let line = (line_start(text, cur), line_end(text, cur));
    let repeat = |f: &dyn Fn(usize) -> usize| (0..n).fold(cur, |at, _| f(at));
    Parse::Done(match toks[0] {
        "h" | "left" | "backspace" => (back(text, cur, n, line.0), Exclusive),
        "l" | "right" | " " => (forward(text, cur, n, line.1), Exclusive),
        "j" | "down" => (down(text, cur, n), Linewise),
        "k" | "up" => (up(text, cur, n), Linewise),
        "enter" | "+" => (first_non_blank(text, line_start(text, down(text, cur, n))), Linewise),
        "-" => (first_non_blank(text, line_start(text, up(text, cur, n))), Linewise),
        "w" => (repeat(&|at| word_start(text, at)), Exclusive),
        "b" => (repeat(&|at| word_back(text, at)), Exclusive),
        "e" => (repeat(&|at| word_end(text, at)), Inclusive),
        "0" | "home" => (line.0, Exclusive),
        "^" => (first_non_blank(text, line.0), Exclusive),
        "$" | "end" => {
            let end = line_end(text, down(text, cur, n - 1));
            (if end > line_start(text, end) { prev(text, end) } else { end }, Inclusive)
        }
        "G" => (first_non_blank(text, nth_line(text, if explicit { n } else { usize::MAX })), Linewise),
        "g" => match toks.get(1) {
            None => return Parse::More,
            Some(&"g") => (first_non_blank(text, nth_line(text, n)), Linewise),
            _ => return Parse::Bad,
        },
        f @ ("f" | "t" | "F" | "T") => {
            let Some(c) = toks.get(1).and_then(|c| c.chars().next()) else { return Parse::More };
            let found = match f {
                "f" | "t" => text[next(text, cur).min(line.1)..line.1].match_indices(c).nth(n - 1).map(|(i, _)| next(text, cur) + i),
                _ => text[line.0..cur].rmatch_indices(c).nth(n - 1).map(|(i, _)| line.0 + i),
            };
            match (found, f) {
                (None, _) => return Parse::Bad,
                (Some(at), "f") => (at, Inclusive),
                (Some(at), "t") => (prev(text, at), Inclusive),
                (Some(at), "F") => (at, Exclusive),
                (Some(at), _) => (next(text, at), Exclusive),
            }
        }
        _ => return Parse::Bad,
    })
}

/// `iw`/`aw`, quotes and brackets; `around` takes the delimiters (and, for a word, the space after).
pub(super) fn object(text: &str, cur: usize, around: bool, what: &str) -> Option<Range<usize>> {
    match what {
        "w" => {
            if cur >= text.len() {
                return None;
            }
            let c = class(text, cur);
            let mut start = cur;
            while start > 0 && class(text, prev(text, start)) == c && !text[prev(text, start)..].starts_with('\n') {
                start = prev(text, start);
            }
            let mut end = cur;
            while end < text.len() && class(text, end) == c && !text[end..].starts_with('\n') {
                end = next(text, end);
            }
            if around {
                while end < text.len() && is_space(text, end) && !text[end..].starts_with('\n') {
                    end = next(text, end);
                }
            }
            Some(start..end)
        }
        "\"" | "'" | "`" => {
            let line = (line_start(text, cur), line_end(text, cur));
            let q = what.chars().next()?;
            let quotes: Vec<usize> = text[line.0..line.1].match_indices(q).map(|(i, _)| line.0 + i).collect();
            let pair = quotes.chunks(2).find(|p| p.len() == 2 && p[0] <= cur && cur <= p[1]).or_else(|| quotes.chunks(2).find(|p| p.len() == 2 && p[0] > cur))?;
            Some(if around { pair[0]..pair[1] + 1 } else { pair[0] + 1..pair[1] })
        }
        _ => {
            let (open, close) = match what {
                "(" | ")" | "b" => ('(', ')'),
                "[" | "]" => ('[', ']'),
                "{" | "}" | "B" => ('{', '}'),
                _ => return None,
            };
            // The nearest unclosed `open` at or before the cursor, then its match.
            let mut depth = 0;
            let start = text[..next(text, cur).min(text.len())].char_indices().rev().find_map(|(i, ch)| {
                if ch == close && i != cur {
                    depth += 1;
                } else if ch == open {
                    if depth == 0 {
                        return Some(i);
                    }
                    depth -= 1;
                }
                None
            })?;
            let mut depth = 0;
            let end = text[start..].char_indices().find_map(|(i, ch)| {
                if ch == open {
                    depth += 1;
                } else if ch == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(start + i);
                    }
                }
                None
            })?;
            Some(if around { start..end + 1 } else { start + 1..end })
        }
    }
}

pub(super) fn line_start(t: &str, i: usize) -> usize {
    t[..i].rfind('\n').map_or(0, |p| p + 1)
}

/// Where the line's break is, or the end of the text.
pub(super) fn line_end(t: &str, i: usize) -> usize {
    t[i..].find('\n').map_or(t.len(), |p| i + p)
}

pub(super) fn next(t: &str, i: usize) -> usize {
    i + t[i..].chars().next().map_or(0, char::len_utf8)
}

pub(super) fn prev(t: &str, i: usize) -> usize {
    t[..i].char_indices().next_back().map_or(0, |(p, _)| p)
}

/// `n` characters on, staying before `end`.
pub(super) fn forward(t: &str, i: usize, n: usize, end: usize) -> usize {
    (0..n).fold(i, |at, _| if at < end { next(t, at) } else { at })
}

pub(super) fn back(t: &str, i: usize, n: usize, start: usize) -> usize {
    (0..n).fold(i, |at, _| if at > start { prev(t, at) } else { at })
}

/// Normal mode's cursor sits on a character, not after a line's last one.
pub(super) fn clamp(t: &str, i: usize) -> usize {
    let i = i.min(t.len());
    let (start, end) = (line_start(t, i), line_end(t, i));
    if i >= end && end > start { prev(t, end) } else { i }
}

pub(super) fn first_non_blank(t: &str, line: usize) -> usize {
    let end = line_end(t, line);
    t[line..end].find(|c: char| !c.is_whitespace()).map_or(end, |p| line + p)
}

pub(super) fn column(t: &str, i: usize) -> usize {
    t[line_start(t, i)..i].chars().count()
}

/// The same column `n` lines down (or on the last line).
pub(super) fn down(t: &str, i: usize, n: usize) -> usize {
    let col = column(t, i);
    let mut ls = line_start(t, i);
    for _ in 0..n {
        let end = line_end(t, ls);
        if end == t.len() {
            break;
        }
        ls = end + 1;
    }
    at_column(t, ls, col)
}

pub(super) fn up(t: &str, i: usize, n: usize) -> usize {
    let col = column(t, i);
    let mut ls = line_start(t, i);
    for _ in 0..n {
        if ls == 0 {
            break;
        }
        ls = line_start(t, ls - 1);
    }
    at_column(t, ls, col)
}

pub(super) fn at_column(t: &str, ls: usize, col: usize) -> usize {
    let end = line_end(t, ls);
    let at = t[ls..end].char_indices().nth(col).map_or(end, |(p, _)| ls + p);
    clamp(t, at)
}

/// The start of line `n` (1-based), or of the last line.
pub(super) fn nth_line(t: &str, n: usize) -> usize {
    let mut ls = 0;
    for _ in 1..n {
        let end = line_end(t, ls);
        if end == t.len() {
            break;
        }
        ls = end + 1;
    }
    ls
}

pub(super) fn is_space(t: &str, i: usize) -> bool {
    t[i..].chars().next().is_none_or(char::is_whitespace)
}

/// 0 space, 1 word character, 2 other.
pub(super) fn class(t: &str, i: usize) -> u8 {
    match t[i..].chars().next() {
        None => 0,
        Some(c) if c.is_whitespace() => 0,
        Some(c) if c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    }
}

pub(super) fn word_start(t: &str, mut i: usize) -> usize {
    let c = class(t, i);
    while i < t.len() && c != 0 && class(t, i) == c {
        i = next(t, i);
    }
    while i < t.len() && class(t, i) == 0 {
        i = next(t, i);
    }
    i
}

pub(super) fn word_end(t: &str, i: usize) -> usize {
    let mut i = next(t, i);
    while i < t.len() && class(t, i) == 0 {
        i = next(t, i);
    }
    let c = class(t, i);
    while next(t, i) < t.len() && class(t, next(t, i)) == c && c != 0 {
        i = next(t, i);
    }
    i.min(t.len())
}

pub(super) fn word_back(t: &str, i: usize) -> usize {
    let mut i = prev(t, i);
    while i > 0 && class(t, i) == 0 {
        i = prev(t, i);
    }
    let c = class(t, i);
    while i > 0 && class(t, prev(t, i)) == c {
        i = prev(t, i);
    }
    i
}
