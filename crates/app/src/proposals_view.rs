//! Agent proposals: each one's SQL, where it would run, and the choice to
//! approve, edit or decline it. Shown over the screen, as Settings is.

use std::sync::Arc;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::EditorState;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::history;
use yadbc_core::proposals::{Proposal, State};

use crate::history_panel::ago;

pub enum ProposalEvent {
    /// Back to whatever was showing.
    Close,
    /// With the SQL that was on screen.
    Approve(Proposal),
    /// Put the SQL in its connection's editor, not run.
    Open(Proposal),
    Decline(Proposal),
}

pub struct ProposalsView {
    focus: FocusHandle,
    items: Arc<[Proposal]>,
    selected: Option<i64>,
    /// The selected proposal's SQL, read-only.
    sql: Entity<EditorState>,
    /// An approval or opening under way.
    pub busy: bool,
    /// Why the last action did nothing.
    error: Option<SharedString>,
}

impl EventEmitter<ProposalEvent> for ProposalsView {}

impl Focusable for ProposalsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ProposalsView {
    pub fn new(items: Arc<[Proposal]>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sql = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true));
        let mut this = Self { focus: cx.focus_handle(), items, selected: None, sql, busy: false, error: None };
        this.select(this.items.first().map(|p| p.id), window, cx);
        this
    }

    pub fn set_items(&mut self, items: Arc<[Proposal]>, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.current().map(|p| p.sql.clone());
        self.items = items;
        match self.current().map(|p| (p.id, Some(&p.sql) == shown.as_ref())) {
            Some((_, true)) => {}
            Some((id, false)) => {
                self.select(Some(id), window, cx);
                self.error = Some("Its SQL just changed. This is what it says now.".into());
            }
            None => self.select(self.items.first().map(|p| p.id), window, cx),
        }
        cx.notify();
    }

    pub fn failed(&mut self, why: String, cx: &mut Context<Self>) {
        (self.busy, self.error) = (false, Some(why.into()));
        cx.notify();
    }

    fn current(&self) -> Option<&Proposal> {
        self.items.iter().find(|p| Some(p.id) == self.selected)
    }

    fn select(&mut self, id: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        (self.selected, self.error) = (id, None);
        let sql = self.current().map_or(String::new(), |p| p.sql.clone());
        self.sql.update(cx, |e, cx| e.set_value(sql, window, cx));
        cx.notify();
    }

    fn step(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.items.iter().position(|p| Some(p.id) == self.selected).unwrap_or(0);
        if let Some(p) = self.items.get(at.saturating_add_signed(by)) {
            self.select(Some(p.id), window, cx);
        }
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, hover, selected, warning) = (theme.muted_foreground, theme.list_hover, theme.list_active, theme.warning);
        let now = history::now();
        v_flex().id("proposals").role(Role::List).size_full().overflow_y_scroll().bg(theme.sidebar).children(self.items.iter().map(|p| {
            let id = p.id;
            let title = heading(p);
            let pending = p.state == State::Pending;
            v_flex()
                .id(("proposal", id as usize))
                .role(Role::Button)
                .aria_label(title.clone())
                .flex_shrink_0()
                .px_3()
                .py_1p5()
                .gap_0p5()
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .when(Some(id) == self.selected, |d| d.bg(selected))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select(Some(id), window, cx);
                    this.focus.focus(window, cx);
                }))
                .child(
                    h_flex()
                        .gap_1p5()
                        .when(pending, |row| row.child(div().flex_shrink_0().size(px(6.)).rounded_full().bg(warning)))
                        .child(div().min_w_0().truncate().text_sm().when(pending, |d| d.font_weight(FontWeight::MEDIUM)).child(title)),
                )
                .child(div().text_xs().truncate().text_color(muted).child(format!("{} · {}", place(p), ago(now.saturating_sub(p.proposed_at)))))
                .child(div().text_xs().truncate().text_color(muted).child(p.state.label()))
                .test_support()
        }))
    }

    fn render_detail(&self, p: &Proposal, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, border) = (theme.muted_foreground, theme.danger, theme.border);
        let pending = p.state == State::Pending;
        let row = |label: &'static str, value: String| {
            h_flex().items_start().gap_2().child(div().flex_shrink_0().w(px(80.)).text_color(muted).child(label)).child(div().flex_1().min_w_0().child(value))
        };
        let state = match &p.detail {
            Some(detail) => format!("{}. {detail}", p.state.label()),
            None => p.state.label().into(),
        };
        let action = |event: fn(Proposal, String) -> ProposalEvent| {
            let p = p.clone();
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                if !std::mem::replace(&mut this.busy, true) {
                    this.error = None;
                    let shown = this.sql.read(cx).value().to_string();
                    cx.emit(event(p.clone(), shown));
                    cx.notify();
                }
            })
        };
        v_flex()
            .size_full()
            .text_sm()
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .p_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(heading(p)))
                    .child(row("From", format!("{} (the name the client gave, not verified)", p.client)))
                    .child(row("Runs on", place(p)))
                    .child(row("Proposed", crate::settings_view::stamp(p.proposed_at)))
                    .child(row("Status", state)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_y_1()
                    .border_color(border)
                    .child(crate::fonts::editor(&self.sql, cx).bordered(false).readonly(true).aria_label("Proposed SQL").size_full()),
            )
            .children(self.error.clone().map(|e| div().flex_shrink_0().px_3().pt_2().text_color(danger).child(e)))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .justify_end()
                    .gap_2()
                    .p_2()
                    .when(pending, |bar| {
                        bar.child(Button::new("decline").small().ghost().label("Decline").disabled(self.busy).on_click(action(|p, _| ProposalEvent::Decline(p))))
                    })
                    .child(
                        Button::new("open-in-editor")
                            .small()
                            .label("Open in editor")
                            .tooltip(if pending { "Edit it and run it yourself; it can't be approved here after that" } else { "Open a copy, not run" })
                            .disabled(self.busy)
                            .on_click(action(|p, _| ProposalEvent::Open(p))),
                    )
                    .when(pending, |bar| {
                        bar.child(Button::new("approve").small().primary().label("Approve and run").loading(self.busy).on_click(action(|p, shown| ProposalEvent::Approve(Proposal { sql: shown, ..p }))))
                    }),
            )
    }
}

