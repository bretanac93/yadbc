//! [`crate::explain`]: EXPLAIN ANALYZE in a transaction that is rolled back,
//! read from its tree of `-> step  (cost=… rows=…) (actual time=a..b rows=… loops=…)`.

use super::Mysql;
use crate::Stopper;
use crate::explain::{Node, Plan};

pub(crate) async fn explain(mysql: &Mysql, sql: &str, stopper: &Stopper) -> Result<Plan, String> {
    let mut tree = mysql.rolled_back(format!("explain analyze {sql}"), stopper).await?.concat();
    // Single-table updates and deletes can't be measured: plan them only.
    if tree.contains("not executable by iterator executor") {
        tree = mysql.rolled_back(format!("explain format=tree {sql}"), stopper).await?.concat();
    }
    let mut plan = read(&tree);
    if plan.roots.iter().all(|n| n.total_ms.is_some()) {
        plan.execution_ms = plan.roots.iter().filter_map(|n| n.total_ms).reduce(f64::max);
    }
    Ok(plan)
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
