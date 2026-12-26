//! Following foreign keys from a browsed row, and going back: what a row
//! links to, and the places left behind. No GPUI.

use yadbc_core::{Dialect, ResultSet};
use yadbc_core::schema::{self, Browse, ForeignKey, Schema};

use super::columns::Selected;

/// Where a link goes from one row: the rows it references, or that reference it.
#[derive(Debug, PartialEq)]
pub(super) struct Link {
    /// "customers where id = 5".
    pub label: String,
    /// The page to open; `None` when a key column is NULL, so there's nothing to find.
    pub target: Option<Browse>,
    /// The browsed table's columns this link reads.
    pub columns: Vec<String>,
    /// The other table, as the label names it.
    table: String,
}

/// The links of one row of `schema.table`, whose `columns` hold `values`
/// (NULL as `None`): first the rows it references, then those that reference it.
pub(super) fn links(
    schemas: &[Schema],
    schema: &str,
    table: &str,
    columns: &[String],
    values: &[Option<String>],
    dialect: Dialect,
) -> (Vec<Link>, Vec<Link>) {
    let value = |name: &str| columns.iter().position(|c| c == name).map(|i| values.get(i).cloned().flatten());
    let keys = schema::find(schemas, schema, table).map(|t| &t.references[..]).unwrap_or_default();
    let outgoing = keys
        .iter()
        .filter_map(|fk| {
            let found: Option<Vec<_>> = fk.columns.iter().map(|c| value(c)).collect();
            let mut link = link(schemas, schema, &fk.ref_schema, &fk.ref_table, &fk.ref_columns, &fk.columns, found?, dialect);
            // Two keys to one table (a buyer and a seller): say which this is.
            let same = |k: &&ForeignKey| (&k.ref_schema, &k.ref_table) == (&fk.ref_schema, &fk.ref_table);
            if link.target.is_some() && keys.iter().filter(same).count() > 1 {
                link.label += &format!(" (by {})", fk.columns.join(", "));
            }
            Some(link)
        })
        .collect();
    let incoming = schema::referencing(schemas, schema, table)
        .filter_map(|(s, t, fk)| {
            let found: Option<Vec<_>> = fk.ref_columns.iter().map(|c| value(c)).collect();
            Some(link(schemas, schema, s, &t.name, &fk.columns, &fk.ref_columns, found?, dialect))
        })
        .collect();
    (outgoing, incoming)
}

/// Closes the links that read a masked column of `rs`: their label, and the
/// filter and SQL they open, would show its value.
pub(super) fn hide_masked(links: &mut [Link], rs: &ResultSet) {
    for link in links {
        if let Some(name) = link.columns.iter().find(|name| rs.columns.iter().position(|c| c == *name).is_some_and(|i| rs.is_masked(i))) {
            (link.label, link.target) = (format!("{}: {name} is masked", link.table), None);
        }
    }
}

/// The link to the rows of `to_schema.to_table` whose `to_columns` equal
/// `values`, read from the browsed table's `from_columns`.
#[allow(clippy::too_many_arguments, reason = "two ends of a key, each a few names")]
fn link(
    schemas: &[Schema],
    schema: &str,
    to_schema: &str,
    to_table: &str,
    to_columns: &[String],
    from_columns: &[String],
    values: Vec<Option<String>>,
    dialect: Dialect,
) -> Link {
    // Another schema's table is named with it.
    let name = if to_schema == schema { to_table.to_string() } else { format!("{to_schema}.{to_table}") };
    let columns = from_columns.to_vec();
    if let Some(i) = values.iter().position(Option::is_none) {
        return Link { label: format!("{name}: {} is NULL", from_columns[i]), target: None, columns, table: name };
    }
    let values: Vec<String> = values.into_iter().flatten().collect();
    let types = schema::find(schemas, to_schema, to_table).map(|t| &t.columns[..]).unwrap_or_default();
    let data_type = |c: &str| types.iter().find(|t| t.name == c).map_or("", |t| t.data_type.as_str());
    let filter = to_columns
        .iter()
        .zip(&values)
        .map(|(c, v)| format!("{} = {}", dialect.ident(c), literal(dialect, v, data_type(c))))
        .collect::<Vec<_>>()
        .join(" and ");
    let shown = to_columns.iter().zip(&values).map(|(c, v)| format!("{c} = {}", short(v))).collect::<Vec<_>>().join(", ");
    Link { label: format!("{name} where {shown}"), target: Some(Browse { filter, ..Browse::new(to_schema, to_table) }), columns, table: name }
}

/// A value for a column of `data_type`: a number as is, where SQLite would
/// otherwise compare it as text; anything else quoted, which every database
/// converts to the column's type.
fn literal(dialect: Dialect, value: &str, data_type: &str) -> String {
    let number = value.parse::<f64>().is_ok_and(f64::is_finite) && !value.starts_with(['+', '.']) && !value.ends_with('.');
    let base = data_type.split(['(', ' ']).next().unwrap_or("").to_ascii_lowercase();
    let numeric = base.is_empty()
        || matches!(
            base.as_str(),
            "int" | "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2" | "int4" | "int8" | "numeric" | "decimal"
                | "real" | "double" | "float" | "float4" | "float8" | "serial" | "bigserial" | "smallserial"
        );
    if number && numeric { value.to_string() } else { dialect.literal(value) }
}

