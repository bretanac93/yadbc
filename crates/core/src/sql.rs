//! Small SQL text helpers that don't need a parser.

use std::ops::Range;

/// Byte ranges of the statements in `sql`, split on `;` outside quotes,
/// comments and Postgres dollar quotes. Each range is trimmed and has no `;`.
/// Blank statements are left out.
pub fn statements(sql: &str) -> Vec<Range<usize>> {
    let b = sql.as_bytes();
    let mut out = vec![];
    let (mut start, mut i) = (0, 0);
    let mut push = |s: usize, e: usize| {
        let text = &sql[s..e];
        let lead = text.len() - text.trim_start().len();
        let body = text.trim();
        if !body.is_empty() {
            out.push(s + lead..s + lead + body.len());
        }
    };
    while i < b.len() {
        match b[i] {
            b';' => {
                push(start, i);
                start = i + 1;
                i += 1;
            }
            q @ (b'\'' | b'"' | b'`') => i = skip_quoted(b, i + 1, q),
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n + 1)
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2)
            }
            b'$' => i = skip_dollar_quote(sql, i),
            _ => i += 1,
        }
    }
    push(start, b.len());
    out
}

/// The statement the cursor at byte `offset` is in, or right after.
pub fn statement_at(sql: &str, offset: usize) -> Option<Range<usize>> {
    let all = statements(sql);
    // A cursor between statements belongs to the one before it, as after typing `;`.
    all.iter().rev().find(|r| r.start <= offset).or(all.first()).cloned()
}

/// Index after the closing quote `q`; a doubled quote is an escaped one.
fn skip_quoted(b: &[u8], mut i: usize, q: u8) -> usize {
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

/// `$tag$ … $tag$` (tag may be empty). Anything else, such as `$1`, is one byte.
fn skip_dollar_quote(sql: &str, i: usize) -> usize {
    let rest = &sql[i + 1..];
    let tag_len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
    let tag = &rest[..tag_len];
    if !rest[tag_len..].starts_with('$') || tag.starts_with(|c: char| c.is_ascii_digit()) {
        return i + 1;
    }
    let delim = &sql[i..i + tag_len + 2];
    let body = i + delim.len();
    sql[body..].find(delim).map_or(sql.len(), |n| body + n + delim.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<&str> {
        statements(sql).into_iter().map(|r| &sql[r]).collect()
    }

    #[test]
    fn splits_outside_quotes_and_comments() {
        let sql = "select ';' as a; -- x; y\nselect \"a;b\" /* ; */ from t;\n\n do $f$ begin; end $f$; select $1;";
        assert_eq!(
            texts(sql),
            [
                "select ';' as a",
                "-- x; y\nselect \"a;b\" /* ; */ from t",
                "do $f$ begin; end $f$",
                "select $1"
            ]
        );
        assert_eq!(texts(" ;; "), Vec::<&str>::new());
        assert_eq!(texts("select 'it''s;'"), ["select 'it''s;'"]);
    }

    #[test]
    fn statement_under_cursor() {
        let sql = "select 1;\nselect 2;\n\nselect 3";
        let at = |o| statement_at(sql, o).map(|r| &sql[r]);
        assert_eq!(at(0), Some("select 1"));
        assert_eq!(at(9), Some("select 1")); // right after the `;`
        assert_eq!(at(12), Some("select 2"));
        assert_eq!(at(20), Some("select 2")); // blank line between
        assert_eq!(at(sql.len()), Some("select 3"));
        assert_eq!(statement_at("  ", 1), None);
    }
}
