//! Vim keys for the SQL editor. [`Vim`] is only the logic: keys in, an [`Action`]
//! on plain text and byte offsets out, so it's testable without a window. The
//! query view applies the actions; the on/off setting is at the end.
//!
//! Covered: normal, insert, visual and visual line modes; counts; h j k l w b e
//! 0 ^ $ gg G f t F T; d c y with motions, iw aw and quote/bracket text objects;
//! dd cc yy x X D C s S Y p P J r o O i a I A u Ctrl+R.
// ponytail: no `.` repeat, registers, marks, macros or : commands; add on request.

use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mode {
    #[default]
    Normal,
    Insert,
    Visual,
    VisualLine,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Insert => "INSERT",
            Mode::Visual => "VISUAL",
            Mode::VisualLine => "VISUAL LINE",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Not a vim key here: the editor handles it as usual.
    Pass,
    /// Taken, nothing to change (a key of an unfinished command, or an unknown one).
    Handled,
    Move(usize),
    Select { range: Range<usize>, reversed: bool },
    Edit { range: Range<usize>, text: String, cursor: usize },
    Undo,
    Redo,
}

#[derive(Default)]
pub struct Vim {
    pub mode: Mode,
    pending: Vec<String>,
    register: String,
    linewise: bool,
    /// Visual mode: where the selection started, and the end that moves.
    anchor: usize,
    head: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Exclusive,
    Inclusive,
    Linewise,
}

enum Parse<T> {
    More,
    Bad,
    Done(T),
}

impl Vim {
    /// The keys typed so far of an unfinished command, to show.
    pub fn pending(&self) -> String {
        self.pending.concat()
    }

    /// `key`: a character as typed ("x", "$", "G"), or a name ("escape",
    /// "enter", "left", "ctrl-r"). `cursor` is the editor's, a byte offset in `text`.
    pub fn key(&mut self, key: &str, text: &str, cursor: usize) -> Action {
        match self.mode {
            Mode::Insert => {
                if key != "escape" {
                    return Action::Pass;
                }
                self.mode = Mode::Normal;
                Action::Move(if cursor > line_start(text, cursor) { prev(text, cursor) } else { cursor })
            }
            Mode::Normal => {
                if key == "escape" && self.pending.is_empty() {
                    return Action::Pass;
                }
                if is_passed(key) {
                    self.pending.clear();
                    return Action::Pass;
                }
                self.pending.push(key.to_string());
                self.normal(text, cursor)
            }
            Mode::Visual | Mode::VisualLine => {
                if is_passed(key) {
                    return Action::Pass;
                }
                self.pending.push(key.to_string());
                self.visual(text)
            }
        }
    }

