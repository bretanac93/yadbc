//! Autocomplete: what fits at the cursor, as plain suggestions an editor can show.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::rc::Rc;

use yadbc_core::Dialect;
use yadbc_core::schema::Schema;

use crate::{Part, scan_all, statement_at, statements};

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
fn context(stmt_before: &str, dialect: Dialect) -> (Ctx, String) {
    let tokens = tokens(stmt_before, dialect);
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
        t if t.starts_with(|c: char| is_ident(c) || c == '"' || c == '`' || c == '\'') && !KEYWORDS.contains(&t) => Ctx::AfterName,
        _ => Ctx::Expr,
    };
    (ctx, clause)
}

/// Lowercased words, quoted names and strings as one token each, other characters alone. Skips comments.
fn tokens(sql: &str, dialect: Dialect) -> Vec<String> {
    let mut out = vec![];
    scan_all(sql, dialect, |part| match part {
        Part::Skipped(r) => {
            if !sql[r.clone()].starts_with(['-', '#', '/']) {
                out.push(sql[r.clone()].to_string());
            }
            r.end
        }
        Part::Code(i) => {
            let rest = &sql[i..];
            let word = rest.len() - rest.trim_start_matches(is_ident).len();
            let end = if word > 0 { word } else { rest.chars().next().map_or(1, char::len_utf8) };
            if !rest[..end].trim().is_empty() {
                out.push(rest[..end].to_lowercase());
            }
            i + end
        }
    });
    out
}

