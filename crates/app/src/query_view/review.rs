//! The SQL that Save will run for the staged edits, shown in place of the grid.

use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::EditorState;
use yadbc_core::edit::Change;
use yadbc_core::mask::PLACEHOLDER;

use super::*;

/// The statements as they were when the review opened. The grid can't be
/// edited while it's open, so they stay the ones Save runs.
pub(super) struct Review {
    sql: String,
    /// Whether `sql` has masked values as the placeholder, unlike what Save runs.
    hidden: bool,
    /// The database and table they change.
    target: String,
    pub(super) editor: Entity<EditorState>,
}

/// Whether `column`'s values are hidden. A name the result doesn't have can't
/// be known to be safe.
pub(super) fn is_masked(rs: &ResultSet, column: &str) -> bool {
    (0..rs.columns.len()).filter(|&c| rs.columns[c] == column).map(|c| rs.is_masked(c)).reduce(|a, b| a || b).unwrap_or(true)
}

/// `changes` to show, not to save: the values of `rs`'s masked columns, keys
/// included, as the placeholder. Also whether there were any. NULL still shows.
pub(super) fn hide_masked(changes: &[Change], rs: &ResultSet) -> (Vec<Change>, bool) {
    let mut changes = changes.to_vec();
    let mut hidden = false;
    for change in &mut changes {
        let values = match change {
            Change::Update { key, set } => key.iter_mut().chain(set.iter_mut()),
            Change::Delete { key } => key.iter_mut().chain([].iter_mut()),
            Change::Insert { values } => values.iter_mut().chain([].iter_mut()),
        };
        for (column, value) in values {
            if let Some(value) = value.as_mut().filter(|_| is_masked(rs, column)) {
                *value = PLACEHOLDER.into();
                hidden = true;
            }
        }
    }
    (changes, hidden)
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
        let (shown, hidden) = hide_masked(&staged.changes, &self.table.read(cx).delegate().rs);
        let sql = match self.session.statements(&staged.schema, &staged.table, &shown) {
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
            b.review = Some(Review { sql, hidden, target, editor });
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
                    .tooltip("Back to grid without discarding edits (Esc)")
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
            .when(review.hidden, |bar| {
                bar.child(div().id("review-hidden").text_color(cx.theme().muted_foreground).child("Masked here. Save uses the real values."))
            })
            .child(match review.hidden {
                // It would write the placeholder over real values, or find no row.
                true => Button::new("copy-review").small().ghost().icon(IconName::Copy).disabled(true).tooltip("Can't copy SQL containing masked values").into_any_element(),
                false => Clipboard::new("copy-review").small().value(review.sql.clone()).accessibility_label("Copy SQL").tooltip("Copy SQL").into_any_element(),
            })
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
    use yadbc_core::{Chunk, Event, Query, ResultSet, Session, Sqlite};

    use super::{Changes, PLACEHOLDER, hide_masked, script, target};

    fn last(query: Query) -> ResultSet {
        let mut rs = ResultSet::default();
        while let Ok(event) = query.events.recv_blocking() {
            match event {
                Event::Columns(empty) => rs = empty,
                Event::Rows(chunk) => rs.append(chunk),
                Event::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        rs
    }

    #[test]
    fn masked_values_are_hidden_in_the_script_and_saved_as_they_are() {
        let path = std::env::temp_dir().join(format!("yadbc-review-{}.db", std::process::id()));
        // An empty file is an empty SQLite database.
        std::fs::write(&path, "").unwrap();
        let session = Session::Sqlite(Sqlite::new(path.to_string_lossy()));
        last(session.query("create table t (email text primary key, name text, phone text); insert into t values ('ana@old.com', 'Ana', '555-1'), ('bo@old.com', 'Bo', '555-2')".into()));
        let mut rs = ResultSet::new(vec!["email".into(), "name".into(), "phone".into()], vec![true, false, true]);
        let mut chunk = Chunk::new(3);
        for v in ["ana@old.com", "Ana", "555-1", "bo@old.com", "Bo", "555-2"] {
            chunk.push(Some(v));
        }
        rs.append(chunk);
        let some = |v: &str| Some(v.to_string());
        let mut staged = Changes::default();
        staged.set(&rs, 0, 1, some("Anna"));
        staged.set(&rs, 0, 2, some("555-9"));
        staged.toggle_delete(&rs, 1);
        staged.add_row(3);
        staged.set(&rs, 2, 0, some("cy@new.com"));
        staged.set(&rs, 2, 1, some("Cy"));
        staged.set(&rs, 2, 2, None);
        let changes = staged.to_changes(&rs, &["email".into()]).unwrap();

        let (shown, hidden) = hide_masked(&changes, &rs);
        let sql = script(&session.statements("main", "t", &shown).unwrap());
        assert!(hidden);
        for value in ["ana@old.com", "bo@old.com", "cy@new.com", "555"] {
            assert!(!sql.contains(value), "{value} in {sql}");
        }
        for part in ["'Anna'", "'Cy'", "NULL", PLACEHOLDER] {
            assert!(sql.contains(part), "no {part} in {sql}");
        }

        // The statements Save runs are untouched.
        last(session.query(script(&session.statements("main", "t", &changes).unwrap())));
        let saved = last(session.query("select email, name, phone from t order by email".into()));
        let rows: Vec<Vec<_>> = (0..saved.rows()).map(|r| (0..3).map(|c| saved.get(r, c)).collect()).collect();
        assert_eq!(rows, [[Some("ana@old.com"), Some("Anna"), Some("555-9")], [Some("cy@new.com"), Some("Cy"), None]]);
        // Windows keeps a file that's still open.
        drop(session);
        let _ = std::fs::remove_file(&path);

        // Nothing masked: shown as it runs, and can be copied.
        let plain = ResultSet::new(rs.columns.clone(), vec![]);
        assert_eq!(hide_masked(&changes, &plain), (changes, false));
    }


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
