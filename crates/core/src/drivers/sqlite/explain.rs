//! [`crate::explain`]: `explain query plan`, which plans without running.

use crate::Session;
use crate::explain::{Node, Plan};
use crate::schema::collect;

pub(crate) async fn explain(session: &Session, sql: &str) -> Result<Plan, String> {
    let rs = collect(session.query(format!("explain query plan {sql}"))).await?;
    let rows = (0..rs.rows()).map(|r| {
        let int = |c| rs.get(r, c).and_then(|v| v.parse().ok()).unwrap_or(0);
        (int(0), int(1), rs.get(r, 3).unwrap_or("").to_string())
    });
    Ok(sqlite_plan(rows.collect()))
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