/// Where the name that ends `before` starts, and the `qualifier.` before it.
fn name_before(before: &str) -> (usize, Option<String>) {
    let start = before.trim_end_matches(is_ident).len();
    let qualifier = before[..start].strip_suffix('.').map(|q| {
        let name = q.trim_end_matches(|c: char| is_ident(c) || c == '"' || c == '`').len();
        sql_name(&q[name..])
    });
    (start, qualifier)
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
    /// For a CTE or a subquery in `from`: the select that makes its rows.
    pub query: Option<String>,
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
    let raw = |node: Option<tree_sitter::Node>| node.and_then(|n| n.utf8_text(sql.as_bytes()).ok()).unwrap_or("");
    let text = |node: Option<tree_sitter::Node>| node.and_then(|n| n.utf8_text(sql.as_bytes()).ok()).map(sql_name);
    let mut out = vec![];
    let mut cursor = tree.walk();
    // Depth-first over every node: `relation`s sit at any depth, inside errors too.
    'walk: loop {
        let node = cursor.node();
        match node.kind() {
            "relation" => {
                let alias = text(node.child_by_field_name("alias"));
                match node.named_child(0) {
                    Some(reference) if reference.kind() == "object_reference" => {
                        if let Some(name) = text(reference.child_by_field_name("name")) {
                            out.push(Relation { schema: text(reference.child_by_field_name("schema")), name, alias, cte: false, query: None });
                        }
                    }
                    // `(select …) s`: a table named by its alias.
                    Some(sub) if sub.kind() == "subquery" => {
                        if let Some(alias) = alias {
                            let query = raw(Some(sub)).trim().trim_start_matches('(').trim_end_matches(')').to_string();
                            out.push(Relation { schema: None, name: alias.clone(), alias: Some(alias), cte: false, query: Some(query) });
                        }
                    }
                    _ => {}
                }
            }
            "cte" => {
                if let Some(name) = text(node.named_child(0).filter(|n| n.kind() == "identifier")) {
                    let query = (0..node.named_child_count() as u32)
                        .filter_map(|i| node.named_child(i))
                        .find(|n| n.kind() == "statement")
                        .map(|n| raw(Some(n)).to_string());
                    out.push(Relation { schema: None, name, alias: None, cte: true, query });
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

/// An unqualified table is the one `search_path` finds: schemas come in its order.
fn with_schemas(relations: Vec<Relation>, schemas: &[Schema]) -> Vec<Relation> {
    relations
        .into_iter()
        .map(|mut r| {
            if r.schema.is_none() && !r.cte && r.query.is_none() {
                r.schema = schemas
                    .iter()
                    .find(|s| s.tables.iter().any(|t| t.name.to_lowercase() == r.name))
                    .map(|s| s.name.to_lowercase());
            }
            r
        })
        .collect()
}

/// What the name at byte `offset` is, for a hover: the word's range and a short
/// Markdown description of the table or column it names.
pub fn describe(text: &str, offset: usize, schemas: &[Schema], dialect: Dialect) -> Option<(Range<usize>, String)> {
    let offset = offset.min(text.len());
    let (word_start, qualifier) = name_before(&text[..offset]);
    let word_end = text[offset..].find(|c: char| !is_ident(c)).map_or(text.len(), |i| offset + i);
    // Just after a word is also where pointing at the space past a line's end lands.
    if offset == word_end || text[word_start..].starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let word = sql_name(&text[word_start..word_end]);
    let stmt = statement_at(text, offset, dialect)?;
    let relations = with_schemas(relations(&text[stmt]), schemas);
    let ctes: Vec<Relation> = relations.iter().filter(|r| r.cte).cloned().collect();
    let outer: Vec<&Relation> = relations.iter().filter(|r| !r.cte).collect();
    let mut selects = Selects::new(schemas, &ctes);
    let schema_named = |name: &str| schemas.iter().find(|s| s.name.to_lowercase() == name);
    fn table_in<'a>(schema: &'a Schema, name: &str) -> Option<(&'a Schema, &'a yadbc_core::schema::Table)> {
        schema.tables.iter().find(|t| t.name.to_lowercase() == name).map(|t| (schema, t))
    }
    let found = |what: String| Some((word_start..word_end, what));

    // A relation by its alias or name: a table, a CTE or a subquery.
    let relation = |name: &str| outer.iter().find(|r| r.alias.as_deref() == Some(name)).or_else(|| outer.iter().find(|r| r.alias.is_none() && r.name == name)).copied();
    let source = |r: &Relation| r.query.clone().or_else(|| ctes.iter().find(|c| c.name == r.name)?.query.clone());
    let mut column_of = |r: &Relation, name: &str| -> Option<String> {
        if let Some(t) = table_of(r, schemas) {
            let schema = schemas.iter().find(|s| s.tables.iter().any(|x| std::ptr::eq(x, t)))?;
            return t.columns.iter().find(|c| c.name.to_lowercase() == name).map(|c| describe_column(schema, t, c));
        }
        let columns = selects.columns(&source(r)?, 0);
        let (col, detail) = columns.iter().find(|(c, _)| c.to_lowercase() == name)?;
        Some(format!("**{col}** {detail}\n\nfrom `{}`", r.name))
    };

    match &qualifier {
        Some(q) => {
            if let Some(r) = relation(q) {
                return found(column_of(r, &word)?);
            }
            // `schema.table`, or `table.column` for a table the statement doesn't alias.
            if let Some((schema, t)) = schema_named(q).and_then(|s| table_in(s, &word)) {
                return found(describe_table(schema, t));
            }
            let (schema, t) = schemas.iter().find_map(|s| table_in(s, q))?;
            found(describe_column(schema, t, t.columns.iter().find(|c| c.name.to_lowercase() == word)?))
        }
        None => {
            if let Some(r) = outer.iter().find(|r| r.name == word || r.alias.as_deref() == Some(&word)) {
                if let Some(t) = table_of(r, schemas) {
                    let schema = schemas.iter().find(|s| s.tables.iter().any(|x| std::ptr::eq(x, t)))?;
                    return found(describe_table(schema, t));
                }
                if source(r).is_some() {
                    let cols = selects.columns(&source(r)?, 0);
                    let list: Vec<String> = cols.iter().map(|(c, d)| format!("- {c} {d}")).collect();
                    return found(format!("**{}** (subquery or CTE)\n\n{}", r.name, list.join("\n")));
                }
            }
            // A column of one of the statement's tables, the first that has it.
            if let Some(what) = outer.iter().find_map(|r| column_of(r, &word)) {
                return found(what);
            }
            let (schema, t) = schemas.iter().find_map(|s| table_in(s, &word))?;
            found(describe_table(schema, t))
        }
    }
}

fn describe_table(schema: &Schema, t: &yadbc_core::schema::Table) -> String {
    use yadbc_core::schema::TableKind;
    let kind = match t.kind {
        TableKind::Table => "table",
        TableKind::View => "view",
        TableKind::MaterializedView => "materialized view",
        TableKind::ForeignTable => "foreign table",
    };
    let mut out = format!("**{}.{}** {kind}\n", schema.name, t.name);
    for c in t.columns.iter().take(20) {
        out += &format!("\n- {} {}", c.name, column_detail(c));
    }
    if t.columns.len() > 20 {
        out += &format!("\n- … {} more", t.columns.len() - 20);
    }
    for fk in &t.foreign_keys {
        out += &format!("\n\nforeign key {}", fk.detail);
    }
    out
}

fn describe_column(schema: &Schema, t: &yadbc_core::schema::Table, c: &yadbc_core::schema::Column) -> String {
    let null = if c.primary_key { "primary key" } else if c.nullable { "null" } else { "not null" };
    let mut out = format!("**{}** {} · {null}\n\nin `{}.{}`", c.name, c.data_type, schema.name, t.name);
    // Foreign keys over this column, as "(user_id) → users(id)".
    let name = c.name.to_lowercase();
    for fk in t.foreign_keys.iter().filter(|fk| {
        let cols = fk.detail.split(')').next().unwrap_or("").trim_start_matches('(');
        cols.split(',').any(|x| x.trim().trim_matches(['"', '`']).to_lowercase() == name)
    }) {
        out += &format!("\n\nreferences {}", fk.detail.split('→').nth(1).unwrap_or(&fk.detail).trim());
    }
    out
}

/// The tables of `schemas` a relation names: `search_path` order when unqualified.
fn table_of<'a>(r: &Relation, schemas: &'a [Schema]) -> Option<&'a yadbc_core::schema::Table> {
    if r.query.is_some() || r.cte {
        return None;
    }
    schemas
        .iter()
        .filter(|s| r.schema.as_ref().is_none_or(|n| *n == s.name.to_lowercase()))
        .find_map(|s| s.tables.iter().find(|t| t.name.to_lowercase() == r.name))
}

/// A column as offered: its name, and its type with what else matters.
fn column_detail(c: &yadbc_core::schema::Column) -> String {
    match (c.primary_key, c.nullable) {
        (true, _) => format!("{} · primary key", c.data_type),
        (false, false) => format!("{} · not null", c.data_type),
        _ => c.data_type.clone(),
    }
}

/// Names, with what's known of their types.
type Columns = Vec<(String, String)>;

/// Works out what one statement's selects return, each select once: every column
/// that reads a CTE asks for all of the CTE's, so chained CTEs would otherwise
/// cost their column count to the power of the chain's length.
struct Selects<'a> {
    schemas: &'a [Schema],
    /// The statement's, for a select that reads one.
    ctes: &'a [Relation],
    /// By select and depth: near the depth limit, the same select knows less.
    known: HashMap<(String, u8), Rc<Columns>>,
}

