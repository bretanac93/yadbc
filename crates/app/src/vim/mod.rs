//! Vim keys for the SQL editor. [`Vim`] is only the logic: keys in, an [`Action`]
//! on plain text and byte offsets out, so it's testable without a window. The
//! query view applies the actions; the on/off setting is in `app.rs`.
//!
//! Covered: normal, insert, visual and visual line modes; counts; h j k l w b e
//! 0 ^ $ gg G f t F T; d c y with motions, iw aw and quote/bracket text objects;
//! dd cc yy x X D C s S Y p P J r o O i a I A u Ctrl+R; `.` repeats the last
//! normal-mode change with what was typed after it; / ? n N search, ignoring case
//! unless the pattern has a capital.

mod app;
mod editor;
mod text;

use std::ops::Range;

pub use app::{Enabled, enabled, init, set, toggle};
pub use editor::VimCursor;
use text::*;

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
    /// For `.`: the last change's keys, and the text typed in the insert mode it began.
    last_change: Vec<String>,
    inserted: String,
    /// Insert mode begun by a change: where typing started, and the text's length then.
    typing_from: Option<(usize, usize)>,
    /// The last search, and whether it went backwards (`?`).
    search: Option<(String, bool)>,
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
                // What was typed, assuming it was typed in one place.
                if let Some((start, before)) = self.typing_from.take() {
                    let end = start + text.len().saturating_sub(before);
                    self.inserted = text.get(start..end).filter(|_| end == cursor).unwrap_or_default().to_string();
                }
                Action::Move(if cursor > line_start(text, cursor) { prev(text, cursor) } else { cursor })
            }
            Mode::Normal => {
                if key == "escape" && self.pending.is_empty() {
                    return Action::Pass;
                }
                if matches!(self.pending.first().map(String::as_str), Some("/" | "?")) {
                    return self.typing_search(key, text, cursor);
                }
                if is_passed(key) {
                    self.pending.clear();
                    return Action::Pass;
                }
                if key == "." && self.pending.is_empty() {
                    return self.repeat(text, cursor);
                }
                self.pending.push(key.to_string());
                let keys = self.pending.clone();
                let action = self.normal(text, cursor);
                if self.pending.is_empty() && (matches!(action, Action::Edit { .. }) || self.mode == Mode::Insert) {
                    self.last_change = keys;
                    self.inserted.clear();
                    if self.mode == Mode::Insert {
                        self.typing_from = Some(match &action {
                            Action::Edit { range, text: with, cursor } => (*cursor, text.len() - range.len() + with.len()),
                            _ => (match action { Action::Move(at) => at, _ => cursor }, text.len()),
                        });
                    }
                }
                action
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
            "/" | "?" => return Action::Handled, // keep pending: the pattern follows
            "n" | "N" => self.find(rest[0] == "N", text, cursor),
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

    /// `.`: the last change again, with the text typed after it, back in normal mode.
    fn repeat(&mut self, text: &str, cursor: usize) -> Action {
        if self.last_change.is_empty() {
            return Action::Handled;
        }
        self.pending = self.last_change.clone();
        let action = self.normal(text, cursor);
        if self.mode != Mode::Insert {
            return action;
        }
        self.mode = Mode::Normal;
        let (range, mut with, at) = match action {
            Action::Edit { range, text, cursor } => (range, text, cursor),
            Action::Move(at) => (at..at, String::new(), at),
            other => return other,
        };
        with.insert_str(at - range.start, &self.inserted);
        let end = at + self.inserted.len();
        let mut out = text.to_string();
        out.replace_range(range.clone(), &with);
        let cursor = if end > line_start(&out, end) { prev(&out, end) } else { end };
        Action::Edit { range, text: with, cursor }
    }

    /// A key while typing a `/` or `?` search: Enter searches, Escape gives up.
    fn typing_search(&mut self, key: &str, text: &str, cursor: usize) -> Action {
        match key {
            "escape" => self.pending.clear(),
            "backspace" => {
                self.pending.pop();
            }
            "enter" => {
                let backwards = self.pending[0] == "?";
                let pattern = self.pending[1..].concat();
                self.pending.clear();
                if !pattern.is_empty() {
                    self.search = Some((pattern, backwards));
                }
                return self.find(false, text, cursor);
            }
            k if k.chars().count() == 1 => self.pending.push(k.to_string()),
            _ => {}
        }
        Action::Handled
    }

    /// The next match of the last search, wrapping around; `reverse` for `N`.
    fn find(&self, reverse: bool, text: &str, cursor: usize) -> Action {
        let Some((pattern, backwards)) = &self.search else { return Action::Handled };
        // Smart case: a capital in the pattern makes it match case.
        let exact = pattern.chars().any(char::is_uppercase);
        let needle: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
        // Folded in place: lowercasing the whole text would move what follows, as `İ` grows.
        let matches = |at: &str| match exact {
            true => at.starts_with(pattern),
            false => at.chars().flat_map(char::to_lowercase).take(needle.len()).eq(needle.iter().copied()),
        };
        let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).filter(|&i| matches(&text[i..])).collect();
        let hit = if *backwards != reverse {
            starts.iter().rev().find(|&&i| i < cursor).or(starts.last())
        } else {
            starts.iter().find(|&&i| i > cursor).or(starts.first())
        };
        hit.map_or(Action::Handled, |&i| Action::Move(i))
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

/// Whether vim acts on a key outside insert mode, so a shortcut on it wouldn't arrive.
pub fn takes(key: &gpui_kit::Keystroke) -> bool {
    !is_passed(&app::token(key))
}

/// Keys vim leaves alone: shortcuts with a modifier (Ctrl+Enter runs, Ctrl+C copies…)
/// and function keys, which it has no use for.
fn is_passed(key: &str) -> bool {
    let function = key.strip_prefix('f').is_some_and(|n| n.parse::<u8>().is_ok());
    function
        || (key.starts_with("ctrl-") && key != "ctrl-r") || key == "mod" || matches!(key, "tab" | "pageup" | "pagedown")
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
        assert_eq!(Vim::default().key("f5", "ab", 0), Action::Pass);
        assert_eq!(Vim::default().key("f", "ab", 0), Action::Handled);
    }

    #[test]
    fn repeat() {
        assert_eq!(run("|a b c", "x ."), "|b c");
        assert_eq!(run("|a\nb\nc", "d d ."), "|c");
        assert_eq!(run("|one two three", "c w 1 escape w ."), "1 |1 three");
        assert_eq!(run("|a\nb", "A ; escape j ."), "a;\nb|;");
        assert_eq!(run("|x", "o y escape ."), "x\ny\n|y");
        assert_eq!(run("|x", "."), "|x");
    }

    #[test]
    fn search() {
        assert_eq!(run("|select a from t where a = 1", "/ a enter"), "select |a from t where a = 1");
        assert_eq!(run("|select a from t where a = 1", "/ a enter n"), "select a from t where |a = 1");
        // Wraps around; N goes the other way.
        assert_eq!(run("|select a from t where a = 1", "/ a enter n n"), "select |a from t where a = 1");
        assert_eq!(run("|select a from t where a = 1", "/ a enter N"), "select a from t where |a = 1");
        assert_eq!(run("select a from |t", "? s e l enter"), "|select a from t");
        assert_eq!(run("select a from |t", "? S e L enter"), "select a from |t");
        assert_eq!(run("|İİ É abc", "/ a b enter"), "İİ É |abc");
        assert_eq!(run("|İİ É abc", "/ é enter"), "İİ |É abc");
        assert_eq!(run("|ab ab", "/ x escape"), "|ab ab");
        assert_eq!(run("|ab xb", "/ x y backspace enter"), "ab |xb");
    }
}
