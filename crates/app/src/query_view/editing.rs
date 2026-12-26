//! Editing a browsed table: staged cell changes, new and deleted rows, saving.

use yadbc_core::edit::Change;

use super::*;

/// The staged edits as Save sends them.
pub(super) struct Staged {
    pub schema: String,
    pub table: String,
    pub changes: Vec<Change>,
}

impl QueryView {
    /// The primary key of a plain table, from the sidebar's schema; `None` if it has
    /// none, or while that may be out of date: an edit saved by a key that's no
    /// longer one could change other rows too.
    pub(super) fn primary_key(&self, schema: &str, table: &str, cx: &App) -> Option<Vec<String>> {
        let sidebar = self.sidebar.read(cx);
        let schemas = sidebar.schemas.as_ref().filter(|_| sidebar.is_current())?.as_ref().ok()?;
        let t = schemas.iter().find(|s| s.name == schema)?.tables.iter().find(|t| t.name == table)?;
        let pk: Vec<String> = t.columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
        (t.kind == TableKind::Table && !pk.is_empty()).then_some(pk)
    }

    /// Why the browsed table, which has no primary key to edit by, is read-only.
    pub(super) fn why_read_only(&self, cx: &App) -> &'static str {
        let sidebar = self.sidebar.read(cx);
        if self.session.is_read_only() {
            "Read-only connection"
        } else if sidebar.is_loading() {
            "Checking for a primary key…"
        } else if !sidebar.is_current() {
            "Read-only: couldn't check for a primary key"
        } else {
            "Read-only: no primary key"
        }
    }

    /// Takes the browsed table's keys anew once the sidebar has read them again.
    pub(super) fn follow_catalog(&mut self, cx: &mut Context<Self>) {
        cx.notify(); // whether it's current shows too
        let Some(Browse { schema, table, .. }) = self.browsing.as_ref().map(|b| b.browse.clone()) else { return };
        if !self.sidebar.read(cx).is_current() {
            return;
        }
        let pk = if self.session.is_read_only() { None } else { self.primary_key(&schema, &table, cx) };
        let key_columns = self.key_columns(&schema, &table, cx);
        if let Some(b) = self.browsing.as_mut().filter(|b| b.pk != pk) {
            // The SQL under review finds rows by the old key.
            (b.pk, b.review) = (pk, None);
        }
        self.table.update(cx, |t, cx| {
            t.delegate_mut().key_columns = key_columns;
            cx.notify();
        });
    }

    pub(super) fn has_changes(&self, cx: &App) -> bool {
        !self.table.read(cx).delegate().changes.is_empty()
    }

    /// True, with a note in the status bar, when staged edits would be lost, or
    /// a save or an import is still under way.
    pub fn unsaved(&mut self, cx: &mut Context<Self>) -> bool {
        if self.must_wait(cx) {
            return true;
        }
        let unsaved = self.has_changes(cx);
        if unsaved {
            self.notice = Some(Err("Save or discard your edits first.".into()));
            cx.notify();
        }
        unsaved
    }

    pub(super) fn start_edit(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.browsing.as_ref().is_none_or(|b| b.pk.is_none()) || self.running() {
            return;
        }
        let grid = self.table.read(cx).delegate();
        if grid.changes.deleted.contains(&row) || grid.changes.is_saving() {
            return;
        }
        if grid.is_locked(row, col) {
            self.notice = Some(Err(locked(&grid.rs.columns[col])));
            return cx.notify();
        }
        let value = grid.real_value(row, col).flatten().unwrap_or("").to_string();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
        // Typing replaces the value, as in a spreadsheet.
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all_from_edit_menu(window, cx);
        });
        // Enter or clicking away keeps the edit; Esc (in the key handler) drops it.
        self._edit = Some(cx.subscribe_in(&input, window, |this, _, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_edit(true, window, cx);
            }
        }));
        self.table.update(cx, |t, cx| {
            t.delegate_mut().editing = Some((row, col, input));
            cx.notify();
        });
    }

    pub(super) fn finish_edit(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        self._edit = None;
        let table = self.table.clone();
        table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let Some((row, col, input)) = grid.editing.take() else { return };
            let value = input.read(cx).value().to_string();
            // Leaving a NULL cell empty keeps it NULL; "Set NULL" is the way to clear a value.
            let unchanged = grid.real_value(row, col).map(|v| v.unwrap_or("")) == Some(value.as_str());
            if keep && !unchanged {
                grid.changes.set(&grid.rs, row, col, Some(value));
            }
            cx.notify();
        });
        self.table.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Stages the cell being edited, if there is one.
    pub(super) fn keep_open_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().editing.is_some() {
            self.finish_edit(true, window, cx);
        }
    }

    /// Applies `f` to the staged changes with the selected row, if any, and
    /// the result's column if a cell is selected.
    pub(super) fn change_selected(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Grid, usize, Option<usize>)) {
        self.table.update(cx, |t, cx| {
            let selection = t.selection();
            let col = match selection {
                TableSelection::Cell(_, place) => t.delegate().columns.at(place),
                _ => None,
            };
            if let Some(row) = Grid::selected_row(selection) {
                f(t.delegate_mut(), row, col);
                t.refresh(cx);
            }
        });
        cx.notify();
    }

    /// Stages NULL for the selected cell.
    pub(super) fn set_null(&mut self, cx: &mut Context<Self>) {
        let mut refused = None;
        self.change_selected(cx, |g, row, col| {
            let Some(col) = col.filter(|_| !g.changes.deleted.contains(&row)) else { return };
            match g.is_locked(row, col) {
                true => refused = Some(locked(&g.rs.columns[col])),
                false => g.changes.set(&g.rs, row, col, None),
            }
        });
        if let Some(why) = refused {
            self.notice = Some(Err(why));
        }
    }

    pub(super) fn add_row(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let cols = grid.rs.columns.len();
            if !grid.changes.add_row(cols) {
                return;
            }
            let last = grid.rs.rows() + grid.changes.added.len() - 1;
            t.refresh(cx);
            t.set_selection(TableSelection::Row(last), cx);
        });
        cx.notify();
    }

    /// The staged edits, a cell still being edited included; `None` if there
    /// are none, or with a note in the status bar if they can't be saved.
    pub(super) fn staged(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Staged> {
        self.keep_open_edit(window, cx);
        let Some(Browsing { browse, pk: Some(pk), .. }) = &self.browsing else {
            if self.has_changes(cx) {
                self.notice = Some(Err("Can't save: the table no longer has a primary key to find the rows by.".into()));
                cx.notify();
            }
            return None;
        };
        let grid = self.table.read(cx).delegate();
        match grid.changes.to_changes(&grid.rs, pk) {
            Ok(changes) if changes.is_empty() => None,
            Ok(changes) => Some(Staged { schema: browse.schema.clone(), table: browse.table.clone(), changes }),
            Err(e) => {
                self.notice = Some(Err(e));
                cx.notify();
                None
            }
        }
    }

    pub(super) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_confirmed(None, window, cx);
    }

    /// Like [`Self::save`]. `confirmed` is the SQL the user agreed to; if the
    /// edits make any other now, it asks again.
    pub(super) fn save_confirmed(&mut self, confirmed: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm = None;
        if self.tx.busy.is_some() || self.must_wait(cx) {
            return;
        }
        // The change that has the catalog read again may be to this table's key.
        let sidebar = self.sidebar.read(cx);
        if sidebar.is_loading() && !sidebar.is_current() {
            self.notice = Some(Err("The schema is being refreshed. Save again once it's done.".into()));
            return cx.notify();
        }
        let Some(Staged { schema, table, changes }) = self.staged(window, cx) else { return };
        if self.table.read(cx).delegate().changes.is_saving() {
            return;
        }
        if self.asks_about_writes() {
            let sql = match self.session.statements(&schema, &table, &changes) {
                Ok(statements) => statements.join(";\n"),
                Err(e) => {
                    self.notice = Some(Err(format!("Nothing saved: {e}")));
                    return cx.notify();
                }
            };
            if confirmed != Some(sql.as_str()) {
                let (shown, hidden) = review::hide_masked(&changes, &self.table.read(cx).delegate().rs);
                let shown = hidden.then(|| self.session.statements(&schema, &table, &shown).map(|s| s.join(";\n")));
                return match shown.transpose() {
                    Ok(shown) => self.ask(Act::Save { table, rows: changes.len(), shown }, sql, vec![], window, cx),
                    Err(e) => {
                        self.notice = Some(Err(format!("Nothing saved: {e}")));
                        cx.notify();
                    }
                };
            }
        }
        if !self.table.update(cx, |t, _| t.delegate_mut().changes.begin_save()) {
            return;
        }
        let count = changes.len();
        let session = self.session.clone();
        self.notice = Some(Ok("Saving…".into()));
        self.tx.work = Some(Work::Save);
        self._saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = session.save(&schema, &table, &changes).await;
            let _ = this.update_in(cx, |this, window, cx| match (this.tx.work.take(), result).1 {
                Ok(()) => {
                    this.table.update(cx, |t, _| t.delegate_mut().changes = Changes::default());
                    // The user may have gone on to the SQL editor meanwhile.
                    if this.reviewing().is_some() && !this.editor.focus_handle(cx).is_focused(window) {
                        this.close_review(window, cx);
                    }
                    this.run(Run::Browse, window, cx);
                    this.notice = Some(Ok(format!("Saved {}{}", row_count(count as u64), this.saved_where())));
                }
                // Nothing was applied; the edits stay staged to fix or discard.
                Err(e) => {
                    this.table.update(cx, |t, _| t.delegate_mut().changes.save_failed());
                    this.follow_transaction(false, cx);
                    this.notice = Some(Err(transaction::work_failed(Work::Save, &e, &this.session.transaction(), this.session.is_closed())));
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let discarded = self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            if !grid.changes.discard() {
                return false;
            }
            grid.editing = None;
            t.refresh(cx);
            true
        });
        if !discarded {
            return;
        }
        self._edit = None;
        if self.reviewing().is_some() {
            self.close_review(window, cx);
        }
        (self.notice, self.confirm) = (None, None);
        cx.notify();
    }
}

fn locked(column: &str) -> String {
    format!("Can't edit masked column {column}.")
}
