//! [`crate::explain`]: EXPLAIN ANALYZE in a transaction that is rolled back,
//! read from its tree of `-> step  (cost=… rows=…) (actual time=a..b rows=… loops=…)`.
//! Single-table updates and deletes have no tree: they're read from the plain table.

use mysql_async::Row;

use super::Mysql;
use crate::Stopper;
use crate::explain::{Node, Plan};

/// What stands in for the tree of a statement that MySQL doesn't run with iterators.
const NO_TREE: &str = "not executable by iterator executor";

pub(crate) async fn explain(mysql: &Mysql, sql: &str, stopper: &Stopper) -> Result<Plan, String> {
    let mut text = tree(mysql, "explain analyze", sql, stopper).await?;
    // Not everything can be measured: an insert is only planned.
    if text.contains(NO_TREE) {
        text = tree(mysql, "explain format=tree", sql, stopper).await?;
    }
    // Updates and deletes of one table have no tree either, only the table.
    if text.contains(NO_TREE) {
        let rows = mysql.rolled_back::<Row>(format!("explain format=traditional {sql}"), stopper).await?;
        return Ok(write(rows.iter().map(step)));
    }
    let mut plan = read(&text);
    if plan.roots.iter().all(|n| n.total_ms.is_some()) {
        plan.execution_ms = plan.roots.iter().filter_map(|n| n.total_ms).reduce(f64::max);
    }
    Ok(plan)
}

async fn tree(mysql: &Mysql, explain: &str, sql: &str, stopper: &Stopper) -> Result<String, String> {
    let rows = mysql.rolled_back::<Option<String>>(format!("{explain} {sql}"), stopper).await?;
    Ok(rows.into_iter().flatten().collect())
}

/// A row of `explain format=traditional`: how a statement reads one table.
fn step(row: &Row) -> Node {
    let text = |column: &str| row.get_opt::<Option<String>, _>(column).and_then(Result::ok).flatten();
    Node {
        title: title(&text("select_type").unwrap_or_default(), text("type").as_deref(), text("table").as_deref(), text("key").as_deref()),
        details: text("Extra").into_iter().collect(),
        estimated_rows: text("rows").and_then(|r| r.parse().ok()),
        ..Node::default()
    }
}

/// "Update: index range scan on t using PRIMARY", in the words of MySQL's own trees.
fn title(select_type: &str, access: Option<&str>, table: Option<&str>, key: Option<&str>) -> String {
    let what = select_type.to_lowercase();
    let mut title = what[..what.len().min(1)].to_uppercase() + what.get(1..).unwrap_or_default();
    // No table is read when, say, the condition can't be true; the details say so.
    if let (Some(access), Some(table)) = (access, table) {
        let access = match access {
            "ALL" => "table scan",
            "index" => "index scan",
            "range" => "index range scan",
            "const" | "eq_ref" | "ref" | "ref_or_null" | "unique_subquery" | "index_subquery" => "index lookup",
            other => &other.replace('_', " "),
        };
        title += &format!(": {access} on {table}");
        if let Some(key) = key {
            title += &format!(" using {key}");
        }
    }
    title
}

/// The first step is the write; the others are its subqueries.
fn write(mut steps: impl Iterator<Item = Node>) -> Plan {
    let root = steps.next().map(|write| Node { children: steps.collect(), ..write });
    Plan { roots: root.into_iter().collect(), ..Plan::default() }
}

/// The value after `key` in `text`, up to a space or `)`.
fn after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = &text[text.find(key)? + key.len()..];
    Some(&rest[..rest.find([' ', ')']).unwrap_or(rest.len())])
}

