//! What's left out of SQL and database errors before they go in a log.
//!
//! Text values and comments always; a statement that sets a password goes down
//! to its first two words, since a mistyped one can hold the password outside
//! quotes. Numbers and names stay, so an entry still says what ran.

use std::ops::Range;

use crate::{Dialect, skip, statements, words};

const HIDDEN: &str = "'…'";

/// `sql` without its values: `alter role …`, `select * from t where a = '…'`.
pub fn sql(sql: &str, dialect: Dialect) -> String {
    if quotes_are_ambiguous(sql) {
        return head(sql);
    }
    let parts: Vec<String> = statements(sql, dialect).into_iter().map(|r| statement(&sql[r], dialect)).collect();
    parts.join("; ")
}

/// The first line of a database's `error` about `sql`, without anything it
/// quotes: that can be the SQL, or a value from a row. Postgres puts whole rows
/// on the lines after the first; SQLite ends with the statement, unquoted.
pub fn error(error: &str, sql: &str, dialect: Dialect) -> String {
    let line = error.lines().next().unwrap_or("").trim();
    let starts = statements(sql, dialect).into_iter().filter_map(|r| line.find(sql[r].lines().next()?.trim()));
    let line = starts.min().map_or(line, |at| line[..at].trim_end_matches(" in ").trim_end());
    let Range { start, end } = quoted(line);
    if start == end { line.to_string() } else { format!("{}{HIDDEN}{}", &line[..start], &line[end..]) }
}

fn statement(sql: &str, dialect: Dialect) -> String {
    let words = words(sql, dialect);
    let sets = matches!(words.first().map(String::as_str), Some("create" | "alter" | "set" | "grant"));
    if sets && words.iter().any(|w| ["password", "identified"].contains(&w.as_str())) {
        return head(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while let Some(c) = sql[i..].chars().next() {
        let Some(end) = skip(sql, dialect, i) else {
            out.push(c);
            i += c.len_utf8();
            continue;
        };
        match c {
            // A lone `$`, as in `$1`.
            '$' if end == i + 1 => out.push(c),
            '`' => out.push_str(&sql[i..end]),
            // Only Postgres never reads these as text.
            '"' if dialect == Dialect::POSTGRES => out.push_str(&sql[i..end]),
            '\'' | '"' | '$' => out.push_str(HIDDEN),
            // A comment.
            _ => out.push(' '),
        }
        i = end;
    }
    out.trim().to_string()
}

/// Whether a backslash before a quote escapes it depends on the string's prefix
/// or the server's settings, so there's no telling what is quoted after it.
fn quotes_are_ambiguous(sql: &str) -> bool {
    sql.contains("\\'") || sql.contains("\\\"")
}

/// The first two words, stopping at anything that isn't one.
fn head(sql: &str) -> String {
    let plain = sql.trim_start().split(|c: char| !(c.is_alphanumeric() || c == '_' || c.is_whitespace())).next().unwrap_or("");
    let words: Vec<&str> = plain.split_whitespace().take(2).collect();
    format!("{} …", words.join(" ")).trim_start().to_string()
}

/// From the first quote to the last: a value can have quotes of its own. An
/// apostrophe, as in "doesn't", isn't one. With no closing quote, to the end.
fn quoted(line: &str) -> Range<usize> {
    let alphanumeric = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut quotes = line
        .char_indices()
        .filter(|&(i, c)| ['\'', '"', '`'].contains(&c) && !(alphanumeric(line[..i].chars().next_back()) && alphanumeric(line[i + 1..].chars().next())))
        .map(|(i, _)| i);
    match (quotes.next(), quotes.next_back()) {
        (Some(first), Some(last)) => first..last + 1,
        (Some(first), None) => first..line.len(),
        (None, _) => 0..0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::POSTGRES;
    const MY: Dialect = Dialect::MYSQL;
    const LITE: Dialect = Dialect::SQLITE;

    #[test]
    fn passwords_never_stay() {
        for (dialect, text) in [
            (PG, "create user app password 'hunter2'"),
            (PG, "CREATE ROLE app WITH LOGIN ENCRYPTED PASSWORD 'hunter2'"),
            (PG, "alter role app password $$hunter2$$"),
            (PG, "alter role app password $x$hunter2$x$"),
            (PG, r"alter role app password E'it\'s hunter2'"),
            (PG, "alter role app password \"hunter2\""),
            (PG, "alter role app password hunter2"),
            (PG, "alter role app password 'hunter2"),
            (PG, "select 1; alter role app password hunter2; select 2"),
            (PG, "create user mapping for app server s options (user 'app', password 'hunter2')"),
            (PG, "select * from dblink('host=db password=hunter2', 'select 1') as t (x int)"),
            (PG, "create subscription s connection 'host=db password=hunter2' publication p"),
            (PG, "do $$ begin execute 'alter role app password ''hunter2'''; end $$"),
            (PG, "select 1 -- the password is hunter2"),
            (PG, "/* hunter2 */ select 1"),
            (PG, r"select 'a\', 'hunter2'"),
            (MY, "create user 'app'@'%' identified by 'hunter2'"),
            (MY, "CREATE USER app IDENTIFIED WITH caching_sha2_password BY \"hunter2\""),
            (MY, "alter user app identified by hunter2"),
            (MY, "set password='hunter2'"),
            (MY, "set password for app = hunter2"),
            (MY, "grant all on *.* to app identified by hunter2"),
            (MY, r"select 'it\'s', 'hunter2'"),
            (MY, "select 1 # hunter2"),
            (LITE, "attach 'x.db' as x key 'hunter2'"),
            (LITE, "select * from t where token = \"hunter2\""),
            (LITE, "insert into users (name, password) values ('ada', 'hunter2')"),
        ] {
            let logged = sql(text, dialect);
            assert!(!logged.contains("hunter2"), "{text} -> {logged}");
        }
        assert_eq!(sql("ALTER ROLE app PASSWORD 'x'", PG), "ALTER ROLE …");
        assert_eq!(sql("set password='x'", MY), "set password …");
    }

    #[test]
    fn the_rest_says_what_ran() {
        assert_eq!(sql("update \"Orders\" set status = 'paid', n = $1 where id = 42 -- fix", PG), "update \"Orders\" set status = '…', n = $1 where id = 42");
        assert_eq!(sql("select `a` from t where b = \"x\";\n delete from é", MY), "select `a` from t where b = '…'; delete from é");
        assert_eq!(sql("select 'a''b' || 'c'", PG), "select '…' || '…'");
        assert_eq!(sql("  ", PG), "");
    }

    #[test]
    fn errors_lose_what_they_quote() {
        for (raw, logged) in [
            ("ERROR: duplicate key value violates unique constraint \"users_email_key\"\nDETAIL: Key (email)=(ada@example.com) already exists.", "ERROR: duplicate key value violates unique constraint '…'"),
            ("ERROR: relation \"userz\" does not exist", "ERROR: relation '…' does not exist"),
            ("Duplicate entry 'ada@example.com' for key 'users.email'", "Duplicate entry '…'"),
            ("Table 'shop.userz' doesn't exist", "Table '…' doesn't exist"),
            ("error near ''hunter2' and x' at line 1", "error near '…' at line 1"),
            ("near \"hunter2: syntax error", "near '…'"),
            ("Canceled.", "Canceled."),
            ("", ""),
        ] {
            assert_eq!(error(raw, "select 1", PG), logged);
        }
        let sql = "select 1;\nselect nope -- hunter2\nfrom t";
        assert_eq!(error("no such column: nope in select nope -- hunter2\nfrom t at offset 7", sql, LITE), "no such column: nope");
    }
}
