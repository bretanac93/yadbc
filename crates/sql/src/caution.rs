//! Whether a script should wait for the person before it runs.
//!
//! This reads the text only, and asks whenever that leaves a doubt. It can't
//! know what the text doesn't show: a view, an operator or a cast that calls a
//! function that writes, Postgres's `row.name` for a function `name(row)`, or a
//! function that overloads a built-in one for other argument types, which can
//! win even though Postgres looks in `pg_catalog` first.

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
    statements(sql, dialect).into_iter().all(|r| tokens(&sql[r], dialect).is_some_and(|t| reads(&t, dialect)))
}

#[derive(Debug, PartialEq)]
enum Token {
    /// Lowercased.
    Word(String),
    Quoted,
    /// `(`, and whether it comes right after the token before it.
    Open { glued: bool },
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
    // Whether a backslash escapes a quote depends on the session's settings, and
    // in Postgres on an `E` before the text. SQLite never does it.
    let escapes = |text: &str, quote: char| (postgres || mysql) && text.contains(&['\\', quote][..].iter().collect::<String>());
    let mut last_end = 0;
    scan_all(sql, dialect, |part| match part {
        Part::Code(i) if in_word(b[i]) => {
            // `$` starts a dollar quote in Postgres, except inside a name.
            let end = b[i + 1..].iter().position(|&c| !in_word(c) || (postgres && c == b'$')).map_or(b.len(), |n| i + 1 + n);
            clear &= !(postgres && b.get(end) == Some(&b'$'));
            // SQLite takes an invisible U+FEFF for a space, so what follows it is a word of its own.
            clear &= sql[i..end].chars().all(|c| c.is_ascii() || c.is_alphanumeric());
            out.push(Token::Word(sql[i..end].to_ascii_lowercase()));
            last_end = end;
            end
        }
        Part::Code(i) => {
            // SQLite quotes names in brackets too; `scan` doesn't know.
            clear &= postgres || mysql || b[i] != b'[';
            if b[i] == b'(' {
                out.push(Token::Open { glued: last_end == i });
            } else if !b[i].is_ascii_whitespace() {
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
                    let bare = mysql && text.starts_with("--") && text[2..].starts_with(|c: char| !c.is_ascii_whitespace() && !c.is_ascii_control());
                    !bare && !text.trim_end_matches(['\r', '\n']).contains('\r')
                }
                b'\'' => !escapes(text, '\''),
                // Postgres's names have no escapes.
                b'"' => postgres || !escapes(text, '"'),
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

fn is_word(token: Option<&Token>, words: &[&str]) -> bool {
    matches!(token, Some(Token::Word(w)) if words.contains(&w.as_str()))
}

fn reads(tokens: &[Token], dialect: Dialect) -> bool {
    let has = |words: &[&str]| tokens.iter().any(|t| is_word(Some(t), words));
    match tokens.first() {
        None => true,
        Some(Token::Open { .. }) => known_calls(tokens, dialect) && !writes(tokens),
        Some(Token::Word(first)) => match first.as_str() {
            "select" | "with" | "values" | "table" => known_calls(tokens, dialect) && !writes(tokens),
            "explain" | "describe" | "desc" => explains(tokens, dialect),
            "show" => known_calls(tokens, dialect),
            // Not `commit prepared`, which finishes another session's work, nor
            // MariaDB's `begin not atomic`, which starts a block of any statements.
            "begin" | "commit" | "rollback" | "end" | "abort" | "savepoint" | "release" => !has(&["prepared", "atomic"]),
            "start" => is_word(tokens.get(1), &["transaction"]),
            _ => false,
        },
        _ => false,
    }
}

/// Whether an `explain` only shows a plan, or measures a statement that reads.
fn explains(tokens: &[Token], dialect: Dialect) -> bool {
    let has = |words: &[&str]| tokens.iter().any(|t| is_word(Some(t), words));
    let analyzes = has(&["analyze", "analyse"]);
    let mut at = 1;
    if let Some(Token::Open { .. }) = tokens.get(1) {
        let Some(close) = tokens.iter().position(|t| *t == Token::Other(b')')) else { return false };
        // `("analyze" true)` measures too.
        if tokens[..close].contains(&Token::Quoted) {
            return false;
        }
        at = close + 1;
    }
    while is_word(tokens.get(at), &["analyze", "analyse", "verbose", "query", "plan", "extended", "format"]) || tokens.get(at) == Some(&Token::Other(b'=')) {
        // `format = tree`
        at += if tokens.get(at) == Some(&Token::Other(b'=')) { 2 } else { 1 };
    }
    // SQLite applies some pragmas while it plans them, so not just anything may follow.
    let planned = is_word(tokens.get(at), &["select", "with", "values", "table", "insert", "update", "delete", "replace", "merge"])
        || matches!(tokens.get(at), Some(Token::Open { .. }));
    // MySQL's `desc shop.orders` lists the columns.
    let describes = dialect.backslash_escapes && !analyzes && tokens.len() <= 4;
    (planned || describes) && known_calls(tokens, dialect) && !(analyzes && writes(tokens))
}

/// Words that write, or lock rows, wherever they are in a query: in a CTE,
/// `select … into`, `for update`. A column so named has to be quoted in most databases.
const WRITES: &[&str] = &[
    "insert", "update", "delete", "merge", "into", "create", "alter", "drop", "truncate", "call", "do", "execute", "copy", "refresh", "share", "lock",
];

fn writes(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().any(|(i, t)| match t {
        // `replace(a, b, c)` is a function; MySQL's `replace t …` a statement.
        Token::Word(w) if w == "replace" => !matches!(tokens.get(i + 1), Some(Token::Open { .. })),
        Token::Word(w) => WRITES.contains(&w.as_str()),
        _ => false,
    })
}

/// Whether each name before a `(` is known to be harmless: a function can do anything.
fn known_calls(tokens: &[Token], dialect: Dialect) -> bool {
    let (postgres, mysql) = (dialect.dollar_quotes, dialect.backslash_escapes);
    let (keywords, functions) = match (postgres, mysql) {
        (true, _) => (POSTGRES_KEYWORDS, POSTGRES),
        (_, true) => (MYSQL_KEYWORDS, MYSQL),
        _ => (SQLITE_KEYWORDS, SQLITE),
    };
    let opens = |at: usize| matches!(tokens.get(at), Some(Token::Open { .. }));
    // MySQL before 8 has no window functions, so there one by that name is
    // somebody's own; but it can't read this either.
    let windowed = tokens.windows(3).any(|t| t[0] == Token::Other(b')') && is_word(Some(&t[1]), &["over"]) && matches!(t[2], Token::Open { .. }));
    (0..tokens.len()).filter(|&at| opens(at)).all(|at| {
        let before = |n: usize| at.checked_sub(n).and_then(|at| tokens.get(at));
        // Not a call: an argument that's a query needs parentheses of its own.
        if (postgres || mysql) && is_word(tokens.get(at + 1), &["select"]) {
            return true;
        }
        match before(1) {
            // `with t(a) as …`, `cast(a as decimal(9, 2))`: not calls.
            Some(Token::Word(_) | Token::Quoted) if is_word(before(2), &["with", "recursive", "as"]) => true,
            // `public.count(…)` needn't be the built-in one.
            Some(Token::Word(_)) if before(2) == Some(&Token::Other(b'.')) => false,
            Some(Token::Word(w)) => {
                let word = w.as_str();
                let glued = tokens[at] == Token::Open { glued: true };
                KEYWORDS.contains(&word)
                    || keywords.contains(&word)
                    // Words that Postgres or MySQL also take as a function's name, where they can't be one.
                    || match word {
                        "over" | "filter" => before(2) == Some(&Token::Other(b')')),
                        "by" => is_word(before(2), &["group", "order", "partition"]),
                        // Anywhere else, such as after `order by`, it's a call.
                        "cube" | "rollup" => is_word(before(2), &["by"]) && is_word(before(3), &["group"]),
                        "sets" => is_word(before(2), &["grouping"]),
                        "varying" => is_word(before(2), &["character", "char", "bit"]),
                        "materialized" => is_word(before(2), &["as"]) || (is_word(before(2), &["not"]) && is_word(before(3), &["as"])),
                        "explain" => at == 1,
                        _ => false,
                    }
                    // With a space, MySQL looks for one's own `count (…)` first.
                    || functions.contains(&word) && (!mysql || glued) && (!mysql || windowed || !WINDOWS.contains(&word))
            }
            Some(Token::Quoted) => false,
            _ => true,
        }
    })
}

/// Words that a `(` may follow and that no database takes as a function's name.
const KEYWORDS: &[&str] = &[
    "all", "and", "as", "between", "case", "distinct", "else", "exists", "from", "group", "having", "in", "not", "on", "or", "order", "select",
    "then", "union", "using", "values", "when", "where", "limit",
];

/// The same, only in Postgres.
const POSTGRES_KEYWORDS: &[&str] = &[
    "any", "some", "array", "except", "intersect", "lateral", "offset", "row", "cast", "coalesce", "nullif", "greatest", "least", "extract",
    "position", "substring", "trim", "grouping", "interval", "bit", "char", "character", "varchar", "decimal", "numeric", "float", "time",
    "timestamp",
];

/// The same, only in MySQL and MariaDB.
const MYSQL_KEYWORDS: &[&str] = &[
    "div", "xor", "interval", "partition", "join", "like", "is", "convert", "char", "binary", "varchar", "varbinary", "decimal", "numeric",
    "float", "if",
];

/// SQLite keeps no functions of one's own, so this only has to be SQL.
const SQLITE_KEYWORDS: &[&str] = &[
    "any", "some", "except", "intersect", "materialized", "over", "filter", "by", "with", "join", "like", "is", "offset", "cast", "decimal",
    "numeric", "varchar", "char", "float",
];

const WINDOWS: &[&str] = &[
    "row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile", "lag", "lead", "first_value", "last_value", "nth_value",
];

/// Postgres's own functions that change nothing. Only ones that every supported
/// version has: in an older one, a newer name could be somebody's own function.
const POSTGRES: &[&str] = &[
    "count", "sum", "avg", "min", "max", "array_agg", "string_agg", "bool_and", "bool_or", "every", "stddev", "stddev_pop", "stddev_samp", "variance",
    "var_pop", "var_samp", "percentile_cont", "percentile_disc", "mode", "row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile",
    "lag", "lead", "first_value", "last_value", "nth_value", "abs", "ceil", "ceiling", "floor", "round", "trunc", "mod", "power", "pow", "sqrt",
    "exp", "ln", "log", "sign", "random", "pg_typeof", "lower", "upper", "length", "char_length", "character_length", "octet_length", "substr",
    "ltrim", "rtrim", "btrim", "left", "right", "lpad", "rpad", "repeat", "replace", "reverse", "concat", "concat_ws", "strpos", "split_part",
    "initcap", "format", "md5", "encode", "decode", "quote_ident", "quote_literal", "regexp_replace", "regexp_matches", "to_char", "to_number",
    "translate", "ascii", "chr", "now", "date", "timestamptz", "date_trunc", "date_part", "age", "to_date", "to_timestamp", "make_date", "json_agg",
    "jsonb_agg", "json_object_agg", "jsonb_object_agg", "json_build_object", "jsonb_build_object", "json_build_array", "jsonb_build_array",
    "json_array_length", "jsonb_array_length", "json_array_elements", "jsonb_array_elements", "json_array_elements_text", "jsonb_array_elements_text",
    "json_each", "jsonb_each", "json_each_text", "jsonb_each_text", "json_object_keys", "jsonb_object_keys", "json_typeof", "jsonb_typeof",
    "jsonb_pretty", "to_json", "to_jsonb", "row_to_json", "unnest", "cardinality", "array_length", "array_to_string", "string_to_array",
    "array_position", "generate_series", "version", "current_database", "current_schema", "current_setting", "pg_backend_pid", "pg_size_pretty",
    "pg_total_relation_size", "pg_relation_size", "pg_table_size", "pg_indexes_size", "pg_database_size", "pg_get_viewdef", "pg_get_indexdef",
    "pg_get_constraintdef", "pg_get_functiondef", "pg_get_expr", "obj_description", "col_description", "format_type", "has_table_privilege",
];

/// MySQL's and MariaDB's, likewise.
const MYSQL: &[&str] = &[
    "cast", "count", "sum", "avg", "min", "max", "group_concat", "stddev", "stddev_pop", "stddev_samp", "variance", "var_pop", "var_samp", "row_number",
    "rank", "dense_rank", "percent_rank", "cume_dist", "ntile", "lag", "lead", "first_value", "last_value", "nth_value", "coalesce", "nullif",
    "ifnull", "greatest", "least", "abs", "ceil", "ceiling", "floor", "round", "mod", "power", "pow", "sqrt", "exp", "ln", "log", "log2", "log10",
    "sign", "rand", "lower", "upper", "length", "char_length", "character_length", "octet_length", "substr", "substring", "trim", "ltrim", "rtrim",
    "left", "right", "lpad", "rpad", "repeat", "replace", "reverse", "concat", "concat_ws", "position", "instr", "locate", "substring_index",
    "format", "md5", "sha1", "sha2", "hex", "unhex", "ascii", "now", "date", "time", "timestamp", "extract", "date_format", "date_add", "date_sub",
    "datediff", "timestampdiff", "timestampadd", "from_unixtime", "unix_timestamp", "str_to_date", "curdate", "curtime", "year", "month", "day",
    "hour", "minute", "second", "week", "quarter", "dayofweek", "last_day", "current_timestamp", "json_extract", "json_unquote", "json_array",
    "json_object", "json_length", "json_type", "json_valid", "json_keys", "version", "database", "schema", "user", "connection_id",
];

/// SQLite's.
const SQLITE: &[&str] = &[
    "count", "sum", "avg", "min", "max", "total", "group_concat", "row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile", "lag",
    "lead", "first_value", "last_value", "nth_value", "coalesce", "nullif", "ifnull", "iif", "typeof", "abs", "ceil", "ceiling", "floor", "round",
    "trunc", "mod", "power", "pow", "sqrt", "exp", "ln", "log", "sign", "random", "lower", "upper", "length", "octet_length", "substr", "substring",
    "trim", "ltrim", "rtrim", "replace", "instr", "concat", "concat_ws", "format", "printf", "hex", "unhex", "quote", "unicode", "date", "time",
    "datetime", "julianday", "strftime", "unixepoch", "timediff", "current_timestamp", "json", "json_extract", "json_array", "json_object",
    "json_array_length", "json_each", "json_tree", "json_type", "json_valid", "json_group_array", "json_group_object", "sqlite_version",
    "generate_series",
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
        for sql in [
            r"select 'a\\b' like 'a\d' from t",
            "select count(*) filter (where a > 1), rank() over (order by b) from t",
            "select * from a join (select 1) b on (true) where x = any (select 2)",
            "with a as materialized (select 1), b as not materialized (select 2) select 1",
            "select a, sum(b) from t group by grouping sets ((a), ()) order by (a)",
            "select a::character varying(9), x::numeric(9, 2) from t",
            "explain (analyze, format json) select 1",
            "select a, sum(b) from t group by rollup (a)",
            "select größe, 名前 from t where a = '\u{feff}\u{200b}' -- \u{a0}",
            "explain verbose (select 1)",
        ] {
            assert!(!asks(sql, PG), "{sql}");
        }
        for sql in [
            "select `update`, 'it''s; delete' from t # drop",
            r"select 'C:\\temp', concat(a, '\n') from t",
            "select count(*), row_number() over (order by a) from t",
            "desc shop.t",
            "explain format = tree select 1",
            "select date_add(now(), interval (1) day) from t where a in (1)",
        ] {
            assert!(!asks(sql, MY), "{sql}");
        }
        for sql in ["explain query plan select 1; select \"delete\" from t", r"select 'it\', total(a) from t", "explain query plan delete from t where a = 1"] {
            assert!(!asks(sql, LITE), "{sql}");
        }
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
            // Quoted, an option is still that option.
            "explain (\"analyze\" true) delete from t",
            "explain (verbose, \"analyze\") delete from t",
            // Another database's built-in is anybody's function here.
            "select total()",
            "select * from t where total() > 0",
            "select ifnull(1, 2)",
            "select year(1)",
            // As is a word that's only sometimes SQL's.
            "select filter(1)",
            "select cube(1), rollup(2)",
            "select 1 order by rollup(1)",
            "select sum(a) over (partition by cube(1)) from t",
            "select not materialized(1)",
            "select join(1)",
            "select varying(1)",
            "select explain(1)",
            "select 1; select 2; drop table t",
        ] {
            assert!(asks(sql, PG), "{sql}");
        }
        for sql in ["load data infile 'x' into table t", "explain analyze replace t select * from u", "select 1 into outfile '/x'", "replace into t values (1)", "use other", "start replica", "set global x = 1", "begin not atomic delete from t; end", "select total(1)", "select strpos('a', 'b')",
            "select count (1)", "select cast (1)", "select rank(1)", "select any(1)", "explain analyze delete from t"] {
            assert!(asks(sql, MY), "{sql}");
        }
        for sql in ["pragma user_version = 3", "attach 'x.db' as x", "replace into t values (1)", "explain query plan pragma foreign_keys = off", "explain pragma foreign_keys = off",
            "explain query plan attach 'x' as y", "select load_extension('x')"] {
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
            // Invisible, and a space to some.
            ("with c as (select 1)\u{feff}delete from t", LITE),
            ("select 1\u{a0}, 2", PG),
            ("select 1\u{200b}", MY),
            // MySQL sees no comment without a plain space.
            ("select 1 --\u{a0}1; delete from t", MY),
            // With standard_conforming_strings off.
            (r"select '\' ; select '; delete from t; --'", PG),
            // With NO_BACKSLASH_ESCAPES, and with it in double quotes.
            (r"select '\'; delete from t; -- '", MY),
            (r#"select "\"; delete from t; -- ""#, MY),
            ("select a$b$; delete from t; select b$b$", PG),
            ("select 1 -- x\rdelete from t", PG),
            ("select 1 ` 2; delete from t; select 1 ` 2", PG),
            ("select [a'b]; delete from t; select [a'b]", LITE),
        ] {
            assert!(asks(sql, dialect), "{sql}");
        }
        assert!(!asks("select 1 -- a comment\r\nfrom t", PG));
    }

    /// Waits for `future`, which something else drives.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::sync::Arc::new(Unpark(std::thread::current())).into();
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
                std::task::Poll::Ready(value) => return value,
                std::task::Poll::Pending => std::thread::park(),
            }
        }
    }

