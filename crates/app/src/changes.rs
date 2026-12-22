//! Edits staged in the grid until Save: changed cells, deleted rows, new rows.

use std::collections::{BTreeMap, BTreeSet};

use yadbc_core::ResultSet;
use yadbc_core::edit::{Change, Value};

#[derive(Default)]
pub struct Changes {
    /// (row, column) -> new value, for loaded rows.
    pub edits: BTreeMap<(usize, usize), Value>,
    pub deleted: BTreeSet<usize>,
    /// New rows, shown after the loaded ones. A `None` cell gets its default.
    pub added: Vec<Vec<Option<Value>>>,
    /// Save has sent these and hasn't heard back. Nothing can be changed until
    /// it does: a success drops them all, so a later edit would go with them.
    saving: bool,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.deleted.is_empty() && self.added.is_empty()
    }

    pub fn is_saving(&self) -> bool {
        self.saving
    }

    /// Freezes the changes while they're saved; false if they already are, or
    /// there's nothing to save.
    pub fn begin_save(&mut self) -> bool {
        let begins = !self.saving && !self.is_empty();
        self.saving |= begins;
        begins
    }

    /// Nothing was saved: the changes stay, and can be edited again.
    pub fn save_failed(&mut self) {
        self.saving = false;
    }

    /// Drops the changes, unless they're being saved; true if it did.
    pub fn discard(&mut self) -> bool {
        if !self.saving {
            *self = Self::default();
        }
        !self.saving
    }

    /// Rows touched: edited, deleted or added.
    pub fn count(&self) -> usize {
        let edited: BTreeSet<_> = self.edits.keys().map(|&(r, _)| r).filter(|r| !self.deleted.contains(r)).collect();
        edited.len() + self.deleted.len() + self.added.len()
    }

    /// The value to show: `None` means "default" (an untouched cell of a new row).
    pub fn value<'a>(&'a self, rs: &'a ResultSet, row: usize, col: usize) -> Option<Option<&'a str>> {
        match row.checked_sub(rs.rows()) {
            Some(new) => self.added.get(new)?.get(col)?.as_ref().map(|v| v.as_deref()),
            None => Some(self.edits.get(&(row, col)).map_or_else(|| rs.get(row, col), |v| v.as_deref())),
        }
    }

    pub fn set(&mut self, rs: &ResultSet, row: usize, col: usize, value: Value) {
        if self.saving {
            return;
        }
        match row.checked_sub(rs.rows()) {
            Some(new) => {
                if let Some(cell) = self.added.get_mut(new).and_then(|r| r.get_mut(col)) {
                    *cell = Some(value);
                }
            }
            // Setting a cell back to what it was drops the edit.
            None if rs.get(row, col) == value.as_deref() => {
                self.edits.remove(&(row, col));
            }
            None => {
                self.edits.insert((row, col), value);
            }
        }
    }

    /// Whether a row can be added to a result of `cols` columns. Not before they
    /// arrive: the row would have no cells, and edits keep the result out of the grid.
    pub fn can_add_row(&self, cols: usize) -> bool {
        cols > 0 && !self.saving
    }

    /// Adds a new row, if it can; true if it did.
    pub fn add_row(&mut self, cols: usize) -> bool {
        let can = self.can_add_row(cols);
        if can {
            self.added.push(vec![None; cols]);
        }
        can
    }

    /// Marks a loaded row for deletion, or unmarks it; a new row is just removed.
    pub fn toggle_delete(&mut self, rs: &ResultSet, row: usize) {
        if self.saving {
            return;
        }
        match row.checked_sub(rs.rows()) {
            Some(new) if new < self.added.len() => {
                self.added.remove(new);
            }
            Some(_) => {}
            None => {
                if !self.deleted.remove(&row) {
                    self.deleted.insert(row);
                }
            }
        }
    }

    /// The changes as row operations, keyed by the primary key columns `pk`.
    /// Deletes come first, so a new row may reuse a deleted row's key.
    pub fn to_changes(&self, rs: &ResultSet, pk: &[String]) -> Result<Vec<Change>, String> {
        let col = |name: &String| rs.columns.iter().position(|c| c == name);
        let pk_cols = pk
            .iter()
            .map(|name| col(name).map(|i| (name.clone(), i)).ok_or(format!("The results don't include the key column “{name}”.")))
            .collect::<Result<Vec<_>, _>>()?;
        // A masked value copied from the grid must not be saved as its placeholder.
        let added = self.added.iter().flatten().flatten();
        for value in self.edits.values().chain(added).flatten() {
            yadbc_core::mask::refuse_placeholder(value)?;
        }
        let key = |row: usize| pk_cols.iter().map(|(name, i)| (name.clone(), rs.get(row, *i).map(String::from))).collect();
        let mut out: Vec<Change> = self.deleted.iter().map(|&row| Change::Delete { key: key(row) }).collect();
        let mut by_row: BTreeMap<usize, Vec<(String, Value)>> = BTreeMap::new();
        for (&(row, c), v) in &self.edits {
            if !self.deleted.contains(&row) {
                by_row.entry(row).or_default().push((rs.columns[c].clone(), v.clone()));
            }
        }
        out.extend(by_row.into_iter().map(|(row, set)| Change::Update { key: key(row), set }));
        out.extend(self.added.iter().map(|cells| Change::Insert {
            values: cells.iter().enumerate().filter_map(|(c, v)| Some((rs.columns[c].clone(), v.clone()?))).collect(),
        }));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, Changes, ResultSet};
    use yadbc_core::Chunk;

    fn rs() -> ResultSet {
        let mut rs = ResultSet::new(vec!["id".into(), "name".into()], vec![]);
        let mut chunk = Chunk::new(2);
        for (id, name) in [("1", Some("a")), ("2", None), ("3", Some("c"))] {
            chunk.push(Some(id));
            chunk.push(name);
        }
        rs.append(chunk);
        rs
    }

    fn s(v: &str) -> Option<String> {
        Some(v.into())
    }

    #[test]
    fn staged_changes_become_row_operations() {
        let rs = rs();
        let mut ch = Changes::default();
        ch.set(&rs, 0, 1, s("A"));
        ch.set(&rs, 1, 1, s("x"));
        ch.set(&rs, 1, 1, None); // back to NULL: no change
        ch.set(&rs, 2, 1, s("C"));
        ch.toggle_delete(&rs, 2); // deleting wins over the edit
        ch.add_row(2);
        ch.set(&rs, 3, 1, s("new"));
        assert_eq!(ch.value(&rs, 3, 0), None); // default
        assert_eq!(ch.value(&rs, 0, 1), Some(Some("A")));
        assert_eq!(ch.count(), 3);
        let key = |id: &str| vec![("id".to_string(), s(id))];
        assert_eq!(
            ch.to_changes(&rs, &["id".into()]).unwrap(),
            [
                Change::Delete { key: key("3") },
                Change::Update { key: key("1"), set: vec![("name".into(), s("A"))] },
                Change::Insert { values: vec![("name".into(), s("new"))] },
            ]
        );
        assert!(ch.to_changes(&rs, &["missing".into()]).is_err());
        ch.set(&rs, 0, 1, s(&format!("x{}", yadbc_core::mask::PLACEHOLDER)));
        assert!(ch.to_changes(&rs, &["id".into()]).unwrap_err().contains("masked"));
        ch.set(&rs, 0, 1, s("A"));
        ch.toggle_delete(&rs, 3); // removes the new row
        ch.toggle_delete(&rs, 2); // undeletes
        assert_eq!(ch.count(), 2);
    }

    #[test]
    fn no_new_row_before_the_columns_arrive() {
        let mut ch = Changes::default();
        assert!(!ch.add_row(0));
        assert!(ch.is_empty(), "nothing staged to keep the first result out");
        assert!(ch.add_row(2));
        assert_eq!(ch.count(), 1);
    }

    #[test]
    fn changes_are_frozen_while_they_are_saved() {
        let rs = rs();
        let mut ch = Changes::default();
        assert!(!ch.begin_save(), "nothing to save");
        ch.set(&rs, 0, 1, s("A"));
        assert!(ch.begin_save());
        assert!(!ch.begin_save(), "already saving");
        // None of these may be accepted: the save's success would drop them.
        ch.set(&rs, 1, 1, s("late"));
        ch.set(&rs, 0, 1, s("a")); // back to what it was, which would unstage it
        ch.toggle_delete(&rs, 2);
        ch.add_row(2);
        assert!(!ch.discard());
        let sent = [Change::Update { key: vec![("id".into(), s("1"))], set: vec![("name".into(), s("A"))] }];
        assert_eq!(ch.to_changes(&rs, &["id".into()]).unwrap(), sent);
        // A failed save gives them back as they were.
        ch.save_failed();
        assert_eq!(ch.to_changes(&rs, &["id".into()]).unwrap(), sent);
        ch.toggle_delete(&rs, 2);
        assert_eq!(ch.count(), 2);
        assert!(ch.begin_save(), "can be retried");
        ch.save_failed();
        assert!(ch.discard() && ch.is_empty());
    }
}