impl<'a> Selects<'a> {
    fn new(schemas: &'a [Schema], ctes: &'a [Relation]) -> Self {
        Self { schemas, ctes, known: HashMap::new() }
    }

    fn columns(&mut self, query: &str, depth: u8) -> Rc<Columns> {
        let key = (query.to_string(), depth);
        if let Some(columns) = self.known.get(&key) {
            return columns.clone();
        }
        let columns = Rc::new(output_columns(query, self, depth));
        self.known.insert(key, columns.clone());
        columns
    }
}

/// The columns a select returns: each term's alias or column name; `*` and
/// `t.*` from its tables. Ask [`Selects::columns`], which remembers them.
fn output_columns(query: &str, selects: &mut Selects, depth: u8) -> Columns {
    let Some(tree) = PARSER.with_borrow_mut(|p| p.parse(query, None)) else { return vec![] };
    let inner = relations(query);
    // A relation's columns: a table's, or a CTE's or subquery's.
    let mut columns_of = |r: &Relation| -> Rc<Columns> {
        if let Some(t) = table_of(r, selects.schemas) {
            return Rc::new(t.columns.iter().map(|c| (c.name.clone(), column_detail(c))).collect());
        }
        let query = r.query.as_ref().or_else(|| selects.ctes.iter().find(|c| c.cte && c.name == r.name)?.query.as_ref());
        match query {
            Some(q) if depth < 4 => selects.columns(q, depth + 1),
            _ => Rc::default(),
        }
    };
    let top = inner.iter().filter(|r| !r.cte).collect::<Vec<_>>();
    let by_name = |q: &str| top.iter().find(|r| r.alias.as_deref() == Some(q) || (r.alias.is_none() && r.name == q)).copied();
    let text = |n: Option<tree_sitter::Node>| n.and_then(|n| n.utf8_text(query.as_bytes()).ok()).map(sql_name);
    // The first select list in the tree is the outermost select's.
    let mut stack = vec![tree.root_node()];
    let list = loop {
        let Some(node) = stack.pop() else { return vec![] };
        if node.kind() == "select_expression" {
            break node;
        }
        stack.extend((0..node.named_child_count() as u32).rev().filter_map(|i| node.named_child(i)));
    };
    let mut out = vec![];
    for term in (0..list.named_child_count() as u32).filter_map(|i| list.named_child(i)).filter(|n| n.kind() == "term") {
        let value = term.child_by_field_name("value");
        let qualifier = |v: tree_sitter::Node| text(v.named_child(0).filter(|n| n.kind() == "object_reference").and_then(|r| r.child_by_field_name("name")));
        let field = value.filter(|v| v.kind() == "field").map(|v| {
            let name = text(v.child_by_field_name("name")).unwrap_or_default();
            let from: Vec<&Relation> = match qualifier(v) {
                Some(q) => by_name(&q).into_iter().collect(),
                None => top.clone(),
            };
            let detail = from.iter().find_map(|r| columns_of(r).iter().find(|(c, _)| c.to_lowercase() == name).map(|(_, d)| d.clone()));
            (name, detail.unwrap_or_default())
        });
        if let Some(alias) = text(term.child_by_field_name("alias")) {
            out.push((alias, field.map(|f| f.1).unwrap_or_default()));
        } else if let Some(field) = field {
            out.push(field);
        } else if let Some(v) = value.filter(|v| v.kind() == "all_fields") {
            let from: Vec<&Relation> = match qualifier(v) {
                Some(q) => by_name(&q).into_iter().collect(),
                None => top.clone(),
            };
            for r in from {
                out.extend_from_slice(&columns_of(r));
            }
        } else if let Some(v) = value.filter(|v| v.kind() == "invocation") {
            out.extend(text(v.named_child(0).and_then(|r| r.child_by_field_name("name"))).map(|f| (f, String::new())));
        }
    }
    out
}

