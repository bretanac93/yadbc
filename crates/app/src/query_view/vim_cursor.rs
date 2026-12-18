//! Vim mode in the SQL editor: keys go through [`Vim`], and normal mode gets a
//! block cursor the kit doesn't have.

use std::ops::Range;

use gpui_kit::component::input::{
    EditorState, RangeDecoration, RangeDecorationCollection, RangeDecorationStyle, TextDecoration, TextDecorationCollection,
};
use gpui_kit::component::*;
use gpui_kit::*;

use crate::vim::{self, Action, Mode, Vim};

pub(super) struct VimCursor {
    vim: Vim,
    /// Normal mode's block cursor: the kit's caret is a 1px line, so a fill over the character.
    block: RangeDecorationCollection,
    /// The character under the block, redrawn in the background color.
    block_text: TextDecorationCollection,
    /// What `block` shows now. Setting it notifies the editor, which calls
    /// `follow` again, so only set it when it changes.
    block_at: Option<Range<usize>>,
    /// Normal mode with no character under the cursor (empty text or line, or the
    /// end): `bare_block` paints the block over the editor instead.
    bare: bool,
}

impl VimCursor {
    pub(super) fn new(editor: &Entity<EditorState>, cx: &mut App) -> Self {
        let (block, block_text) = editor.update(cx, |e, cx| {
            (e.create_range_decorations_collection(vec![], cx), e.create_decorations_collection(vec![], cx))
        });
        Self { vim: Vim::default(), block, block_text, block_at: None, bare: false }
    }

    /// Mode and pending keys, for the toolbar.
    pub(super) fn label(&self) -> String {
        format!("{} {}", self.vim.mode.label(), self.vim.pending())
    }

    pub(super) fn is_bare(&self) -> bool {
        self.bare
    }

    /// A key typed in the focused editor; true if the toolbar label or the bare block changed.
    pub(super) fn key(&mut self, ev: &KeystrokeEvent, editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) -> bool {
        if !vim::enabled(cx) || !editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let (text, cursor) = {
            let editor = editor.read(cx);
            (editor.value().to_string(), editor.cursor())
        };
        let before = self.label();
        let action = self.vim.key(&vim::token(&ev.keystroke), &text, cursor);
        if action == Action::Pass {
            return false;
        }
        cx.stop_propagation();
        editor.update(cx, |editor, cx| match action {
            Action::Pass | Action::Handled => {}
            Action::Move(at) => editor.set_selected_range(at..at, cx),
            Action::Select { range, reversed } => editor.set_selected_range_with_direction(range, reversed, cx),
            Action::Edit { range, text, cursor } => {
                editor.set_selected_range(range, cx);
                editor.replace(text, window, cx);
                editor.set_selected_range(cursor..cursor, cx);
            }
            Action::Undo => window.dispatch_action(Box::new(gpui_kit::component::input::Undo), cx),
            Action::Redo => window.dispatch_action(Box::new(gpui_kit::component::input::Redo), cx),
        });
        let bare = self.follow(editor, cx);
        before != self.label() || bare
    }

    /// Puts the block where the editor's cursor is; true if the bare block came or went.
    pub(super) fn follow(&mut self, editor: &Entity<EditorState>, cx: &mut App) -> bool {
        let mut at_range = None;
        let normal = vim::enabled(cx) && self.vim.mode == Mode::Normal;
        if normal {
            let editor = editor.read(cx);
            let (text, at) = (editor.text(), editor.cursor());
            if let Some(c) = (at < text.len()).then(|| text.char(at)).filter(|c| *c != '\n') {
                at_range = Some(at..at + c.len_utf8());
            }
        }
        let bare = normal && at_range.is_none();
        let bare_changed = std::mem::replace(&mut self.bare, bare) != bare;
        if at_range == self.block_at {
            return bare_changed;
        }
        self.block_at = at_range.clone();
        // Solid, in the caret's color: the kit's 1px caret (which can't be hidden)
        // blinks inside it unseen, and the character shows inverted, as in a terminal.
        let (caret, background) = (cx.theme().caret, cx.theme().highlight_theme.style.editor_background.unwrap_or(cx.theme().background));
        let blocks = at_range.clone().map(|r| RangeDecoration::new(r).with_style(RangeDecorationStyle::Fill).with_color(caret));
        let text = at_range.map(|r| TextDecoration::new(r, HighlightStyle { color: Some(background), ..Default::default() }));
        self.block.set(blocks.into_iter().collect(), cx);
        self.block_text.set(text.into_iter().collect(), cx);
        bare_changed
    }

    /// The block where there's no character to cover: one character wide at the
    /// editor's caret, painted after the editor so the caret (in the same color)
    /// disappears under it.
    pub(super) fn bare_block(editor: &Entity<EditorState>, cx: &App) -> impl IntoElement {
        let editor = editor.clone();
        let (color, family, size) = (cx.theme().caret, cx.theme().mono_font_family.clone(), cx.theme().mono_font_size);
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let Some(geometry) = editor.read(cx).prepaint_caret_geometry() else { return };
                let font_id = window.text_system().resolve_font(&font(family));
                let width = window.text_system().em_advance(font_id, size).unwrap_or(size * 0.6);
                let caret = geometry.cursor_bounds();
                let origin = point(caret.origin.x, caret.origin.y + geometry.scroll_offset().y);
                let block = Bounds::new(origin, gpui_kit::size(width, geometry.line_height()));
                // Not when the caret is scrolled out of the editor.
                if geometry.input_bounds().contains(&block.origin) {
                    window.paint_quad(fill(block, color));
                }
            },
        )
        .absolute()
    }
}
