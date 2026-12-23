//! Exporting the grid's rows: the menu of formats, the table that SQL inserts
//! go into, and the file written in the background.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use yadbc_core::export::{self, Format};

use super::*;

/// The formats in the menu; `None` is SQL, which first asks for its table.
const FORMATS: [(&str, Option<Format>); 5] = [
    ("CSV", Some(Format::Csv)),
    ("JSON", Some(Format::Json)),
    ("SQL inserts…", None),
    ("Markdown", Some(Format::Markdown)),
    ("Excel", Some(Format::Excel)),
];

#[derive(Default)]
pub(super) struct Exports {
    under_way: Option<UnderWay>,
    /// Open while asking which table SQL inserts go into.
    pub(super) inserts: Option<Inserts>,
}

/// An export, from choosing its file on. Dropping it, as when its tab closes,
/// stops it, and no file is left behind.
struct UnderWay {
    stop: Arc<AtomicBool>,
    /// Past the dialog, so there's something to cancel.
    writing: bool,
    _task: Task<()>,
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Inserts {
    which: Which,
    table: Entity<InputState>,
    _subscription: Subscription,
}

/// The rows to export.
#[derive(Clone, PartialEq)]
enum Which {
    /// Those loaded once the export starts.
    All,
    /// Those selected when they were offered: a search going on in the background
    /// can still move the selection.
    Selected(Range<usize>),
}

/// Why an export can't start now.
fn waits(running: bool, writing: bool) -> Option<&'static str> {
    match () {
        // It would get the rows there are so far, with no word of the rest.
        _ if running => Some("Wait for the query to finish."),
        // Starting another would cancel it.
        _ if writing => Some("Another export is being written."),
        _ => None,
    }
}

/// The rows a selection reaches, by `range` or else the one selected. Only
/// those among the `loaded` ones: a row being added isn't in the database yet.
fn selected(selection: TableSelection, range: Option<&std::ops::RangeInclusive<usize>>, loaded: usize) -> Option<Range<usize>> {
    let rows = match (selection, range) {
        (TableSelection::Cell(..), Some(rows)) => *rows.start()..rows.end() + 1,
        _ => Grid::selected_row(selection).map(|r| r..r + 1)?,
    };
    let rows = rows.start..rows.end.min(loaded);
    (!rows.is_empty()).then_some(rows)
}

/// What exporting every row means here. `paged`: they're one page of a table;
/// `partial`: the query has, or had, more.
fn all_rows(rows: usize, paged: bool, partial: bool) -> String {
    let count = row_count(rows as u64);
    match () {
        _ if paged => format!("{count} on this page"),
        _ if partial => format!("{count} loaded"),
        _ if rows > 1 => format!("All {count}"),
        _ => count,
    }
}

/// What the inserts will hold: `count` rows, or the ones selected when the prompt
/// opened, by the numbers the inspector gives them; `before` are on earlier pages.
fn inserts_label(which: &Which, count: usize, before: usize) -> String {
    match which {
        Which::All => format!("Insert {} into", row_count(count as u64)),
        Which::Selected(rows) => {
            let (first, last) = (fmt_count((before + rows.start + 1) as u64), fmt_count((before + rows.end) as u64));
            if rows.len() == 1 { format!("Insert row {first} into") } else { format!("Insert rows {first} to {last} into") }
        }
    }
}

impl QueryView {
    fn rows_to_export(&self, which: &Which, cx: &App) -> Option<Range<usize>> {
        let rs = &self.table.read(cx).delegate().rs;
        match which {
            _ if rs.columns.is_empty() => None,
            Which::All => Some(0..rs.rows()),
            Which::Selected(rows) => (rows.end <= rs.rows()).then(|| rows.clone()),
        }
    }

    fn selected_rows(&self, cx: &App) -> Option<Range<usize>> {
        let table = self.table.read(cx);
        let grid = table.delegate();
        selected(table.selection(), grid.range.as_ref().map(|(rows, _)| rows), grid.rs.rows())
    }