/// Its title, or how the SQL starts.
fn heading(p: &Proposal) -> SharedString {
    let first = || p.sql.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(120).collect();
    p.title.clone().unwrap_or_else(first).into()
}

fn place(p: &Proposal) -> String {
    let name = p.target.as_ref().map_or_else(|| p.name(), |c| c.name.clone());
    match p.database_name() {
        Some(d) => format!("{name} / {d}"),
        None => name,
    }
}

impl Render for ProposalsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let body = match self.current().cloned() {
            None => div().p_6().text_color(cx.theme().muted_foreground).child("Nothing proposed yet. SQL that agents add to the scratchpad waits here for you.").into_any_element(),
            Some(p) => h_flex()
                .size_full()
                .items_start()
                .child(div().flex_shrink_0().w(px(280.)).h_full().border_r_1().border_color(border).child(self.render_list(cx)))
                .child(div().flex_1().min_w_0().h_full().child(self.render_detail(&p, cx)))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("ProposalsView")
            .capture_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.emit(ProposalEvent::Close);
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "up" if this.focus.is_focused(window) => this.step(-1, window, cx),
                "down" if this.focus.is_focused(window) => this.step(1, window, cx),
                _ => {}
            }))
            .child(
                h_flex()
                    .gap_1()
                    .px_2()
                    .h(px(36.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Button::new("close-proposals")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .accessibility_label("Close agent proposals")
                            .tooltip("Back (Esc)")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ProposalEvent::Close))),
                    )
                    .child(div().font_weight(FontWeight::MEDIUM).child("Agent proposals")),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}