    fn normal(&mut self, text: &str, cursor: usize) -> Action {
        let pending = self.pending.clone();
        let toks: Vec<&str> = pending.iter().map(String::as_str).collect();
        let (n1, mut i) = count(&toks, 0);
        let op = match toks.get(i) {
            Some(&o @ ("d" | "c" | "y")) => {
                i += 1;
                Some(o)
            }
            _ => None,
        };
        let (n2, j) = count(&toks, i);
        let rest = &toks[j..];
        if rest.is_empty() {
            return Action::Handled; // keep pending
        }
        let explicit = n1.is_some() || n2.is_some();
        let n = n1.unwrap_or(1) * n2.unwrap_or(1);
        let line = (line_start(text, cursor), line_end(text, cursor));
        let done = |vim: &mut Vim, action| {
            vim.pending.clear();
            action
        };

        if let Some(op) = op {
            let range = if rest[0] == op {
                let last = down(text, cursor, n - 1);
                Some((cursor.min(last)..cursor.max(last), Kind::Linewise))
            } else if matches!(rest[0], "i" | "a") {
                match rest.get(1) {
                    None => return Action::Handled,
                    Some(obj) => object(text, cursor, rest[0] == "a", obj).map(|r| (r, Kind::Exclusive)),
                }
            } else {
                // `cw` changes to the end of the word, like `ce`.
                let rest: &[&str] = if op == "c" && rest[0] == "w" && !is_space(text, cursor) { &["e"] } else { rest };
                match motion(rest, n, explicit, text, cursor) {
                    Parse::More => return Action::Handled,
                    Parse::Bad => None,
                    Parse::Done((mut to, kind)) => {
                        // `dw` on a line's last word stops at the line end.
                        if rest[0] == "w" && text[cursor.min(to)..cursor.max(to)].contains('\n') && line.1 > cursor {
                            to = line.1;
                        }
                        Some((cursor.min(to)..cursor.max(to), kind))
                    }
                }
            };
            self.pending.clear();
            return match range {
                Some((r, kind)) => self.operate(op, r, kind, text, cursor),
                None => Action::Handled,
            };
        }

        let action = match rest[0] {
            "i" => self.insert_at(cursor),
            "a" => self.insert_at(if cursor < line.1 { next(text, cursor) } else { cursor }),
            "I" => self.insert_at(first_non_blank(text, line.0)),
            "A" => self.insert_at(line.1),
            "o" => {
                self.mode = Mode::Insert;
                Action::Edit { range: line.1..line.1, text: "\n".into(), cursor: line.1 + 1 }
            }
            "O" => {
                self.mode = Mode::Insert;
                Action::Edit { range: line.0..line.0, text: "\n".into(), cursor: line.0 }
            }
            "x" | "delete" if cursor < line.1 => self.operate("d", cursor..forward(text, cursor, n, line.1), Kind::Exclusive, text, cursor),
            "X" if cursor > line.0 => self.operate("d", back(text, cursor, n, line.0)..cursor, Kind::Exclusive, text, cursor),
            "s" => self.operate("c", cursor..forward(text, cursor, n, line.1), Kind::Exclusive, text, cursor),
            "D" => self.operate("d", cursor..line.1, Kind::Exclusive, text, cursor),
            "C" => self.operate("c", cursor..line.1, Kind::Exclusive, text, cursor),
            "S" => self.operate("c", cursor..down(text, cursor, n - 1), Kind::Linewise, text, cursor),
            "Y" => self.operate("y", cursor..down(text, cursor, n - 1), Kind::Linewise, text, cursor),
            "p" | "P" => self.put(rest[0] == "p", n, text, cursor),
            "J" => {
                let mut out = text.to_string();
                let mut at = cursor;
                for _ in 0..n.max(1) {
                    let end = line_end(&out, at);
                    if end == out.len() {
                        break;
                    }
                    let next_text = first_non_blank(&out, end + 1);
                    let joint = if out[next_text..].starts_with('\n') || next_text == out.len() { "" } else { " " };
                    out.replace_range(end..next_text, joint);
                    at = end;
                }
                // The joined line, before and after.
                let joined = line_end(&out, line.0);
                Action::Edit { range: line.0..joined + text.len() - out.len(), text: out[line.0..joined].to_string(), cursor: at }
            }
            "r" => match rest.get(1) {
                None => return Action::Handled,
                Some(c) if c.chars().count() == 1 && text[cursor..line.1].chars().count() >= n => {
                    let end = forward(text, cursor, n, line.1);
                    Action::Edit { range: cursor..end, text: c.repeat(n), cursor: end - c.len() }
                }
                _ => Action::Handled,
            },
            "u" => Action::Undo,
            "ctrl-r" => Action::Redo,
            "v" | "V" => {
                self.mode = if rest[0] == "v" { Mode::Visual } else { Mode::VisualLine };
                (self.anchor, self.head) = (cursor, cursor);
                self.selection(text)
            }
            _ => match motion(rest, n, explicit, text, cursor) {
                Parse::More => return Action::Handled,
                Parse::Bad => Action::Handled,
                Parse::Done((to, _)) => Action::Move(clamp(text, to)),
            },
        };
        done(self, action)
    }

    fn visual(&mut self, text: &str) -> Action {
        let pending = self.pending.clone();
        let toks: Vec<&str> = pending.iter().map(String::as_str).collect();
        let (n1, i) = count(&toks, 0);
        let rest = &toks[i..];
        if rest.is_empty() {
            return Action::Handled;
        }
        let linewise = self.mode == Mode::VisualLine;
        let (lo, hi) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let range = if linewise { lo..hi } else { lo..next(text, hi) };
        let kind = if linewise { Kind::Linewise } else { Kind::Exclusive };
        let action = match rest[0] {
            "escape" => self.leave_visual(text),
            "v" | "V" if (rest[0] == "V") == linewise => self.leave_visual(text),
            "v" => {
                self.mode = Mode::Visual;
                self.selection(text)
            }
            "V" => {
                self.mode = Mode::VisualLine;
                self.selection(text)
            }
            "o" => {
                (self.anchor, self.head) = (self.head, self.anchor);
                self.selection(text)
            }
            "d" | "x" | "delete" => {
                self.mode = Mode::Normal;
                self.operate("d", range, kind, text, lo)
            }
            "c" | "s" => {
                self.mode = Mode::Normal;
                self.operate("c", range, kind, text, lo)
            }
            "y" => {
                self.mode = Mode::Normal;
                self.operate("y", range, kind, text, lo)
            }
            _ => match motion(rest, n1.unwrap_or(1), n1.is_some(), text, self.head) {
                Parse::More => return Action::Handled,
                Parse::Bad => Action::Handled,
                Parse::Done((to, _)) => {
                    self.head = clamp(text, to);
                    self.selection(text)
                }
            },
        };
        self.pending.clear();
        action
    }

