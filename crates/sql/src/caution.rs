//! Whether a script should wait for the person before it runs.
//!
//! This reads the text only. It can't know that a view calls a function that
//! writes, so it asks whenever the text itself leaves a doubt.

use yadbc_core::connections::Confirm;

use crate::{Dialect, Part, scan_all, statements, unfiltered_writes};

/// Why a script has to be confirmed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Caution {
    /// The starts of the updates and deletes that change every row.
    pub unfiltered: Vec<String>,
}

/// Why `sql`, as it will be sent, has to be confirmed under `policy`; `None` if it can just run.
pub fn caution(policy: Confirm, sql: &str, dialect: Dialect) -> Option<Caution> {
    let unfiltered = unfiltered_writes(sql, dialect);
    let ask = match policy {
        Confirm::Unfiltered => !unfiltered.is_empty(),
        Confirm::Writes => !only_reads(sql, dialect),
    };
    ask.then_some(Caution { unfiltered })
}

/// Whether every statement of `sql` is certain to change nothing. Whatever
/// isn't recognized counts as a write.
fn only_reads(sql: &str, dialect: Dialect) -> bool {
    statements(sql, dialect).into_iter().all(|r| tokens(&sql[r], dialect).is_some_and(|t| reads(&t)))
}

#[derive(Debug, PartialEq)]
enum Token {
    /// Lowercased.
    Word(String),
    Quoted,
    Other(u8),
}

/// The tokens of `sql`, comments left out; `None` when the database could
/// split it differently than [`crate::scan`] does, and so find a statement
/// where this sees a string or a comment.
fn tokens(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    let b = sql.as_bytes();
    let (postgres, mysql) = (dialect.dollar_quotes, dialect.backslash_escapes);
    let in_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let (mut out, mut clear) = (vec![], true);
    scan_all(sql, dialect, |part| match part {
        Part::Code(i) if in_word(b[i]) => {
            // `$` starts a dollar quote in Postgres, except inside a name.
            let end = b[i + 1..].iter().position(|&c| !in_word(c) || (postgres && c == b'$')).map_or(b.len(), |n| i + 1 + n);
            clear &= !(postgres && b.get(end) == Some(&b'$'));
            out.push(Token::Word(sql[i..end].to_ascii_lowercase()));
            end
        }
        Part::Code(i) => {
            // SQLite quotes names in brackets too; `scan` doesn't know.
            clear &= postgres || mysql || b[i] != b'[';
            if !b[i].is_ascii_whitespace() {
                out.push(Token::Other(b[i]));
            }
            i + 1
        }
        Part::Skipped(r) => {
            let text = &sql[r.clone()];
            clear &= match b[r.start] {
                // MySQL runs what's in `/*! … */`. Postgres comments nest.
                b'/' => !(mysql && (text.starts_with("/*!") || text.starts_with("/*M!"))) && !(postgres && text[2..].contains("/*")),
                // MySQL wants a space after `--`. Postgres ends the line at a lone `\r` too.
                b'-' | b'#' => {
                    let bare = mysql && text.starts_with("--") && text[2..].starts_with(|c: char| !c.is_whitespace() && !c.is_control());
                    !bare && !text.trim_end_matches(['\r', '\n']).contains('\r')
                }
                // `E'…'` has backslash escapes.
                b'\'' if postgres => !(text.contains('\\') && r.start > 0 && matches!(b[r.start - 1], b'e' | b'E')),
                b'`' => !postgres,
                _ => true,
            };
            if !matches!(b[r.start], b'/' | b'-' | b'#') {
                out.push(Token::Quoted);
            }
            r.end
        }
    });
    clear.then_some(out)
}

fn reads(tokens: &[Token]) -> bool {
    let word = |i: usize| match tokens.get(i) {
        Some(Token::Word(w)) => w.as_str(),
        _ => "",
    };
    let has = |words: &[&str]| tokens.iter().any(|t| matches!(t, Token::Word(w) if words.contains(&w.as_str())));
    let query = |i: usize| matches!(word(i), "select" | "with" | "values" | "table") || matches!(tokens.get(i), Some(Token::Other(b'(')));
    match word(0) {
        _ if tokens.is_empty() => true,
        "explain" | "describe" | "desc" => known_calls(tokens) && !(has(&["analyze", "analyse"]) && writes(tokens)),
        "show" => known_calls(tokens),
        // Not `commit prepared`, which finishes another session's work, nor
        // MariaDB's `begin not atomic`, which starts a block of any statements.
        "begin" | "commit" | "rollback" | "end" | "abort" | "savepoint" | "release" => !has(&["prepared", "atomic"]),
        "start" => word(1) == "transaction",
        _ => query(0) && known_calls(tokens) && !writes(tokens),
    }
}

