//! Autocomplete: what fits at the cursor, as plain suggestions an editor can show.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;

use yadbc_core::schema::{Schema, quote_ident};

use crate::{statement_at, statements};

const KEYWORDS: &[&str] = &[
    "select", "from", "where", "and", "or", "not", "null", "is", "in", "exists", "between", "like",
    "ilike", "as", "distinct", "join", "left", "right", "inner", "outer", "full", "cross", "on",
    "using", "group", "by", "having", "order", "asc", "desc", "nulls", "first", "last", "limit",
    "offset", "union", "all", "intersect", "except", "with", "recursive", "case", "when", "then",
    "else", "end", "insert", "into", "values", "update", "set", "delete", "returning", "create",
    "table", "view", "index", "drop", "alter", "add", "column", "primary", "key", "foreign",
    "references", "default", "unique", "check", "constraint", "begin", "commit", "rollback",
    "explain", "analyze", "count", "sum", "avg", "min", "max", "coalesce", "cast", "true", "false",
];

/// Keywords that begin a statement.
const STARTERS: &[&str] = &[
    "select", "with", "insert", "update", "delete", "create", "drop", "alter", "explain", "begin", "commit", "rollback",
];

/// Keywords that start a value: after `select`, `where`, `on`, an operator…
const EXPR_WORDS: &[&str] = &[
    "distinct", "count", "sum", "avg", "min", "max", "coalesce", "case", "cast", "not", "exists", "null", "true", "false",
];

/// Keywords likely after a complete name or value, most likely first, by clause.
fn followers(clause: &str) -> &'static [&'static str] {
    match clause {
        "select" => &["from", "as", "case"],
        "from" | "join" | "update" | "into" => &["where", "join", "left", "inner", "on", "as", "order", "group", "limit", "set", "values"],
        "where" | "on" | "having" => &["and", "or", "order", "group", "limit", "is", "in", "like", "ilike", "between", "not"],
        "by" => &["limit", "desc", "asc", "offset", "having", "nulls"],
        _ => &["from", "where", "and", "or", "as", "limit"],
    }
}

/// Words that finish a value, so what follows is a keyword (`x is null` → `and`).
const VALUE_WORDS: &[&str] = &["null", "true", "false", "asc", "desc", "end"];

/// What fits at the cursor, judged from the tokens before it in its statement.
// ponytail: a token heuristic. tree-sitter's recovery on half-typed SQL is too
// loose for this (`select  from t` parses `from` as a column); it does find the
// statement's tables well, so `relations` uses it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ctx {
    /// Nothing yet: a statement keyword.
    Start,
    /// After `from`, `join`, `into`, `update`: a table.
    Table,
    /// After a complete name or value (`from users `, `limit 10 `): a keyword.
    AfterName,
    /// Inside an expression (`select `, `where `, `a = `): a column.
    Expr,
}

/// The context, and the clause the cursor is in (the last of a few clause keywords, or "").
fn context(stmt_before: &str) -> (Ctx, String) {
    let tokens = tokens(stmt_before);
    let clause = tokens
        .iter()
        .rev()
        .find(|t| {
            matches!(t.as_str(), "select" | "from" | "join" | "where" | "on" | "set" | "by" | "having" | "values" | "into" | "update")
        })
        .cloned()
        .unwrap_or_default();
    let Some(last) = tokens.last() else { return (Ctx::Start, clause) };
    let ctx = match last.as_str() {
        "from" | "join" | "into" | "update" | "table" => Ctx::Table,
        "," if clause == "from" => Ctx::Table,
        ")" | "*" => Ctx::AfterName,
        t if VALUE_WORDS.contains(&t) => Ctx::AfterName,
        t if t.starts_with(|c: char| is_ident(c) || c == '"' || c == '\'') && !KEYWORDS.contains(&t) => Ctx::AfterName,
        _ => Ctx::Expr,
    };
    (ctx, clause)
}

/// Lowercased words, quoted names and strings as one token each, other characters alone. Skips comments.
fn tokens(sql: &str) -> Vec<String> {
    let mut out = vec![];
    let mut chars = sql.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c == '-' && sql[i..].starts_with("--") {
            while chars.next_if(|&(_, c)| c != '\n').is_some() {}
        } else if is_ident(c) {
            let mut word = c.to_lowercase().to_string();
            while let Some((_, c)) = chars.next_if(|&(_, c)| is_ident(c)) {
                word.extend(c.to_lowercase());
            }
            out.push(word);
        } else if c == '"' || c == '\'' {
            let mut tok = c.to_string();
            for (_, d) in chars.by_ref() {
                tok.push(d);
                if d == c {
                    break;
                }
            }
            out.push(tok);
        } else {
            out.push(c.to_string());
        }
    }
    out
}