    fn leave_visual(&mut self, text: &str) -> Action {
        self.mode = Mode::Normal;
        Action::Move(clamp(text, self.head))
    }

    /// The editor's selection for visual mode: whole lines, or up to and including the head's character.
    fn selection(&self, text: &str) -> Action {
        let (lo, hi) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let range = match self.mode {
            Mode::VisualLine => line_start(text, lo)..line_end(text, hi),
            _ => lo..next(text, hi),
        };
        Action::Select { range, reversed: self.head < self.anchor }
    }

    fn insert_at(&mut self, at: usize) -> Action {
        self.mode = Mode::Insert;
        Action::Move(at)
    }

    /// Applies `op` (d, c or y) to `range`; for linewise ranges, to the whole lines it touches.
    fn operate(&mut self, op: &str, range: Range<usize>, kind: Kind, text: &str, cursor: usize) -> Action {
        let range = match kind {
            Kind::Inclusive => range.start..next(text, range.end),
            Kind::Exclusive => range,
            Kind::Linewise => line_start(text, range.start)..line_end(text, range.end),
        };
        self.linewise = kind == Kind::Linewise;
        self.register = text[range.clone()].to_string();
        if self.linewise {
            self.register.push('\n');
        }
        match op {
            "y" => Action::Move(if self.linewise { cursor } else { range.start }),
            "c" => {
                self.mode = Mode::Insert;
                let start = if self.linewise { first_non_blank(text, range.start).min(range.end) } else { range.start };
                Action::Edit { range: start..range.end, text: String::new(), cursor: start }
            }
            _ => {
                // Whole lines go with their line break: the one after, or for the last line the one before.
                let range = match self.linewise {
                    true if range.end < text.len() => range.start..range.end + 1,
                    true if range.start > 0 => range.start - 1..range.end,
                    _ => range,
                };
                let mut out = text.to_string();
                out.replace_range(range.clone(), "");
                let at = range.start.min(out.len());
                let cursor = if self.linewise { first_non_blank(&out, line_start(&out, at)) } else { clamp(&out, at) };
                Action::Edit { range, text: String::new(), cursor }
            }
        }
    }

    fn put(&mut self, after: bool, n: usize, text: &str, cursor: usize) -> Action {
        if self.register.is_empty() {
            return Action::Handled;
        }
        let what = self.register.repeat(n.max(1));
        if self.linewise {
            let (at, what) = match after {
                false => (line_start(text, cursor), what),
                true => {
                    let end = line_end(text, cursor);
                    match end == text.len() {
                        // No line after: the new lines go after a line break instead of before one.
                        true => (end, format!("\n{}", &what[..what.len() - 1])),
                        false => (end + 1, what),
                    }
                }
            };
            let start = if what.starts_with('\n') { at + 1 } else { at };
            let mut out = text.to_string();
            out.insert_str(at, &what);
            Action::Edit { range: at..at, text: what, cursor: first_non_blank(&out, start) }
        } else {
            let at = if after && cursor < line_end(text, cursor) { next(text, cursor) } else { cursor };
            Action::Edit { range: at..at, cursor: prev(&format!("{}{what}", &text[..at]), at + what.len()), text: what }
        }
    }
}

/// Keys vim leaves alone: shortcuts with a modifier (Ctrl+Enter runs, Ctrl+C copies…).
fn is_passed(key: &str) -> bool {
    (key.starts_with("ctrl-") && key != "ctrl-r") || key == "mod" || matches!(key, "tab" | "pageup" | "pagedown")
}

/// A count at `toks[i..]`: digits, not starting with 0 (that's a motion).
fn count(toks: &[&str], mut i: usize) -> (Option<usize>, usize) {
    let mut n: Option<usize> = None;
    while let Some(d) = toks.get(i).and_then(|t| t.parse::<usize>().ok()).filter(|d| *d < 10 && (n.is_some() || *d > 0)) {
        n = Some(n.unwrap_or(0).saturating_mul(10).saturating_add(d).min(100_000));
        i += 1;
    }
    (n, i)
}