/// Words that write, or lock rows, wherever they are in a query: in a CTE,
/// `select … into`, `for update`. A column so named has to be quoted in most databases.
const WRITES: &[&str] = &[
    "insert", "update", "delete", "merge", "into", "create", "alter", "drop", "truncate", "call", "do", "execute", "copy", "refresh", "share", "lock",
];

fn writes(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().any(|(i, t)| match t {
        // `replace(a, b, c)` is a function; MySQL's `replace t …` a statement.
        Token::Word(w) if w == "replace" => tokens.get(i + 1) != Some(&Token::Other(b'(')),
        Token::Word(w) => WRITES.contains(&w.as_str()),
        _ => false,
    })
}

/// Whether each name before a `(` is known to be harmless: a function can do anything.
fn known_calls(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().filter(|(_, t)| **t == Token::Other(b'(')).all(|(i, _)| {
        let before = |n: usize| i.checked_sub(n).and_then(|i| tokens.get(i));
        let names = matches!(before(2), Some(Token::Word(w)) if ["with", "recursive", "as"].contains(&w.as_str()));
        match before(1) {
            // `with t(a) as …`, `cast(a as decimal(9, 2))`: not calls.
            Some(Token::Word(_) | Token::Quoted) if names => true,
            // `public.count(…)` needn't be the built-in one.
            Some(Token::Word(_)) if before(2) == Some(&Token::Other(b'.')) => false,
            Some(Token::Word(w)) => HARMLESS.contains(&w.as_str()),
            Some(Token::Quoted) => false,
            _ => true,
        }
    })
}

