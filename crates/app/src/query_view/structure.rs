//! The Structure view of a browsed table: columns, constraints, indexes,
//! triggers, and the SQL that creates them.

use gpui_kit::component::input::EditorState;
use yadbc_core::schema::Object;

use super::*;

impl QueryView {
    /// Shows the browsed table's data (0), structure (1) or SQL (2), loading the
    /// structure once.
    pub(super) fn show_table_view(&mut self, view: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &mut self.browsing else { return };
        b.view = view;
        if view > 0 && matches!(b.structure, Load::Idle) {
            self.load_structure(window, cx);
        }
        cx.notify();
    }

    pub(super) fn load_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let Some(b) = &mut self.browsing else { return };
        let (schema, table) = (b.browse.schema.clone(), b.browse.table.clone());
        b.structure = Load::Loading(cx.spawn_in(window, async move |this, cx| {
            let structure = yadbc_core::structure::structure(&session, &schema, &table).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Another table may be open by now.
                let Some(b) = this.browsing.as_mut().filter(|b| b.browse.schema == schema && b.browse.table == table) else { return };
                if let Ok(s) = &structure {
                    let ddl = s.ddl.clone();
                    let editor = b.ddl.get_or_insert_with(|| {
                        cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(false))
                    });
                    editor.update(cx, |e, cx| e.set_value(ddl, window, cx));
                }
                b.structure = Load::Ready(structure);
                cx.notify();
            });
        }));
    }

    /// Copy and open the structure's SQL, for the bar above it.
    pub(super) fn structure_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loaded = self.browsing.as_ref().and_then(|b| b.structure.loaded()).is_some();
        h_flex()
            .gap_1()
            .child(Button::new("copy-ddl").small().ghost().label("Copy SQL").disabled(!loaded).on_click(cx.listener(|this, _, _, cx| {
                if let Some(s) = this.browsing.as_ref().and_then(|b| b.structure.loaded()) {
                    cx.write_to_clipboard(ClipboardItem::new_string(s.ddl.clone()));
                }
            })))
            .child(Button::new("open-ddl").small().ghost().label("Open in new tab").disabled(!loaded).on_click(cx.listener(|this, _, _, cx| {
                if let Some(s) = this.browsing.as_ref().and_then(|b| b.structure.loaded()) {
                    cx.emit(TabEvent::OpenSql(s.ddl.clone()));
                }
            })))
    }

    pub(super) fn render_structure(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(b) = &self.browsing else { return div().into_any_element() };
        let structure = match &b.structure {
            Load::Idle | Load::Loading(_) => {
                return div().p_3().text_color(theme.muted_foreground).child("Loading the structure…").into_any_element();
            }
            Load::Ready(Err(e)) => return div().p_3().text_color(theme.danger).child(e.clone()).into_any_element(),
            Load::Ready(Ok(s)) => s,
        };
        if b.view == 2 {
            return match &b.ddl {
                Some(ddl) => div().flex_1().min_h_0().child(crate::fonts::editor(ddl, cx).readonly(true).aria_label("Table SQL").size_full()).into_any_element(),
                None => div().into_any_element(),
            };
        }
        let mono = theme.mono_font_family.clone();
        let muted = theme.muted_foreground;
        let heading = |title: &str, count: usize| {
            div()
                .px_2()
                .pt_4()
                .pb_1()
                .font_weight(FontWeight::SEMIBOLD)
                .child(if count > 0 { format!("{title} ({count})") } else { title.to_string() })
        };
        let row = || h_flex().gap_3().px_2().py_1().items_start().border_b_1().border_color(cx.theme().border);
        let cell = |w: f32| div().flex_shrink_0().w(px(w)).min_w_0().overflow_hidden();

        let columns = structure.columns.iter().map(|c| {
            row()
                .child(
                    cell(200.)
                        .font_family(mono.clone())
                        .child(c.name.clone())
                        .when(c.primary_key, |d| d.child(div().text_xs().text_color(muted).child("primary key"))),
                )
                .child(cell(180.).font_family(mono.clone()).child(c.data_type.clone()))
                .child(cell(80.).text_color(muted).child(if c.nullable { "null" } else { "not null" }))
                .child(div().flex_1().min_w_0().font_family(mono.clone()).child(c.default.clone().unwrap_or_default()))
                .child(div().flex_1().min_w_0().text_color(muted).child(c.comment.clone().unwrap_or_default()))
        });
        let objects = |objects: &[Object]| {
            objects
                .iter()
                .map(|o| {
                    row()
                        .child(
                            cell(200.)
                                .font_family(mono.clone())
                                .child(if o.name.is_empty() { "—".to_string() } else { o.name.clone() })
                                .when(!o.detail.is_empty(), |d| d.child(div().text_xs().text_color(muted).child(o.detail.clone()))),
                        )
                        .child(div().flex_1().min_w_0().font_family(mono.clone()).child(o.definition.clone()))
                })
                .collect::<Vec<_>>()
        };
        let section = |title: &str, objs: &[Object]| {
            (!objs.is_empty()).then(|| v_flex().child(heading(title, objs.len())).children(objects(objs)))
        };
        v_flex()
            .id("structure")
            .flex_1().min_h_0().w_full()
            .overflow_y_scroll()
            .pb_4()
            .when_some(structure.comment.clone(), |v, comment| v.child(div().px_2().pt_2().text_color(muted).child(comment)))
            .child(heading("Columns", structure.columns.len()))
            .child(
                row()
                    .text_xs()
                    .text_color(muted)
                    .child(cell(200.).child("Name"))
                    .child(cell(180.).child("Type"))
                    .child(cell(80.).child("Null"))
                    .child(div().flex_1().child("Default"))
                    .child(div().flex_1().child("Comment")),
            )
            .children(columns)
            .children(section("Constraints", &structure.constraints))
            .children(section("Indexes", &structure.indexes))
            .children(section("Triggers", &structure.triggers))
            .into_any_element()
    }
}
