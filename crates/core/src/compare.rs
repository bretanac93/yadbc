//! Comparing two results row by row, matched by the columns that identify a
//! row: what was added, removed or changed from the one before to the one after.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::ResultSet;

/// A column both results have.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub name: String,
    /// Where it is in each result.
    pub before: usize,
    pub after: usize,
    /// Its values are hidden in either result, so it's neither compared nor a key:
    /// even saying whether two are equal would tell something about them.
    pub masked: bool,
    /// Numbers on both sides, where `1.0` and `1.00` are the same.
    numeric: bool,
}

/// How the columns of two results correspond.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Columns {
    pub pairs: Vec<Pair>,
    /// The names of those only one result has. They aren't compared.
    pub only_before: Vec<String>,
    pub only_after: Vec<String>,
}

/// One difference, by row number in each result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Added(usize),
    Removed(usize),
    Changed(usize, usize),
    /// Its key is on several rows of a result, so there's no telling which row
    /// it corresponds to in the other.
    RepeatedBefore(usize),
    RepeatedAfter(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    Added,
    Removed,
    Changed,
    Repeated,
}

impl Change {
    pub const ALL: [Change; 4] = [Change::Added, Change::Removed, Change::Changed, Change::Repeated];

    pub fn label(self) -> &'static str {
        match self {
            Change::Added => "Added",
            Change::Removed => "Removed",
            Change::Changed => "Changed",
            Change::Repeated => "Repeated key",
        }
    }
}

impl Row {
    pub fn change(self) -> Change {
        match self {
            Row::Added(_) => Change::Added,
            Row::Removed(_) => Change::Removed,
            Row::Changed(..) => Change::Changed,
            Row::RepeatedBefore(_) | Row::RepeatedAfter(_) => Change::Repeated,
        }
    }