/// Words that a `(` may follow in a read: SQL's own, types, and built-in
/// functions that change nothing in any of the databases.
const HARMLESS: &[&str] = &[
    // Keywords.
    "all", "and", "any", "as", "between", "by", "case", "distinct", "else", "except", "exists", "explain", "filter", "from", "group", "having", "in",
    "intersect", "is", "join", "lateral", "like", "ilike", "limit", "materialized", "not", "offset", "on", "or", "order", "over", "partition", "return",
    "row", "select", "some", "then", "union", "using", "values", "when", "where", "within", "cube", "rollup", "sets", "array", "interval",
    // Types.
    "bit", "char", "character", "varchar", "varying", "decimal", "numeric", "float", "time", "timestamp", "timestamptz", "binary", "varbinary",
    // Aggregates and windows.
    "count", "sum", "total", "avg", "min", "max", "array_agg", "string_agg", "group_concat", "bool_and", "bool_or", "every", "stddev", "stddev_pop", "stddev_samp",
    "variance", "var_pop", "var_samp", "percentile_cont", "percentile_disc", "mode", "row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile",
    "lag", "lead", "first_value", "last_value", "nth_value",
    // Values and numbers.
    "coalesce", "nullif", "ifnull", "if", "iif", "greatest", "least", "cast", "convert", "typeof", "pg_typeof", "abs", "ceil", "ceiling", "floor", "round",
    "trunc", "mod", "power", "pow", "sqrt", "exp", "ln", "log", "sign", "random", "rand",
    // Text.
    "lower", "upper", "length", "char_length", "character_length", "octet_length", "substr", "substring", "trim", "ltrim", "rtrim", "btrim", "left", "right",
    "lpad", "rpad", "repeat", "replace", "reverse", "concat", "concat_ws", "position", "strpos", "instr", "locate", "split_part", "substring_index", "initcap",
    "format", "printf", "md5", "sha1", "sha2", "hex", "unhex", "encode", "decode", "quote_ident", "quote_literal", "regexp_replace", "regexp_match",
    "regexp_matches", "regexp_like", "regexp_substr", "to_char", "to_number", "translate", "ascii",
    // Dates.
    "now", "date", "datetime", "julianday", "strftime", "unixepoch", "date_trunc", "date_part", "extract", "age", "to_date", "to_timestamp", "make_date",
    "date_format", "date_add", "date_sub", "datediff", "timestampdiff", "timestampadd", "from_unixtime", "unix_timestamp", "str_to_date", "curdate", "curtime",
    "year", "month", "day", "hour", "minute", "second", "week", "quarter", "dayofweek", "last_day", "current_timestamp",
    // JSON and arrays.
    "json_extract", "json_unquote", "json_array", "json_object", "json_array_length", "json_length", "json_each", "json_tree", "json_type", "json_valid",
    "json_agg", "jsonb_agg", "json_object_agg", "jsonb_object_agg", "json_build_object", "jsonb_build_object", "json_build_array", "jsonb_build_array",
    "json_array_elements", "jsonb_array_elements", "json_array_elements_text", "jsonb_array_elements_text", "jsonb_array_length", "jsonb_each",
    "jsonb_each_text", "json_each_text", "jsonb_object_keys", "json_object_keys", "jsonb_typeof", "jsonb_pretty", "to_json", "to_jsonb", "row_to_json",
    "json_table", "json_group_array", "json_group_object", "unnest", "cardinality", "array_length", "array_to_string", "string_to_array", "array_position",
    "generate_series",
    // About the session and the database.
    "version", "database", "schema", "user", "current_database", "current_schema", "current_setting", "connection_id", "pg_backend_pid", "pg_size_pretty",
    "pg_total_relation_size", "pg_relation_size", "pg_table_size", "pg_indexes_size", "pg_database_size", "pg_get_viewdef", "pg_get_indexdef",
    "pg_get_constraintdef", "pg_get_functiondef", "pg_get_expr", "obj_description", "col_description", "format_type", "has_table_privilege",
];

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Dialect = Dialect::POSTGRES;
    const MY: Dialect = Dialect::MYSQL;
    const LITE: Dialect = Dialect::SQLITE;

    fn asks(sql: &str, dialect: Dialect) -> bool {
        caution(Confirm::Writes, sql, dialect).is_some()
    }

    #[test]
    fn the_default_asks_only_about_missing_wheres() {
        let ask = |sql| caution(Confirm::Unfiltered, sql, PG);
        assert_eq!(ask("select 1; delete from t").unwrap().unfiltered, ["delete from t"]);
        for sql in ["delete from t where id = 1", "drop table t", "insert into t values (1)", "do $$ begin end $$", ""] {
            assert_eq!(ask(sql), None, "{sql}");
        }
    }

    #[test]
    fn reads_run_without_asking() {
        for sql in [
            "",
            "-- nothing; here",
            "select * from users where name = 'delete from t; drop table x' -- update",
            "SELECT count(*), max(price) FROM t WHERE id IN (1, 2) AND (a OR b) GROUP BY x HAVING sum(y) > 1",
            "with a as (select 1), b as (select 2) select * from a join b on (true)",
            "with recursive g(n) as (select 1 union all select n + 1 from g) select n from g",
            "select cast(a as decimal(9, 2)), row_number() over (partition by b) from t",
            "(select 1) union (select 2)",
            "values (1), (2)",
            "select replace(name, 'a', 'b') from t",
            "explain delete from t",
            "explain analyze select * from t",
            "show search_path",
            "begin; select last_update from t; commit",
            "start transaction; select 1; rollback to savepoint a",
            "select $1, $$ delete $$, a[1] from t",
        ] {
            assert!(!asks(sql, PG), "{sql}");
        }
        assert!(!asks("select `update`, 'it\\'s; delete' from t # drop", MY));
        assert!(!asks("explain query plan select 1; select \"delete\" from t", LITE));
    }

    #[test]
    fn whatever_may_write_asks() {
        for sql in [
            "insert into t values (1)",
            "update t set a = 1 where id = 1",
            "create table t (a int)",
            "truncate t",
            "with d as (delete from t where id = 1 returning *) select * from d",
            "select * into copy from t",
            "select * from t for update",
            "call f()",
            "do $$ begin delete from t; end $$",
            "select nextval('s')",
            "select archive_users(3)",
            "select public.count(1)",
            "select \"f\"(1)",
            "select * from t where id in (select purge())",
            "explain analyze delete from t where id = 1",
            "explain (analyze, buffers) update t set a = 1 where b = 2",
            "copy t from stdin",
            "set role admin",
            "vacuum",
            "commit prepared 'x'",
            "grant select on t to u",
            "nonsense",
            "select 1; select 2; drop table t",
        ] {
            assert!(asks(sql, PG), "{sql}");
        }
        for sql in ["load data infile 'x' into table t", "explain analyze replace t select * from u", "select 1 into outfile '/x'", "replace into t values (1)", "use other", "start replica", "set global x = 1", "begin not atomic delete from t; end"] {
            assert!(asks(sql, MY), "{sql}");
        }
        for sql in ["pragma user_version = 3", "attach 'x.db' as x", "replace into t values (1)"] {
            assert!(asks(sql, LITE), "{sql}");
        }
    }

    /// Text the database would split differently: each hides a delete from a
    /// reading that takes the quotes and comments at face value.
    #[test]
    fn text_that_could_hide_a_statement_asks() {
        for (sql, dialect) in [
            ("select 1 /*! ; delete from t */", MY),
            ("select 1 /*M! ; delete from t */", MY),
            ("select 1 --1; delete from t", MY),
            ("select 1 /* /* */ ' */; delete from t; --'", PG),
            (r"select E'\'' ; delete from t; select ''", PG),
            ("select a$b$; delete from t; select b$b$", PG),
            ("select 1 -- x\rdelete from t", PG),
            ("select 1 ` 2; delete from t; select 1 ` 2", PG),
            ("select [a'b]; delete from t; select [a'b]", LITE),
        ] {
            assert!(asks(sql, dialect), "{sql}");
        }
        assert!(!asks("select 1 -- a comment\r\nfrom t", PG));
    }
}
