//! Editor autocomplete: `yadbc_sql::complete` over the schema the sidebar has loaded.

use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt as _};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};
use yadbc_sql::complete::{Kind, complete};

use crate::schema_tree::SchemaTree;

pub struct SqlCompletions {
    pub sidebar: WeakEntity<SchemaTree>,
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
        let schemas = match sidebar.as_ref().and_then(|s| s.read(cx).schemas.as_ref()) {
            Some(Ok(schemas)) => schemas.as_slice(),
            _ => &[],
        };
        let found = complete(&rope.to_string(), offset, invoked, schemas);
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
