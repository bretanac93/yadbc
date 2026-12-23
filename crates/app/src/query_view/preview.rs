//! The row inspector: Shift+Enter in the grid shows the selected row beside it,
//! one field under the other, with long values and JSON to expand.
//!
//! It holds no row of its own: each field on screen is read from the grid as it's
//! drawn, so staged edits show at once. Only expanded values are copied, into
//! their editors.

use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::scroll::ScrollableElement as _;

use super::*;

/// A value longer than this is cut to one line until it's expanded.
const LINE: usize = 60;

/// An expanded value is as tall as its text, up to this many lines; then it scrolls.
const MAX_LINES: usize = 20;

/// How much indenting may add to a JSON text, besides four times its length:
/// each level adds to every line in it, so 10 MB of nested lists could take gigabytes.
const INDENTS: usize = 1 << 20;

pub(super) struct Inspector {
    focus: FocusHandle,
    search: Entity<InputState>,
    list: ListState,
    /// The names of the result's columns, to notice another result.
    columns: Vec<String>,
    /// The result's columns listed: those the search finds.
    fields: Vec<usize>,
    /// The result's column selected in the grid.
    selected: Option<usize>,
    /// By the result's column, so a field stays expanded from row to row.
    expanded: BTreeMap<usize, Expanded>,
    _subscriptions: [Subscription; 3],
}

struct Expanded {
    editor: Entity<EditorState>,
    /// The value in the editor, before formatting.
    text: String,
    lines: usize,
}

/// The columns whose name contains `search`, in any case.
fn matching(columns: &[String], search: &str) -> Vec<usize> {
    let search = search.trim().to_lowercase();
    (0..columns.len()).filter(|&c| columns[c].to_lowercase().contains(&search)).collect()
}

/// What stands for a value with no text to show, told apart from a text that
/// reads the same by its style.
fn marker(value: Option<Option<&str>>) -> Option<&'static str> {
    match value {
        None => Some("DEFAULT"),
        Some(None) => Some("NULL"),
        Some(Some("")) => Some("Empty"),
        Some(Some(_)) => None,
    }
}

/// Whether one line doesn't show all of `s`, or shows it less well. Runs for each
/// field on screen in every frame, so only a short text is read as JSON.
fn expands(s: &str) -> bool {
    s.len() > LINE || s.contains(|c: char| c.is_whitespace() && c != ' ') || pretty_json(s).is_some()
}

/// The start of `s`, on one line.
fn one_line(s: &str) -> String {
    s.chars().take(4 * LINE).map(|c| if c.is_whitespace() { ' ' } else { c }).collect()
}

/// About how many lines `text` takes, up to [`MAX_LINES`].
fn line_count(text: &str) -> usize {
    text.lines().take(MAX_LINES).map(|l| 1 + l.chars().take(MAX_LINES * LINE).count() / LINE).sum::<usize>().clamp(1, MAX_LINES)
}

/// Whether `s` is JSON. Its numbers may be ones an `f64` can't hold, which
/// databases can, so it isn't parsed into values.
fn is_json(s: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(s).is_ok()
}

/// `value` as JSON. A string, unless the column's type says it's something else
/// and it reads as that.
fn json_value(value: &str, data_type: Option<&str>) -> String {
    let data_type = data_type.unwrap_or_default().to_lowercase();
    let name = data_type.split('(').next().unwrap_or_default().trim_end_matches(" unsigned").trim();
    // Around a typed number a space means nothing.
    let trimmed = value.trim();
    let as_is = match name {
        "smallint" | "integer" | "int" | "bigint" | "tinyint" | "mediumint" | "int2" | "int4" | "int8" | "numeric" | "decimal" | "real" | "float"
        | "float4" | "float8" | "double" | "double precision" => trimmed.starts_with(|c: char| c == '-' || c.is_ascii_digit()) && is_json(trimmed),
        "json" | "jsonb" => is_json(value),
        // Postgres sends `t` and `f`; SQLite keeps 1 and 0.
        "bool" | "boolean" => match value {
            "t" | "true" | "1" => return "true".into(),
            "f" | "false" | "0" => return "false".into(),
            _ => false,
        },
        _ => false,
    };
    // Its own digits: a parsed number could lose some.
    if as_is { trimmed.into() } else { serde_json::Value::from(value).to_string() }
}

