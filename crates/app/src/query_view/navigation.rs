//! Following a row's foreign keys to related rows, and Back and Forward
//! between the tables browsed in a tab.

use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};

use super::columns::Selected;
use super::relations::{self, Link, Place};
use super::*;

impl QueryView {
    /// Where the browsed table is now, to come back to.
    pub(super) fn place(&self, cx: &App) -> Option<Place> {
        let b = self.browsing.as_ref()?;
        let t = self.table.read(cx);
        let selection = Selected::new(t.selection(), &t.delegate().columns, &t.delegate().rs.columns);
        Some(Place { browse: b.browse.clone(), view: b.view, top: t.visible_range().rows().start, selection })
    }

    /// The rows `row` of the browsed table references, and those that reference it.
    pub(super) fn row_links(&self, row: usize, cx: &App) -> (Vec<Link>, Vec<Link>) {
        let (Some(b), Some(Ok(schemas))) = (&self.browsing, &self.sidebar.read(cx).schemas) else { return Default::default() };
        let grid = self.table.read(cx).delegate();
        if row >= grid.rs.rows() {
            return Default::default(); // a new row isn't saved, so nothing refers to it yet
        }
        let values: Vec<_> = (0..grid.rs.columns.len()).map(|c| grid.rs.get(row, c).map(String::from)).collect();
        let (mut outgoing, mut incoming) = relations::links(schemas, &b.browse.schema, &b.browse.table, &grid.rs.columns, &values, self.session.dialect());
        relations::hide_masked(&mut outgoing, &grid.rs);
        relations::hide_masked(&mut incoming, &grid.rs);
        (outgoing, incoming)
    }

    /// Whether the browsed table has foreign keys, either way.
    pub(super) fn has_links(&self, cx: &App) -> bool {
        let (Some(b), Some(Ok(schemas))) = (&self.browsing, &self.sidebar.read(cx).schemas) else { return false };
        let (schema, table) = (b.browse.schema.as_str(), b.browse.table.as_str());
        yadbc_core::schema::find(schemas, schema, table).is_some_and(|t| !t.references.is_empty())
            || yadbc_core::schema::referencing(schemas, schema, table).next().is_some()
    }

    /// Whether a transaction command is still running, and says so. The rows
    /// couldn't load, so the last table's would stay under the next one's name.
    fn between_transactions(&mut self, cx: &mut Context<Self>) -> bool {
        let busy = self.tx.busy.is_some();
        if busy {
            self.notice = Some(Err("Wait for the transaction or connection to finish, then retry.".into()));
            cx.notify();
        }
        busy
    }

    /// Opens a link's rows, in this tab; Back returns here.
    pub(super) fn follow(&mut self, target: Browse, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() || self.between_transactions(cx) || self.unsaved(cx) {
            return;
        }
        let Some(from) = self.place(cx) else { return };
        let order = self.layout(&target.schema, &target.table).sort;
        self.history.leave(from);
        let browse = Browse { order, ..target };
        self.go(Place { browse, view: 0, top: 0, selection: Selected::NONE }, window, cx);
    }

    /// The columns of `schema.table` that are part of a foreign key.
    pub(super) fn key_columns(&self, schema: &str, table: &str, cx: &App) -> Vec<String> {
        let Some(Ok(schemas)) = &self.sidebar.read(cx).schemas else { return vec![] };
        let keys = yadbc_core::schema::find(schemas, schema, table).map(|t| &t.references[..]).unwrap_or_default();
        keys.iter().flat_map(|fk| fk.columns.iter().cloned()).collect()
    }