/// A table a statement reads or writes, or a CTE it defines. Names are as SQL
/// compares them: unquoted ones lowercased, quoted ones exact.
#[derive(Clone, Debug, PartialEq)]
pub struct Relation {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
    /// Defined by `with name as (…)` rather than a table.
    pub cte: bool,
}

thread_local! {
    static PARSER: RefCell<tree_sitter::Parser> = RefCell::new({
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&tree_sitter_sequel::LANGUAGE.into()).expect("SQL grammar");
        parser
    });
}

/// The tables and CTEs in `sql`, also from a statement still being typed.
pub fn relations(sql: &str) -> Vec<Relation> {
    let Some(tree) = PARSER.with_borrow_mut(|p| p.parse(sql, None)) else { return vec![] };
    let text = |node: Option<tree_sitter::Node>| node.and_then(|n| n.utf8_text(sql.as_bytes()).ok()).map(sql_name);
    let mut out = vec![];
    let mut cursor = tree.walk();
    // Depth-first over every node: `relation`s sit at any depth, inside errors too.
    'walk: loop {
        let node = cursor.node();
        match node.kind() {
            "relation" => {
                if let Some(reference) = node.named_child(0).filter(|n| n.kind() == "object_reference")
                    && let Some(name) = text(reference.child_by_field_name("name"))
                {
                    let (schema, alias) = (text(reference.child_by_field_name("schema")), text(node.child_by_field_name("alias")));
                    out.push(Relation { schema, name, alias, cte: false });
                }
            }
            "cte" => {
                if let Some(name) = text(node.named_child(0).filter(|n| n.kind() == "identifier")) {
                    out.push(Relation { schema: None, name, alias: None, cte: true });
                }
            }
            _ => {}
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        while cursor.goto_parent() {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
        }
        break;
    }
    out
}