/// `"Name"` (or MySQL's `` `Name` ``) → `Name`, `Name` → `name`.
fn sql_name(ident: &str) -> String {
    for q in ['"', '`'] {
        if let Some(quoted) = ident.strip_prefix(q).and_then(|s| s.strip_suffix(q)) {
            return quoted.replace(&format!("{q}{q}"), &q.to_string());
        }
    }
    ident.to_lowercase()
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
/// `dialect` quotes the names that need it.
pub fn complete(text: &str, offset: usize, invoked: bool, schemas: &[Schema], dialect: Dialect) -> Completions {
    let before = &text[..offset.min(text.len())];
    // `name.` narrows to that table's columns, or that schema's tables.
    let (prefix_start, qualifier) = name_before(before);
    let replace = prefix_start..before.len();
    let prefix = before[prefix_start..].to_lowercase();
    if prefix.is_empty() && qualifier.is_none() && !invoked {
        return Completions { replace, items: vec![] };
    }

    // The statement the cursor is in: before it for context, all of it for its tables.
    let stmt_start = match statements(before, dialect).last() {
        Some(r) if !before[r.end..].contains(';') => r.start,
        _ => before.rfind(';').map_or(0, |i| i + 1),
    };
    let (ctx, clause) = context(&before[stmt_start.min(prefix_start)..prefix_start], dialect);
    // Parsed with a name typed at the cursor: `u.` and `select  from` alone confuse the parser.
    let at = before.len();
    let found_relations = statement_at(text, offset, dialect).map_or_else(Vec::new, |r| match r.start <= at {
        true => relations(&format!("{}x{}", &text[r.start..at], &text[at..r.end.max(at)])),
        false => relations(&text[r]),
    });
    let relations = with_schemas(found_relations, schemas);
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
    // `detail` is a function because most names don't match what's typed.
    let mut add = |label: &str, rank: (u8, u16), kind, detail: &dyn Fn() -> String| {
        if label.to_lowercase().starts_with(&prefix) {
            let entry = found.entry(label.to_string()).or_insert_with(|| (rank, kind, detail()));
            if rank < entry.0 {
                *entry = (rank, kind, detail());
            }
        }
    };
    if qualifier.is_none() {
        for cte in relations.iter().filter(|r| r.cte) {
            add(&cte.name, (table_rank, 0), Kind::Table, &|| "with".into());
        }
    }
    // Columns of the CTEs and subqueries the statement reads: `r.` lists one's,
    // and in an expression they're the statement's own columns.
    let ctes: Vec<Relation> = relations.iter().filter(|r| r.cte).cloned().collect();
    let mut selects = Selects::new(schemas, &ctes);
    for r in relations.iter().filter(|r| !r.cte) {
        let query = r.query.as_ref().or_else(|| ctes.iter().find(|c| c.name == r.name)?.query.as_ref());
        let Some(query) = query else { continue };
        let named = qualifier.is_some() && (alias == Some(r) || (alias.is_none() && qualifier.as_ref() == Some(&r.name)));
        if named || (qualifier.is_none() && ctx != Ctx::Table) {
            for (name, detail) in selects.columns(query, 0).iter() {
                add(name, (if named { 0 } else { mentioned_col_rank }, 0), Kind::Column, &|| detail.clone());
            }
        }
    }
    for schema in schemas {
        if qualifier.is_none() && schemas.len() > 1 {
            add(&schema.name, (table_rank, 0), Kind::Schema, &|| "schema".into());
        }
        let in_schema = qualified_schema(&schema.name);
        for table in &schema.tables {
            if qualifier.is_none() || in_schema {
                add(&table.name, (if in_schema { 0 } else { table_rank }, 0), Kind::Table, &|| schema.name.clone());
            }
            let is_table = qualified_table(&schema.name, &table.name);
            // Where a table goes, only tables: columns there are noise.
            if (qualifier.is_none() && ctx != Ctx::Table) || is_table {
                let rank = if is_table { 0 } else if mentions(&schema.name, &table.name) { mentioned_col_rank } else { other_col_rank };
                for col in &table.columns {
                    add(&col.name, (rank, 0), Kind::Column, &|| column_detail(col));
                }
            }
        }
    }
    if qualifier.is_none() && ctx != Ctx::Table {
        // Match the case the user is typing in.
        let upper = before[prefix_start..].starts_with(|c: char| c.is_ascii_uppercase());
        for kw in KEYWORDS {
            let rank = keyword_rank(kw);
            add(&if upper { kw.to_uppercase() } else { kw.to_string() }, rank, Kind::Keyword, &String::new);
        }
    }

    // Nothing typed yet: only what fits here.
    let mut found: Vec<_> = found.into_iter().filter(|(_, ((rank, _), ..))| !prefix.is_empty() || *rank < 3).collect();
    found.sort_by_key(|(label, (rank, ..))| (*rank, label.len()));
    let items = found
        .into_iter()
        .take(MAX_ITEMS)
        .map(|(label, (_, kind, detail))| Suggestion { label: quote_if_needed(&label, dialect), kind, detail })
        .collect();
    Completions { replace, items }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Names that aren't plain lowercase identifiers need quotes in SQL.
fn quote_if_needed(name: &str, dialect: Dialect) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    // Keywords arrive here uppercased when the user types in caps; leave them be.
    if plain || KEYWORDS.contains(&name.to_lowercase().as_str()) { name.to_string() } else { dialect.ident(name) }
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
            assert_eq!(context(sql, Dialect::POSTGRES).0, want, "{sql:?}");
        }
    }

    fn rel(schema: Option<&str>, name: &str, alias: Option<&str>, cte: bool) -> Relation {
        Relation { schema: schema.map(Into::into), name: name.into(), alias: alias.map(Into::into), cte, query: None }
    }

    #[test]
    fn relations_from_partial_statements() {
        assert_eq!(
            relations("select u.id from public.Users u join \"Orders\" as o on o.user_id = u.id where "),
            vec![rel(Some("public"), "users", Some("u"), false), rel(None, "Orders", Some("o"), false)]
        );
        let cte = Relation { query: Some("select 1".into()), ..rel(None, "recent", None, true) };
        assert_eq!(relations("with recent as (select 1) select * from recent, "), vec![cte, rel(None, "recent", None, false)]);
        assert_eq!(relations("update accounts set "), vec![rel(None, "accounts", None, false)]);
    }

    fn table(name: &str, columns: &[&str]) -> Table {
        let columns = columns.iter().map(|c| Column { name: c.to_string(), data_type: "int4".into(), nullable: true, primary_key: false }).collect();
        Table { name: name.into(), kind: TableKind::Table, columns, indexes: vec![], foreign_keys: vec![], triggers: vec![], references: vec![] }
    }

    fn labels(sql: &str, schemas: &[Schema]) -> Vec<String> {
        let at = sql.find('|').expect("cursor");
        let text = sql.replace('|', "");
        complete(&text, at, true, schemas, Dialect::POSTGRES).items.into_iter().map(|s| s.label).collect()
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
        assert!(labels("select e| from orders", &schemas).iter().any(|name| name == "email"));
        // CTEs are tables here.
        assert_eq!(labels("with recent as (select 1) select * from rec|", &schemas)[0], "recent");
        assert_eq!(labels("select * from orders o, users u where u.|  ", &schemas), ["id", "email"]);
        // After from/join: tables only, though a column or keyword starts the same.
        assert_eq!(labels("select * from u|", &schemas), ["users"]);
        assert_eq!(labels("select * from orders join t|", &schemas), Vec::<String>::new());
        // CTEs and subqueries: their select's columns, types where they're plain columns.
        let cte = "with recent as (select o.id, total as amount, count(*), u.* from orders o join users u on true) ";
        assert_eq!(labels(&format!("{cte}select r.| from recent r"), &schemas), ["id", "count", "email", "amount"]);
        assert_eq!(labels(&format!("{cte}select recent.| from recent"), &schemas)[0], "id");
        assert_eq!(labels("select s.| from (select id, total * 2 as twice from orders) s", &schemas), ["id", "twice"]);
        assert!(labels("select | from (select user_id as who from orders) s", &schemas).iter().any(|name| name == "who"));
        let detail = |sql: &str, label: &str| {
            let at = sql.find('|').unwrap();
            complete(&sql.replace('|', ""), at, true, &schemas, Dialect::POSTGRES).items.into_iter().find(|s| s.label == label).map(|s| s.detail)
        };
        assert_eq!(detail("select s.| from (select o.total as t from orders o) s", "t").as_deref(), Some("int4"));
        // Hovers: tables, columns through aliases, CTE columns.
        let hover = |sql: &str| {
            let at = sql.find('|').unwrap();
            describe(&sql.replace('|', ""), at, &schemas, Dialect::POSTGRES).map(|(r, s)| (sql.replace('|', "")[r].to_string(), s))
        };
        let (word, text) = hover("select o.to|tal from orders o").unwrap();
        assert_eq!(word, "total");
        assert_eq!(text, "**total** int4 · null\n\nin `public.orders`");
        assert!(hover("select * from aud|it.users").is_none(), "schemas have no hover");
        assert!(hover("select * from audit.us|ers").unwrap().1.starts_with("**audit.users** table"));
        assert!(hover("select * from us|ers u").unwrap().1.starts_with("**public.users** table\n\n- id int4"));
        assert!(hover("select em|ail from users").unwrap().1.contains("in `public.users`"));
        assert!(hover(&format!("{cte}select r.amo|unt from recent r")).unwrap().1.starts_with("**amount** int4\n\nfrom `recent`"));
        assert!(hover("select 1|0").is_none());
        assert!(hover("select * from |users").is_some(), "its first letter");
        assert!(hover("select * from users|").is_none(), "the space after it");
        // Comments don't count.
        assert_eq!(labels("select * from /* x */ u|", &schemas)[0], "users");
        assert_eq!(labels("select * from -- from where\nu|", &schemas)[0], "users");
        // Pasted text has quotes and spaces wider than a byte.
        for sql in ["select “us|", "select\u{a0}us|", "select *\u{a0}from\u{a0}us|"] {
            assert!(labels(sql, &schemas).contains(&"users".to_string()), "{sql}");
            assert_eq!(hover(&sql.replace("us|", "nope|x")), None);
        }
        assert!(labels("select “u”.us|", &schemas).is_empty(), "no such table");
        // Nothing typed and not asked: nothing.
        assert!(complete("select ", 7, false, &schemas, Dialect::POSTGRES).items.is_empty());
    }

    #[test]
    fn chained_ctes_are_worked_out_once() {
        // Once per column that reads them, this would be 60^4 selects and never finish.
        let names: Vec<String> = (0..60).map(|i| format!("col_{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let schemas = [Schema { name: "public".into(), tables: vec![table("orders", &names)], functions: vec![] }];
        let list = names.join(", ");
        let mut sql = format!("with s0 as (select {list} from orders)");
        for i in 1..5 {
            sql += &format!(", s{i} as (select {list} from s{})", i - 1);
        }
        sql += " select x.col_7 from s4 x";
        let at = sql.find("x.col_7").unwrap() + "x.col_7".len();
        let found = complete(&sql, at, false, &schemas, Dialect::POSTGRES).items;
        assert_eq!(found, [Suggestion { label: "col_7".into(), kind: Kind::Column, detail: "int4".into() }]);
        let (_, hover) = describe(&sql, at - 1, &schemas, Dialect::POSTGRES).unwrap();
        assert_eq!(hover, "**col_7** int4\n\nfrom `s4`");
    }

    #[test]
    fn a_select_read_at_two_depths_keeps_both_answers() {
        // `s5` reads `s1` at the depth limit, where its column's type is lost. That
        // must not stand for `s1` read directly, which comes later.
        let schemas = [Schema { name: "public".into(), tables: vec![table("orders", &["id"])], functions: vec![] }];
        let mut sql = "with recursive ".to_string();
        for i in (1..=6).rev() {
            sql += &format!("s{i} as (select c{0} as c{i} from s{0}), ", i - 1);
        }
        sql += "s0 as (select id as c0 from orders) select c1";
        let at = sql.len();
        sql += " from s6";
        let found = complete(&sql, at, false, &schemas, Dialect::POSTGRES).items;
        assert_eq!(found, [Suggestion { label: "c1".into(), kind: Kind::Column, detail: "int4".into() }]);
    }
}
