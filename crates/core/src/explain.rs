//! Query plans: how the database runs a statement, as a tree with timings.

use serde_json::Value;

use crate::{Event, Query, ResultSet, Session};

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
    let sql = sql.trim().trim_end_matches(';');
    match session {
        // One query string: an error aborts all of it, and the rollback ends
        // the implicit transaction it runs in, undoing any writes.
        Session::Pg(_) => {
            let rs = last_result(session.query(format!("explain (analyze, format json) {sql};\nrollback"))).await?;
            pg_plan(rs.get(0, 0).ok_or("Postgres returned no plan.")?)
        }
        Session::Sqlite { .. } => {
            let rs = last_result(session.query(format!("explain query plan {sql}"))).await?;
            let rows = (0..rs.rows()).map(|r| {
                let int = |c| rs.get(r, c).and_then(|v| v.parse().ok()).unwrap_or(0);
                (int(0), int(1), rs.get(r, 3).unwrap_or("").to_string())
            });
            Ok(sqlite_plan(rows.collect()))
        }
        Session::Synthetic { .. } => Err("Generated rows have no plan.".into()),
    }
}

/// The last result set a script returned.
async fn last_result(query: Query) -> Result<ResultSet, String> {
    let mut last = None;
    while let Ok(ev) = query.events.recv().await {
        match ev {
            Event::Columns(cols) => last = Some(ResultSet::new(cols)),
            Event::Rows(chunk) => last.get_or_insert_default().append(chunk),
            Event::Done { .. } => {}
            Event::Error { message, .. } => return Err(message),
            Event::Canceled => return Err("Canceled.".into()),
        }
    }
    last.ok_or_else(|| "No plan came back.".into())
}

/// Postgres's `format json` plan.
fn pg_plan(json: &str) -> Result<Plan, String> {
    let top: Value = serde_json::from_str(json).map_err(|e| format!("Couldn't read the plan: {e}"))?;
    let top = top.get(0).ok_or("The plan is empty.")?;
    Ok(Plan {
        roots: top.get("Plan").map(pg_node).into_iter().collect(),
        planning_ms: top.get("Planning Time").and_then(Value::as_f64),
        execution_ms: top.get("Execution Time").and_then(Value::as_f64),
    })
}

fn pg_node(v: &Value) -> Node {
    let text = |k: &str| v.get(k).and_then(Value::as_str);
    let num = |k: &str| v.get(k).and_then(Value::as_f64);
    let mut title = text("Node Type").unwrap_or("?").to_string();
    if let Some(join) = text("Join Type").filter(|j| *j != "Inner") {
        title = format!("{title} ({})", join.to_lowercase());
    }
    if let Some(index) = text("Index Name") {
        title = format!("{title} using {index}");
    }
    if let Some(table) = text("Relation Name") {
        title = format!("{title} on {table}");
        if let Some(alias) = text("Alias").filter(|a| *a != table) {
            title = format!("{title} {alias}");
        }
    }
    if let Some(name) = text("Subplan Name").or(text("CTE Name")) {
        title = format!("{title} ({name})");
    }
    let mut details: Vec<String> = ["Index Cond", "Recheck Cond", "Hash Cond", "Merge Cond", "Join Filter", "Filter"]
        .into_iter()
        .filter_map(|k| text(k).map(|c| format!("{k}: {c}")))
        .collect();
    for key in ["Sort Key", "Group Key"] {
        if let Some(keys) = v.get(key).and_then(Value::as_array) {
            details.push(format!("{key}: {}", keys.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")));
        }
    }
    if let Some(removed) = num("Rows Removed by Filter").filter(|n| *n > 0.) {
        details.push(format!("Rows removed by filter: {removed}"));
    }
    let loops = num("Actual Loops").unwrap_or(1.);
    let children: Vec<Node> = v.get("Plans").and_then(Value::as_array).map_or(vec![], |p| p.iter().map(pg_node).collect());
    let total_ms = num("Actual Total Time").map(|t| t * loops);
    let below: f64 = children.iter().filter_map(|c| c.total_ms).sum();
    Node {
        title,
        details,
        estimated_rows: num("Plan Rows").map(|r| r * loops),
        rows: num("Actual Rows").map(|r| r * loops),
        total_ms,
        self_ms: total_ms.map(|t| (t - below).max(0.)),
        children,
    }
}

/// SQLite's `explain query plan` rows: (id, parent id, detail), parents first.
fn sqlite_plan(rows: Vec<(i64, i64, String)>) -> Plan {
    fn below(parent: i64, rows: &[(i64, i64, String)]) -> Vec<Node> {
        rows.iter()
            .filter(|(_, p, _)| *p == parent)
            .map(|(id, _, detail)| Node { title: detail.clone(), children: below(*id, rows), ..Node::default() })
            .collect()
    }
    Plan { roots: below(0, &rows), ..Plan::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;

    #[test]
    fn reads_postgres_plans() {
        let json = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Left", "Hash Cond": "(o.user_id = u.id)",
            "Plan Rows": 10, "Actual Rows": 500, "Actual Loops": 1, "Actual Total Time": 9.0,
            "Plans": [
              {"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "o", "Filter": "(total > 5)",
               "Rows Removed by Filter": 20, "Plan Rows": 400, "Actual Rows": 500, "Actual Loops": 1, "Actual Total Time": 6.0},
              {"Node Type": "Index Scan", "Index Name": "users_pkey", "Relation Name": "users", "Alias": "users",
               "Plan Rows": 1, "Actual Rows": 1, "Actual Loops": 2, "Actual Total Time": 0.5}]},
          "Planning Time": 0.2, "Execution Time": 9.5}]"#;
        let plan = pg_plan(json).unwrap();
        assert_eq!((plan.planning_ms, plan.execution_ms), (Some(0.2), Some(9.5)));
        let join = &plan.roots[0];
        assert_eq!(join.title, "Hash Join (left)");
        assert_eq!(join.details, ["Hash Cond: (o.user_id = u.id)"]);
        // 9 ms in all, 6 in the scan and 2 × 0.5 in the index scan's loops.
        assert_eq!(join.self_ms, Some(2.));
        assert_eq!(join.misestimate(), Some(50.));
        let [scan, index] = &join.children[..] else { panic!() };
        assert_eq!(scan.title, "Seq Scan on orders o");
        assert_eq!(scan.details, ["Filter: (total > 5)", "Rows removed by filter: 20"]);
        assert_eq!(index.title, "Index Scan using users_pkey on users");
        assert_eq!((index.rows, index.total_ms), (Some(2.), Some(1.)));
    }

    #[test]
    fn sqlite_plans_are_trees() {
        let dir = std::env::temp_dir().join(format!("yadbc-explain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (a int, b int); create table u (a int)").unwrap();
        let session = Session::Sqlite { path: path.to_string_lossy().into(), read_only: false };
        let plan = RT.block_on(explain(&session, "select * from t where a in (select a from u) order by b;")).unwrap();
        let titles: Vec<&str> = plan.roots.iter().map(|n| n.title.as_str()).collect();
        assert!(titles.iter().any(|t| t.starts_with("SCAN t")), "{titles:?}");
        assert!(plan.roots.iter().any(|n| !n.children.is_empty()), "the subquery nests: {plan:?}");
        assert!(RT.block_on(explain(&session, "select * from nope")).unwrap_err().contains("nope"));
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