/// A row as a JSON object, from each field's name, type and value. A new row's
/// untouched fields are left out: what they'll hold isn't known. A name that
/// comes again gets a number, or a reader would drop one of the two.
fn row_json<'a>(fields: impl Iterator<Item = (&'a str, Option<&'a str>, Option<Option<&'a str>>)>) -> String {
    let fields: Vec<_> = fields.collect();
    let keys = yadbc_core::export::unique(&fields.iter().map(|f| f.0).collect::<Vec<_>>());
    let mut out = vec![];
    for (key, (_, data_type, value)) in keys.into_iter().zip(fields) {
        if let Some(value) = value {
            let value = value.map_or("null".into(), |v| json_value(v, data_type));
            out.push(format!("{}:{value}", serde_json::Value::from(key)));
        }
    }
    let object = format!("{{{}}}", out.join(","));
    pretty_json(&object).unwrap_or(object)
}

/// `s` indented two spaces a level, if it is a JSON object or array and that
/// doesn't make it far longer; `None` otherwise. Re-indents the text instead of re-serializing it, so keys keep
/// their order and numbers their digits.
pub(super) fn pretty_json(s: &str) -> Option<String> {
    let s = s.trim();
    if !(s.starts_with('{') || s.starts_with('[')) || !is_json(s) {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 2);
    let mut depth = 0usize;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    let (mut in_string, mut escaped) = (false, false);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if out.len() > INDENTS + 4 * s.len() {
            return None;
        }
        if in_string {
            out.push(c);
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                // `{}` and `[]` stay on one line.
                if let Some(close) = chars.next_if(|&n| n == if c == '{' { '}' } else { ']' }) {
                    out.push(close);
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    Some(out)
}

/// What `selection` inspects: its row, and the result's column if it's a cell.
/// Nothing once either is gone: a selection outlives the result it was made in.
fn inspected(selection: TableSelection, grid: &Grid) -> Option<(usize, Option<usize>)> {
    let (row, col) = match selection {
        TableSelection::Row(row) => (row, None),
        TableSelection::Cell(row, place) => (row, Some(grid.columns.at(place)?)),
        _ => return None,
    };
    (row < grid.rs.rows() + grid.changes.added.len()).then_some((row, col))
}

/// Row `row` as JSON, by the types that came with it: the sidebar's may have
/// changed since.
fn grid_row_json(grid: &Grid, row: usize) -> String {
    row_json(grid.rs.columns.iter().enumerate().map(|(c, name)| (name.as_str(), grid.rs.data_type(c), grid.value(row, c))))
}

impl QueryView {
    /// Shift+Enter in the grid: opens the inspector, or closes it.
    pub(super) fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            return cx.notify();
        }
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find field"));
        let find = cx.subscribe_in(&search, window, |this, search, event, _, cx| {
            let Some(inspector) = &mut this.preview else { return };
            if matches!(event, InputEvent::Change) {
                inspector.fields = matching(&inspector.columns, &search.read(cx).value());
                inspector.list.reset(inspector.fields.len());
                cx.notify();
            }
        });
        // The table notifies when the selection moves or rows arrive, but not when
        // it's refreshed for another result or discarded edits; this view does then.
        let selection = cx.observe(&self.table, |_, _, cx| cx.notify());
        let follow = cx.observe_in(&cx.entity(), window, |this, _, window, cx| this.sync_inspector(window, cx));
        self.preview = Some(Inspector {
            focus: cx.focus_handle(),
            search,
            list: ListState::new(0, ListAlignment::Top, px(200.)),
            columns: vec![],
            fields: vec![],
            selected: None,
            expanded: BTreeMap::new(),
            _subscriptions: [find, selection, follow],
        });
        self.sync_inspector(window, cx);
        // The cell it was opened on, in full.
        if let Some(col) = self.preview.as_ref().and_then(|i| i.selected) {
            self.toggle_field(col, window, cx);
        }
        cx.notify();
    }

    /// Brings the open inspector up to date with the grid. Runs whenever this view
    /// notifies, so it mustn't itself.
    fn sync_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inspector) = &mut self.preview else { return };
        let table = self.table.read(cx);
        let grid = table.delegate();
        // None while a query starts: most likely the same columns are on their way.
        if !grid.rs.columns.is_empty() && inspector.columns != grid.rs.columns {
            inspector.columns = grid.rs.columns.clone();
            inspector.fields = matching(&inspector.columns, &inspector.search.read(cx).value());
            inspector.list.reset(inspector.fields.len());
            inspector.expanded.clear();
            inspector.selected = None;
        }
        let at = inspected(table.selection(), grid);
        let selected = at.and_then(|(_, col)| col);
        if selected != inspector.selected {
            inspector.selected = selected;
            if let Some(ix) = selected.and_then(|col| inspector.fields.iter().position(|&c| c == col)) {
                let view = inspector.list.viewport_bounds();
                let in_view = inspector.list.bounds_for_item(ix).is_some_and(|b| b.top() >= view.top() && b.bottom() <= view.bottom());
                if !in_view {
                    inspector.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
                }
            }
        }
        let Some((row, _)) = at else { return };
        let mut changed = vec![];
        for (&col, expanded) in &mut inspector.expanded {
            if let Some(Some(value)) = grid.value(row, col)
                && value != expanded.text
            {
                expanded.text = value.to_string();
                let json = pretty_json(value);
                let language = if json.is_some() { "json" } else { "text" };
                let shown = json.unwrap_or_else(|| value.to_string());
                expanded.lines = line_count(&shown);
                changed.push((expanded.editor.clone(), shown, language));
            }
        }
        for (editor, shown, language) in changed {
            editor.update(cx, |e, cx| {
                e.set_highlighter(language, cx);
                e.set_value(shown, window, cx);
            });
        }
    }

    /// Expands the field of the result's column `col`, or collapses it.
    fn toggle_field(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inspector) = &mut self.preview else { return };
        if inspector.expanded.remove(&col).is_none() {
            let editor = cx.new(|cx| EditorState::new(window, cx).language("text").line_number(false));
            inspector.expanded.insert(col, Expanded { editor, text: String::new(), lines: 1 });
            self.sync_inspector(window, cx);
        }
        cx.notify();
    }

    /// The row inspected: the grid's selected one.
    fn inspected_row(&self, cx: &App) -> Option<usize> {
        let table = self.table.read(cx);
        inspected(table.selection(), table.delegate()).map(|(row, _)| row)
    }

    /// The type of the result's column `col`: in a browsed table as the sidebar has
    /// it, with its length and the database's own types, else as the driver told.
    fn field_type<'a>(&'a self, col: usize, cx: &'a App) -> Option<&'a str> {
        let rs = &self.table.read(cx).delegate().rs;
        let known = || {
            let b = self.browsing.as_ref()?;
            let schemas = self.sidebar.read(cx).schemas.as_ref()?.as_ref().ok()?;
            let table = yadbc_core::schema::find(schemas, &b.browse.schema, &b.browse.table)?;
            Some(table.columns.iter().find(|c| c.name == rs.columns[col])?.data_type.as_str())
        };
        known().or_else(|| rs.data_type(col)).filter(|t| !t.is_empty())
    }

    fn inspected_json(&self, cx: &App) -> String {
        self.inspected_row(cx).map(|row| grid_row_json(self.table.read(cx).delegate(), row)).unwrap_or_default()
    }

    /// Selects the row `by` rows further in the grid, which the inspector follows.
    fn step_row(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(row) = self.inspected_row(cx) else { return };
        self.table.update(cx, |t, cx| {
            let grid = t.delegate();
            let last = (grid.rs.rows() + grid.changes.added.len()).saturating_sub(1);
            let to = row.saturating_add_signed(by).min(last);
            match t.selection() {
                TableSelection::Cell(_, place) => t.set_selected_cell(to, place, cx),
                _ => t.set_selected_row(to, cx),
            }
            t.scroll_to_row(to, cx);
        });
    }

    fn focus_grid(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.table.focus_handle(cx).focus(window, cx);
    }

    /// Goes back to the grid if the focus is in the inspector; true if it was.
    pub(super) fn leave_inspector(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let inside = self.preview.as_ref().is_some_and(|i| i.focus.contains_focused(window, cx));
        if inside {
            self.focus_grid(window, cx);
        }
        inside
    }

    /// The grid, with the inspector beside it while it's open.
    pub(super) fn with_preview(&self, grid: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let Some(inspector) = &self.preview else { return grid };
        h_resizable("grid-preview")
            // Clipped: the table is otherwise as wide as its columns and runs under the inspector.
            .child(resizable_panel().child(v_flex().size_full().min_w_0().overflow_hidden().child(grid)))
            .child(
                resizable_panel()
                    .size(px(460.))
                    .size_range(px(200.)..px(2000.))
                    .child(self.render_inspector(inspector, cx)),
            )
            .into_any_element()
    }

    fn render_inspector(&self, inspector: &Inspector, cx: &mut Context<Self>) -> AnyElement {
        let row = self.inspected_row(cx);
        let grid = self.table.read(cx).delegate();
        let rows = grid.rs.rows() + grid.changes.added.len();
        // Counted as the pager does, from the table's first page.
        let before = self.browsing.as_ref().map_or(0, |b| b.browse.page * Browse::PAGE_ROWS);
        let title = match row {
            None => "No row selected".to_string(),
            Some(row) if row >= grid.rs.rows() => "New row".into(),
            Some(row) => format!("Row {}", fmt_count((before + row + 1) as u64)),
        };
        let deleted = row.is_some_and(|r| grid.changes.deleted.contains(&r));
        let view = cx.entity().downgrade();
        let muted = cx.theme().muted_foreground;
        let header = h_flex()
            .gap_1()
            .px_2()
            .h(px(30.))
            .flex_shrink_0()
            .child(div().min_w_0().truncate().child(title))
            .when(deleted, |bar| bar.child(div().text_xs().text_color(cx.theme().danger).child("Deleted")))
            .child(div().flex_1())
            .child(
                Button::new("previous-row")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronUp)
                    .accessibility_label("Previous row")
                    .tooltip("Previous row")
                    .disabled(row.is_none_or(|r| r == 0))
                    .on_click(cx.listener(|this, _, _, cx| this.step_row(-1, cx))),
            )
            .child(
                Button::new("next-row")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronDown)
                    .accessibility_label("Next row")
                    .tooltip("Next row")
                    .disabled(row.is_none_or(|r| r + 1 >= rows))
                    .on_click(cx.listener(|this, _, _, cx| this.step_row(1, cx))),
            )
            .when(row.is_some(), |bar| {
                bar.child(
                    Clipboard::new("copy-row")
                        .accessibility_label("Copy row as JSON")
                        .tooltip("Copy row as JSON")
                        .value_fn(move |_, cx| view.upgrade().map(|v| v.read(cx).inspected_json(cx)).unwrap_or_default().into()),
                )
            })
            .child(
                Button::new("close-inspector")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label("Close row inspector")
                    .tooltip("Close (Shift+Enter in the grid)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.preview = None;
                        this.focus_grid(window, cx);
                        cx.notify();
                    })),
            );
        let search = inspector.search.clone();
        let body = match row {
            None => div().p_3().text_color(muted).child("Select a row to inspect it.").into_any_element(),
            Some(_) if inspector.fields.is_empty() => div().p_3().text_color(muted).child("No matching fields.").into_any_element(),
            Some(_) => div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(list(inspector.list.clone(), cx.processor(|this, ix, _, cx| this.render_field(ix, cx))).size_full())
                .vertical_scrollbar(&inspector.list)
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .track_focus(&inspector.focus)
            // Before the search box: the arrows change the row while a field is searched for.
            .capture_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                let searching = search.focus_handle(cx).is_focused(window);
                match ev.keystroke.key.as_str() {
                    "up" if searching => this.step_row(-1, cx),
                    "down" if searching => this.step_row(1, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(header)
            .child(div().px_2().pb_1().child(Input::new(&inspector.search).small().cleanable(true).aria_label("Find field")))
            .child(body)
            .into_any_element()
    }

    /// Field `ix` of those listed: its name and type over its value.
    fn render_field(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let (Some(inspector), Some(row)) = (&self.preview, self.inspected_row(cx)) else { return div().into_any_element() };
        let grid = self.table.read(cx).delegate();
        // A frame may still list the columns of the result before.
        let Some(&col) = inspector.fields.get(ix).filter(|&&c| c < grid.rs.columns.len()) else { return div().into_any_element() };
        let theme = cx.theme();
        let name = grid.rs.columns[col].clone();
        // Two columns can have one name, and their buttons still need to differ.
        let title = columns::title(&grid.rs.columns, col);
        let value = grid.value(row, col);
        let masked = grid.rs.is_masked(col);
        let text = value.flatten().filter(|_| !masked);
        let expands = text.is_some_and(expands);
        let expanded = inspector.expanded.get(&col).filter(|_| expands);
        let new_row = row >= grid.rs.rows();
        let edited = grid.changes.edits.contains_key(&(row, col)) || (new_row && value.is_some());
        let (family, size) = crate::fonts::table_font(cx);
        let shown = match (marker(value), expanded) {
            (Some(marker), _) => div().italic().text_color(theme.muted_foreground).child(marker).into_any_element(),
            (None, Some(e)) => {
                let height = px((e.lines as f32 * size * 1.6).ceil() + 12.);
                Editor::new(&e.editor)
                    .bordered(false)
                    .readonly(true)
                    .font_family(family.clone())
                    .text_size(px(size))
                    .aria_label(format!("Value of {title}"))
                    .h(height)
                    .into_any_element()
            }
            (None, None) => {
                let line = one_line(value.flatten().unwrap_or_default());
                div().when(masked, |d| d.text_color(theme.muted_foreground)).when(expands, |d| d.truncate()).child(line).into_any_element()
            }
        };
        let view = cx.entity().downgrade();
        v_flex()
            .id(("field", col))
            .w_full()
            .pl_2()
            // Room for the scrollbar beside the buttons.
            .pr_4()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .when(inspector.selected == Some(col), |d| d.bg(theme.list_active))
            .when(edited, |d| d.bg(if new_row { theme.success } else { theme.warning }.opacity(0.18)))
            .child(
                h_flex()
                    .gap_2()
                    .min_h(px(22.))
                    .text_xs()
                    .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(name.clone()))
                    .children(self.field_type(col, cx).map(|t| div().min_w_0().truncate().text_color(theme.muted_foreground).child(t.to_string())))
                    .child(div().flex_1())
                    .when(expands, |bar| {
                        let (icon, verb) = if expanded.is_some() { (IconName::ChevronDown, "Collapse") } else { (IconName::ChevronRight, "Expand") };
                        bar.child(
                            Button::new(("expand-field", col))
                                .xsmall()
                                .ghost()
                                .icon(icon)
                                .accessibility_label(format!("{verb} {title}"))
                                .tooltip(verb)
                                .on_click(cx.listener(move |this, _, window, cx| this.toggle_field(col, window, cx))),
                        )
                    })
                    .when(text.is_some(), |bar| {
                        bar.child(
                            Clipboard::new(("copy-field", col)).accessibility_label(format!("Copy {title}")).tooltip("Copy value").value_fn(move |_, cx| {
                                let Some(view) = view.upgrade() else { return "".into() };
                                let view = view.read(cx);
                                let row = view.inspected_row(cx);
                                let grid = view.table.read(cx).delegate();
                                row.and_then(|row| grid.value(row, col).flatten()).unwrap_or_default().to_string().into()
                            }),
                        )
                    }),
            )
            .child(div().w_full().min_w_0().font_family(family).text_size(px(size)).child(shown))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::component::table::TableSelection;
    use yadbc_core::{Chunk, ResultSet};

    use super::{Columns, Grid, INDENTS, LINE, MAX_LINES, expands, grid_row_json, inspected, json_value, line_count, marker, matching, one_line, pretty_json, row_json};

    #[test]
    fn missing_values_and_texts_that_read_alike_differ() {
        assert_eq!([marker(None), marker(Some(None)), marker(Some(Some("")))], [Some("DEFAULT"), Some("NULL"), Some("Empty")]);
        assert_eq!([marker(Some(Some("NULL"))), marker(Some(Some(" ")))], [None, None]);
    }

    #[test]
    fn finds_fields_by_part_of_their_name() {
        let columns = ["id".into(), "Billing_City".into(), "city".into()];
        assert_eq!(matching(&columns, " CITY "), [1, 2]);
        assert_eq!(matching(&columns, ""), [0, 1, 2]);
        assert!(matching(&columns, "zip").is_empty());
    }

    #[test]
    fn long_texts_and_json_expand() {
        for s in ["a\nb", r#"{"a":1}"#, "[]", &"x".repeat(LINE + 1)] {
            assert!(expands(s), "{s}");
        }
        for s in ["", "plain", "{not json", "42", &"x".repeat(LINE)] {
            assert!(!expands(s), "{s}");
        }
        assert_eq!(one_line("a\n\tb"), "a  b");
        assert_eq!(one_line(&"é".repeat(100_000)).chars().count(), 4 * LINE);
        assert_eq!(line_count("a\nb\nc"), 3);
        assert_eq!(line_count(&"x".repeat(2 * LINE + 1)), 3, "it wraps");
        assert_eq!([line_count(""), line_count(&"a\n".repeat(1000))], [1, MAX_LINES]);
    }

    #[test]
    fn json_values_follow_a_known_type_only() {
        assert_eq!(json_value("42", None), r#""42""#, "not a guess");
        assert_eq!(json_value("42", Some("varchar(9)")), r#""42""#);
        for (value, t) in [("12345678901234567890.10", "numeric(30,2)"), ("7", "bigint unsigned"), ("1.5", "REAL"), ("[1, 2]", "jsonb")] {
            assert_eq!(json_value(value, Some(t)), value);
        }
        assert_eq!(["t", "0", "2"].map(|v| json_value(v, Some("boolean"))), ["true", "false", "\"2\""]);
        assert_eq!(json_value(" 42 ", Some("int4")), "42", "typed with spaces");
        assert_eq!(json_value(" 42", Some("text")), r#"" 42""#);
        // A type the value doesn't keep to: SQLite allows it, and Postgres has NaN.
        for (value, t) in [("NaN", "numeric"), ("007", "INTEGER"), ("{1,2}", "integer[]"), ("{1,2}", "numeric(10,2)[]"), ("{oops", "json")] {
            assert_eq!(json_value(value, Some(t)), format!("{value:?}"));
        }
    }

    #[test]
    fn numbers_past_an_f64_stay_numbers() {
        for (value, t) in [("1e400", "numeric"), ("-1e400", "numeric"), (r#"{"n":[1e400]}"#, "jsonb")] {
            assert_eq!(json_value(value, Some(t)), value);
        }
        assert_eq!(pretty_json(r#"{"n":1e400}"#).unwrap(), "{\n  \"n\": 1e400\n}");
        assert_eq!(json_value("[1]", Some("numeric")), r#""[1]""#, "JSON, but no number");
    }

    #[test]
    fn json_that_indenting_would_blow_up_is_left_as_it_is() {
        let nested = |items: usize| format!("{}0{}{}", "[".repeat(120), ",0".repeat(items), "]".repeat(120));
        assert!(pretty_json(&nested(100)).is_some(), "deep but small");
        assert_eq!(pretty_json(&nested(INDENTS / 100)), None);
        let flat = format!("[0{}]", ",0".repeat(INDENTS));
        assert!(pretty_json(&flat).is_some(), "long but not deep");
    }

    /// One row with the columns `names`, the first an int4.
    fn grid(names: &[&str]) -> Grid {
        let mut rs = ResultSet::new(names.iter().map(|n| n.to_string()).collect(), vec![]).with_types(vec![Some("int4".into())]);
        let mut chunk = Chunk::new(names.len());
        names.iter().for_each(|_| chunk.push(Some("1")));
        rs.append(chunk);
        Grid { rs: Arc::new(rs), columns: Columns::all(names.len()), ..Grid::default() }
    }

    #[test]
    fn a_selection_that_outlived_its_result_inspects_nothing() {
        let (wide, narrow) = (grid(&["a", "b", "c"]), grid(&["a"]));
        let cell = TableSelection::Cell(0, 2);
        assert_eq!(inspected(cell, &wide), Some((0, Some(2))));
        assert_eq!(inspected(cell, &narrow), None, "no such column");
        assert_eq!(inspected(TableSelection::Cell(1, 0), &narrow), None, "no such row");
        assert_eq!(inspected(TableSelection::Row(0), &narrow), Some((0, None)));
        assert_eq!([inspected(TableSelection::Column(0), &wide), inspected(TableSelection::None, &wide)], [None, None]);
    }

    #[test]
    fn a_rows_json_goes_by_the_types_that_came_with_it() {
        assert_eq!(grid_row_json(&grid(&["a", "b"]), 0), "{\n  \"a\": 1,\n  \"b\": \"1\"\n}");
    }

    #[test]
    fn a_row_is_one_json_object() {
        let fields = [
            ("id", Some("int4"), Some(Some("1"))),
            ("note", Some("text"), Some(Some(""))),
            ("gone", None, Some(None)),
            ("created", None, None),
            ("id", None, Some(Some("a \"b\""))),
            ("id_2", None, Some(Some("x"))),
        ];
        assert_eq!(
            row_json(fields.into_iter()),
            "{\n  \"id\": 1,\n  \"note\": \"\",\n  \"gone\": null,\n  \"id_3\": \"a \\\"b\\\"\",\n  \"id_2\": \"x\"\n}"
        );
    }

    #[test]
    fn indents_objects_and_arrays_keeping_key_order() {
        assert_eq!(
            pretty_json(r#"{"b": 1, "a": [1, {"x": "y"}], "e": {}, "f": []}"#).unwrap(),
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    {\n      \"x\": \"y\"\n    }\n  ],\n  \"e\": {},\n  \"f\": []\n}"
        );
    }

    #[test]
    fn leaves_strings_alone() {
        assert_eq!(
            pretty_json(r#"{"k": "a, {b}: \"c\" \\"}"#).unwrap(),
            "{\n  \"k\": \"a, {b}: \\\"c\\\" \\\\\"\n}"
        );
    }

    #[test]
    fn keeps_number_digits() {
        assert_eq!(pretty_json("[12345678901234567890.000]").unwrap(), "[\n  12345678901234567890.000\n]");
    }

    #[test]
    fn only_objects_and_arrays() {
        assert_eq!(pretty_json("42"), None);
        assert_eq!(pretty_json(r#""text""#), None);
        assert_eq!(pretty_json("{not json"), None);
        assert_eq!(pretty_json("plain text"), None);
    }
}
