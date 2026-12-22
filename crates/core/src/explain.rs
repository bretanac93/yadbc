//! Query plans: how the database runs a statement, as a tree with timings.

use crate::drivers::{mysql, pg, sqlite};
use crate::{Event, Query, ResultSet, Session, Stopper};

/// A statement's plan.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Several for SQLite when a statement has more than one top-level step.
    pub roots: Vec<Node>,
    pub planning_ms: Option<f64>,
    /// With timings (Postgres): the whole run.
    pub execution_ms: Option<f64>,
}

/// One step of a plan.
#[derive(Debug, Default, PartialEq)]
pub struct Node {
    /// What it does and to what: "Index Scan using users_pkey on users".
    pub title: String,
    /// Conditions, sort keys and such: "Filter: (id > 1)".
    pub details: Vec<String>,
    /// Rows the planner expected, over all loops.
    pub estimated_rows: Option<f64>,
    /// Rows it produced, over all loops.
    pub rows: Option<f64>,
    /// Time in this step and the ones below it, over all loops.
    pub total_ms: Option<f64>,
    /// Time in this step alone.
    pub self_ms: Option<f64>,
    pub children: Vec<Node>,
}

impl Node {
    /// Actual rows off from the estimate by this factor or more: the planner
    /// was wrong, a common cause of a bad plan.
    pub const MISESTIMATE: f64 = 10.;

    /// How far the actual rows are from the estimate, as a factor of at least 1.
    pub fn misestimate(&self) -> Option<f64> {
        let (est, rows) = (self.estimated_rows?.max(1.), self.rows?.max(1.));
        Some(if rows > est { rows / est } else { est / rows })
    }
}

/// Plans `sql`, one statement. Postgres runs it to measure it (EXPLAIN ANALYZE)
/// and rolls back, so writes leave nothing behind; SQLite only plans it.
/// Awaitable from any executor.
pub async fn explain(session: &Session, sql: &str) -> Result<Plan, String> {
    explain_with(session, sql, &session.stopper()).await
}

/// Like [`explain`], until `stopper`, one of the session's, cancels it. Writes
/// are undone all the same.
pub async fn explain_with(session: &Session, sql: &str, stopper: &Stopper) -> Result<Plan, String> {
    let sql = sql.trim().trim_end_matches(';');
    match session {
        Session::Pg(pg) => pg::explain::explain(pg, sql, stopper).await,
        Session::Mysql(my) => mysql::explain::explain(my, sql, stopper).await,
        Session::Sqlite(_) => sqlite::explain::explain(session, sql).await,
        Session::Synthetic { .. } => Err("Generated rows have no plan.".into()),
    }
}

/// The last result set a script returned.
pub(crate) async fn last_result(query: Query) -> Result<ResultSet, String> {
    let mut last = None;
    while let Ok(ev) = query.events.recv().await {
        match ev {
            Event::Columns(cols) => last = Some(ResultSet::new(cols)),
            Event::Rows(chunk) => last.get_or_insert_default().append(chunk),
            Event::Done { .. } => {}
            Event::Error { message, .. } => return Err(message),
            Event::TimedOut { after } => return Err(crate::timeout::Late::Stopped(after).to_string()),
            Event::Canceled => return Err("Canceled.".into()),
        }
    }
    last.ok_or_else(|| "No plan came back.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;

    #[test]
    fn sqlite_plans_are_trees() {
        let dir = std::env::temp_dir().join(format!("yadbc-explain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (a int, b int); create table u (a int)").unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let plan = RT.block_on(explain(&session, "select * from t where a in (select a from u) order by b;")).unwrap();
        let titles: Vec<&str> = plan.roots.iter().map(|n| n.title.as_str()).collect();
        assert!(titles.iter().any(|t| t.starts_with("SCAN t")), "{titles:?}");
        assert!(plan.roots.iter().any(|n| !n.children.is_empty()), "the subquery nests: {plan:?}");
        assert!(RT.block_on(explain(&session, "select * from nope")).unwrap_err().contains("nope"));
    }

    /// YADBC_TEST_MYSQL: a query is measured; a write is only planned, and
    /// leaves nothing behind; an error leaves the connection usable.
    #[test]
    fn mysql_explain_rolls_back() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        let count = || RT.block_on(crate::schema::collect(session.query("select count(*) from yadbc_explain".into()))).unwrap();
        RT.block_on(session.apply(vec!["drop table if exists yadbc_explain".into(), "create table yadbc_explain (x int)".into()])).unwrap();
        let plan = RT.block_on(explain(&session, "select * from yadbc_explain a join yadbc_explain b on a.x = b.x where a.x > 1")).unwrap();
        assert!(plan.execution_ms.is_some(), "{plan:?}");
        assert!(plan.roots[0].title.contains("join"), "{plan:?}");
        let plan = RT.block_on(explain(&session, "insert into yadbc_explain values (1)")).unwrap();
        assert_eq!(plan.execution_ms, None);
        let plan = RT.block_on(explain(&session, "update yadbc_explain set x = 2 where x = 1")).unwrap();
        assert!(!plan.roots.is_empty(), "{plan:?}");
        assert_eq!(count().get(0, 0), Some("0"));
        assert!(RT.block_on(explain(&session, "select * from nope")).is_err());
        assert_eq!(count().get(0, 0), Some("0"));
        RT.block_on(session.apply(vec!["drop table yadbc_explain".into()])).unwrap();
    }

    /// YADBC_TEST_PG: EXPLAIN ANALYZE measures a write and leaves nothing behind,
    /// and an error leaves the connection usable.
    #[test]
    fn pg_explain_rolls_back() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        let count = || RT.block_on(crate::schema::collect(session.query("select count(*) from yadbc_explain".into()))).unwrap();
        RT.block_on(session.apply(vec!["drop table if exists yadbc_explain".into(), "create table yadbc_explain (x int)".into()])).unwrap();
        let plan = RT.block_on(explain(&session, "insert into yadbc_explain select generate_series(1, 100)")).unwrap();
        assert_eq!(plan.roots[0].title, "ModifyTable on yadbc_explain");
        assert!(plan.execution_ms.is_some());
        assert_eq!(count().get(0, 0), Some("0"));
        assert!(RT.block_on(explain(&session, "select * from nope")).is_err());
        assert_eq!(count().get(0, 0), Some("0"));
        RT.block_on(session.apply(vec!["drop table yadbc_explain".into()])).unwrap();
    }
}