    /// Its row in each result.
    pub fn sides(self) -> (Option<usize>, Option<usize>) {
        match self {
            Row::Added(after) | Row::RepeatedAfter(after) => (None, Some(after)),
            Row::Removed(before) | Row::RepeatedBefore(before) => (Some(before), None),
            Row::Changed(before, after) => (Some(before), Some(after)),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Comparison {
    /// In the order of the result before, then those only in the one after.
    pub rows: Vec<Row>,
    /// Rows that are the same in both.
    pub same: usize,
}

impl Comparison {
    pub fn count(&self, change: Change) -> usize {
        self.rows.iter().filter(|r| r.change() == change).count()
    }
}

/// Matches columns by name, as written or else ignoring case. The second `id`
/// of a join goes with the second `id` of the other.
pub fn columns(before: &ResultSet, after: &ResultSet) -> Columns {
    let mut left: Vec<usize> = (0..after.columns.len()).collect();
    let mut found = vec![None; before.columns.len()];
    let exact = |a: &str, b: &str| a == b;
    for same in [exact, |a: &str, b: &str| a.eq_ignore_ascii_case(b)] {
        for (b, name) in before.columns.iter().enumerate().filter(|(b, _)| found[*b].is_none()).collect::<Vec<_>>() {
            if let Some(at) = left.iter().position(|a| same(name, &after.columns[*a])) {
                found[b] = Some(left.remove(at));
            }
        }
    }
    let mut out = Columns { only_after: left.iter().map(|a| after.columns[*a].clone()).collect(), ..Columns::default() };
    for (b, (name, a)) in before.columns.iter().zip(found).enumerate() {
        let Some(a) = a else {
            out.only_before.push(name.clone());
            continue;
        };
        let number = |rs: &ResultSet, c| rs.data_type(c).is_some_and(|t| family(t) == Family::Number);
        out.pairs.push(Pair {
            name: name.clone(),
            before: b,
            after: a,
            masked: before.is_masked(b) || after.is_masked(a),
            numeric: number(before, b) && number(after, a),
        });
    }
    out
}

/// The pairs that likely identify a row: the `primary` key's, if the results
/// have all of it, else `id`, else the first column. Empty if none can be a key.
pub fn suggest_key(columns: &Columns, primary: &[String]) -> Vec<usize> {
    let find = |name: &str| columns.pairs.iter().position(|p| !p.masked && p.name.eq_ignore_ascii_case(name));
    let whole: Option<Vec<usize>> = primary.iter().map(|name| find(name)).collect();
    whole
        .filter(|key| !key.is_empty())
        .or_else(|| find("id").map(|i| vec![i]))
        .or_else(|| columns.pairs.iter().position(|p| !p.masked).map(|i| vec![i]))
        .unwrap_or_default()
}

/// Kinds of type whose values can't be expected to look alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Number,
    Text,
    Time,
    Boolean,
    Binary,
    Json,
    Other,
}

/// The family of a type as any of the databases names it.
fn family(data_type: &str) -> Family {
    let name = data_type.trim().to_ascii_lowercase();
    // `integer[]` and Postgres's ranges look nothing like their elements.
    if name.ends_with(']') || name.contains("range") {
        return Family::Other;
    }
    let word = name.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or_default();
    match word {
        "bool" | "boolean" => Family::Boolean,
        "json" | "jsonb" => Family::Json,
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" | "bit" | "varbit" => Family::Binary,
        "date" | "time" | "timetz" | "timestamp" | "timestamptz" | "datetime" | "year" | "interval" => Family::Time,
        "int" | "integer" | "tinyint" | "smallint" | "mediumint" | "bigint" | "int2" | "int4" | "int8" | "serial" | "bigserial" | "smallserial" | "oid" | "numeric" | "decimal" | "real" | "float"
        | "float4" | "float8" | "double" => Family::Number,
        "text" | "tinytext" | "mediumtext" | "longtext" | "char" | "bpchar" | "varchar" | "character" | "nvarchar" | "nchar" | "clob" | "name" | "enum" | "set" | "citext" => Family::Text,
        _ => Family::Other,
    }
}

/// What to know before trusting a comparison of these: columns left out, types
/// that differ, values that aren't there. `sides` names the results.
pub fn notes(before: &ResultSet, after: &ResultSet, columns: &Columns, sides: (&str, &str)) -> Vec<String> {
    let mut notes = vec![];
    for (names, side) in [(&columns.only_before, sides.0), (&columns.only_after, sides.1)] {
        if !names.is_empty() {
            notes.push(format!("Only in {side}, not compared: {}.", names.join(", ")));
        }
    }
    let masked: Vec<&str> = columns.pairs.iter().filter(|p| p.masked).map(|p| p.name.as_str()).collect();
    if !masked.is_empty() {
        notes.push(format!("Masked, not compared: {}.", masked.join(", ")));
    }
    let binary = |rs: &ResultSet| rs.sizes(0..rs.rows()).map(|(_, col)| col).collect::<std::collections::HashSet<_>>();
    let (binary_before, binary_after) = (binary(before), binary(after));
    for p in columns.pairs.iter().filter(|p| !p.masked) {
        if let (Some(b), Some(a)) = (before.data_type(p.before), after.data_type(p.after))
            && family(b) != family(a)
        {
            notes.push(format!("{} is {b} in {} and {a} in {}. Equal values may be written differently.", p.name, sides.0, sides.1));
        }
        if binary_before.contains(&p.before) || binary_after.contains(&p.after) {
            notes.push(format!("{} holds binary values. Only their sizes are compared.", p.name));
        }
    }
    notes
}

/// Compares every row, matching them by the pairs in `keys`; NULL matches NULL.
/// `None` once `stop` is set.
///
/// # Panics
/// When `keys` has an index past `columns.pairs`.
pub fn compare(before: &ResultSet, after: &ResultSet, columns: &Columns, keys: &[usize], stop: &AtomicBool) -> Option<Comparison> {
    /// The rows with one key: how many in each result, and the first of each.
    #[derive(Default)]
    struct Found {
        before: usize,
        after: usize,
        row_after: usize,
    }
    let keys: Vec<&Pair> = keys.iter().map(|k| &columns.pairs[*k]).collect();
    let compared: Vec<&Pair> = columns.pairs.iter().filter(|p| !p.masked).collect();
    let stopped = |row: usize| row.is_multiple_of(4096) && stop.load(Ordering::Relaxed);
    let key_before = |r: usize| keys.iter().map(|p| value(before, r, p.before, p)).collect::<Box<[_]>>();
    let key_after = |r: usize| keys.iter().map(|p| value(after, r, p.after, p)).collect::<Box<[_]>>();

    let mut found: HashMap<Box<[Option<&str>]>, Found> = HashMap::with_capacity(after.rows());
    for r in 0..after.rows() {
        if stopped(r) {
            return None;
        }
        let entry = found.entry(key_after(r)).or_default();
        if entry.after == 0 {
            entry.row_after = r;
        }
        entry.after += 1;
    }
    for r in 0..before.rows() {
        if stopped(r) {
            return None;
        }
        found.entry(key_before(r)).or_default().before += 1;
    }

    let mut out = Comparison::default();
    for r in 0..before.rows() {
        if stopped(r) {
            return None;
        }
        let entry = &found[&key_before(r)];
        if entry.before > 1 || entry.after > 1 {
            out.rows.push(Row::RepeatedBefore(r));
        } else if entry.after == 0 {
            out.rows.push(Row::Removed(r));
        } else if compared.iter().any(|p| differs(before, after, r, entry.row_after, p)) {
            out.rows.push(Row::Changed(r, entry.row_after));
        } else {
            out.same += 1;
        }
    }
    for r in 0..after.rows() {
        if stopped(r) {
            return None;
        }
        let entry = &found[&key_after(r)];
        if entry.before > 1 || entry.after > 1 {
            out.rows.push(Row::RepeatedAfter(r));
        } else if entry.before == 0 {
            out.rows.push(Row::Added(r));
        }
    }
    Some(out)
}

/// Whether column `p` has another value in row `a` after than in row `b` before.
/// Never for a masked one.
pub fn differs(before: &ResultSet, after: &ResultSet, b: usize, a: usize, p: &Pair) -> bool {
    !p.masked && value(before, b, p.before, p) != value(after, a, p.after, p)
}

fn value<'a>(rs: &'a ResultSet, row: usize, col: usize, p: &Pair) -> Option<&'a str> {
    rs.get(row, col).map(|v| if p.numeric { plain(v) } else { v })
}

