//! The query engine end to end: streaming, cancel, errors, both drivers.

use super::*;
use crate::query::RT;
use crate::drivers::sqlite::sqlite_query;
use std::thread;
use std::time::{Duration, Instant};

fn collect(q: &Query) -> Result<ResultSet, String> {
    let mut rs = ResultSet::default();
    while let Ok(ev) = q.events.recv_blocking() {
        match ev {
            Event::Columns { names, masked } => rs = ResultSet::new(names, masked),
            Event::Rows(chunk) => rs.append(chunk),
            Event::Done { .. } => return Ok(rs),
            Event::Error { message, .. } => return Err(message),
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
            Event::Columns { names, masked } => out.push(ResultSet::new(names, masked)),
            Event::Rows(chunk) => out.last_mut().unwrap().append(chunk),
            Event::Error { message, at } => return (out, Some((message, at))),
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
    let ro = |sql: &str| collect(&sqlite_query(path.to_string_lossy().into(), sql.into(), true, Default::default()));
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

/// Runs queries over a table with a masked `email` in `schema`, each with which
/// of its columns must be masked.
fn masks_columns(session: &Session, schema: &str) {
    let run = |sql: &str| RT.block_on(session.apply(vec![sql.into()])).unwrap();
    for sql in [
        "drop view if exists yadbc_people",
        "drop table if exists yadbc_users",
        "drop table if exists yadbc_orders",
        "create table yadbc_users (id int primary key, email varchar(50), name varchar(50))",
        "create table yadbc_orders (id int primary key, email varchar(50))",
        "insert into yadbc_users values (1, 'ana@example.com', 'Ana'), (2, null, 'Bo')",
        "insert into yadbc_orders values (1, 'shop@example.com')",
        "create view yadbc_people as select id, email, name from yadbc_users",
    ] {
        run(sql);
    }
    let masked = |session: &Session, sql: &str| -> Vec<Vec<bool>> {
        let (results, error) = all_results(&session.query(sql.into()));
        assert_eq!(error, None, "{sql}");
        results.iter().map(|rs| (0..rs.columns.len()).map(|c| rs.is_masked(c)).collect()).collect()
    };
    let cases: &[(&str, &[bool])] = &[
        ("select * from yadbc_users", &[false, true, false]),
        ("select email as x, id as email from yadbc_users;", &[true, false]),
        ("select u.email as x, o.email as y from yadbc_users u join yadbc_orders o on o.id = u.id", &[true, false]),
        ("select x, n from (select email as x, id as n from yadbc_users) t", &[true, false]),
        ("with t as (select email as x from yadbc_users) select x from t", &[true]),
        ("select x from (select email as x from yadbc_users group by email) t", &[true]),
        ("select email as x from yadbc_users union select email from yadbc_orders", &[true]),
        ("select name as x from yadbc_users union select email from yadbc_users", &[true]),
        ("select x from (select name as x from yadbc_users union all select email from yadbc_users) t", &[true]),
        ("select name from (select email as name from yadbc_users) t", &[true]),
        ("select name from (select email as name from yadbc_users group by email) yadbc_users", &[true]),
        ("select upper(email) as x from yadbc_users", &[true]),
        ("select max(email) as x from yadbc_users", &[true]),
        ("select id, email as x from yadbc_people", &[false, true]),
        ("select x from (select email as x from yadbc_people group by email) t", &[true]),
        ("select count(*) as n from yadbc_orders", &[false]),
        ("select email from yadbc_orders", &[false]),
        ("select 1 as n", &[false]),
    ];
    // Around a nested query, MySQL can't tell the other columns apart and masks them too.
    let right = |sql: &str, got: &[bool], want: &[bool]| match sql.matches("select").count() {
        1 => got == want,
        _ => got.len() == want.len() && got.iter().zip(want).all(|(got, want)| *got || !want),
    };
    let wrong: Vec<_> = cases.iter().map(|(sql, want)| (sql, masked(session, sql).concat(), want)).filter(|(sql, got, want)| !right(sql, got, want)).collect();
    assert!(wrong.is_empty(), "(SQL, masked, wanted): {wrong:#?}");
    let forked = RT.block_on(session.fork()).unwrap();
    assert_eq!(masked(&forked, cases[0].0), [cases[0].1.to_vec()], "a new tab's connection");
    // Several statements: at least the masked ones.
    let script = masked(session, "select 1 as n; select id, email as x from yadbc_users");
    assert!(script.len() == 2 && script[1][1], "{script:?}");
    // The real value stays for saving; what's shown is the placeholder, and NULL.
    let rs = collect(&session.query("select email as x from yadbc_users order by id".into())).unwrap();
    assert_eq!([rs.get(0, 0), rs.shown(0, 0), rs.shown(1, 0)], [Some("ana@example.com"), Some(crate::mask::PLACEHOLDER), None]);
    let rs = collect(&session.query_read_only(format!("select email as x from {schema}.yadbc_users"))).unwrap();
    assert!(rs.is_masked(0));
    run("drop view yadbc_people");
    run("drop table yadbc_users");
    run("drop table yadbc_orders");
}

#[test]
fn sqlite_masks_columns() {
    let path = std::env::temp_dir().join(format!("yadbc-masks-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path).unwrap();
    let rules = crate::mask::parse("main.yadbc_users.email").unwrap();
    masks_columns(&Session::Sqlite(Sqlite::new(path.to_string_lossy()).with_masks(&rules)), "main");
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn mysql_masks_columns() {
    let Some(my) = mysql() else { return };
    let rules = crate::mask::parse("yadbc_test.yadbc_users.email").unwrap();
    masks_columns(&Session::Mysql(my.with_masks(&rules)), "yadbc_test");
}

#[test]
fn pg_masks_columns() {
    let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
    let rules = crate::mask::parse("public.yadbc_users.email").unwrap();
    let pg = Session::Pg(RT.block_on(Pg::connect_url(&url)).unwrap().with_masks(&rules));
    masks_columns(&pg, "public");
    // Looking up origins must not abort a transaction the user has open.
    let run = |sql: &str| all_results(&pg.query(sql.into()));
    run("create table yadbc_doc (id int, email text); insert into yadbc_doc values (1, 'x')");
    run("begin");
    assert_eq!(run("select 1; select 2").1, None);
    assert_eq!(run("update yadbc_doc set id = 2 returning email as x").1, None);
    let (results, error) = run("select to_jsonb(d) as doc from yadbc_doc d");
    assert_eq!((results[0].is_masked(0), error), (false, None));
    assert_eq!(run("commit").1, None);
    assert_eq!(run("drop table yadbc_doc").1, None);
    // An error still points into the SQL.
    let sql = "select nope from pg_class";
    assert_eq!(run(sql).1.unwrap().1, Some(7));
}
