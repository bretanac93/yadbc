//! Editor autocomplete and hovers: `yadbc_sql::complete` and `describe` over
//! the schema the sidebar has loaded.

use gpui_kit::component::input::{CompletionProvider, HoverProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};
use yadbc_sql::complete::{Kind, complete, describe};

use crate::schema_tree::SchemaTree;

pub struct SqlCompletions {
    pub sidebar: WeakEntity<SchemaTree>,
    pub dialect: yadbc_core::Dialect,
}

impl CompletionProvider for SqlCompletions {
    fn completions(
        &self,
        rope: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let invoked = trigger.trigger_kind == lsp_types::CompletionTriggerKind::INVOKED;
        let sidebar = self.sidebar.upgrade();
        let schemas = schemas(sidebar.as_ref(), cx);
        let found = complete(&rope.to_string(), offset, invoked, schemas, self.dialect);
        let replace = lsp_types::Range::new(rope.offset_to_position(found.replace.start), rope.offset_to_position(found.replace.end));
        let items = found
            .items
            .into_iter()
            .map(|s| CompletionItem {
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(replace, s.label.clone()))),
                label: s.label,
                kind: Some(match s.kind {
                    Kind::Keyword => CompletionItemKind::KEYWORD,
                    Kind::Schema => CompletionItemKind::MODULE,
                    Kind::Table => CompletionItemKind::STRUCT,
                    Kind::Column => CompletionItemKind::FIELD,
                }),
                detail: (!s.detail.is_empty()).then_some(s.detail),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') && !new_text.is_empty()
    }
}

fn schemas<'a>(sidebar: Option<&Entity<SchemaTree>>, cx: &'a App) -> &'a [yadbc_core::schema::Schema] {
    match sidebar.and_then(|s| s.read(cx).schemas.as_ref()) {
        Some(Ok(schemas)) => schemas.as_slice(),
        _ => &[],
    }
}

impl HoverProvider for SqlCompletions {
    fn hover(&self, rope: &Rope, offset: usize, _: &mut Window, cx: &mut App) -> Task<Result<Option<lsp_types::Hover>>> {
        let sidebar = self.sidebar.upgrade();
        let hover = describe(&rope.to_string(), offset, schemas(sidebar.as_ref(), cx), self.dialect).map(|(range, text)| lsp_types::Hover {
            contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent { kind: lsp_types::MarkupKind::Markdown, value: text }),
            range: Some(lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end))),
        });
        Task::ready(Ok(hover))
    }
}
