//! The query engine end to end: streaming, cancel, errors, both drivers.

use super::*;
use crate::mask;
use crate::query::RT;
use std::thread;
use std::time::{Duration, Instant};

fn collect(q: &Query) -> Result<ResultSet, String> {
    let mut rs = ResultSet::default();
    while let Ok(ev) = q.events.recv_blocking() {
        match ev {
            Event::Columns(empty) => rs = empty,
            Event::Rows(chunk) => rs.append(chunk),
            Event::Done { .. } => return Ok(rs),
            Event::Error { message, .. } => return Err(message),
            Event::TimedOut { .. } => return Err("timed out".into()),
            Event::Canceled => return Err("canceled".into()),
        }
    }
    Err("channel closed without Done".into())
}

/// Cancels `q` after `after`, and returns its error and how long it took to stop.
fn cancel_after(q: Query, after: Duration) -> (String, Duration) {
    thread::sleep(after);
    let t = Instant::now();
    q.cancel();
    let err = collect(&q).err().expect("canceled query should end in an error");
    (err, t.elapsed())
}

/// The `rows` of the final `Done` event.
fn done_rows(q: &Query) -> u64 {
    while let Ok(ev) = q.events.recv_blocking() {
        match ev {
            Event::Done { rows, .. } => return rows,
            Event::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    panic!("no Done event")
}

#[test]
fn sqlite_reports_affected_rows() {
    let path = std::env::temp_dir().join(format!("yadbc-affected-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
    let run = |sql: &str| done_rows(&sqlite(path.to_string_lossy().into(), sql.into()));
    assert_eq!(run("insert into t values (1), (2), (3)"), 3);
    assert_eq!(run("update t set x = x + 1 where x > 1"), 2);
    assert_eq!(run("select * from t"), 3);
    std::fs::remove_file(&path).unwrap();
}

/// Every result set of a run, in order, and the error if it ended in one.
fn all_results(q: &Query) -> (Vec<ResultSet>, Option<(String, Option<usize>)>) {
    let mut out: Vec<ResultSet> = vec![];
    while let Ok(ev) = q.events.recv_blocking() {
        match ev {
            Event::Columns(rs) => out.push(rs),
            Event::Rows(chunk) => out.last_mut().unwrap().append(chunk),
            Event::Error { message, at, .. } => return (out, Some((message, at))),
            _ => {}
        }
    }
    (out, None)
}

#[test]
fn sqlite_runs_every_statement() {
    let path = std::env::temp_dir().join(format!("yadbc-multi-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
    let run = |sql: &str| all_results(&sqlite(path.to_string_lossy().into(), sql.into()));
    let (results, error) = run("insert into t values (1), (2); select x from t; select 'two' as y;");
    assert_eq!(error, None);
    assert_eq!(results.iter().map(|r| (r.columns.clone(), r.rows())).collect::<Vec<_>>(), [(vec!["x".to_string()], 2), (vec!["y".to_string()], 1)]);
    let sql = "select 1;\nselect * frm t";
    let (results, error) = run(sql);
    assert_eq!(results.len(), 1);
    let (_, at) = error.expect("syntax error");
    assert_eq!(&sql[at.unwrap()..], "frm t", "points into the second statement");
    std::fs::remove_file(&path).unwrap();
}

/// A script runs with a NUL after it, which must not show: the same results and
/// table, message and position as when SQLite is given the bare text.
#[test]
fn sqlite_scripts_run_as_their_bare_text_does() {
    let dir = std::env::temp_dir().join(format!("yadbc-bare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fresh = |name: &str| {
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
        path.to_string_lossy().into_owned()
    };
    let table = |path: &str| -> Vec<String> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn.prepare("select quote(x) from t order by rowid").unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    // How many statements had columns, and the error with its position.
    let bare = |path: &str, sql: &str| {
        use rusqlite::fallible_iterator::FallibleIterator as _;
        let conn = rusqlite::Connection::open(path).unwrap();
        let (mut batch, mut results) = (rusqlite::Batch::new(&conn, sql), 0);
        let mut run = || -> rusqlite::Result<()> {
            while let Some(mut stmt) = batch.next()? {
                results += usize::from(stmt.column_count() > 0);
                let mut rows = stmt.query([])?;
                while rows.next()?.is_some() {}
            }
            Ok(())
        };
        let error = run().err().map(|e| {
            let at = match &e {
                rusqlite::Error::SqlInputError { offset, sql: rest, .. } => Some(sql.len() - rest.len() + usize::try_from(*offset).unwrap()),
                _ => None,
            };
            (e.to_string(), at)
        });
        (results, error)
    };
    let trigger = "create trigger g after insert on t when new.x < 5 begin insert into t values (new.x + 5); select 1; end; insert into t values (1);";
    let cases = [
        // Nothing to run.
        "", " \n", ";", ";;\n;", "-- only this", "/* only this */", "/* never closed", "\0", "\0\0",
        // How a script can end.
        "insert into t values (1)", "insert into t values (1);", "insert into t values (1);\n\n", "insert into t values (1); -- done",
        "insert into t values (1) -- done", "insert into t values (1); /* done */", "insert into t values (1); /* never closed",
        "insert into t values (1);;", "select 1; select 2",
        // Errors in the first, a middle and the last statement, some without a position.
        "selec 1; insert into t values (1);", "insert into t values (1); insert into nope values (2); insert into t values (3);",
        "insert into t values (1); select nope from t; insert into t values (3)", "insert into t values (1);\nselect * frm t", "insert into t values (1); select nope",
        "insert into t values (1); select nope;\n-- done", "insert into t values (1); select abs('a', 'b')", "insert into t values (1); select abs(-9223372036854775808); select 2",
        // The last statement isn't finished.
        "insert into t values (1); insert into t values (", "insert into t values (1); select", "insert into t values (1); insert into t values ('open",
        "insert into t values (1); select \"open", "insert into t values (1); select x'0", "insert into t values (1); create trigger g after insert on t begin select 1;",
        // Text of several bytes a character, before, at and after an error.
        "insert into t values ('añ€🦀'); insert into t values ('é')", "insert into t values ('añ€🦀'); select ñandú from t; select '🦀'", "select '🦀' as 🦀; select * frm 🦀", "insert into t values ('é'); 🦀",
        // Statements within a statement.
        trigger, "create trigger g after insert on t begin select 1; selec 2; end; select 1",
        // Text with a NUL of its own: SQLite reads no further.
        "insert into t values (1);\0insert into t values (2);", "insert into t values (1)\0; insert into t values (2);", "insert into t values (1); insert into t values ('a\0b'); select 1",
        "insert into t values (1); selec\0", "insert into t values (1);\0", "insert into t values (1);\0\0", "\0insert into t values (1);", "insert into t values (1); -- a\0b\ninsert into t values (2);",
    ];
    for sql in cases {
        let (ours, theirs) = (fresh("ours.db"), fresh("theirs.db"));
        let (results, error) = all_results(&sqlite(ours.clone(), sql.into()));
        assert_eq!((results.len(), error), bare(&theirs, sql), "{sql:?}");
        assert_eq!(table(&ours), table(&theirs), "{sql:?}");

        // Saves and imports.
        let (ours, theirs) = (fresh("ours.db"), fresh("theirs.db"));
        let error = RT.block_on(Sqlite::new(&ours).execute_atomically(sql.into(), Transaction::default())).err();
        let conn = rusqlite::Connection::open(&theirs).unwrap();
        conn.execute_batch("begin").unwrap();
        assert_eq!(error, conn.execute_batch(sql).err().map(|e| e.to_string()), "{sql:?}");
        conn.execute_batch(if error.is_none() { "commit" } else { "rollback" }).unwrap();
        assert_eq!(table(&ours), table(&theirs), "{sql:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Each statement must cost what it is long, not what's left of the script. Copying
/// the rest for each of these adds up to 600 GB, minutes of it.
#[test]
fn sqlite_long_scripts_take_time_by_their_length() {
    let path = std::env::temp_dir().join(format!("yadbc-long-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
    let session = Session::Sqlite(Sqlite::new(path.to_string_lossy()));
    let sql = "delete from t;".repeat(5_000) + "--" + &"x".repeat(60 << 20);
    let started = Instant::now();
    let (_, error) = all_results(&session.query(format!("begin;{sql}\n;commit")));
    assert_eq!(error.map(|(message, _)| message), None);
    RT.block_on(session.apply(vec![sql])).unwrap();
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    drop(session);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn chunk_roundtrip() {
    let mut c = Chunk::new(2);
    for v in [Some("a"), None, Some(""), Some("dé")] {
        c.push(v);
    }
    assert_eq!(c.rows(), 2);
    assert_eq!([c.get(0, 0), c.get(0, 1), c.get(1, 0), c.get(1, 1)], [Some("a"), None, Some(""), Some("dé")]);
}

#[test]
fn synthetic_spans_chunks() {
    let rs = collect(&synthetic(10_000, 4)).unwrap();
    assert_eq!(rs.rows(), 10_000);
    assert_eq!(rs.get(9_999, 0), Some("9999"));
    assert_eq!(rs.get(7_000, 2), None); // 7000 % 7 == 0
}

#[test]
fn synthetic_cancel() {
    let (err, took) = cancel_after(synthetic(100_000_000, 4), Duration::from_millis(50));
    assert_eq!(err, "canceled");
    assert!(took < Duration::from_millis(200), "{took:?}");
}

#[test]
fn sqlite_types() {
    let sql = "select 1 as i, 2.5 as f, 'x' as t, null as n, x'0102' as b union all select 2, 0, '', null, null";
    let rs = collect(&sqlite(":memory:".into(), sql.into())).unwrap();
    assert_eq!(rs.columns, ["i", "f", "t", "n", "b"]);
    assert_eq!((0..5).map(|c| rs.get(0, c)).collect::<Vec<_>>(), [Some("1"), Some("2.5"), Some("x"), None, Some("<blob 2 bytes>")]);
    assert_eq!(rs.get(1, 2), Some(""));
}

fn data_types(rs: &ResultSet) -> Vec<Option<&str>> {
    (0..rs.columns.len()).map(|c| rs.data_type(c)).collect()
}

#[test]
fn sqlite_tells_declared_types() {
    let sql = "create temp table t (id integer, price decimal(10,2), any); select id, price, any, id + 1 from t; select price from t";
    let (results, error) = all_results(&sqlite(":memory:".into(), sql.into()));
    assert_eq!(error, None);
    assert_eq!(data_types(&results[0]), [Some("INTEGER"), Some("decimal(10,2)"), None, None], "none declared, and an expression");
    assert_eq!(data_types(&results[1]), [Some("decimal(10,2)")]);
}

#[test]
fn sqlite_missing_file_is_an_error_not_a_new_db() {
    let path = std::env::temp_dir().join("yadbc-does-not-exist.db");
    assert!(collect(&sqlite(path.to_string_lossy().into(), "select 1".into())).is_err());
    assert!(!path.exists());
}

#[test]
fn sqlite_interrupt_stops_a_query_with_no_rows_yet() {
    // Counts forever and yields no row until done: only interrupt() can stop it.
    let sql = "with recursive c(x) as (select 1 union all select x + 1 from c) select count(*) from c";
    let (err, took) = cancel_after(sqlite(":memory:".into(), sql.into()), Duration::from_millis(100));
    assert_eq!(err, "canceled");
    assert!(took < Duration::from_millis(200), "{took:?}");
}

#[test]
fn a_cancel_right_after_sending_runs_nothing_more() {
    let path = std::env::temp_dir().join(format!("yadbc-early-cancel-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
    // The interrupt can come before the first statement starts, and be lost.
    let sql = "insert into t with recursive c(x) as (select 1 union all select x + 1 from c where x < 100000000) select x from c";
    for _ in 0..20 {
        let q = sqlite(path.to_string_lossy().into(), sql.into());
        q.cancel();
        assert_eq!(collect(&q).err().as_deref(), Some("canceled"));
    }
    let left: i64 = rusqlite::Connection::open(&path).unwrap().query_row("select count(*) from t", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
    std::fs::remove_file(&path).unwrap();
}

/// The byte offset an error points at, if any.
fn error_at(q: &Query) -> Option<usize> {
    while let Ok(ev) = q.events.recv_blocking() {
        if let Event::Error { at, .. } = ev {
            return at;
        }
    }
    panic!("no error")
}

#[test]
fn errors_point_into_the_sql() {
    let sql = "select 'é', nope from (select 1) t";
    assert_eq!(error_at(&sqlite(":memory:".into(), sql.into())), sql.find("nope"));
    if let Some(pg) = pg() {
        assert_eq!(error_at(&pg.query(sql.into())), sql.find("nope"));
    }
    if let Some(my) = mysql() {
        assert_eq!(error_at(&my.query(sql.into())), sql.find("nope"));
        // A syntax error's `near '…' at line 2`.
        let sql = "select 1;\nselect * frm t";
        let (results, error) = all_results(&my.query(sql.into()));
        assert_eq!(results.len(), 1);
        let (_, at) = error.expect("syntax error");
        assert_eq!(&sql[at.unwrap()..], "frm t", "points into the second statement");
    }
}

#[test]
fn errors_carry_the_databases_code() {
    let code = |q: Query| loop {
        match q.events.recv_blocking().expect("an error") {
            Event::Error { code, message, .. } => return (code, message),
            Event::Done { .. } => panic!("no error"),
            _ => {}
        }
    };
    assert_eq!(code(sqlite(":memory:".into(), "select * from nope".into())).0.as_deref(), Some("1"));
    if let Some(pg) = pg() {
        assert_eq!(code(pg.query("select * from nope".into())).0.as_deref(), Some("42P01"));
        // The message is whatever the SQL says: only the code is safe to log.
        let (code, message) = code(pg.query("do $$ begin raise exception 'token=hunter2'; end $$".into()));
        assert_eq!(code.as_deref(), Some("P0001"));
        assert!(message.contains("hunter2"), "{message}");
    }
    if let Some(my) = mysql() {
        assert_eq!(code(my.query("select * from nope_at_all".into())).0.as_deref(), Some("1146"));
    }
}

/// Set YADBC_TEST_PG=postgres://... to run the Postgres tests.
fn pg() -> Option<Pg> {
    let url = std::env::var("YADBC_TEST_PG").ok()?;
    Some(RT.block_on(Pg::connect_url(&url)).expect("connect"))
}

#[test]
fn pg_read_only_query_cannot_write() {
    let Some(pg) = pg() else { return };
    let table = format!("yadbc_ro_{}", std::process::id());
    collect(&pg.query(format!("create table {table} (x int)"))).unwrap();
    let ro = |sql: String| collect(&pg.query_read_only(sql));
    assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("0"));
    for sql in [
        format!("insert into {table} values (1)"),
        format!("commit; insert into {table} values (1)"),
        format!("set transaction read write; insert into {table} values (1)"),
        "set transaction read write".into(),
    ] {
        assert!(ro(sql.clone()).is_err(), "{sql} should be refused");
    }
    // A SET is rolled back with the rest, and the connection still works for writes.
    ro("set default_transaction_read_only = off".into()).unwrap();
    collect(&pg.query(format!("insert into {table} values (1)"))).unwrap();
    assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("1"));
    collect(&pg.query(format!("drop table {table}"))).unwrap();
}

#[test]
fn sqlite_read_only_query_cannot_write() {
    let path = std::env::temp_dir().join(format!("yadbc-ro-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
    let ro = |sql: &str| collect(&Sqlite::new(path.to_string_lossy()).query_read_only(sql.into()));
    assert!(ro("insert into t values (1)").is_err());
    assert!(ro("pragma query_only = off; insert into t values (1)").is_err());
    assert_eq!(ro("select count(*) from t").unwrap().get(0, 0), Some("0"));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn pg_reconnect_opens_an_independent_connection() {
    let Some(pg) = pg() else { return };
    let other = RT.block_on(pg.reconnect()).unwrap();
    // The original is busy; the new connection answers anyway.
    let slow = pg.query("select pg_sleep(1)".into());
    let started = Instant::now();
    let pid = |p: &Pg| collect(&p.query("select pg_backend_pid()".into())).unwrap().get(0, 0).unwrap().to_string();
    let other_pid = pid(&other);
    assert!(started.elapsed() < Duration::from_millis(500));
    collect(&slow).unwrap();
    assert_ne!(pid(&pg), other_pid);
}

#[test]
fn pg_streams_and_reuses_connection() {
    let Some(pg) = pg() else { return };
    let rs = collect(&pg.query("select g, null::text from generate_series(1, 10000) g".into())).unwrap();
    assert_eq!((rs.rows(), rs.get(9_999, 0), rs.get(0, 1)), (10_000, Some("10000"), None));
    let err = collect(&pg.query("select nope".into())).err().unwrap();
    assert!(err.contains("nope"), "{err}");
    assert_eq!(collect(&pg.query("select 1".into())).unwrap().get(0, 0), Some("1"));
    assert_eq!(done_rows(&pg.query("create temp table t as select generate_series(1, 5) x".into())), 5);
    assert_eq!(done_rows(&pg.query("update t set x = 0 where x > 2".into())), 3);
    assert_eq!(done_rows(&pg.query("select * from t".into())), 5);
}

#[test]
fn pg_tells_each_results_types() {
    let Some(pg) = pg() else { return };
    let sql = "create type pg_temp.mood as enum ('ok'); select 1 as i, 'x'::text as t, array[1.5] as a, 'ok'::pg_temp.mood as m;
               select; select now() as d, '{}'::jsonb as j where false";
    let plain = Session::Pg(pg);
    // With masks a query is prepared first, which describes its columns too.
    for session in [plain.clone(), with_masks(&plain, "secret")] {
        for _ in 0..2 {
            let (results, error) = all_results(&session.query(sql.into()));
            assert_eq!(error, None);
            let types: Vec<_> = results.iter().map(data_types).collect();
            assert_eq!(types, [vec![Some("int4"), Some("text"), Some("numeric[]"), None], vec![], vec![Some("timestamptz"), Some("jsonb")]]);
            collect(&session.query("drop type pg_temp.mood".into())).unwrap_or_default();
        }
        let (results, _) = all_results(&session.query("select 2::int8".into()));
        assert_eq!(data_types(&results[0]), [Some("int8")]);
    }
}

/// YADBC_TEST_PG_SELF_SIGNED=postgres://... pointing at a server with a self-signed cert.
#[test]
fn pg_tls_rejects_untrusted_cert() {
    let Ok(url) = std::env::var("YADBC_TEST_PG_SELF_SIGNED") else { return };
    let err = RT.block_on(Pg::connect_url(&url)).err().expect("self-signed cert must be rejected");
    assert!(err.to_lowercase().contains("certificate"), "{err}");
}

#[test]
fn pg_cancel_stops_the_server() {
    let Some(pg) = pg() else { return };
    let (err, took) = cancel_after(pg.query("select pg_sleep(30)".into()), Duration::from_millis(200));
    assert_eq!(err, "canceled");
    assert!(took < Duration::from_millis(500), "{took:?}");
    // The connection is still usable afterwards.
    assert_eq!(collect(&pg.query("select 1".into())).unwrap().get(0, 0), Some("1"));
}

/// YADBC_TEST_MYSQL=mysql://user:password@host:port runs the MySQL tests, in a
/// database `yadbc_test` they create.
pub(crate) fn mysql() -> Option<Mysql> {
    let url = std::env::var("YADBC_TEST_MYSQL").ok()?;
    let url = url.trim_end_matches('/');
    let admin = RT.block_on(Mysql::connect_url(url)).expect("connect");
    collect(&admin.query("create database if not exists yadbc_test".into())).unwrap();
    Some(RT.block_on(Mysql::connect_url(&format!("{url}/yadbc_test"))).expect("connect"))
}

#[test]
fn mysql_streams_and_reuses_connection() {
    let Some(my) = mysql() else { return };
    let sql = "set cte_max_recursion_depth = 20000;
               with recursive g(n) as (select 1 union all select n + 1 from g where n < 10000) select n, null from g";
    let rs = collect(&my.query(sql.into())).unwrap();
    assert_eq!((rs.rows(), rs.get(9_999, 0), rs.get(0, 1)), (10_000, Some("10000"), None));
    let err = collect(&my.query("select nope".into())).err().unwrap();
    assert!(err.contains("nope"), "{err}");
    assert_eq!(collect(&my.query("select 1".into())).unwrap().get(0, 0), Some("1"));
    assert_eq!(done_rows(&my.query("create temporary table t as select 1 x union all select 2 union all select 3 union all select 4 union all select 5".into())), 5);
    assert_eq!(done_rows(&my.query("update t set x = 0 where x > 2".into())), 3);
    assert_eq!(done_rows(&my.query("select * from t".into())), 5);
    let sql = "create temporary table bits (b bit(3)); insert into bits values (b'101');
               select 1 as i, 2.5 as f, 'x' as t, null as n, x'0102' as b, (select b from bits) as bits, cast('é' as char) as u, now() is not null as d";
    let rs = collect(&my.query(sql.into())).unwrap();
    let row: Vec<_> = (0..8).map(|c| rs.get(0, c)).collect();
    assert_eq!(row, [Some("1"), Some("2.5"), Some("x"), None, Some("<blob 2 bytes>"), Some("5"), Some("é"), Some("1")]);
}

#[test]
fn mysql_tells_types_it_is_sure_of() {
    let Some(my) = mysql() else { return };
    let sql = "create temporary table kinds (id bigint unsigned, ok bool, price decimal(10,2), code char(2), name varchar(9), day year,
                   size enum('s', 'l'), tags set('a'), doc json, body longtext, raw varbinary(4));
               select * from kinds";
    let (results, error) = all_results(&my.query(sql.into()));
    assert_eq!(error, None);
    let sure = ["bigint unsigned", "tinyint", "decimal", "char", "varchar", "year", "enum", "set", "json"].map(Some);
    // `text` and `longtext` look the same.
    assert_eq!(data_types(&results[0]), [&sure[..], &[None, Some("varbinary")]].concat());
}

#[test]
fn mysql_cancel_stops_the_server() {
    let Some(my) = mysql() else { return };
    let (err, took) = cancel_after(my.query("select sleep(30)".into()), Duration::from_millis(200));
    assert_eq!(err, "canceled");
    assert!(took < Duration::from_millis(500), "{took:?}");
    assert_eq!(collect(&my.query("select 1".into())).unwrap().get(0, 0), Some("1"));
}

#[test]
fn mysql_read_only_query_cannot_write() {
    let Some(my) = mysql() else { return };
    let table = format!("yadbc_ro_{}", std::process::id());
    collect(&my.query(format!("create table {table} (x int)"))).unwrap();
    let ro = |sql: String| collect(&my.query_read_only(sql));
    assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("0"));
    for sql in [
        format!("insert into {table} values (1)"),
        format!("commit; insert into {table} values (1)"),
        format!("set transaction read write; insert into {table} values (1)"),
        "set transaction read write".into(),
    ] {
        assert!(ro(sql.clone()).is_err(), "{sql} should be refused");
    }
    collect(&my.query(format!("insert into {table} values (1)"))).unwrap();
    assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("1"));
    collect(&my.query(format!("drop table {table}"))).unwrap();
}

#[test]
fn mysql_reconnect_opens_an_independent_connection() {
    let Some(my) = mysql() else { return };
    let other = RT.block_on(my.reconnect()).unwrap();
    let slow = my.query("select sleep(1)".into());
    let started = Instant::now();
    let id = |m: &Mysql| collect(&m.query("select connection_id()".into())).unwrap().get(0, 0).unwrap().to_string();
    let other_id = id(&other);
    assert!(started.elapsed() < Duration::from_millis(500));
    collect(&slow).unwrap();
    assert_ne!(id(&my), other_id);
}

/// The same database with `rules` on, loaded now.
fn with_masks(session: &Session, rules: &str) -> Session {
    let rules = mask::parse(rules).unwrap();
    RT.block_on(async {
        match session.clone() {
            Session::Pg(pg) => Session::Pg(pg.reconnect().await.unwrap().with_masks(&rules).await),
            Session::Mysql(my) => Session::Mysql(my.reconnect().await.unwrap().with_masks(&rules).await),
            Session::Sqlite(lite) => Session::Sqlite(lite.reconnect().with_masks(&rules)),
            other => other,
        }
    })
}

/// Which columns of each result of `sql` are masked.
fn masked_in(session: &Session, sql: &str) -> Vec<Vec<bool>> {
    let (results, error) = all_results(&session.query(sql.into()));
    assert_eq!(error, None, "{sql}");
    results.iter().map(|rs| (0..rs.columns.len()).map(|c| rs.is_masked(c)).collect()).collect()
}

/// Runs queries over a masked `email` in `schema`, with rules that name its
/// table and with ones that name only the column.
fn masks_columns(plain: &Session, schema: &str) {
    let run = |sql: &str| RT.block_on(plain.apply(vec![sql.into()])).unwrap();
    let clean = || {
        for sql in ["drop view if exists yadbc_outer", "drop view if exists yadbc_people", "drop view if exists yadbc_loud"] {
            run(sql);
        }
        for table in ["yadbc_users", "yadbc_orders", "yadbc_plain"] {
            run(&format!("drop table if exists {table}"));
        }
    };
    clean();
    for sql in [
        "create table yadbc_users (id int primary key, email varchar(50), name varchar(50))",
        "create table yadbc_orders (id int primary key, email varchar(50))",
        "create table yadbc_plain (id int primary key, city varchar(50))",
        "insert into yadbc_users values (1, 'ana@example.com', 'Ana'), (2, null, 'Bo')",
        "insert into yadbc_orders values (1, 'shop@example.com')",
        "create view yadbc_people as select id, email as address, name from yadbc_users",
        "create view yadbc_outer as select name, address as contact from yadbc_people",
        "create view yadbc_loud as select id, upper(email) as loud from yadbc_users",
    ] {
        run(sql);
    }
    // Which columns must be masked, under either rule.
    let cases: &[(&str, &[bool])] = &[
        ("select * from yadbc_users", &[false, true, false]),
        ("select email as x, id as email from yadbc_users;", &[true, false]),
        ("select u.email as x, o.id as y from yadbc_users u join yadbc_orders o on o.id = u.id", &[true, false]),
        ("select * from yadbc_people", &[false, true, false]),
        ("select address as x, id from yadbc_people", &[true, false]),
        ("select contact as x, name from yadbc_outer", &[true, false]),
        ("select loud as x, id from yadbc_loud", &[true, false]),
        ("select count(*) as n from yadbc_plain", &[false]),
        ("select * from yadbc_plain", &[false, false]),
        ("select 1 as n", &[false]),
        ("select upper(email) as x from yadbc_users", &[true]),
        ("select max(address) as x from yadbc_people", &[true]),
        ("select max(contact) as x from yadbc_outer", &[true]),
        ("select x, n from (select email as x, id as n from yadbc_users) t", &[true, false]),
        ("with t as (select email as x from yadbc_users) select x from t", &[true]),
        ("with t(a, x, c) as (select * from yadbc_users) select x, upper(x) as y from t", &[true, true]),
        ("select x from (select email as x from yadbc_users group by email) t", &[true]),
        ("select email as x from yadbc_users union select email from yadbc_orders", &[true]),
        ("select name as x from yadbc_users union select email from yadbc_users", &[true]),
        ("select 1 as a, 'public' as x, '' as c union all select * from yadbc_users", &[false, true, false]),
        ("select x from (select name as x from yadbc_users union all select email from yadbc_users) t", &[true]),
        ("select name from (select email as name from yadbc_users) t", &[true]),
        ("select name from (select email as name from yadbc_users group by email) yadbc_users", &[true]),
    ];
    // Around a nested query or a union, other columns may be masked too.
    let right = |sql: &str, got: &[bool], want: &[bool]| match sql.matches("select").count() {
        1 => got == want,
        _ => got.len() == want.len() && got.iter().zip(want).all(|(got, want)| *got || !want),
    };
    for rules in [format!("{schema}.yadbc_users.email"), "email".into()] {
        let session = with_masks(plain, &rules);
        let wrong: Vec<_> = cases.iter().map(|(sql, want)| (sql, masked_in(&session, sql).concat(), want)).filter(|(sql, got, want)| !right(sql, got, want)).collect();
        assert!(wrong.is_empty(), "{rules}: (SQL, masked, wanted): {wrong:#?}");
        // A new tab's connection, and several statements at once.
        assert_eq!(masked_in(&RT.block_on(session.fork()).unwrap(), cases[0].0), [cases[0].1.to_vec()]);
        let script = masked_in(&session, "select 1 as n; select id, email as x from yadbc_users");
        assert!(script.len() == 2 && script[1][1], "{script:?}");
        // The real value stays for saving; what's shown is the placeholder, and NULL.
        let rs = collect(&session.query("select email as x from yadbc_users order by id".into())).unwrap();
        assert_eq!([rs.get(0, 0), rs.shown(0, 0), rs.shown(1, 0)], [Some("ana@example.com"), Some(mask::PLACEHOLDER), None]);
        assert!(collect(&session.query_read_only(format!("select email as x from {schema}.yadbc_users"))).unwrap().is_masked(0));
        // The placeholder never runs, however it got into the SQL.
        let write = format!("update yadbc_users set email = '{}'", mask::PLACEHOLDER);
        for query in [session.query(write.clone()), session.query_read_only(write)] {
            assert!(collect(&query).err().unwrap().contains("masked value"));
        }
        // Tables made since are known.
        assert_eq!(all_results(&session.query("create table yadbc_since as select id, email as e from yadbc_users".into())).1, None);
        assert_eq!(masked_in(&session, "select id from yadbc_since"), [[false]]);
        assert_eq!(all_results(&session.query("drop table yadbc_since".into())).1, None);
    }
    assert_eq!(masked_in(&with_masks(plain, &format!("{schema}.yadbc_users.email")), "select email from yadbc_orders"), [[false]]);
    // A rule on a view's own column.
    let session = with_masks(plain, &format!("{schema}.yadbc_people.address"));
    assert_eq!(masked_in(&session, "select * from yadbc_people"), [[false, true, false]]);
    assert_eq!(masked_in(&session, "select address as x from yadbc_people"), [[true]]);
    assert_eq!(masked_in(&session, "select contact as x from yadbc_outer"), [[true]]);
    // One made by the script that reads it.
    run("drop view yadbc_outer");
    run("drop view yadbc_people");
    let script = "create view yadbc_people as select id, email as address, name from yadbc_users; select address as x from yadbc_people";
    assert_eq!(masked_in(&session, script).concat(), [true]);
    // A temporary table is this session's alone.
    let session = with_masks(plain, "email");
    let make = "create temporary table yadbc_temp (email varchar(50)); insert into yadbc_temp values ('ana@example.com')";
    let union = "select 'public' as x union all select * from yadbc_temp";
    if matches!(session, Session::Sqlite(_)) {
        // There it lasts only as long as the script.
        assert_eq!(masked_in(&session, &format!("{make}; {union}; select email as x from yadbc_temp")), [[true], [true]]);
    } else {
        assert_eq!(all_results(&session.query(make.into())).1, None);
        assert_eq!(masked_in(&session, union), [[true]]);
        assert_eq!(masked_in(&session, "select email as x from yadbc_temp"), [[true]]);
        assert_eq!(masked_in(&session, "select id, email as x from yadbc_users"), [[false, true]]);
        assert_eq!(all_results(&session.query("drop table yadbc_temp".into())).1, None);
    }
    clean();
}

/// A new, empty database file. Drop its sessions before removing it: Windows keeps
/// a file that's open, and a query's thread may close it a moment later.
fn sqlite_file(name: &str) -> (std::path::PathBuf, Session) {
    let path = std::env::temp_dir().join(format!("yadbc-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap();
    let session = Session::Sqlite(Sqlite::new(path.to_string_lossy()));
    (path, session)
}

#[test]
fn sqlite_masks_what_outlives_a_script() {
    let (path, plain) = sqlite_file("masks-session");
    RT.block_on(plain.apply(vec!["create table users (id int, email text); insert into users values (1, 'ana@example.com')".into()])).unwrap();
    let session = with_masks(&plain, "email");
    let run = |sql: &str| assert_eq!(all_results(&session.query(sql.into())).1, None, "{sql}");
    // Temporary tables and views from an earlier run.
    run("create temp table t as select * from users; create temp view v as select upper(email) as e, id from users");
    assert_eq!(masked_in(&session, "select email as x, id from t"), [[true, false]]);
    assert_eq!(masked_in(&session, "select lower(email) as x from t"), [[true]]);
    assert_eq!(masked_in(&session, "select e as x, id from v"), [[true, false]]);
    // A rename seen by the next run, inside the transaction and once it's undone.
    run("alter table users rename to people");
    run("begin; alter table people rename column id to other; alter table people rename column email to id; alter table people rename column other to email");
    assert_eq!(masked_in(&session, "select id, email from people"), [[false, true]]);
    run("rollback");
    assert_eq!(masked_in(&session, "select id, email from people"), [[false, true]]);
    // Reading the tables doesn't change what the session reports.
    run("insert into people values (2, 'b'), (3, 'c')");
    let (results, _) = all_results(&session.query("select changes() * 1 as n, last_insert_rowid() * 1 as last".into()));
    assert_eq!((results[0].get(0, 0), results[0].get(0, 1)), (Some("2"), Some("3")));
    // A file still attached: its views may show anything.
    let other = path.with_extension("other.db");
    std::fs::write(&other, "").unwrap();
    run(&format!("attach '{}' as other", other.display()));
    run("create table other.w (email text); create view other.shown as select email as e from w");
    assert_eq!(masked_in(&session, "select upper(e) as x from other.shown"), [[true]]);
    assert_eq!(masked_in(&session, "select e as x from other.shown"), [[true]]);
    assert_eq!(masked_in(&session, "select id, email from people"), [[false, true]]);
    run("detach other");
    assert_eq!(masked_in(&session, "select 1 + 1 as n"), [[false]]);
    // Another tab's session masks too, and has none of this one's.
    let tab = RT.block_on(session.fork()).unwrap();
    assert!(all_results(&tab.query("select * from t".into())).1.is_some());
    assert_eq!(masked_in(&tab, "select id, email from people"), [[false, true]]);
    assert!(all_results(&session.query_read_only("select email from people".into())).0[0].is_masked(0));
    drop((session, tab, plain));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&other);
}

/// Masking looks things up before each statement: that must leave the session's
/// transaction, and what's known of it, as they would be without rules.
fn masks_inside_transactions(plain: &Session) {
    use crate::transaction::{TxCommand, TxState};
    let setup = ["drop table if exists yadbc_masked_tx", "create table yadbc_masked_tx (id int, email varchar(40))", "insert into yadbc_masked_tx values (1, 'ana@example.com')"];
    RT.block_on(plain.apply(setup.map(String::from).to_vec())).unwrap();
    let session = with_masks(plain, "email");
    let failed = if matches!(plain, Session::Pg(_)) { TxState::Failed } else { TxState::Open };
    for _ in 0..5 {
        RT.block_on(session.transact(TxCommand::Begin)).unwrap();
        assert_eq!(masked_in(&session, "select id, email as x from yadbc_masked_tx"), [[false, true]]);
        RT.block_on(session.apply(vec!["update yadbc_masked_tx set email = 'new'".into()])).unwrap();
        assert_eq!(masked_in(&session, "select id, email as x from yadbc_masked_tx"), [[false, true]]);
        assert_eq!(session.transaction().state, TxState::Open);
        assert!(all_results(&session.query("select nope from yadbc_masked_tx".into())).1.is_some());
        assert_eq!(session.transaction().state, failed);
        RT.block_on(session.transact(TxCommand::Rollback)).unwrap();
        assert_eq!(session.transaction().state, TxState::AutoCommit);
        assert_eq!(collect(&plain.query("select email from yadbc_masked_tx".into())).unwrap().get(0, 0), Some("ana@example.com"));
    }
    RT.block_on(plain.apply(vec!["drop table yadbc_masked_tx".into()])).unwrap();
}

#[test]
fn sqlite_masks_inside_transactions() {
    let (path, plain) = sqlite_file("masks-tx");
    masks_inside_transactions(&plain);
    drop(plain);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mysql_masks_inside_transactions() {
    let Some(my) = mysql() else { return };
    masks_inside_transactions(&Session::Mysql(my));
}

#[test]
fn pg_masks_inside_transactions() {
    let Some(pg) = pg() else { return };
    masks_inside_transactions(&Session::Pg(pg));
}

#[test]
fn sqlite_masks_columns() {
    let (path, plain) = sqlite_file("masks");
    masks_columns(&plain, "main");
    drop(plain);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_masks_quoted_names_and_unions_in_views() {
    let (path, plain) = sqlite_file("masks-quoted");
    let sql = r#"create table u (id int, name text, "private""email" text);
        create view both_names as select name as x from u union all select "private""email" from u;
        create view over as select x as y from both_names"#;
    RT.block_on(plain.apply(vec![sql.into()])).unwrap();
    let session = with_masks(&plain, r#""private""email""#);
    for sql in [r#"select lower("private""email") as x from u"#, "select x from both_names", "select y from over", "select max(y) as z from over"] {
        assert_eq!(masked_in(&session, sql), [[true]], "{sql}");
    }
    assert_eq!(masked_in(&session, "select name, rowid from u"), [[false, false]]);
    drop((session, plain));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_masks_what_reads_a_table_under_a_masked_view() {
    let (path, plain) = sqlite_file("masks-under");
    let sql = "create table users (id int, contact text); create table shops (id int); insert into users values (1, 'ana@example.com');
        create view contacts as select contact as address from users;
        create view loud as select upper(contact) as l from users;
        create view louder as select l || '!' as m from loud";
    RT.block_on(plain.apply(vec![sql.into()])).unwrap();
    let session = with_masks(&plain, "main.contacts.address");
    for sql in ["select contact from users", "select contact || '' as x from users", "select l as x from loud", "select m as x from louder", "select max(m) as x from louder"] {
        assert_eq!(masked_in(&session, sql), [[true]], "{sql}");
    }
    assert_eq!(masked_in(&session, "select id from users"), [[false]]);
    assert_eq!(masked_in(&session, "select count(*) as n from shops"), [[false]]);
    // Renamed and put back by a script: read again after each step.
    let session = with_masks(&plain, "shops.email");
    let script = "begin; alter table shops rename column id to email; select email as x from shops; rollback; select id as y from shops";
    assert_eq!(masked_in(&session, script), [[true], [false]]);
    drop((session, plain));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_masks_views_made_and_remade_by_a_script() {
    let (path, plain) = sqlite_file("masks-remade");
    RT.block_on(plain.apply(vec!["create table users (id int, email text); insert into users values (1, 'ana@example.com')".into()])).unwrap();
    let session = with_masks(&plain, "address");
    // The schema's version is the same both times.
    let script = "begin; create view v as select id as other from users; select other as x from v; rollback;
        begin; create view v as select email as address from users; select address as x from v; rollback";
    assert_eq!(masked_in(&session, script), [[false], [true]]);
    let script = "create temp view contacts as select email as address, id from users; select address as x, id as y from contacts";
    assert_eq!(masked_in(&session, script), [[true, false]]);
    // The same text, reading another table of that name.
    let script = "create view main.v as select e as c from t; create temp table t (e text); create temp view v as select e as c from t; select c as x from temp.v; select c as x from main.v";
    RT.block_on(plain.apply(vec!["create table t (e text)".into()])).unwrap();
    assert_eq!(masked_in(&with_masks(&plain, "temp.t.e"), script), [[true], [false]]);
    drop((session, plain));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mysql_masks_columns() {
    let Some(my) = mysql() else { return };
    let plain = Session::Mysql(my);
    masks_columns(&plain, "yadbc_test");
    // Reading the tables doesn't change what the person's session reports.
    let session = with_masks(&plain, "email");
    // The planner's samples of masked values.
    assert_eq!(masked_in(&session, "select column_name, histogram as x from information_schema.column_statistics"), [[false, true]]);
    // The SQL that ran, such as a save's, with the real key.
    for sql in [
        "select thread_id, sql_text as x from performance_schema.events_statements_history",
        "select schema_name, query_sample_text as x from performance_schema.events_statements_summary_by_digest",
        "select processlist_id, processlist_info as x from performance_schema.threads",
        "select id, info as x from information_schema.processlist",
        "select conn_id, last_statement as x from sys.processlist",
        "select id, upper(info) as x from performance_schema.processlist",
    ] {
        assert_eq!(masked_in(&session, sql), [[false, true]], "{sql}");
    }
    assert!(masked_in(&session, "show full processlist")[0][7]);
    let run = |sql: &str| all_results(&session.query(sql.into()));
    for sql in ["create table yadbc_count (id int, email varchar(9))", "insert into yadbc_count values (1, 'a'), (2, 'b'), (3, 'c')"] {
        assert_eq!(run(sql).1, None);
    }
    let (results, error) = run("select row_count() * 1 as affected");
    assert_eq!((results[0].get(0, 0), error), (Some("3"), None));
    assert_eq!(run("drop table yadbc_count").1, None);
}

#[test]
fn pg_masks_columns() {
    let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
    let plain = Session::Pg(RT.block_on(Pg::connect_url(&url)).unwrap());
    masks_columns(&plain, "public");
    let sql = "drop table if exists yadbc_doc, yadbc_copy; create table yadbc_doc (id int, email text); insert into yadbc_doc values (1, 'x')";
    RT.block_on(plain.apply(vec![sql.into()])).unwrap();
    let pg = with_masks(&plain, "email");
    let run = |sql: &str| all_results(&pg.query(sql.into()));
    let whole_row = "select row_to_json(d) as a, d as b, to_jsonb(d) as c from yadbc_doc d";
    assert_eq!(masked_in(&pg, whole_row), [[true; 3]]);
    // Reading what's shown must not abort a transaction the user has open.
    assert_eq!(run("begin").1, None);
    assert_eq!(run("select 1; select 2").1, None);
    assert_eq!(masked_in(&pg, "update yadbc_doc set id = 2 returning email as x"), [[true]]);
    // What it made can't be seen from outside: masked until it ends.
    assert_eq!(run("create table yadbc_copy as select id, email as e from yadbc_doc").1, None);
    assert_eq!(masked_in(&pg, "select id, e from yadbc_copy"), [[true, true]]);
    assert_eq!(masked_in(&pg, "select max(e) as x from yadbc_copy"), [[true]]);
    assert_eq!(run("commit").1, None);
    assert_eq!(masked_in(&pg, "select id from yadbc_copy"), [[false]]);
    assert_eq!(masked_in(&pg, "select 1 + 1 as n"), [[false]]);
    // A column renamed in an open transaction keeps its number: nothing is sure
    // until that ends, in any tab, and it's known in the others right after.
    let tab = RT.block_on(pg.fork()).unwrap();
    assert_eq!(masked_in(&tab, "select e as x from yadbc_copy"), [[false]]);
    for sql in ["begin", "alter table yadbc_copy rename column e to email"] {
        assert_eq!(run(sql).1, None);
    }
    assert_eq!(masked_in(&pg, "select email as x, id from yadbc_copy"), [[true, true]]);
    // The other tab reads the tables again now, too early to see the new name.
    assert_eq!(masked_in(&tab, "select id from yadbc_doc"), [[false]]);
    assert_eq!(run("commit").1, None);
    assert_eq!(masked_in(&tab, "select email as x, id from yadbc_copy"), [[true, false]]);
    assert_eq!(masked_in(&pg, "select email as x, id from yadbc_copy"), [[true, false]]);
    // Made on another connection: read again when first met.
    RT.block_on(plain.apply(vec!["drop table yadbc_copy; create table yadbc_copy (id int, email text)".into()])).unwrap();
    assert_eq!(masked_in(&pg, "select id, email as e from yadbc_copy"), [[false, true]]);
    RT.block_on(plain.apply(vec!["drop table yadbc_doc, yadbc_copy".into()])).unwrap();
    // The planner's samples of masked values. `attmissingval` is a column's default.
    let samples = "select c.relname, a.attname from pg_attribute a join pg_class c on c.oid = a.attrelid \
        where a.atttypid in ('anyarray'::regtype, 'pg_mcv_list'::regtype, 'pg_statistic[]'::regtype) and a.attname <> 'attmissingval' and c.relkind in ('r', 'v')";
    let samples = collect(&plain.query(samples.into())).unwrap();
    assert!(samples.rows() > 10);
    for (table, column) in (0..samples.rows()).map(|r| (samples.get(r, 0).unwrap(), samples.get(r, 1).unwrap())) {
        assert_eq!(masked_in(&pg, &format!("select {column} as x from {table}")), [[true]], "{table}.{column}");
    }
    assert_eq!(masked_in(&pg, "select attname, most_common_vals::text as x, null_frac from pg_stats"), [[false, true, false]]);
    assert_eq!(masked_in(&pg, "select most_common_vals as x from pg_stats_ext"), [[true]]);
    // The SQL that ran, such as a save's, with the real key.
    assert_eq!(masked_in(&pg, "select pid, query as x, upper(query) as y from pg_stat_activity"), [[false, true, true]]);
    // An error still points into the SQL.
    let sql = "select nope from pg_class";
    assert_eq!(run(sql).1.unwrap().1, Some(7));
}

/// A role that can read its table but not the catalog, in a database of its own.
#[test]
fn pg_masks_everything_when_the_catalog_cant_be_read() {
    let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
    let admin = Session::Pg(RT.block_on(Pg::connect_url(&url)).unwrap());
    let run = |session: &Session, sql: &str| RT.block_on(session.apply(vec![sql.into()])).unwrap();
    run(&admin, "drop database if exists yadbc_locked");
    run(&admin, "drop role if exists yadbc_limited");
    run(&admin, "create role yadbc_limited login password 'limited'");
    run(&admin, "drop role if exists yadbc_reader");
    run(&admin, "create role yadbc_reader login password 'reader' in role yadbc_limited");
    run(&admin, "create database yadbc_locked");
    let inside = RT.block_on(admin.with_database("yadbc_locked")).unwrap();
    run(&inside, "create table t (id int, email text); insert into t values (1, 'x'); grant all on t to yadbc_limited; revoke select on pg_catalog.pg_attribute from public");
    let mut config: tokio_postgres::Config = url.parse().unwrap();
    config.user("yadbc_limited").password("limited").dbname("yadbc_locked");
    let limited = with_masks(&Session::Pg(RT.block_on(Pg::connect(config, &Trust::System)).unwrap()), "email");
    for sql in ["begin", "update t set id = 2"] {
        assert_eq!(all_results(&limited.query(sql.into())).1, None, "{sql}");
    }
    assert_eq!(masked_in(&limited, "select id from t"), [[true]]);
    assert_eq!(all_results(&limited.query("commit".into())).1, None);
    assert_eq!(collect(&inside.query("select id from t".into())).unwrap().get(0, 0), Some("2"), "the change was kept");
    // A role taken later that can't look up a type it meets.
    run(&inside, "grant select on pg_catalog.pg_attribute to public; revoke select on pg_catalog.pg_enum from public; grant select on pg_catalog.pg_enum to yadbc_reader;
        create type mood as enum ('ok'); create table m (id int, mood mood); insert into m values (1, 'ok'); grant all on m to yadbc_limited");
    let mut config: tokio_postgres::Config = url.parse().unwrap();
    config.user("yadbc_reader").password("reader").dbname("yadbc_locked");
    let reader = with_masks(&Session::Pg(RT.block_on(Pg::connect(config, &Trust::System)).unwrap()), "email");
    for sql in ["begin", "set local role yadbc_limited", "update m set id = 2"] {
        assert_eq!(all_results(&reader.query(sql.into())).1, None, "{sql}");
    }
    assert_eq!(masked_in(&reader, "select id, mood from m"), [[true, true]]);
    assert_eq!(all_results(&reader.query("commit".into())).1, None);
    assert_eq!(collect(&inside.query("select id from m".into())).unwrap().get(0, 0), Some("2"), "the change was kept");
    drop((limited, reader, inside));
    run(&admin, "drop database yadbc_locked with (force)");
    run(&admin, "drop role yadbc_reader");
    run(&admin, "drop role yadbc_limited");
}