/// A value cut to fit a menu.
fn short(value: &str) -> String {
    const MAX: usize = 40;
    let line = value.lines().next().unwrap_or("");
    match line.chars().count() > MAX || line.len() < value.len() {
        true => format!("{}…", line.chars().take(MAX).collect::<String>()),
        false => line.to_string(),
    }
}

/// Where a browsed table was left: the page, and the place on it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    pub browse: Browse,
    /// Data (0), structure (1) or SQL (2).
    pub view: usize,
    /// The row at the top of the grid.
    pub top: usize,
    pub selection: Selected,
}

/// Back and Forward between browsed tables, within one tab.
#[derive(Debug, Default)]
pub(super) struct History {
    back: Vec<Place>,
    forward: Vec<Place>,
}

impl History {
    /// Places kept each way; older ones are dropped.
    const KEEP: usize = 100;

    /// Leaving `from` for somewhere new: Back returns to it, and what was ahead is gone.
    pub fn leave(&mut self, from: Place) {
        if self.back.len() == Self::KEEP {
            self.back.remove(0);
        }
        self.back.push(from);
        self.forward.clear();
    }

    /// The place before `current`, which Forward then returns to.
    pub fn back(&mut self, current: Place) -> Option<Place> {
        let to = self.back.pop()?;
        self.forward.push(current);
        Some(to)
    }

    /// The place `back` left, which Back then returns from.
    pub fn forward(&mut self, current: Place) -> Option<Place> {
        let to = self.forward.pop()?;
        self.back.push(current);
        Some(to)
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::table::TableSelection;
    use crate::query_view::columns::Columns;
    use yadbc_core::schema::{Column, Table, TableKind};

    use super::*;

    fn table(name: &str, columns: &[(&str, &str)], references: Vec<ForeignKey>) -> Table {
        Table {
            name: name.into(),
            kind: TableKind::Table,
            columns: columns
                .iter()
                .map(|(n, t)| Column { name: (*n).into(), data_type: (*t).into(), nullable: true, primary_key: *n == "id" })
                .collect(),
            indexes: vec![],
            foreign_keys: vec![],
            triggers: vec![],
            references,
        }
    }

    fn fk(columns: &[&str], schema: &str, table: &str, ref_columns: &[&str]) -> ForeignKey {
        ForeignKey {
            name: columns.join("_"),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            ref_schema: schema.into(),
            ref_table: table.into(),
            ref_columns: ref_columns.iter().map(|c| c.to_string()).collect(),
        }
    }

    /// Orders reference their customer twice (buyer, seller) and a composite
    /// address key; lines reference orders; audit, in another schema, too.
    fn shop() -> Vec<Schema> {
        let tables = vec![
            table("addresses", &[("cust", "bigint"), ("n", "int")], vec![]),
            table("customers", &[("id", "bigint"), ("name", "text")], vec![]),
            table(
                "lines",
                &[("order_id", "bigint")],
                vec![fk(&["order_id"], "public", "orders", &["id"])],
            ),
            table(
                "orders",
                &[("id", "bigint"), ("buyer", "bigint"), ("seller", "bigint"), ("cust", "bigint"), ("n", "int"), ("code", "text")],
                vec![
                    fk(&["buyer"], "public", "customers", &["id"]),
                    fk(&["seller"], "public", "customers", &["id"]),
                    fk(&["cust", "n"], "public", "addresses", &["cust", "n"]),
                ],
            ),
        ];
        let audit = table("log", &[("order_id", "bigint")], vec![fk(&["order_id"], "public", "orders", &["id"])]);
        vec![
            Schema { name: "public".into(), tables, functions: vec![] },
            Schema { name: "audit".into(), tables: vec![audit], functions: vec![] },
        ]
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_row_links_to_what_it_references_and_what_references_it() {
        let columns = strings(&["id", "buyer", "seller", "cust", "n", "code"]);
        let values = vec![Some("7".into()), Some("1".into()), None, Some("1".into()), Some("2".into()), Some("x".into())];
        let (out, inc) = links(&shop(), "public", "orders", &columns, &values, Dialect::POSTGRES);
        let labels: Vec<_> = out.iter().chain(&inc).map(|l| (l.label.as_str(), l.target.as_ref().map(|b| b.filter.as_str()))).collect();
        assert_eq!(
            labels,
            [
                ("customers where id = 1 (by buyer)", Some("\"id\" = 1")),
                // Two keys to one table stay apart; a NULL one leads nowhere.
                ("customers: seller is NULL", None),
                ("addresses where cust = 1, n = 2", Some("\"cust\" = 1 and \"n\" = 2")),
                ("lines where order_id = 7", Some("\"order_id\" = 7")),
                ("audit.log where order_id = 7", Some("\"order_id\" = 7")),
            ]
        );
        let target = out[0].target.as_ref().unwrap();
        assert_eq!((target.schema.as_str(), target.table.as_str(), target.page, &target.order), ("public", "customers", 0, &None));
        assert_eq!(inc[1].target.as_ref().unwrap().schema, "audit");
        assert_eq!(out[2].columns, strings(&["cust", "n"]));
        assert_eq!(inc[0].columns, strings(&["id"]));
    }

    #[test]
    fn links_through_a_masked_column_show_nothing_and_lead_nowhere() {
        let columns = strings(&["id", "buyer", "seller", "cust", "n", "code"]);
        let values: Vec<_> = ["7", "1", "2", "4242", "2", "x"].map(|v| Some(v.to_string())).to_vec();
        let (mut out, _) = links(&shop(), "public", "orders", &columns, &values, Dialect::POSTGRES);
        let cust = strings(&["cust"]);
        out.push(link(&shop(), "public", "public", "order items", &cust, &cust, vec![Some("4242".into())], Dialect::POSTGRES));
        hide_masked(&mut out, &ResultSet::new(columns, vec![false, false, false, true, false, false]));
        assert_eq!((out[2].label.as_str(), &out[2].target), ("addresses: cust is masked", &None));
        assert_eq!(out.last().unwrap().label, "order items: cust is masked");
        assert!(out[0].target.is_some() && out[1].target.is_some(), "other keys still open");
    }

    #[test]
    fn a_table_without_keys_or_a_missing_column_has_no_links() {
        let (out, inc) = links(&shop(), "public", "customers", &strings(&["name"]), &[Some("a".into())], Dialect::POSTGRES);
        assert!(out.is_empty() && inc.is_empty(), "no id column in the result");
        let (out, inc) = links(&shop(), "public", "nowhere", &strings(&["id"]), &[Some("1".into())], Dialect::POSTGRES);
        assert!(out.is_empty() && inc.is_empty());
    }

    #[test]
    fn values_are_quoted_unless_numbers_for_numeric_columns() {
        assert_eq!(literal(Dialect::POSTGRES, "42", "bigint"), "42");
        assert_eq!(literal(Dialect::POSTGRES, "4.5", "numeric(10,2)"), "4.5");
        assert_eq!(literal(Dialect::MYSQL, "7", "int unsigned"), "7");
        assert_eq!(literal(Dialect::POSTGRES, "42", "text"), "'42'", "digits in a text column stay text");
        assert_eq!(literal(Dialect::POSTGRES, "42", "interval"), "'42'");
        assert_eq!(literal(Dialect::SQLITE, "42", ""), "42", "SQLite's untyped columns compare by value");
        assert_eq!(literal(Dialect::SQLITE, "NaN", ""), "'NaN'");
        assert_eq!(literal(Dialect::SQLITE, "1e999", "real"), "'1e999'");
        assert_eq!(literal(Dialect::POSTGRES, "O'Brien", "text"), "'O''Brien'");
        assert_eq!(literal(Dialect::MYSQL, "a\\b", "varchar(9)"), "'a\\\\b'");
        assert_eq!(literal(Dialect::POSTGRES, "0x1F", "int"), "'0x1F'");
    }

    #[test]
    fn long_values_are_cut_in_labels() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("line one\nline two"), "line one…");
        assert_eq!(short(&"é".repeat(50)), format!("{}…", "é".repeat(40)));
    }