    /// The names trusted for Postgres are its own, as it lists them.
    #[test]
    fn postgres_has_every_name_it_is_trusted_with() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let pg = block_on(yadbc_core::Pg::connect_url(&url)).unwrap();
        let missing = |names: &[&str], known: &str| {
            let sql = format!("select w from unnest(array['{}']) w where w not in ({known})", names.join("', '"));
            let rs = block_on(yadbc_core::schema::collect(pg.query(sql))).unwrap();
            (0..rs.rows()).map(|r| rs.get(r, 0).unwrap().to_string()).collect::<Vec<_>>()
        };
        // `C` and `R`: can't be a function's name.
        assert_eq!(missing(&[KEYWORDS, POSTGRES_KEYWORDS].concat(), "select word from pg_get_keywords() where catcode in ('C', 'R')"), [""; 0]);
        assert_eq!(missing(POSTGRES, "select proname from pg_proc where pronamespace = 'pg_catalog'::regnamespace"), [""; 0]);
    }

    /// MySQL refuses a function by each name trusted there, or warns that its own goes first.
    #[test]
    fn mysql_has_every_name_it_is_trusted_with() {
        let Ok(url) = std::env::var("YADBC_TEST_MYSQL") else { return };
        let my = block_on(yadbc_core::Mysql::connect_url(&url)).unwrap();
        let run = |sql: &str| block_on(yadbc_core::schema::collect(my.query(sql.into())));
        run("drop database if exists yadbc_names; create database yadbc_names; use yadbc_names").unwrap();
        for name in [KEYWORDS, MYSQL_KEYWORDS, MYSQL].concat() {
            match run(&format!("create function {name}() returns int deterministic return 1; show warnings")) {
                Ok(warnings) => assert!((0..warnings.rows()).any(|r| warnings.get(r, 1) == Some("1585")), "{name} could be somebody's own"),
                Err(e) => assert!(e.contains("1064"), "{name}: {e}"),
            }
        }
        run("drop database yadbc_names").unwrap();
    }
}