    /// Alt+Enter: opens the row the selected cell's foreign key references.
    pub(super) fn follow_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let Some((row, place)) = table.selected_cell() else { return };
        let Some(col) = table.delegate().columns.at(place) else { return };
        self.follow_cell(row, col, window, cx);
    }

    /// Opens the row that the foreign key in cell (`row`, `col`) references.
    pub(super) fn follow_cell(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.table.read(cx).delegate().rs.columns.get(col).cloned() else { return };
        let (outgoing, _) = self.row_links(row, cx);
        match outgoing.into_iter().find(|l| l.columns.contains(&name)) {
            Some(Link { target: Some(target), .. }) => self.follow(target, window, cx),
            Some(Link { label, .. }) => self.notice = Some(Err(format!("Nothing to open: {label}."))),
            None if self.sidebar.read(cx).is_loading() => self.notice = Some(Err("Foreign keys are still loading. Try again in a moment.".into())),
            None => self.notice = Some(Err(format!("{name} isn't a foreign key. Use Related to see links."))),
        }
        cx.notify();
    }

    pub(super) fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.retrace(relations::History::back, window, cx);
    }

    pub(super) fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.retrace(relations::History::forward, window, cx);
    }

    fn retrace(&mut self, step: fn(&mut relations::History, Place) -> Option<Place>, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() || self.between_transactions(cx) || self.unsaved(cx) {
            return;
        }
        let Some(current) = self.place(cx) else { return };
        if let Some(to) = step(&mut self.history, current) {
            self.go(to, window, cx);
        }
    }

    /// Shows `place`: its table, filter, sort and page now, and once the rows
    /// are in, where it was scrolled to and what was selected.
    fn go(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let Place { browse, view, top, selection } = place;
        self.name = browse.table.clone().into();
        let filter = browse.filter.clone();
        let mut b = Browsing::new(&browse.schema, &browse.table, None, view);
        (b.browse, b.restore) = (browse, Some((top, selection)));
        // Before the filter box changes, so its new text isn't applied as an edit.
        self.browsing = Some(b);
        self.filter.update(cx, |f, cx| f.set_value(filter, window, cx));
        // The last table's selection means nothing here; the place's own comes back once loaded.
        self.table.update(cx, |t, cx| t.clear_selection(cx));
        if view > 0 {
            self.load_structure(window, cx);
        }
        self.run(Run::Browse, window, cx);
    }

    /// Puts back the scroll and selection of a place returned to, once its rows are in.
    pub(super) fn restore_place(&mut self, cx: &mut Context<Self>) {
        let Some((top, selection)) = self.browsing.as_mut().and_then(|b| b.restore.take()) else { return };
        self.table.update(cx, |t, cx| {
            let (rows, cols) = (t.delegate().rs.rows(), t.delegate().columns.len());
            match selection.again(&t.delegate().columns, &t.delegate().rs.columns) {
                TableSelection::Cell(r, c) if r < rows && c < cols => t.set_selected_cell(r, c, cx),
                TableSelection::Row(r) if r < rows => t.set_selected_row(r, cx),
                TableSelection::Column(c) if c < cols => t.set_selected_col(c, cx),
                _ => {}
            }
            // Strict: `scroll_to_row` leaves a row that's already in view where it is.
            if top < rows {
                t.vertical_scroll_handle.scroll_to_item_strict(top, ScrollStrategy::Top);
                cx.notify();
            }
        });
    }
}

/// The menu of a row's links: each opens its rows; a NULL key's is disabled.
pub(super) fn link_menu(view: WeakEntity<QueryView>, mut menu: PopupMenu, outgoing: Vec<Link>, incoming: Vec<Link>) -> PopupMenu {
    if outgoing.is_empty() && incoming.is_empty() {
        return menu.item(PopupMenuItem::new("No related rows").disabled(true));
    }
    let item = |link: Link| {
        let view = view.clone();
        let target = link.target.clone();
        PopupMenuItem::new(link.label).disabled(target.is_none()).on_click(move |_, window, cx| {
            if let Some(target) = target.clone() {
                let _ = view.update(cx, |this, cx| this.follow(target, window, cx));
            }
        })
    };
    let both = !outgoing.is_empty() && !incoming.is_empty();
    if !outgoing.is_empty() {
        menu = menu.label("References");
        for link in outgoing {
            menu = menu.item(item(link));
        }
    }
    if both {
        menu = menu.separator();
    }
    if !incoming.is_empty() {
        menu = menu.label("Referenced by");
        for link in incoming {
            menu = menu.item(item(link));
        }
    }
    menu
}