    fn export_waits(&self) -> Option<&'static str> {
        waits(self.running(), self.export.under_way.as_ref().is_some_and(|e| e.writing))
    }

    /// The Export menu, or the button to cancel the export being written.
    pub(super) fn render_export(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(export) = self.export.under_way.as_ref().filter(|e| e.writing) {
            let stopping = export.stop.load(Ordering::Relaxed);
            let cancel = Button::new("cancel-export").xsmall().label("Cancel export").disabled(stopping);
            return Some(cancel.on_click(cx.listener(|this, _, _, cx| this.cancel_export(cx))).into_any_element());
        }
        if self.running() || self.table.read(cx).delegate().rs.columns.is_empty() {
            return None;
        }
        let view = cx.entity().downgrade();
        let button = Button::new("export").xsmall().ghost().label("Export").dropdown_caret(true);
        Some(button.dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, window, cx| match view.upgrade() {
            Some(this) => export_menu(menu, &this, window, cx),
            None => menu,
        }).into_any_element())
    }

    fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(export) = &self.export.under_way {
            export.stop.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    /// Asks which table the inserts go into: the browsed one, unless changed.
    fn ask_table(&mut self, which: Which, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.session.dialect();
        // Before the person types a name for nothing.
        if self.refuses(&which, &Format::Sql { dialect, into: String::new() }, cx) {
            return;
        }
        self.notice = None;
        let name = self.browsing.as_ref().map(|b| export::spell_table(&b.browse.schema, &b.browse.table, dialect)).unwrap_or_default();
        let hint = if dialect.schemas { "schema.table" } else { "table" };
        let table = cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(name));
        table.update(cx, |t, cx| t.focus(window, cx));
        let subscription = cx.subscribe_in(&table, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.export_inserts(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        self.export.inserts = Some(Inserts { which, table, _subscription: subscription });
        cx.notify();
    }

    fn close_inserts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.export.inserts = None;
        self.table.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn export_inserts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Inserts { which, table, .. }) = &self.export.inserts else { return };
        let (which, dialect) = (which.clone(), self.session.dialect());
        // The bar already says what's wrong with the name.
        let Ok(into) = export::table_name(&table.read(cx).value(), dialect) else { return };
        if self.export_waits().is_none() && self.rows_to_export(&which, cx).is_some() {
            self.close_inserts(window, cx);
            self.export(which, Format::Sql { dialect, into }, cx);
        }
    }

    /// Whether `format` can't hold the rows, saying so.
    fn refuses(&mut self, which: &Which, format: &Format, cx: &mut Context<Self>) -> bool {
        let Some(rows) = self.rows_to_export(which, cx) else { return true };
        let refusal = export::refusal(&self.table.read(cx).delegate().rs, rows, format);
        let refused = refusal.is_some();
        if let Some(why) = refusal {
            self.notice = Some(Err(format!("Nothing exported. {why}")));
            cx.notify();
        }
        refused
    }

    /// Writes the rows to a file the user picks, in the background.
    fn export(&mut self, which: Which, format: Format, cx: &mut Context<Self>) {
        if self.export_waits().is_some() || self.must_wait(cx) || self.refuses(&which, &format, cx) {
            return;
        }
        let Some(rows) = self.rows_to_export(&which, cx) else { return };
        let rs = self.table.read(cx).delegate().rs.clone();
        let hint = self.exec.export_hint().filter(|_| which == Which::All);
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let name: String = self.name.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
        let chosen = cx.prompt_for_new_path(&dir, Some(&format!("{name}.{}", format.extension())));
        let stop = Arc::<AtomicBool>::default();
        let stopped = stop.clone();
        let task = cx.spawn(async move |this, cx| {
            let path = match chosen.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| this.end_export(Some(Err(format!("Couldn't open the save dialog: {e}"))), cx));
                    return;
                }
                _ => {
                    let _ = this.update(cx, |this, cx| this.end_export(None, cx));
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(export) = &mut this.export.under_way {
                    export.writing = true;
                }
                this.notice = Some(Ok("Exporting…".into()));
                cx.notify();
            });
            let count = row_count(rows.len() as u64);
            let saved = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { export::save(&rs, rows, &format, &path, &stopped) }
                })
                .await;
            let notice = saved.map(|notes| match notes {
                None => "Export canceled. No file was written.".into(),
                Some(notes) => {
                    let done = format!("Exported {count} to {}.", path.display());
                    [done.as_str()].into_iter().chain(hint).chain(notes.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
                }
            });
            let _ = this.update(cx, |this, cx| this.end_export(Some(notice), cx));
        });
        self.export.under_way = Some(UnderWay { stop, writing: false, _task: task });
    }

    fn end_export(&mut self, notice: Option<Result<String, String>>, cx: &mut Context<Self>) {
        self.export.under_way = None;
        self.notice = notice.or(self.notice.take());
        cx.notify();
    }

    /// Which table the inserts go into, above the grid.
    pub(super) fn render_inserts(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Inserts { which, table, .. } = self.export.inserts.as_ref()?;
        let theme = cx.theme();
        let rows = self.rows_to_export(which, cx);
        let before = self.browsing.as_ref().map_or(0, |b| b.browse.page * Browse::PAGE_ROWS);
        let what = inserts_label(which, rows.as_ref().map_or(0, |r| r.len()), before);
        let typed = table.read(cx).value();
        let name = export::table_name(&typed, self.session.dialect());
        let waits = self.export_waits();
        let ready = name.is_ok() && rows.is_some() && waits.is_none();
        // As the file will have it: names are quoted, so case and spaces count.
        let (note, color) = match name {
            _ if waits.is_some() => (waits.unwrap_or_default().to_string(), theme.muted_foreground),
            Ok(name) => (name, theme.muted_foreground),
            Err(_) if typed.trim().is_empty() => (String::new(), theme.muted_foreground),
            Err(why) => (why, theme.danger),
        };
        Some(
            h_flex()
                .flex_wrap()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.close_inserts(window, cx);
                    }
                }))
                .child(div().flex_shrink_0().child(what))
                .child(div().w(px(260.)).child(Input::new(table).small().aria_label("Target table")))
                .child(div().id("insert-into").test_support().flex_1().min_w(px(280.)).truncate().font_family(theme.mono_font_family.clone()).text_color(color).child(note))
                .child(Button::new("cancel-inserts").small().ghost().label("Cancel").on_click(cx.listener(|this, _, window, cx| this.close_inserts(window, cx))))
                .child(
                    Button::new("export-inserts")
                        .small()
                        .primary()
                        .label("Export SQL")
                        .disabled(!ready)
                        .on_click(cx.listener(|this, _, window, cx| this.export_inserts(window, cx))),
                ),
        )
    }
}

