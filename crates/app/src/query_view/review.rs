//! The SQL that Save will run for the staged edits, shown in place of the grid.

use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::EditorState;

use super::*;

/// The statements as they were when the review opened. The grid can't be
/// edited while it's open, so they stay the ones Save runs.
pub(super) struct Review {
    sql: String,
    /// The database and table they change.
    target: String,
    pub(super) editor: Entity<EditorState>,
}

/// Statements as a script to read or paste elsewhere.
fn script(statements: &[String]) -> String {
    statements.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n")
}

/// Where the edits go: `shop · public.users`. MySQL has no `database` apart
/// from the schema, and SQLite no `schema` worth naming.
fn target(database: Option<&str>, schema: Option<&str>, table: &str) -> String {
    let table = schema.map_or(table.to_string(), |s| format!("{s}.{table}"));
    database.map_or(table.clone(), |d| format!("{d} · {table}"))
}

impl QueryView {
    /// Shows the statements Save would run, without running them.
    pub(super) fn open_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(staged) = self.staged(window, cx) else { return };
        let sql = match self.session.statements(&staged.schema, &staged.table, &staged.changes) {
            Ok(statements) => script(&statements),
            Err(e) => {
                self.notice = Some(Err(format!("Nothing saved: {e}")));
                return cx.notify();
            }
        };
        let database = match &self.session {
            Session::Sqlite(lite) => Path::new(&lite.path).file_name().map(|n| n.to_string_lossy().into_owned()),
            session => session.database(),
        };
        let schema = self.session.dialect().schemas.then_some(staged.schema.as_str());
        let target = target(database.as_deref(), schema, &staged.table);
        let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true).soft_wrap(true).default_value(sql.clone()));
        editor.update(cx, |e, cx| e.focus(window, cx));
        if let Some(b) = &mut self.browsing {
            b.review = Some(Review { sql, target, editor });
        }
        self.notice = None;
        cx.notify();
    }

    /// Back to the grid, with the edits still staged.
    pub(super) fn close_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(b) = &mut self.browsing {
            b.review = None;
        }
        self.table.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(super) fn reviewing(&self) -> Option<&Review> {
        self.browsing.as_ref()?.review.as_ref()
    }

    /// The bar over the statements, in place of the browse bar.
    pub(super) fn render_review_bar(&self, review: &Review, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("close-review")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .label("Back to grid")
                    .tooltip("Your edits stay staged (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_review(window, cx))),
            )
            .child(
                div()
                    .id("review-target")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(review.target.clone())
                    .tooltip({
                        let target = review.target.clone();
                        move |window, cx| gpui_kit::component::tooltip::Tooltip::new(target.clone()).build(window, cx)
                    }),
            )
            .child(Clipboard::new("copy-review").small().value(review.sql.clone()).accessibility_label("Copy SQL").tooltip("Copy SQL"))
            .children(self.save_buttons(cx))
            .into_any_element()
    }

    pub(super) fn render_review(&self, review: &Review, cx: &mut Context<Self>) -> AnyElement {
        div()
            .size_full()
            // Not on capture: Escape closes the editor's search first.
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    this.close_review(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(crate::fonts::editor(&review.editor, cx).bordered(false).readonly(true).aria_label("SQL to save").size_full())
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{script, target};

    #[test]
    fn statements_become_a_script() {
        assert_eq!(script(&["delete from t".into(), "insert into t default values".into()]), "delete from t;\ninsert into t default values;");
    }

    #[test]
    fn target_names_what_each_database_has() {
        assert_eq!(target(Some("shop"), Some("public"), "users"), "shop · public.users"); // Postgres
        assert_eq!(target(None, Some("shop"), "users"), "shop.users"); // MySQL
        assert_eq!(target(Some("shop.db"), None, "users"), "shop.db · users"); // SQLite
    }
}
