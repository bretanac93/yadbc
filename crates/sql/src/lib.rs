//! SQL text understanding: statements, `:name` parameters, and (in `complete`)
//! what fits at the cursor. No UI types, so the MCP server can use it too.

pub mod caution;
pub mod complete;
pub mod redact;

use std::ops::Range;

pub use yadbc_core::Dialect;

/// Byte ranges of the statements in `sql`, split on `;` outside quotes,
/// comments and Postgres dollar quotes. Each range is trimmed and has no `;`.
/// Blank statements are left out.
pub fn statements(sql: &str, dialect: Dialect) -> Vec<Range<usize>> {
    let b = sql.as_bytes();
    let mut out = vec![];
    let mut start = 0;
    let mut push = |s: usize, e: usize| {
        let text = &sql[s..e];
        let lead = text.len() - text.trim_start().len();
        let body = text.trim();
        if !body.is_empty() {
            out.push(s + lead..s + lead + body.len());
        }
    };
    scan(sql, dialect, |i| {
        if b[i] == b';' {
            push(start, i);
            start = i + 1;
        }
        i + 1
    });
    push(start, b.len());
    out
}

/// `sql` laid out one clause per line, statements a blank line apart. Keywords
/// keep their case. A statement with a dollar-quoted body (a function, a `do`
/// block) is left as written: its body is text the formatter would reflow.
pub fn format(sql: &str, dialect: Dialect) -> String {
    let options = sqlformat::FormatOptions { lines_between_queries: 2, ..Default::default() };
    let formatted: Vec<String> = statements(sql, dialect)
        .into_iter()
        .map(|r| match dialect.dollar_quotes && has_dollar_quote(&sql[r.clone()]) {
            true => sql[r].to_string(),
            false => sqlformat::format(&sql[r], &sqlformat::QueryParams::None, &options),
        })
        .collect();
    let end = if sql.trim_end().ends_with(';') { ";" } else { "" };
    formatted.join(";\n\n") + end
}

fn has_dollar_quote(sql: &str) -> bool {
    sql.match_indices('$').any(|(i, _)| skip_dollar_quote(sql, i) != i + 1)
}

/// Statements that update or delete every row of a table, having no `where` of
/// their own: the start of each, such as `delete from orders`.
pub fn unfiltered_writes(sql: &str, dialect: Dialect) -> Vec<String> {
    statements(sql, dialect)
        .into_iter()
        .filter_map(|r| {
            let text = &sql[r];
            let words = placed_words(text, dialect);
            let is = |i: usize, any: &[&str]| words.get(i).is_some_and(|w| any.contains(&w.word.as_str()));
            // Postgres can change data in a `with` too: `with gone as (delete …) select …`.
            let starts = |i: usize| match (i, is(0, &["with"])) {
                (0, _) => true,
                (_, false) => false,
                (_, true) if words[i].depth == 0 => !is(i - 1, &["for", "do", "key"]),
                (_, true) => is(i - 1, &["as", "materialized"]) && words[i - 1].depth < words[i].depth,
            };
            (0..words.len()).find_map(|i| {
                let head = match words[i].word.as_str() {
                    "update" => 2,
                    "delete" => 3,
                    _ => return None,
                };
                // Up to the end of its parentheses; what's in further ones is another query's.
                let depth = words[i].depth;
                let filtered = words[i..].iter().take_while(|w| w.depth >= depth).any(|w| w.depth == depth && w.word == "where");
                (starts(i) && !filtered).then(|| text[words[i].at..].split_whitespace().take(head).collect::<Vec<_>>().join(" "))
            })
        })
        .collect()
}

/// Whether `sql` may add, remove or rename tables or columns.
pub fn changes_schema(sql: &str, dialect: Dialect) -> bool {
    statements(sql, dialect).into_iter().any(|r| {
        let word = first_word(&sql[r], dialect);
        ["create", "drop", "alter", "truncate", "comment", "import"].iter().any(|w| word.eq_ignore_ascii_case(w))
    })
}

