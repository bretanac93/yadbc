//! Asking before something runs: what waits, and what the person sees of it.

use gpui_kit::component::input::EditorState;
use yadbc_core::connections::{Confirm, Connection};
use yadbc_sql::caution::{Caution, caution};

use super::*;
use crate::proposals::Approved;

/// What the connection asks about, its name to show when it does, and its time limit.
#[derive(Clone)]
pub struct Safety {
    connection: SharedString,
    confirm: Confirm,
    /// How long a run may wait for the database.
    pub(super) timeout: Option<Duration>,
}

impl Safety {
    /// `None` is a connection that isn't saved, as from the command line.
    pub fn new(saved: Option<&Connection>) -> Self {
        Self {
            connection: saved.map_or("this connection".into(), |c| c.name.clone().into()),
            confirm: saved.map(|c| c.confirm).unwrap_or_default(),
            timeout: saved.and_then(|c| c.timeout).map(|s| Duration::from_secs(s.get().into())),
        }
    }
}

/// What runs once confirmed.
pub(super) enum Act {
    Run(Run),
    /// A proposal the person approved. Dropping the question drops the approval,
    /// which notes that it didn't run.
    Approved(Box<Approved>),
    /// The staged edits, which are read again when it's confirmed.
    Save {
        table: String,
        rows: usize,
        /// What to show instead of the SQL, if it has masked values.
        shown: Option<String>,
    },
    Import(Import),
    Explain,
}

/// A CSV file's rows, ready to insert.
pub(super) struct Import {
    pub table: String,
    pub path: PathBuf,
    pub rows: usize,
    pub statements: Vec<String>,
    /// The first statement as shown, if some values are masked.
    pub shown: Option<String>,
    /// The transaction open when the file was chosen, which it must still join.
    pub within: yadbc_core::Transaction,
}

/// How much of an import's SQL is shown. Every statement is an insert into the
/// same table, so the start says it all.
const PREVIEW: usize = 20_000;

impl Import {
    pub(super) fn preview(&self) -> String {
        let first = self.shown.as_ref().or(self.statements.first()).map_or("", String::as_str);
        let shown = &first[..first.floor_char_boundary(PREVIEW)];
        let others: usize = self.statements.iter().skip(1).map(String::len).sum();
        match first.len() - shown.len() + others {
            0 => shown.to_string(),
            rest => format!("{shown}\n-- … and {} more bytes of rows like these", fmt_count(rest)),
        }
    }
}

/// Something waiting to be confirmed.
pub(super) struct Pending {
    act: Act,
    /// As it's sent.
    sql: String,
    /// The starts of the statements that would change every row of a table.
    unfiltered: Vec<String>,
    /// The SQL and where it runs, on a connection that asks about every write.
    details: Option<Details>,
}

struct Details {
    editor: Entity<EditorState>,
    /// The database, once known; it can't be confirmed before.
    database: Load<Option<String>>,
}

/// The question over the SQL: "Run on prod · shop?".
fn question(act: &Act, connection: &str, database: Option<&str>) -> String {
    let place = database.map_or(connection.to_string(), |d| format!("{connection} · {d}"));
    match act {
        Act::Run(_) | Act::Approved(_) => format!("Run on {place}?"),
        Act::Save { table, rows, .. } => format!("Save {} to {table} on {place}?", counted(*rows)),
        Act::Import(i) => {
            let file = i.path.file_name().unwrap_or_default().to_string_lossy();
            let statements = match i.statements.len() {
                1 => "1 statement".to_string(),
                n => format!("{} statements", fmt_count(n)),
            };
            format!("Import {} from {file} into {} on {place}, in {statements}?", counted(i.rows), i.table)
        }
        Act::Explain => format!("Explain on {place}?"),
    }
}

fn counted(rows: usize) -> String {
    format!("{} {}", fmt_count(rows), if rows == 1 { "row" } else { "rows" })
}

/// Why the statements starting with `unfiltered` deserve a second look.
fn warning(unfiltered: &[String]) -> Option<String> {
    let what = unfiltered.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ");
    (!unfiltered.is_empty()).then(|| format!("{what} has no `where`: it changes every row."))
}

impl Act {
    /// What's shown in place of the SQL that runs, when that has masked values.
    fn shown(&self) -> Option<&String> {
        match self {
            Act::Save { shown, .. } | Act::Import(Import { shown, .. }) => shown.as_ref(),
            Act::Run(_) | Act::Approved(_) | Act::Explain => None,
        }
    }
}

impl QueryView {
    /// Whether everything that writes waits for a confirmation. A read-only
    /// connection refuses it anyway.
    pub(super) fn asks_about_writes(&self) -> bool {
        self.safety.confirm == Confirm::Writes && !self.session.is_read_only()
    }

    /// Why `sql` has to be confirmed, if it does.
    pub(super) fn caution(&self, sql: &str) -> Option<Caution> {
        (!self.session.is_read_only()).then(|| caution(self.safety.confirm, sql, self.session.dialect())).flatten()
    }

