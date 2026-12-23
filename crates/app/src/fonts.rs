//! Font overrides shared by the workspace and the live settings preview.

use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::table::{DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, Theme};
use gpui_kit::*;
use yadbc_core::settings::{Fonts, TextRendering};

pub(crate) struct Appearance {
    fonts: Fonts,
    default_family: SharedString,
    default_size: Pixels,
}

impl Global for Appearance {}

/// Remember the platform defaults before any theme or override is applied.
pub fn init(fonts: Fonts, cx: &mut App) {
    cx.set_global(Appearance {
        fonts,
        default_family: cx.theme().font_family.clone(),
        default_size: cx.theme().font_size,
    });
}

/// Current choices, including unsaved previews.
pub fn current(cx: &App) -> &Fonts {
    &cx.global::<Appearance>().fonts
}

/// Restore theme defaults when an override is cleared or the palette changes.
pub fn apply_ui(cx: &mut App) {
    let a = cx.global::<Appearance>();
    let theme = cx.theme();
    let config = if theme.mode.is_dark() { &theme.dark_theme } else { &theme.light_theme };
    let ui = &a.fonts.ui;
    let family = ui.family.clone().map(SharedString::from).or_else(|| config.font_family.clone()).unwrap_or_else(|| a.default_family.clone());
    let size = ui.size.map(f32::from).or(config.font_size).map(px).unwrap_or(a.default_size);
    let mode = match a.fonts.rendering {
        TextRendering::System => TextRenderingMode::PlatformDefault,
        TextRendering::Grayscale => TextRenderingMode::Grayscale,
        TextRendering::Subpixel => TextRenderingMode::Subpixel,
    };
    cx.set_text_rendering_mode(mode);
    Theme::update(cx, |theme| {
        theme.font_family = family;
        theme.font_size = size;
    });
}

/// Update the live preview without writing preferences.
pub fn preview(fonts: Fonts, cx: &mut App) {
    cx.global_mut::<Appearance>().fonts = fonts;
    apply_ui(cx);
}

/// The Vim block cursor needs the same metrics as the text it covers.
pub fn editor_font(cx: &App) -> (SharedString, Pixels) {
    let choice = &current(cx).editor;
    let family = choice.family.clone().map(SharedString::from).unwrap_or_else(|| cx.theme().mono_font_family.clone());
    (family, choice.size.map(|s| px(s.into())).unwrap_or(cx.theme().mono_font_size))
}

/// SQL editor with the current font.
pub fn editor(state: &Entity<EditorState>, cx: &App) -> Editor {
    let (family, size) = editor_font(cx);
    Editor::new(state).font_family(family).text_size(size)
}

/// Keep the default grid at 12 px even when the interface is scaled.
pub fn table_size(cx: &App) -> f32 {
    current(cx).table.size.unwrap_or(12).into()
}

/// The grid's font, for values shown outside it.
pub fn table_font(cx: &App) -> (SharedString, f32) {
    let family = current(cx).table.family.clone().map(SharedString::from).unwrap_or_else(|| cx.theme().mono_font_family.clone());
    (family, table_size(cx))
}

/// A custom row height lets the kit inherit our pixel size instead of using UI rems.
pub fn table<D: TableDelegate>(state: &Entity<TableState<D>>, cx: &App) -> Div {
    let (family, size) = table_font(cx);
    div().size_full().font_family(family).text_size(px(size))
        .child(DataTable::new(state).with_size(row_size(cx)).bordered(false))
}

/// Row metrics for the grid and the settings sample.
pub fn row_size(cx: &App) -> Size {
    let size = table_size(cx);
    if size == 12. && cx.theme().font_size == px(16.) {
        Size::XSmall
    } else {
        Size::Size(px((size * 1.5).ceil() + 8.))
    }
}