/// The first word of `stmt` outside comments; empty when it starts with something else.
fn first_word(stmt: &str, dialect: Dialect) -> &str {
    let mut word = "";
    scan(stmt, dialect, |i| {
        if stmt.as_bytes()[i].is_ascii_whitespace() {
            return i + 1;
        }
        word = stmt[i..].split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
        stmt.len()
    });
    word
}

/// Whether `sql`, a select, reads only what its `from` names: it's one
/// statement, and no other query's rows are added to its own.
pub fn is_one_select(sql: &str, dialect: Dialect) -> bool {
    let adds = |w: &PlacedWord| w.depth == 0 && ["union", "intersect", "except"].contains(&w.word.as_str());
    // MySQL runs what's in `/*! … */`.
    let hidden = dialect.backslash_escapes && (sql.contains("/*!") || sql.contains("/*M!"));
    !hidden && statements(sql, dialect).len() == 1 && !placed_words(sql, dialect).iter().any(adds)
}

/// The words of `sql` outside quotes and comments, lowercased.
fn words(sql: &str, dialect: Dialect) -> Vec<String> {
    placed_words(sql, dialect).into_iter().map(|w| w.word).collect()
}

struct PlacedWord {
    /// Lowercased.
    word: String,
    /// Where it starts.
    at: usize,
    /// How many parentheses it's in.
    depth: usize,
}

fn placed_words(sql: &str, dialect: Dialect) -> Vec<PlacedWord> {
    let b = sql.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let (mut out, mut depth) = (vec![], 0usize);
    scan(sql, dialect, |i| {
        if !word(b[i]) {
            match b[i] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            return i + 1;
        }
        let end = b[i..].iter().position(|&c| !word(c)).map_or(b.len(), |n| i + n);
        out.push(PlacedWord { word: sql[i..end].to_ascii_lowercase(), at: i, depth });
        end
    });
    out
}

/// Calls `code` with the index of each byte outside quotes, comments and dollar
/// quotes; it returns where to continue.
fn scan(sql: &str, dialect: Dialect, mut code: impl FnMut(usize) -> usize) {
    scan_all(sql, dialect, |part| match part {
        Part::Code(i) => code(i),
        Part::Skipped(r) => r.end,
    });
}

/// What [`scan_all`] finds: a byte of code, or a whole quoted text or comment.
enum Part {
    Code(usize),
    Skipped(Range<usize>),
}

/// Calls `part` with each part of `sql` in order; it returns where to continue.
fn scan_all(sql: &str, dialect: Dialect, mut part: impl FnMut(Part) -> usize) {
    let mut i = 0;
    while i < sql.len() {
        i = part(skip(sql, dialect, i).map_or(Part::Code(i), |end| Part::Skipped(i..end)));
    }
}

/// The end of the quoted text or comment starting at byte `i`; None if neither
/// starts there.
fn skip(sql: &str, dialect: Dialect, i: usize) -> Option<usize> {
    let b = sql.as_bytes();
    let line_end = || b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n + 1);
    Some(match b[i] {
        q @ (b'\'' | b'"') => skip_quoted(b, i + 1, q, dialect.backslash_escapes),
        b'`' => skip_quoted(b, i + 1, b'`', false),
        b'[' if dialect.bracket_names => b[i..].iter().position(|&c| c == b']').map_or(b.len(), |n| i + n + 1),
        b'-' if b.get(i + 1) == Some(&b'-') && (!dialect.spaced_dash_comments || b.get(i + 2).is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control())) => line_end(),
        b'#' if dialect.hash_comments => line_end(),
        b'/' if b.get(i + 1) == Some(&b'*') => skip_comment(b, i + 2, dialect.nested_comments),
        // Alone, as in `$1`, it's code.
        b'$' if dialect.dollar_quotes => Some(skip_dollar_quote(sql, i)).filter(|end| *end > i + 1)?,
        _ => return None,
    })
}