/// `"Name"` → `Name`, `Name` → `name`.
fn sql_name(ident: &str) -> String {
    match ident.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => ident.to_lowercase(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Keyword,
    Schema,
    Table,
    Column,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    /// What to insert, quoted where SQL needs it.
    pub label: String,
    pub kind: Kind,
    /// The column's type, or the table's schema.
    pub detail: String,
}

pub struct Completions {
    /// The typed word the chosen suggestion replaces; never a `u.` before it.
    pub replace: Range<usize>,
    /// Most likely first.
    pub items: Vec<Suggestion>,
}

/// Most items to offer; more is just noise.
const MAX_ITEMS: usize = 100;

/// Suggestions for the cursor at byte `offset`. `invoked` (Ctrl+Space) lists
/// what fits even before anything is typed.
pub fn complete(text: &str, offset: usize, invoked: bool, schemas: &[Schema]) -> Completions {
    let before = &text[..offset.min(text.len())];
    let prefix_start = before.rfind(|c: char| !is_ident(c)).map_or(0, |i| i + 1);
    let replace = prefix_start..before.len();
    let prefix = before[prefix_start..].to_lowercase();
    // `name.` narrows to that table's columns, or that schema's tables.
    let qualifier = before[..prefix_start].strip_suffix('.').map(|q| {
        let start = q.rfind(|c: char| !is_ident(c) && c != '"').map_or(0, |i| i + 1);
        sql_name(&q[start..])
    });
    if prefix.is_empty() && qualifier.is_none() && !invoked {
        return Completions { replace, items: vec![] };
    }

    // The statement the cursor is in: before it for context, all of it for its tables.
    let stmt_start = match statements(before).last() {
        Some(r) if !before[r.end..].contains(';') => r.start,
        _ => before.rfind(';').map_or(0, |i| i + 1),
    };
    let (ctx, clause) = context(&before[stmt_start.min(prefix_start)..prefix_start]);
    // Parsed with a name typed at the cursor: `u.` and `select  from` alone confuse the parser.
    let at = before.len();
    let found_relations = statement_at(text, offset).map_or_else(Vec::new, |r| match r.start <= at {
        true => relations(&format!("{}x{}", &text[r.start..at], &text[at..r.end.max(at)])),
        false => relations(&text[r]),
    });
    // An unqualified table is the one `search_path` finds: schemas come in its order.
    let relations: Vec<Relation> = found_relations
        .into_iter()
        .map(|mut r| {
            if r.schema.is_none() && !r.cte {
                r.schema = schemas
                    .iter()
                    .find(|s| s.tables.iter().any(|t| t.name.to_lowercase() == r.name))
                    .map(|s| s.name.to_lowercase());
            }
            r
        })
        .collect();
    let mentions = |schema: &str, table: &str| {
        relations.iter().any(|r| !r.cte && r.name == table.to_lowercase() && r.schema.as_ref().is_none_or(|s| *s == schema.to_lowercase()))
    };
    // A qualifier names an alias, a table, or a schema; an alias wins, as in SQL.
    let alias = qualifier.as_ref().and_then(|q| relations.iter().find(|r| r.alias.as_ref() == Some(q)));
    let qualified_table = |schema: &str, table: &str| match (alias, &qualifier) {
        (Some(r), _) => r.name == table.to_lowercase() && r.schema.as_ref().is_none_or(|s| *s == schema.to_lowercase()),
        (None, Some(q)) => *q == table.to_lowercase(),
        (None, None) => false,
    };
    let qualified_schema = |schema: &str| alias.is_none() && qualifier.as_deref() == Some(&schema.to_lowercase());

    // Rank 3 means "unlikely here": listed only once a matching prefix is typed.
    let (table_rank, mentioned_col_rank, other_col_rank) = match ctx {
        Ctx::Table => (0, 3, 3),
        Ctx::Expr => (3, 0, 3),
        Ctx::Start | Ctx::AfterName => (3, 3, 3),
    };
    let pos = |list: &[&str], kw: &str| list.iter().position(|k| *k == kw).map(|i| i as u16);
    let keyword_rank = |kw: &str| match ctx {
        Ctx::Start => pos(STARTERS, kw).map_or((3, 0), |i| (0, i)),
        Ctx::AfterName => pos(followers(&clause), kw).map_or((3, 0), |i| (0, i)),
        Ctx::Expr => pos(EXPR_WORDS, kw).map_or((3, 0), |i| (1, i)),
        Ctx::Table => (3, 0),
    };

    // label -> ((rank, order), kind, detail); a map dedups columns shared by many tables.
    let mut found: BTreeMap<String, ((u8, u16), Kind, String)> = BTreeMap::new();
    let mut add = |label: &str, rank: (u8, u16), kind, detail: &str| {
        if label.to_lowercase().starts_with(&prefix) {
            let entry = found.entry(label.to_string()).or_insert((rank, kind, detail.to_string()));
            if rank < entry.0 {
                *entry = (rank, kind, detail.to_string());
            }
        }
    };
    if qualifier.is_none() {
        for cte in relations.iter().filter(|r| r.cte) {
            add(&cte.name, (table_rank, 0), Kind::Table, "with");
        }
    }
    for schema in schemas {
        if qualifier.is_none() && schemas.len() > 1 {
            add(&schema.name, (table_rank, 0), Kind::Schema, "schema");
        }
        let in_schema = qualified_schema(&schema.name);
        for table in &schema.tables {
            if qualifier.is_none() || in_schema {
                add(&table.name, (if in_schema { 0 } else { table_rank }, 0), Kind::Table, &schema.name);
            }
            let is_table = qualified_table(&schema.name, &table.name);
            // Where a table goes, only tables: columns there are noise.
            if (qualifier.is_none() && ctx != Ctx::Table) || is_table {
                let rank = if is_table { 0 } else if mentions(&schema.name, &table.name) { mentioned_col_rank } else { other_col_rank };
                for col in &table.columns {
                    add(&col.name, (rank, 0), Kind::Column, &col.data_type);
                }
            }
        }
    }
    if qualifier.is_none() && ctx != Ctx::Table {
        // Match the case the user is typing in.
        let upper = before[prefix_start..].starts_with(|c: char| c.is_ascii_uppercase());
        for kw in KEYWORDS {
            let rank = keyword_rank(kw);
            add(&if upper { kw.to_uppercase() } else { kw.to_string() }, rank, Kind::Keyword, "");
        }
    }

    // Nothing typed yet: only what fits here.
    let mut found: Vec<_> = found.into_iter().filter(|(_, ((rank, _), ..))| !prefix.is_empty() || *rank < 3).collect();
    found.sort_by_key(|(label, (rank, ..))| (*rank, label.len()));
    let items = found
        .into_iter()
        .take(MAX_ITEMS)
        .map(|(label, (_, kind, detail))| Suggestion { label: quote_if_needed(&label), kind, detail })
        .collect();
    Completions { replace, items }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Names that aren't plain lowercase identifiers need double quotes in SQL.
fn quote_if_needed(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    // Keywords arrive here uppercased when the user types in caps; leave them be.
    if plain || KEYWORDS.contains(&name.to_lowercase().as_str()) { name.to_string() } else { quote_ident(name) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yadbc_core::schema::{Column, Table, TableKind};

    #[test]
    fn contexts() {
        use Ctx::*;
        for (sql, want) in [
            ("", Start),
            ("select ", Expr),
            ("select id, ", Expr),
            ("select * ", AfterName),
            ("select count(*) ", AfterName),
            ("select * from ", Table),
            ("select * from a, ", Table),
            ("select * from transfers ", AfterName),
            ("select * from transfers t where ", Expr),
            ("select * from t where id = ", Expr),
            ("select * from t where name is null ", AfterName),
            ("select * from t where name = 'x;y' ", AfterName),
            ("select * from t limit 10 ", AfterName),
            ("update ", Table),
            ("select 1 -- from\n", AfterName),
        ] {
            assert_eq!(context(sql).0, want, "{sql:?}");
        }
    }

    fn rel(schema: Option<&str>, name: &str, alias: Option<&str>, cte: bool) -> Relation {
        Relation { schema: schema.map(Into::into), name: name.into(), alias: alias.map(Into::into), cte }
    }

    #[test]
    fn relations_from_partial_statements() {
        assert_eq!(
            relations("select u.id from public.Users u join \"Orders\" as o on o.user_id = u.id where "),
            vec![rel(Some("public"), "users", Some("u"), false), rel(None, "Orders", Some("o"), false)]
        );
        assert_eq!(relations("with recent as (select 1) select * from recent, "), vec![rel(None, "recent", None, true), rel(None, "recent", None, false)]);
        assert_eq!(relations("update accounts set "), vec![rel(None, "accounts", None, false)]);
    }

    fn table(name: &str, columns: &[&str]) -> Table {
        let columns = columns.iter().map(|c| Column { name: c.to_string(), data_type: "int4".into(), nullable: true, primary_key: false }).collect();
        Table { name: name.into(), kind: TableKind::Table, columns, indexes: vec![], foreign_keys: vec![], triggers: vec![] }
    }

    fn labels(sql: &str, schemas: &[Schema]) -> Vec<String> {
        let at = sql.find('|').expect("cursor");
        let text = sql.replace('|', "");
        complete(&text, at, true, schemas).items.into_iter().map(|s| s.label).collect()
    }

    #[test]
    fn suggestions() {
        let schemas = vec![
            Schema { name: "public".into(), tables: vec![table("users", &["id", "email"]), table("orders", &["id", "total", "user_id"])], functions: vec![] },
            Schema { name: "audit".into(), tables: vec![table("users", &["changed_at"])], functions: vec![] },
        ];
        // An alias resolves to its table, schema included.
        assert_eq!(labels("select o.| from orders o", &schemas), ["id", "total", "user_id"]);
        assert_eq!(labels("select a.| from audit.users a", &schemas), ["changed_at"]);
        // A schema lists its tables.
        assert_eq!(labels("select * from audit.|", &schemas), ["users"]);
        // The statement's tables' columns come first; others need a prefix.
        assert_eq!(labels("select | from orders", &schemas)[..3], ["id", "total", "user_id"]);
        assert!(labels("select e| from orders", &schemas).contains(&"email".to_string()));
        // CTEs are tables here.
        assert_eq!(labels("with recent as (select 1) select * from rec|", &schemas)[0], "recent");
        assert_eq!(labels("select * from orders o, users u where u.|  ", &schemas), ["id", "email"]);
        // After from/join: tables only, though a column or keyword starts the same.
        assert_eq!(labels("select * from u|", &schemas), ["users"]);
        assert_eq!(labels("select * from orders join t|", &schemas), Vec::<String>::new());
        // Nothing typed and not asked: nothing.
        assert!(complete("select ", 7, false, &schemas).items.is_empty());
    }
}