fn node(line: &str) -> Node {
    let line = line.trim_start().trim_start_matches("-> ");
    let (title, numbers) = match line.find("  (") {
        Some(i) => (&line[..i], &line[i..]),
        None => (line, ""),
    };
    let actual = numbers.find("(actual ").map(|i| &numbers[i..]);
    let cost = numbers.find("(cost=").map(|i| &numbers[i..]);
    let loops = actual.and_then(|a| after(a, "loops=")).and_then(|l| l.parse::<f64>().ok()).unwrap_or(1.);
    let num = |part: Option<&str>, key: &str| part.and_then(|p| after(p, key)).and_then(|v| v.parse::<f64>().ok());
    let end = actual.and_then(|a| after(a, "time=")).and_then(|t| t.split("..").nth(1)).and_then(|t| t.parse::<f64>().ok());
    Node {
        title: title.to_string(),
        estimated_rows: num(cost, "rows=").map(|r| r * loops),
        rows: num(actual, "rows=").map(|r| r * loops),
        total_ms: end.map(|t| t * loops),
        ..Node::default()
    }
}

/// Each line is a step, indented 4 spaces deeper than its parent.
fn read(tree: &str) -> Plan {
    fn below(lines: &[(usize, &str)], depth: usize) -> Vec<Node> {
        let mut out = vec![];
        for (i, &(d, line)) in lines.iter().enumerate() {
            if d < depth {
                break;
            }
            if d == depth {
                let end = lines[i + 1..].iter().position(|&(dd, _)| dd <= depth).map_or(lines.len(), |n| i + 1 + n);
                let mut n = node(line);
                n.children = below(&lines[i + 1..end], depth + 1);
                let under: f64 = n.children.iter().filter_map(|c| c.total_ms).sum();
                n.self_ms = n.total_ms.map(|t| (t - under).max(0.));
                out.push(n);
            }
        }
        out
    }
    let lines: Vec<(usize, &str)> = tree
        .lines()
        .filter(|l| l.trim_start().starts_with("->"))
        .map(|l| ((l.len() - l.trim_start().len()) / 4, l))
        .collect();
    Plan { roots: below(&lines, 0), ..Plan::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_without_a_tree_read_like_one() {
        assert_eq!(title("UPDATE", Some("range"), Some("t"), Some("PRIMARY")), "Update: index range scan on t using PRIMARY");
        assert_eq!(title("DELETE", Some("ALL"), Some("t"), None), "Delete: table scan on t");
        assert_eq!(title("DEPENDENT SUBQUERY", Some("eq_ref"), Some("u"), Some("k")), "Dependent subquery: index lookup on u using k");
        assert_eq!(title("UPDATE", None, None, None), "Update", "nothing to read");
        let node = |title: &str| Node { title: title.into(), ..Node::default() };
        let plan = write([node("Update"), node("Subquery")].into_iter());
        assert_eq!((plan.roots.len(), &plan.roots[0].children[0].title[..]), (1, "Subquery"));
    }

    #[test]
    fn reads_mysql_trees() {
        let tree = "-> Inner hash join (b.v = a.v)  (cost=1.56 rows=2) (actual time=0.0611..0.5 rows=2 loops=1)
    -> Table scan on b  (cost=0.175 rows=2) (actual time=0.00393..0.1 rows=2 loops=1)
    -> Hash
        -> Filter: (a.id > 0)  (cost=0.91 rows=20) (actual time=0.0193..0.05 rows=1 loops=2)
";
        let plan = read(tree);
        let join = &plan.roots[0];
        assert_eq!(join.title, "Inner hash join (b.v = a.v)");
        assert_eq!((join.estimated_rows, join.rows, join.total_ms), (Some(2.), Some(2.), Some(0.5)));
        let [scan, hash] = &join.children[..] else { panic!("{join:?}") };
        assert_eq!(scan.title, "Table scan on b");
        assert_eq!(hash.title, "Hash");
        let filter = &hash.children[0];
        assert_eq!((filter.rows, filter.total_ms, filter.estimated_rows), (Some(2.), Some(0.1), Some(40.)));
        // Estimates only: no times.
        let plan = read("-> Update t  (cost=0.35 rows=1)\n    -> Single-row index lookup on t using PRIMARY (id=1)  (cost=0.35 rows=1)");
        assert_eq!(plan.roots[0].children[0].title, "Single-row index lookup on t using PRIMARY (id=1)");
        assert_eq!(plan.roots[0].total_ms, None);
    }
}