    fn place(table: &str) -> Place {
        Place { browse: Browse::new("s", table), view: 0, top: 0, selection: Selected::NONE }
    }

    #[test]
    fn back_and_forward_retrace_the_places_left() {
        let mut h = History::default();
        assert!(!h.can_go_back() && !h.can_go_forward());
        assert_eq!(h.back(place("a")), None);
        let mut orders = place("orders");
        (orders.browse.filter, orders.browse.page, orders.top, orders.selection) = ("id > 3".into(), 2, 40, Selected::new(TableSelection::Cell(45, 1), &Columns::all(2), &["id".into(), "note".into()]));
        h.leave(orders.clone());
        h.leave(place("customers"));
        assert_eq!(h.back(place("lines")), Some(place("customers")));
        assert_eq!(h.back(place("customers")), Some(orders.clone()), "filter, page, scroll and selection come back");
        assert!(!h.can_go_back());
        assert_eq!(h.forward(orders.clone()), Some(place("customers")));
        assert_eq!(h.forward(place("customers")), Some(place("lines")));
        assert!(!h.can_go_forward());
        // Going somewhere new from the middle drops what was ahead.
        h.back(place("lines"));
        h.leave(place("customers"));
        assert!(!h.can_go_forward());
        assert_eq!(h.back(place("x")), Some(place("customers")));
    }

    #[test]
    fn history_keeps_the_latest_places() {
        let mut h = History::default();
        for i in 0..History::KEEP + 5 {
            h.leave(place(&i.to_string()));
        }
        let mut n = 0;
        while h.back(place("now")).is_some() {
            n += 1;
        }
        assert_eq!(n, History::KEEP);
    }
}