/// `:name` parameters: byte range of each (colon included) and the name.
/// `::type` casts and anything in strings or comments are not parameters.
pub fn parameters(sql: &str, dialect: Dialect) -> Vec<(Range<usize>, String)> {
    let b = sql.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    let mut out = vec![];
    scan(sql, dialect, |i| {
        if b[i] != b':' {
            return i + 1;
        }
        if b.get(i + 1) == Some(&b':') {
            return i + 2; // a cast
        }
        let starts = b.get(i + 1).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_' || c >= 0x80);
        if !starts || (i > 0 && ident(b[i - 1])) {
            return i + 1;
        }
        let end = b[i + 1..].iter().position(|&c| !ident(c)).map_or(b.len(), |n| i + 1 + n);
        out.push((i..end, sql[i + 1..end].to_string()));
        end
    });
    out
}

/// SQL with each `:name` replaced by its value's text, as typed (so `'text'` needs its quotes).
pub struct Bound {
    pub sql: String,
    /// For each replacement: its range in `sql` and the `:name` range in the original.
    spans: Vec<(Range<usize>, Range<usize>)>,
}

impl Bound {
    /// Maps a byte offset in the bound SQL back to the original text;
    /// inside a value, to its `:name`.
    pub fn original_offset(&self, at: usize) -> usize {
        let mut mapped = at;
        for (bound, orig) in &self.spans {
            if at < bound.start {
                break;
            }
            if at < bound.end {
                return orig.start;
            }
            mapped = at - bound.end + orig.end;
        }
        mapped
    }
}

/// How a parameter value goes into SQL: as text, quoted, unless it's a number,
/// `true`/`false`/`null`, already quoted, or an expression in parentheses.
pub fn param_literal(value: &str, dialect: Dialect) -> String {
    let v = value.trim();
    let keyword = ["true", "false", "null"].iter().any(|k| v.eq_ignore_ascii_case(k));
    let number = v.parse::<f64>().is_ok_and(f64::is_finite) && !v.ends_with('.') && !v.starts_with('.');
    let quoted = v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'');
    let expression = v.starts_with('(') && v.ends_with(')');
    if keyword || number || quoted || expression {
        v.to_string()
    } else {
        dialect.literal(value)
    }
}

/// Fills in `:name` parameters from `value`; the names without a value are the error.
pub fn bind(sql: &str, value: impl Fn(&str) -> Option<String>, dialect: Dialect) -> Result<Bound, Vec<String>> {
    let mut out = String::with_capacity(sql.len());
    let (mut spans, mut missing, mut last) = (vec![], vec![], 0);
    for (range, name) in parameters(sql, dialect) {
        let Some(v) = value(&name) else {
            if !missing.contains(&name) {
                missing.push(name);
            }
            continue;
        };
        out.push_str(&sql[last..range.start]);
        let start = out.len();
        out.push_str(&param_literal(&v, dialect));
        spans.push((start..out.len(), range.clone()));
        last = range.end;
    }
    if !missing.is_empty() {
        return Err(missing);
    }
    out.push_str(&sql[last..]);
    Ok(Bound { sql: out, spans })
}

/// The statement the cursor at byte `offset` is in, or right after.
pub fn statement_at(sql: &str, offset: usize, dialect: Dialect) -> Option<Range<usize>> {
    let all = statements(sql, dialect);
    // A cursor between statements belongs to the one before it, as after typing `;`.
    all.iter().rev().find(|r| r.start <= offset).or(all.first()).cloned()
}

