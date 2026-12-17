//! Editor autocomplete: SQL keywords plus the table and column names the
//! sidebar has loaded.

use std::collections::BTreeMap;

use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};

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

        // After these words a table name is likelier than a column name.
        let want_table = matches!(
            words(&before[..prefix_start]).last().map(String::as_str),
            Some("from" | "join" | "into" | "update" | "table")
        );
        let (table_rank, column_rank) = if want_table { (0, 1) } else { (1, 0) };
        // Columns of tables the text names come first; other tables' columns after keywords.
        let mentioned = words(&text);

        // label -> (rank, kind, detail); a map dedups columns shared by many tables.
        let mut found: BTreeMap<String, (u8, CompletionItemKind, String)> = BTreeMap::new();
        let mut add = |label: &str, rank, kind, detail: String| {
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
                    add(&schema.name, table_rank, CompletionItemKind::MODULE, "schema".into());
                }
                for table in &schema.tables {
                    let is_table = qualifier.as_deref() == Some(&table.name.to_lowercase());
                    if qualifier.is_none() || in_schema {
                        add(&table.name, table_rank, CompletionItemKind::STRUCT, schema.name.clone());
                    }
                    if qualifier.is_none() || is_table {
                        for col in &table.columns {
                            let in_query = mentioned.contains(&table.name.to_lowercase());
                            let rank = if in_query || is_table { column_rank } else { 3 };
                            add(&col.name, rank, CompletionItemKind::FIELD, col.data_type.clone());
                        }
                    }
                }
            }
        }
        if qualifier.is_none() {
            // Match the case the user is typing in.
            let upper = before[prefix_start..].starts_with(|c: char| c.is_ascii_uppercase());
            for kw in KEYWORDS {
                let kw = if upper { kw.to_uppercase() } else { kw.to_string() };
                add(&kw, 2, CompletionItemKind::KEYWORD, String::new());
            }
        }

        // Replace just the typed word, never a `u.` qualifier before it.
        let replace = lsp_types::Range::new(rope.offset_to_position(prefix_start), rope.offset_to_position(before.len()));
        let mut found: Vec<_> = found.into_iter().collect();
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
