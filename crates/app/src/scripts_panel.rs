//! The sidebar's Scripts view: this connection's scratch files.

use std::path::PathBuf;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::history;
use yadbc_core::scripts::{self, Script};

use crate::history_panel::ago;

pub enum ScriptEvent {
    Open(PathBuf),
    New,
    Rename(PathBuf, String),
    Delete(PathBuf),
}

pub struct ScriptsPanel {
    dir: PathBuf,
    scripts: Result<Vec<Script>, String>,
    /// The script being renamed, and its name box.
    renaming: Option<(PathBuf, Entity<InputState>)>,
    /// Delete asks once more before removing the file.
    confirm_delete: Option<PathBuf>,
    /// Why the last rename failed.
    pub error: Option<String>,
    _rename: Option<Subscription>,
}

impl EventEmitter<ScriptEvent> for ScriptsPanel {}

impl ScriptsPanel {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, scripts: Ok(vec![]), renaming: None, confirm_delete: None, error: None, _rename: None }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.scripts = scripts::list(&self.dir).map_err(|e| e.to_string());
        cx.notify();
    }

    fn start_rename(&mut self, script: &Script, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(script.name.clone()));
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all_from_edit_menu(window, cx);
        });
        let path = script.path.clone();
        self._rename = Some(cx.subscribe(&input, move |this, input, ev, cx| match ev {
            InputEvent::PressEnter { .. } => {
                let name = input.read(cx).value().to_string();
                this.renaming = None;
                cx.emit(ScriptEvent::Rename(path.clone(), name));
                cx.notify();
            }
            InputEvent::Blur => {
                this.renaming = None;
                cx.notify();
            }
            _ => {}
        }));
        (self.renaming, self.error, self.confirm_delete) = (Some((script.path.clone(), input)), None, None);
        cx.notify();
    }
}

impl Render for ScriptsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, hover) = (theme.muted_foreground, theme.danger, theme.list_hover);
        let now = history::now();
        let header = h_flex().p_2().child(
            Button::new("new-script")
                .small()
                .ghost()
                .icon(IconName::Plus)
                .label("New script")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ScriptEvent::New))),
        );
        let body = match &self.scripts {
            Err(e) => div().p_3().text_color(danger).child(format!("Couldn't list the scripts: {e}")).into_any_element(),
            Ok(list) if list.is_empty() => div().p_3().text_color(muted).child("No scripts yet.").into_any_element(),
            Ok(list) => v_flex()
                .children(list.iter().enumerate().map(|(i, script)| {
                    if let Some((_, input)) = self.renaming.as_ref().filter(|(p, _)| *p == script.path) {
                        return div().px_2().py_1().child(Input::new(input).small().aria_label("Script name")).into_any_element();
                    }
                    let confirming = self.confirm_delete.as_ref() == Some(&script.path);
                    let (open, rename, delete) = (script.path.clone(), script.clone(), script.path.clone());
                    h_flex()
                        .id(("script", i))
                        .px_3()
                        .py_1p5()
                        .gap_1()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ScriptEvent::Open(open.clone()))))
                        .child(
                            v_flex()
                                .id(("script-open", i))
                                .role(Role::Button)
                                .aria_label(SharedString::from(script.name.clone()))
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().child(script.name.clone()))
                                .child(div().text_xs().text_color(muted).child(ago(now.saturating_sub(script.modified))))
                                .test_support(),
                        )
                        .child(
                            h_flex()
                                .gap_0p5()
                                .child(
                                    Button::new(("rename-script", i))
                                        .xsmall()
                                        .ghost()
                                        .label("Rename")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.start_rename(&rename, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("delete-script", i))
                                        .xsmall()
                                        .map(|b| if confirming { b.danger().label("Delete?") } else { b.ghost().icon(IconName::Delete) })
                                        .accessibility_label(if confirming { "Confirm delete" } else { "Delete script" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.confirm_delete.as_ref() == Some(&delete) {
                                                this.confirm_delete = None;
                                                cx.emit(ScriptEvent::Delete(delete.clone()));
                                            } else {
                                                this.confirm_delete = Some(delete.clone());
                                            }
                                            cx.notify();
                                        })),
                                ),
                        )
                        .into_any_element()
                }))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(header)
            .when_some(self.error.clone(), |el, e| el.child(div().px_3().pb_1().text_sm().text_color(danger).child(e)))
            .child(div().id("scripts-list").flex_1().min_h_0().overflow_y_scroll().child(body))
    }
}