/// Index after the closing quote `q`; a doubled quote is an escaped one, and
/// with `backslash` so is one after a backslash.
fn skip_quoted(b: &[u8], mut i: usize, q: u8, backslash: bool) -> usize {
    while i < b.len() {
        if backslash && b[i] == b'\\' {
            i += 2;
            continue;
        }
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

/// Index after the `*/` that closes the comment whose text starts at `i`.
fn skip_comment(b: &[u8], mut i: usize, nested: bool) -> usize {
    let mut depth = 1;
    while i < b.len() {
        match &b[i..] {
            [b'*', b'/', ..] => {
                (depth, i) = (depth - 1, i + 2);
                if depth == 0 {
                    return i;
                }
            }
            [b'/', b'*', ..] if nested => (depth, i) = (depth + 1, i + 2),
            _ => i += 1,
        }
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
    const PG: Dialect = Dialect::POSTGRES;

    #[test]
    fn schema_changes_are_found_past_comments() {
        for sql in ["alter table t add c int", "-- add it\nalter table t add c int", "/* x */ DROP table t", "select 1;\n-- c\ncreate table t(a int)"] {
            assert!(changes_schema(sql, Dialect::POSTGRES), "{sql}");
        }
        for sql in ["", "select 1", "-- create table t\nselect 1", "select ';create'", "(select 1)"] {
            assert!(!changes_schema(sql, Dialect::POSTGRES), "{sql}");
        }
    }

    #[test]
    fn finds_updates_and_deletes_without_where() {
        let sql = "UPDATE users SET a = 1; update t set a = 'where'; delete from orders -- where\n;\
                   delete from x where id = 1; update y set b = 2 where c; select 1 where true";
        assert_eq!(unfiltered_writes(sql, PG), ["UPDATE users", "update t", "delete from orders"]);
        assert!(unfiltered_writes("insert into t values (1); select * from t", PG).is_empty());
        // Another query's `where` isn't its own.
        let nested = "update users set enabled = (select enabled from defaults where id = 1)";
        assert_eq!(unfiltered_writes(nested, PG), ["update users"]);
        assert_eq!(unfiltered_writes("with x as (select 1 where true) delete from users", PG), ["delete from users"]);
        let inside = "with gone as (delete from users returning *), b as (select 1 where true) select * from gone where id = 1";
        assert_eq!(unfiltered_writes(inside, PG), ["delete from users"]);
        for filtered in ["with gone as materialized (delete from t where a returning *) select * from gone", "with x as (select 1) select * from t for update", "with x as (select 1) delete from users where id in (select * from x)", "update t set a = (select 1) where b", "with x as (select 1) select * from x"] {
            assert!(unfiltered_writes(filtered, PG).is_empty(), "{filtered}");
        }
    }

    #[test]
    fn only_postgres_comments_nest() {
        let sql = "delete from t /* a /* b */ where; */";
        assert_eq!(unfiltered_writes(sql, PG), ["delete from t"]);
        assert_eq!(statements(sql, PG).len(), 1);
        for flat in [Dialect::MYSQL, Dialect::SQLITE] {
            assert!(unfiltered_writes(sql, flat).is_empty(), "the comment ends at the first */");
            assert_eq!(statements(sql, flat).len(), 2);
        }
        for open in ["select 1 /* a /* b */ ; x", "select 1 /*/ ; x", "select 1 /* ; *"] {
            assert_eq!(statements(open, PG).len(), 1, "{open}");
        }
    }

    #[test]
    fn formats_statements_and_leaves_function_bodies_alone() {
        let body = "create function f() returns int as $$ select  1 $$ language sql";
        let sql = format!("select a, :p::int from t where x = 'a;b' order by a;\n{body};");
        assert_eq!(
            format(&sql, PG),
            format!("select\n  a,\n  :p::int\nfrom\n  t\nwhere\n  x = 'a;b'\norder by\n  a;\n\n{body};")
        );
        assert_eq!(format("  ", PG), "");
    }

    #[test]
    fn parameters_skip_casts_strings_and_comments() {
        let sql = "select :a::int, ':no', \"x:no\", x:y, $$ :no $$ -- :no\n/* :no */ from t where c = :cat_2 and d = :é";
        let names: Vec<_> = parameters(sql, PG).into_iter().map(|(r, n)| (sql[r].to_string(), n)).collect();
        assert_eq!(names, [(":a".into(), "a".into()), (":cat_2".into(), "cat_2".into()), (":é".into(), "é".into())]);
        assert!(parameters("select 1::text, now()::date, a[1:2]", PG).is_empty());
    }

    #[test]
    fn bind_fills_values_and_maps_offsets_back() {
        let sql = "select * from m where c = :cat and n > :n and :cat <> ''";
        let values = |name: &str| match name {
            "cat" => Some("'magnets'".to_string()),
            "n" => Some("10".to_string()),
            _ => None,
        };
        let b = bind(sql, values, PG).unwrap();
        assert_eq!(b.sql, "select * from m where c = 'magnets' and n > 10 and 'magnets' <> ''");
        // Before any value, in a value, and after values.
        assert_eq!(b.original_offset(7), 7);
        assert_eq!(b.original_offset(b.sql.find("magnets").unwrap()), sql.find(":cat").unwrap());
        assert_eq!(b.original_offset(b.sql.find("and n").unwrap()), sql.find("and n").unwrap());
        assert_eq!(b.original_offset(b.sql.find("<>").unwrap()), sql.find("<>").unwrap());
        assert_eq!(bind("select :x, :y, :x", |_| None, PG).err().unwrap(), ["x", "y"]);
        assert_eq!(bind("select :c", |_| Some("magnets".into()), PG).unwrap().sql, "select 'magnets'");
    }

    #[test]
    fn parameter_values_are_text_unless_clearly_not() {
        for (value, sql) in [
            ("magnets", "'magnets'"),
            ("it's", "'it''s'"),
            (" 42 ", "42"),
            ("-1.5e3", "-1.5e3"),
            ("1.", "'1.'"),
            ("inf", "'inf'"),
            ("NULL", "NULL"),
            ("true", "true"),
            ("'already'", "'already'"),
            ("(now() - interval '1 day')", "(now() - interval '1 day')"),
            ("2024-01-01", "'2024-01-01'"),
            ("", "''"),
        ] {
            assert_eq!(param_literal(value, PG), sql, "{value:?}");
        }
        assert_eq!(bind("select 1", |_| None, PG).unwrap().sql, "select 1");
    }

    fn texts(sql: &str) -> Vec<&str> {
        statements(sql, PG).into_iter().map(|r| &sql[r]).collect()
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
        // Postgres reads `$` names as dollar quotes; a backslash is plain text.
        assert_eq!(texts(r"select 'C:\'; select 2"), [r"select 'C:\'", "select 2"]);
    }

    #[test]
    fn mysql_strings_comments_and_names() {
        let my = Dialect::MYSQL;
        let sql = "select 'it\\'s; ok', `a;b` # one; two\nfrom t; select a$b$c from u; select :p, '\\\\'";
        let texts: Vec<&str> = statements(sql, my).into_iter().map(|r| &sql[r]).collect();
        assert_eq!(texts, ["select 'it\\'s; ok', `a;b` # one; two\nfrom t", "select a$b$c from u", "select :p, '\\\\'"]);
        assert_eq!(parameters("select ':no', # :no\n :yes", my).len(), 1);
        assert_eq!(param_literal(r"a\b", my), r"'a\\b'");
    }

    #[test]
    fn statement_under_cursor() {
        let sql = "select 1;\nselect 2;\n\nselect 3";
        let at = |o| statement_at(sql, o, PG).map(|r| &sql[r]);
        assert_eq!(at(0), Some("select 1"));
        assert_eq!(at(9), Some("select 1")); // right after the `;`
        assert_eq!(at(12), Some("select 2"));
        assert_eq!(at(20), Some("select 2")); // blank line between
        assert_eq!(at(sql.len()), Some("select 3"));
        assert_eq!(statement_at("  ", 1, PG), None);
    }
}