fn motion(toks: &[&str], n: usize, explicit: bool, text: &str, cur: usize) -> Parse<(usize, Kind)> {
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
fn object(text: &str, cur: usize, around: bool, what: &str) -> Option<Range<usize>> {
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

fn line_start(t: &str, i: usize) -> usize {
    t[..i].rfind('\n').map_or(0, |p| p + 1)
}

/// Where the line's break is, or the end of the text.
fn line_end(t: &str, i: usize) -> usize {
    t[i..].find('\n').map_or(t.len(), |p| i + p)
}

fn next(t: &str, i: usize) -> usize {
    i + t[i..].chars().next().map_or(0, char::len_utf8)
}

fn prev(t: &str, i: usize) -> usize {
    t[..i].char_indices().next_back().map_or(0, |(p, _)| p)
}

/// `n` characters on, staying before `end`.
fn forward(t: &str, i: usize, n: usize, end: usize) -> usize {
    (0..n).fold(i, |at, _| if at < end { next(t, at) } else { at })
}

fn back(t: &str, i: usize, n: usize, start: usize) -> usize {
    (0..n).fold(i, |at, _| if at > start { prev(t, at) } else { at })
}

/// Normal mode's cursor sits on a character, not after a line's last one.
fn clamp(t: &str, i: usize) -> usize {
    let i = i.min(t.len());
    let (start, end) = (line_start(t, i), line_end(t, i));
    if i >= end && end > start { prev(t, end) } else { i }
}

fn first_non_blank(t: &str, line: usize) -> usize {
    let end = line_end(t, line);
    t[line..end].find(|c: char| !c.is_whitespace()).map_or(end, |p| line + p)
}

fn column(t: &str, i: usize) -> usize {
    t[line_start(t, i)..i].chars().count()
}

/// The same column `n` lines down (or on the last line).
fn down(t: &str, i: usize, n: usize) -> usize {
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

fn up(t: &str, i: usize, n: usize) -> usize {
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

fn at_column(t: &str, ls: usize, col: usize) -> usize {
    let end = line_end(t, ls);
    let at = t[ls..end].char_indices().nth(col).map_or(end, |(p, _)| ls + p);
    clamp(t, at)
}

/// The start of line `n` (1-based), or of the last line.
fn nth_line(t: &str, n: usize) -> usize {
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

fn is_space(t: &str, i: usize) -> bool {
    t[i..].chars().next().is_none_or(char::is_whitespace)
}

/// 0 space, 1 word character, 2 other.
fn class(t: &str, i: usize) -> u8 {
    match t[i..].chars().next() {
        None => 0,
        Some(c) if c.is_whitespace() => 0,
        Some(c) if c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    }
}

fn word_start(t: &str, mut i: usize) -> usize {
    let c = class(t, i);
    while i < t.len() && c != 0 && class(t, i) == c {
        i = next(t, i);
    }
    while i < t.len() && class(t, i) == 0 {
        i = next(t, i);
    }
    i
}

fn word_end(t: &str, i: usize) -> usize {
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

fn word_back(t: &str, i: usize) -> usize {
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

/// Whether vim keys are on, for every editor. Saved in settings.toml.
pub struct Enabled(pub bool);

impl gpui_kit::Global for Enabled {}

pub fn init(cx: &mut gpui_kit::App) {
    cx.set_global(Enabled(yadbc_core::settings::load(&yadbc_core::settings::default_path()).vim));
}

pub fn enabled(cx: &gpui_kit::App) -> bool {
    cx.global::<Enabled>().0
}

pub fn toggle(cx: &mut gpui_kit::App) {
    let on = !enabled(cx);
    cx.set_global(Enabled(on));
    let path = yadbc_core::settings::default_path();
    let settings = yadbc_core::settings::Settings { vim: on, ..yadbc_core::settings::load(&path) };
    if let Err(e) = yadbc_core::settings::save(&path, &settings) {
        eprintln!("couldn't save the vim setting: {e}");
    }
    cx.refresh_windows();
}

/// A keystroke as [`Vim::key`] takes it: the typed character, or the key's name.
pub fn token(k: &gpui_kit::Keystroke) -> String {
    let m = &k.modifiers;
    if m.alt || m.platform || m.function {
        return "mod".into();
    }
    if m.control {
        return format!("ctrl-{}", k.key);
    }
    match k.key.as_str() {
        "enter" | "backspace" | "tab" | "escape" | "left" | "right" | "up" | "down" | "home" | "end" | "delete" | "pageup" | "pagedown" => k.key.clone(),
        _ => k.key_char.clone().unwrap_or_else(|| k.key.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Types `keys` (space-separated tokens) starting at `|` in `text`; returns
    /// the text with `|` at the cursor.
    fn run(text: &str, keys: &str) -> String {
        let mut cursor = text.find('|').unwrap();
        let mut text = text.replacen('|', "", 1);
        let mut vim = Vim::default();
        for k in keys.split(' ') {
            match vim.key(k, &text, cursor) {
                Action::Pass => {
                    // Insert mode: type it.
                    let k = if k == "space" { " " } else { k };
                    text.insert_str(cursor, k);
                    cursor += k.len();
                }
                Action::Handled | Action::Undo | Action::Redo => {}
                Action::Move(at) => cursor = at,
                Action::Select { range, reversed } => cursor = if reversed { range.start } else { range.end },
                Action::Edit { range, text: with, cursor: at } => {
                    text.replace_range(range, &with);
                    cursor = at;
                }
            }
        }
        text.insert(cursor, '|');
        text
    }

    #[test]
    fn motions() {
        assert_eq!(run("|select id from t", "w"), "select |id from t");
        assert_eq!(run("|select id from t", "3 w"), "select id from |t");
        assert_eq!(run("select id |from t", "b"), "select |id from t");
        assert_eq!(run("|select id", "e"), "selec|t id");
        assert_eq!(run("a.b|c", "0"), "|a.bc");
        assert_eq!(run("  a|bc", "^"), "  |abc");
        assert_eq!(run("|abc\nde", "$"), "ab|c\nde");
        assert_eq!(run("ab|cd\nx\nefgh", "j"), "abcd\n|x\nefgh");
        assert_eq!(run("ab|cd\nx\nefgh", "2 j"), "abcd\nx\nef|gh");
        assert_eq!(run("a\nb\n|c", "g g"), "|a\nb\nc");
        assert_eq!(run("|a\nb\nc", "G"), "a\nb\n|c");
        assert_eq!(run("|a\nb\nc", "2 G"), "a\n|b\nc");
        assert_eq!(run("|select x, y", "f ,"), "select x|, y");
        assert_eq!(run("|select x, y", "t ,"), "select |x, y");
        assert_eq!(run("ab|c", "l l"), "ab|c");
    }

    #[test]
    fn operators() {
        assert_eq!(run("|select id from t", "d w"), "|id from t");
        assert_eq!(run("select |id from t", "c w name escape"), "select nam|e from t");
        assert_eq!(run("select |id\nfrom t", "d w"), "select| \nfrom t");
        assert_eq!(run("a\n|b\nc", "d d"), "a\n|c");
        assert_eq!(run("a\nb\n|c", "d d"), "a\n|b");
        assert_eq!(run("|a\nb\nc", "2 d d"), "|c");
        assert_eq!(run("select |id, name", "d t ,"), "select |, name");
        assert_eq!(run("select |id from t", "D"), "select| ");
        assert_eq!(run("|abc", "x"), "|bc");
        assert_eq!(run("ab|c", "x"), "a|b");
        assert_eq!(run("f(a, |b)", "c i ( x escape"), "f(|x)");
        assert_eq!(run("where n = 'a|bc'", "d i '"), "where n = '|'");
        assert_eq!(run("one |two three", "d a w"), "one |three");
        assert_eq!(run("|a b", "r x"), "|x b");
        assert_eq!(run("|a\n  b", "J"), "a| b");
    }

    #[test]
    fn insert_and_put() {
        assert_eq!(run("a|b", "i x escape"), "a|xb");
        assert_eq!(run("a|b", "a x escape"), "ab|x");
        assert_eq!(run("a|b", "A x escape"), "ab|x");
        assert_eq!(run("  a|b", "I x escape"), "  |xab");
        assert_eq!(run("a|b\nc", "o x escape"), "ab\n|x\nc");
        assert_eq!(run("a|b\nc", "O x escape"), "|x\nab\nc");
        assert_eq!(run("|a\nb", "y y j p"), "a\nb\n|a");
        assert_eq!(run("|a\nb", "d d p"), "b\n|a");
        assert_eq!(run("|a\nb", "y y P"), "|a\na\nb");
        assert_eq!(run("|ab", "x p"), "b|a");
        assert_eq!(run("|ab cd", "y w $ p"), "ab cdab| ");
    }

    #[test]
    fn visual() {
        assert_eq!(run("|select id from t", "v e d"), "| id from t");
        assert_eq!(run("a\n|b\nc\nd", "V j d"), "a\n|d");
        assert_eq!(run("|ab cd", "v l y $ p"), "ab cda|b");
        assert_eq!(run("ab |cd", "v escape"), "ab |cd");
        // Shortcuts stay the app's.
        assert_eq!(Vim::default().key("ctrl-enter", "ab", 0), Action::Pass);
    }
}