/// Every row's formats, what they leave out, then the selected rows' formats.
fn export_menu(menu: PopupMenu, view: &Entity<QueryView>, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let this = view.read(cx);
    let grid = this.table.read(cx).delegate();
    let hint = this.exec.export_hint();
    let unsaved = !grid.changes.is_empty();
    let mut menu = menu.label(all_rows(grid.rs.rows(), this.browsing.is_some(), hint.is_some()));
    let selected = this.selected_rows(cx);
    for note in hint.into_iter().chain(unsaved.then_some("Unsaved edits aren't included.")) {
        menu = menu.label(note);
    }
    menu = formats(menu, view, &Which::All);
    let Some(selected) = selected else { return menu };
    let label = if selected.len() == 1 { "Selected row".to_string() } else { format!("{} selected rows", fmt_count(selected.len() as u64)) };
    let (view, which) = (view.clone(), Which::Selected(selected));
    menu.separator().submenu(label, window, cx, move |menu, _, _| formats(menu, &view, &which))
}

fn formats(menu: PopupMenu, view: &Entity<QueryView>, which: &Which) -> PopupMenu {
    FORMATS.into_iter().fold(menu, |menu, (label, format)| {
        let (view, which) = (view.clone(), which.clone());
        menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
            view.update(cx, |this, cx| match &format {
                Some(format) => this.export(which.clone(), format.clone(), cx),
                None => this.ask_table(which.clone(), window, cx),
            })
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::{Arc, AtomicBool, Ordering, TableSelection, Task, UnderWay, Which, all_rows, inserts_label, selected, waits};

    #[test]
    fn selected_rows_are_those_in_the_database() {
        let cell = TableSelection::Cell(3, 1);
        assert_eq!(selected(cell, Some(&(1..=3)), 10), Some(1..4));
        assert_eq!(selected(cell, None, 10), Some(3..4));
        assert_eq!(selected(TableSelection::Row(0), None, 10), Some(0..1));
        assert_eq!(selected(cell, Some(&(1..=3)), 3), Some(1..3), "the last one is being added");
        assert_eq!(selected(cell, None, 3), None);
        assert_eq!(selected(TableSelection::Column(1), None, 10), None);
        assert_eq!(selected(TableSelection::None, None, 10), None);
    }

    #[test]
    fn says_which_rows_all_of_them_are() {
        assert_eq!(all_rows(1200, false, false), "All 1,200 rows");
        assert_eq!(all_rows(1, false, false), "1 row");
        assert_eq!(all_rows(50_000, false, true), "50,000 rows loaded");
        assert_eq!(all_rows(1000, true, false), "1,000 rows on this page");
    }

    #[test]
    fn the_prompt_names_the_rows_it_will_insert() {
        assert_eq!(inserts_label(&Which::All, 1200, 0), "Insert 1,200 rows into");
        assert_eq!(inserts_label(&Which::Selected(0..1), 1, 0), "Insert row 1 into");
        assert_eq!(inserts_label(&Which::Selected(2..5), 3, 1000), "Insert rows 1,003 to 1,005 into");
    }

    #[test]
    fn an_export_waits_for_the_query_and_the_export_before_it() {
        assert_eq!(waits(false, false), None);
        assert!(waits(true, false).unwrap().contains("query"));
        assert!(waits(false, true).unwrap().contains("export"));
    }

    #[test]
    fn dropping_an_export_stops_it() {
        let stop = Arc::<AtomicBool>::default();
        drop(UnderWay { stop: stop.clone(), writing: true, _task: Task::ready(()) });
        assert!(stop.load(Ordering::Relaxed));
    }
}
