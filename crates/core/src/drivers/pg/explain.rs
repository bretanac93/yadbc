//! [`crate::explain`]: EXPLAIN ANALYZE, read from its JSON.

use serde_json::Value;

use crate::explain::{Node, Plan, last_result};
use crate::schema::collect;
use crate::transaction::{self, TxState};
use crate::Session;

pub(crate) async fn explain(session: &Session, sql: &str) -> Result<Plan, String> {
    let explain = format!("explain (analyze, format json) {sql}");
    let rs = if session.transaction().state == TxState::Open {
        // Undo only this, not the user's transaction around it.
        collect(session.query(transaction::SAVEPOINT.into())).await?;
        let rs = last_result(session.query(explain)).await;
        collect(session.query(format!("{}; {}", transaction::UNDO, transaction::RELEASE))).await?;
        rs?
    } else {
        // One query string: an error aborts all of it, and the rollback ends
        // the implicit transaction it runs in, undoing any writes.
        last_result(session.query(format!("{explain};\nrollback"))).await?
    };
    pg_plan(rs.get(0, 0).ok_or("Postgres returned no plan.")?)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