/// A decimal number without the zeros that only show its scale: `1.50` as `1.5`.
fn plain(number: &str) -> &str {
    if number.contains('.') && number.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-') {
        number.trim_end_matches('0').trim_end_matches('.')
    } else {
        number
    }
}

/// The differences in `rows` as tab-separated text with a header, to paste in a
/// spreadsheet. A changed row takes two lines, its values before and after.
/// Masked values are the placeholder.
pub fn tsv(before: &ResultSet, after: &ResultSet, columns: &Columns, rows: impl IntoIterator<Item = Row>) -> String {
    let mut out = String::from("change");
    for p in &columns.pairs {
        out.push('\t');
        push_field(&mut out, &p.name);
    }
    for row in rows {
        let (b, a) = row.sides();
        let both = b.is_some() && a.is_some();
        for (rs, r, side) in [(before, b, "before"), (after, a, "after")] {
            let Some(r) = r else { continue };
            out.push('\n');
            match row.change() {
                Change::Repeated => out.push_str(&format!("repeated key ({side})")),
                change if both => out.push_str(&format!("{} ({side})", change.label().to_lowercase())),
                change => out.push_str(&change.label().to_lowercase()),
            }
            for p in &columns.pairs {
                let col = if side == "before" { p.before } else { p.after };
                // Hidden in one result is hidden in both.
                let value = rs.get(r, col).map(|v| if p.masked { crate::mask::PLACEHOLDER } else { v });
                out.push('\t');
                push_field(&mut out, value.unwrap_or("NULL"));
            }
        }
    }
    out
}