    /// Shows what `act` would do and waits. The focus stays where it is, so a
    /// key pressed too many times can't confirm.
    pub(super) fn ask(&mut self, act: Act, sql: String, unfiltered: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let shown = match &act {
            Act::Save { shown: Some(shown), .. } => shown.clone(),
            _ => sql.clone(),
        };
        let details = self.asks_about_writes().then(|| {
            let editor = cx.new(|cx| EditorState::new(window, cx).language("sql").soft_wrap(true).default_value(shown));
            let session = self.session.clone();
            let database = Load::Loading(cx.spawn(async move |this, cx| {
                let database = session.current_database().await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(details) = this.confirm.as_mut().and_then(|p| p.details.as_mut()) {
                        details.database = Load::Ready(database);
                    }
                    cx.notify();
                });
            }));
            Details { editor, database }
        });
        self.confirm = Some(Pending { act, sql, unfiltered, details });
        cx.notify();
    }

    fn go_ahead(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Pending { act, sql, .. }) = self.confirm.take() else { return };
        self.focus_after(&act, window, cx);
        match act {
            Act::Run(what) => self.run_confirmed(what, Some(&sql), window, cx),
            Act::Approved(approved) => self.send_approved(*approved, window, cx),
            Act::Save { .. } => self.save_confirmed(Some(&sql), window, cx),
            Act::Import(import) => self.import(import, window, cx),
            Act::Explain => self.explain_confirmed(Some(&sql), window, cx),
        }
    }

    /// Drops what's waiting, without running it.
    pub(super) fn dismiss_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.confirm.take() else { return };
        self.focus_after(&pending.act, window, cx);
        cx.notify();
    }

    /// The buttons go away with the question: puts the focus back where it's from.
    fn focus_after(&self, act: &Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::Run(Run::Editor { .. }) | Act::Approved(_) | Act::Explain => self.focus_editor(window, cx),
            _ if let Some(review) = self.reviewing() => review.editor.update(cx, |e, cx| e.focus(window, cx)),
            _ => self.table.focus_handle(cx).focus(window, cx),
        }
    }

    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Pending { act, unfiltered, details, .. } = self.confirm.as_ref()?;
        let connection = &self.safety.connection;
        let database = details.as_ref().map(|d| &d.database);
        let ready = !matches!(database, Some(Load::Idle | Load::Loading(_) | Load::Ready(Err(_))));
        let failed = match database {
            Some(Load::Ready(Err(e))) => Some(format!("Couldn't check which database this runs on: {e}")),
            _ => None,
        };
        let title = details.as_ref().map(|d| question(act, connection, d.database.loaded().and_then(|d| d.as_deref())));
        let go = match (act, details) {
            (_, None) => "Run anyway".to_string(),
            (Act::Run(_) | Act::Approved(_), _) => format!("Run on {connection}"),
            (Act::Save { .. }, _) => format!("Save to {connection}"),
            (Act::Explain, _) => format!("Explain on {connection}"),
            (Act::Import(_), _) => format!("Import into {connection}"),
        };
        let text = v_flex()
            .flex_1()
            .min_w(px(200.))
            .children(title.map(|t| div().id("confirm-title").test_support().font_weight(FontWeight::MEDIUM).child(t)))
            .when(act.shown().is_some(), |text| text.child(div().id("confirm-hidden").test_support().child("Masked values are hidden. The real ones are used.")))
            .children(warning(unfiltered).map(|w| div().child(w)))
            .when(matches!(act, Act::Explain), |text| {
                text.child("The database may run the statement to measure it, and then rolls it back. Sequences, and anything outside the database, stay changed.")
            })
            .children(failed.map(|e| div().text_color(cx.theme().danger).child(e)));
        Some(
            v_flex()
                .flex_shrink_0()
                .border_b_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().warning.opacity(0.15))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .child(text)
                        .child(Button::new("cancel-run").small().ghost().label("Cancel").on_click(cx.listener(|this, _, window, cx| this.dismiss_confirm(window, cx))))
                        .child(
                            Button::new("run-anyway")
                                .small()
                                .danger()
                                .label(go)
                                .disabled(!ready)
                                .on_click(cx.listener(|this, _, window, cx| this.go_ahead(window, cx))),
                        ),
                )
                .children(details.as_ref().map(|d| {
                    div()
                        .h(px(120.))
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(crate::fonts::editor(&d.editor, cx).bordered(false).readonly(true).aria_label("SQL to confirm").size_full())
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    // Not super::*: gpui's own `test` macro would replace the standard one.
    use super::{Act, Import, PREVIEW, Run, question, warning};

    fn import(statements: &[&str]) -> Import {
        Import { table: "users".into(), path: "x.csv".into(), rows: 1200, statements: statements.iter().map(|s| s.to_string()).collect(), shown: None, within: Default::default() }
    }

    #[test]
    fn the_question_names_the_place() {
        let run = Act::Run(Run::Editor { current: true });
        assert_eq!(question(&run, "prod", Some("shop")), "Run on prod · shop?");
        assert_eq!(question(&run, "prod", None), "Run on prod?");
        assert_eq!(question(&Act::Import(import(&["a", "b", "c"])), "prod", Some("shop")), "Import 1,200 rows from x.csv into users on prod · shop, in 3 statements?");
        assert_eq!(question(&Act::Save { table: "users".into(), rows: 1, shown: None }, "prod", Some("shop")), "Save 1 row to users on prod · shop?");
        assert_eq!(warning(&[]), None);
        assert!(warning(&["delete from t".into(), "update u".into()]).unwrap().starts_with("`delete from t`, `update u` has"));
    }

    #[test]
    fn a_long_import_says_what_it_leaves_out() {
        assert_eq!(import(&["insert 1"]).preview(), "insert 1");
        let masked = Import { shown: Some("insert ••••••".into()), ..import(&["insert secret", "insert 2"]) }.preview();
        assert_eq!(masked, "insert ••••••\n-- … and 8 more bytes of rows like these");
        let long = "é".repeat(PREVIEW);
        let preview = import(&[&long, "insert 2"]).preview();
        assert!(preview.starts_with("éé") && preview.len() < PREVIEW + 100, "{}", preview.len());
        assert!(preview.ends_with("20,008 more bytes of rows like these"), "{}", &preview[PREVIEW..]);
    }
}
