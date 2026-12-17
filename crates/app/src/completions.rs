//! Editor autocomplete: SQL keywords plus the table and column names the
//! sidebar has loaded.

use std::collections::BTreeMap;

use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};

use yadbc_core::sql::{statement_at, statements};

use crate::schema_tree::SchemaTree;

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
// ponytail: a token heuristic, not a parser. Swap for an error-tolerant parse
// (tree-sitter-sql is already linked) or a SQL language server when it falls short.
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
    // The clause the cursor is in: the last of these keywords.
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

/// Most items to put in the menu; more is just noise.
const MAX_ITEMS: usize = 100;

pub struct SqlCompletions {
    pub sidebar: WeakEntity<SchemaTree>,
}

impl CompletionProvider for SqlCompletions {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let rope = text;
        let text = rope.to_string();
        let before = &text[..offset.min(text.len())];
        let prefix_start = before.rfind(|c: char| !is_ident(c)).map_or(0, |i| i + 1);
        let prefix = before[prefix_start..].to_lowercase();
        // `name.` narrows to that table's columns, or that schema's tables.
        let qualifier = before[..prefix_start].strip_suffix('.').map(|q| {
            let start = q.rfind(|c: char| !is_ident(c)).map_or(0, |i| i + 1);
            q[start..].trim_matches('"').to_lowercase()
        });
        // Typing an empty word asks for nothing; Ctrl+Space (invoked) lists everything.
        let invoked = trigger.trigger_kind == lsp_types::CompletionTriggerKind::INVOKED;
        if prefix.is_empty() && qualifier.is_none() && !invoked {
            return Task::ready(Ok(CompletionResponse::Array(vec![])));
        }

        // The statement the cursor is in: before it for context, all of it for named tables.
        let stmt_start = match statements(before).last() {
            Some(r) if !before[r.end..].contains(';') => r.start,
            _ => before.rfind(';').map_or(0, |i| i + 1),
        };
        let (ctx, clause) = context(&before[stmt_start.min(prefix_start)..prefix_start]);
        let mentioned = statement_at(&text, offset).map_or_else(Vec::new, |r| words(&text[r]));
        // Rank 3 means "unlikely here": listed only once the user has typed a matching prefix.
        let (table_rank, mentioned_col_rank, other_col_rank) = match ctx {
            Ctx::Table => (0, 3, 3),
            Ctx::Expr => (3, 0, 3),
            Ctx::Start | Ctx::AfterName => (3, 3, 3),
        };
        // (rank, position in the context's list): lists are ordered most likely first.
        let pos = |list: &[&str], kw: &str| list.iter().position(|k| *k == kw).map(|i| i as u16);
        let keyword_rank = |kw: &str| match ctx {
            Ctx::Start => pos(STARTERS, kw).map_or((3, 0), |i| (0, i)),
            Ctx::AfterName => pos(followers(&clause), kw).map_or((3, 0), |i| (0, i)),
            Ctx::Expr => pos(EXPR_WORDS, kw).map_or((3, 0), |i| (1, i)),
            Ctx::Table => (3, 0),
        };

        // label -> (rank, kind, detail); a map dedups columns shared by many tables.
        // label -> ((rank, order), kind, detail); a map dedups columns shared by many tables.
        let mut found: BTreeMap<String, ((u8, u16), CompletionItemKind, String)> = BTreeMap::new();
        let mut add = |label: &str, rank: (u8, u16), kind, detail: String| {
            if label.to_lowercase().starts_with(&prefix) {
                let entry = found.entry(label.to_string()).or_insert((rank, kind, detail.clone()));
                if rank < entry.0 {
                    *entry = (rank, kind, detail);
                }
            }
        };
        if let Some(Ok(schemas)) = self.sidebar.upgrade().as_ref().and_then(|s| s.read(cx).schemas.as_ref()) {
            let tables = || schemas.iter().flat_map(|s| &s.tables).map(|t| t.name.to_lowercase());
            // `u.` where the statement says `from users u` or `users as u`.
            let qualifier = qualifier.clone().map(|q| {
                if tables().any(|t| t == q) || schemas.iter().any(|s| s.name.to_lowercase() == q) {
                    return q;
                }
                let w = words(&text);
                w.iter()
                    .enumerate()
                    .find(|&(i, t)| {
                        (w.get(i + 1) == Some(&q) || (w.get(i + 1).is_some_and(|a| a == "as") && w.get(i + 2) == Some(&q)))
                            && tables().any(|n| &n == t)
                    })
                    .map_or(q, |(_, t)| t.clone())
            });
            for schema in schemas {
                let in_schema = qualifier.as_deref() == Some(&schema.name.to_lowercase());
                if qualifier.is_none() && schemas.len() > 1 {
                    add(&schema.name, (table_rank, 0), CompletionItemKind::MODULE, "schema".into());
                }
                for table in &schema.tables {
                    let is_table = qualifier.as_deref() == Some(&table.name.to_lowercase());
                    if qualifier.is_none() || in_schema {
                        add(&table.name, (if in_schema { 0 } else { table_rank }, 0), CompletionItemKind::STRUCT, schema.name.clone());
                    }
                    if qualifier.is_none() || is_table {
                        for col in &table.columns {
                            let in_query = mentioned.contains(&table.name.to_lowercase());
                            let rank = if is_table { 0 } else if in_query { mentioned_col_rank } else { other_col_rank };
                            add(&col.name, (rank, 0), CompletionItemKind::FIELD, col.data_type.clone());
                        }
                    }
                }
            }
        }
        if qualifier.is_none() {
            // Match the case the user is typing in.
            let upper = before[prefix_start..].starts_with(|c: char| c.is_ascii_uppercase());
            for kw in KEYWORDS {
                let rank = keyword_rank(kw);
                let kw = if upper { kw.to_uppercase() } else { kw.to_string() };
                add(&kw, rank, CompletionItemKind::KEYWORD, String::new());
            }
        }

        // Replace just the typed word, never a `u.` qualifier before it.
        let replace = lsp_types::Range::new(rope.offset_to_position(prefix_start), rope.offset_to_position(before.len()));
        // Nothing typed yet: only what fits here.
        let mut found: Vec<_> = found.into_iter().filter(|(_, ((rank, _), ..))| !prefix.is_empty() || *rank < 3).collect();
        found.sort_by_key(|(label, (rank, ..))| (*rank, label.len()));
        let items = found
            .into_iter()
            .take(MAX_ITEMS)
            .map(|(label, (_, kind, detail))| CompletionItem {
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(replace, quote_if_needed(&label)))),
                label: quote_if_needed(&label),
                kind: Some(kind),
                detail: (!detail.is_empty()).then_some(detail),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text.chars().all(|c| is_ident(c) || c == '.') && !new_text.is_empty()
    }
}

/// Lowercased identifiers in `text`, in order (quotes and strings not special-cased).
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !is_ident(c)).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Names that aren't plain lowercase identifiers need double quotes in SQL.
fn quote_if_needed(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    // Keywords arrive here uppercased when the user types in caps; leave them be.
    if plain || KEYWORDS.contains(&name.to_lowercase().as_str()) {
        name.to_string()
    } else {
        yadbc_core::schema::quote_ident(name)
    }
}

#[cfg(test)]
mod tests {
    use super::{Ctx, context};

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
}