fn push_field(out: &mut String, text: &str) {
    if text.contains(['\t', '\n', '\r', '"']) {
        out.push('"');
        out.push_str(&text.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Chunk;

    fn result(columns: &[&str], rows: &[&[Option<&str>]]) -> ResultSet {
        let mut rs = ResultSet::new(columns.iter().map(|c| c.to_string()).collect(), vec![]);
        // Several chunks, as a real result has.
        for rows in rows.chunks(2) {
            let mut chunk = Chunk::new(columns.len());
            rows.iter().flat_map(|r| r.iter()).for_each(|v| chunk.push(*v));
            rs.append(chunk);
        }
        rs
    }

    fn typed(rs: ResultSet, types: &[&str]) -> ResultSet {
        rs.with_types(types.iter().map(|t| Some(t.to_string())).collect())
    }

    fn run(before: &ResultSet, after: &ResultSet, keys: &[&str]) -> Comparison {
        let columns = columns(before, after);
        let keys: Vec<usize> = keys.iter().map(|k| columns.pairs.iter().position(|p| p.name == *k).unwrap()).collect();
        compare(before, after, &columns, &keys, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn matches_rows_by_key_whatever_their_order() {
        let before = result(&["id", "name"], &[&[Some("1"), Some("Ana")], &[Some("2"), Some("Bo")], &[Some("3"), None], &[Some("4"), Some("Di")]]);
        let after = result(&["name", "id"], &[&[Some("Di"), Some("4")], &[Some("Eve"), Some("5")], &[Some(""), Some("3")], &[Some("Ana"), Some("1")]]);
        let found = run(&before, &after, &["id"]);
        assert_eq!(found.rows, [Row::Removed(1), Row::Changed(2, 2), Row::Added(1)], "NULL isn't the empty text");
        assert_eq!((found.same, found.count(Change::Changed)), (2, 1));
    }

    #[test]
    fn a_null_in_a_composite_key_matches_a_null() {
        let before = result(&["a", "b", "v"], &[&[Some("1"), None, Some("x")], &[Some("1"), Some(""), Some("y")], &[None, Some("1"), Some("z")]]);
        let after = result(&["a", "b", "v"], &[&[None, Some("1"), Some("z")], &[Some("1"), None, Some("changed")], &[Some("1"), Some(""), Some("y")]]);
        assert_eq!(run(&before, &after, &["a", "b"]).rows, [Row::Changed(0, 1)]);
    }

    #[test]
    fn rows_with_a_repeated_key_are_set_apart_on_both_sides() {
        let before = result(&["id", "v"], &[&[Some("1"), Some("a")], &[Some("1"), Some("b")], &[Some("2"), Some("c")], &[Some("3"), Some("d")]]);
        let after = result(&["id", "v"], &[&[Some("1"), Some("a")], &[Some("2"), Some("c")], &[Some("2"), Some("c")], &[Some("3"), Some("d")]]);
        let found = run(&before, &after, &["id"]);
        assert_eq!(found.rows, [Row::RepeatedBefore(0), Row::RepeatedBefore(1), Row::RepeatedBefore(2), Row::RepeatedAfter(0), Row::RepeatedAfter(1), Row::RepeatedAfter(2)]);
        assert_eq!(found.same, 1);
        // Repeated on one side only is still said, not taken for added rows.
        let none = result(&["id", "v"], &[]);
        assert_eq!(run(&none, &after, &["id"]).rows, [Row::Added(0), Row::RepeatedAfter(1), Row::RepeatedAfter(2), Row::Added(3)]);
    }

    #[test]
    fn numbers_compare_by_value_and_text_as_written() {
        let rows: [&[Option<&str>]; 2] = [&[Some("1"), Some("1.50")], &[Some("2"), Some("10.00")]];
        let other: [&[Option<&str>]; 2] = [&[Some("1.0"), Some("1.5")], &[Some("2"), Some("10")]];
        let before = typed(result(&["id", "total"], &rows), &["int4", "numeric"]);
        assert_eq!(run(&before, &typed(result(&["id", "total"], &other), &["DECIMAL(10,1)", "real"]), &["id"]), Comparison { rows: vec![], same: 2 });
        let as_text = typed(result(&["id", "total"], &other), &["numeric", "varchar(9)"]);
        assert_eq!(run(&before, &as_text, &["id"]).rows, [Row::Changed(0, 0), Row::Changed(1, 1)]);
        let notes = notes(&before, &as_text, &columns(&before, &as_text), ("Before", "After"));
        assert_eq!(notes, ["total is numeric in Before and varchar(9) in After. Equal values may be written differently."]);
        assert_eq!([plain("100"), plain("-0.10"), plain("1.2.0x"), plain("1.50e10")], ["100", "-0.1", "1.2.0x", "1.50e10"]);
    }

    #[test]
    fn masked_columns_are_never_compared_shown_or_a_key() {
        let hide = |rs: ResultSet| ResultSet::new(rs.columns.clone(), vec![false, true]);
        let mut before = hide(result(&["id", "email"], &[]));
        let mut after = result(&["id", "email"], &[]);
        for (rs, email) in [(&mut before, "ana@old.com"), (&mut after, "ana@new.com")] {
            for id in ["1", "2"] {
                let mut chunk = Chunk::new(2);
                // Row 2 is only before.
                if id == "1" || email.contains("old") {
                    chunk.push(Some(id));
                    chunk.push(Some(email));
                    rs.append(chunk);
                }
            }
        }
        let columns = columns(&before, &after);
        assert_eq!(suggest_key(&columns, &["email".into()]), [0]);
        let found = run(&before, &after, &["id"]);
        assert_eq!(found, Comparison { rows: vec![Row::Removed(1)], same: 1 }, "a difference would tell the values apart");
        assert!(!tsv(&before, &after, &columns, [Row::Changed(0, 0), Row::Removed(1)]).contains("ana@"));
        assert_eq!(notes(&before, &after, &columns, ("Before", "After")), ["Masked, not compared: email."]);
    }

    #[test]
    fn columns_pair_by_name_and_place() {
        let before = result(&["ID", "id", "id", "gone"], &[]);
        let after = result(&["id", "new", "Id", "id"], &[]);
        let c = columns(&before, &after);
        assert_eq!(c.pairs.iter().map(|p| (p.before, p.after)).collect::<Vec<_>>(), [(0, 2), (1, 0), (2, 3)]);
        assert_eq!((c.only_before, c.only_after), (vec!["gone".to_string()], vec!["new".to_string()]));
    }

    #[test]
    fn suggests_the_whole_primary_key_or_none_of_it() {
        let rs = result(&["name", "Id", "line"], &[]);
        let c = columns(&rs, &rs);
        assert_eq!(suggest_key(&c, &["id".into(), "line".into()]), [1, 2]);
        assert_eq!(suggest_key(&c, &["tenant".into(), "line".into()]), [1]);
        let c = columns(&result(&["x", "y"], &[]), &result(&["y", "x"], &[]));
        assert_eq!(suggest_key(&c, &[]), [0]);
        assert!(suggest_key(&Columns::default(), &[]).is_empty());
    }

    #[test]
    fn copies_both_values_of_a_changed_row() {
        let before = result(&["id", "note"], &[&[Some("1"), Some("a\tb")], &[Some("2"), Some("x")]]);
        let after = result(&["id", "note"], &[&[Some("1"), None], &[Some("3"), Some("y")]]);
        let columns = columns(&before, &after);
        let rows = run(&before, &after, &["id"]).rows;
        assert_eq!(tsv(&before, &after, &columns, rows), "change\tid\tnote\nchanged (before)\t1\t\"a\tb\"\nchanged (after)\t1\tNULL\nremoved\t2\tx\nadded\t3\ty");
    }

    #[test]
    fn stops_when_asked() {
        let rs = result(&["id"], &[&[Some("1")]]);
        assert_eq!(compare(&rs, &rs, &columns(&rs, &rs), &[0], &AtomicBool::new(true)), None);
    }

    /// Reversed, so nothing can match by place; every tenth row changed.
    #[test]
    fn a_large_result_is_compared_whole() {
        const ROWS: usize = 200_000;
        let make = |ids: &mut dyn Iterator<Item = usize>, changed: bool| {
            let mut rs = ResultSet::new(vec!["id".into(), "v".into()], vec![]);
            let mut chunk = Chunk::new(2);
            for (i, id) in ids.enumerate() {
                chunk.push(Some(&id.to_string()));
                chunk.push(Some(if changed && id % 10 == 0 { "new" } else { "old" }));
                if i % 1000 == 999 {
                    rs.append(std::mem::replace(&mut chunk, Chunk::new(2)));
                }
            }
            rs
        };
        let found = run(&make(&mut (0..ROWS), false), &make(&mut (0..ROWS).rev(), true), &["id"]);
        assert_eq!((found.count(Change::Changed), found.rows.len(), found.same), (ROWS / 10, ROWS / 10, ROWS - ROWS / 10));
        assert_eq!(found.rows[1], Row::Changed(10, ROWS - 11));
    }
}
