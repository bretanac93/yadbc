//! A diagram of a database's tables and the foreign keys between them: which to
//! show, where each goes, and the picture as SVG. The app draws the same boxes.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use crate::schema::{Schema, TableKind};

/// A schema with no more tables than this shows whole at first.
const WHOLE: usize = 40;
/// Of a larger one, its most connected tables; and how many expanding adds.
const SOME: usize = 30;
/// Columns a box shows; keys always are.
const ROWS: usize = 12;

pub const HEADER: f32 = 28.;
pub const ROW: f32 = 20.;
/// Around the diagram, and between boxes of a layer.
const GAP: f32 = 32.;
/// Between layers, where the lines run.
const LAYER_GAP: f32 = 96.;
/// Taller layers go on in another column.
const TALLEST: f32 = 1600.;

/// Every table of a catalog, and those only named by a foreign key.
#[derive(Debug, Default)]
pub struct Graph {
    pub tables: Vec<Table>,
    pub links: Vec<Link>,
    by_name: HashMap<(String, String), usize>,
    /// For each table, those it's linked to either way, without itself.
    neighbors: Vec<BTreeSet<usize>>,
}

#[derive(Debug)]
pub struct Table {
    pub schema: String,
    pub name: String,
    /// The ones its box shows, in the table's order.
    pub columns: Vec<Column>,
    /// How many more it has.
    pub more: usize,
    /// Whether the catalog has it. If not, it's one this user can't see, or
    /// that doesn't exist.
    pub found: bool,
}

#[derive(Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub primary_key: bool,
    pub foreign_key: bool,
}

/// A foreign key, from the table that has it to the one it references.
#[derive(Debug, PartialEq)]
pub struct Link {
    pub name: String,
    pub from: usize,
    pub to: usize,
    /// Column by column: rows of the two tables' boxes.
    pub columns: Vec<(usize, usize)>,
}

impl Graph {
    /// Views are left out: they have no keys.
    pub fn new(schemas: &[Schema]) -> Self {
        let mut graph = Self::default();
        // The columns foreign keys point to show too, though not all are primary keys.
        let mut referenced: HashMap<(&str, &str), BTreeSet<&str>> = HashMap::new();
        for fk in schemas.iter().flat_map(|s| &s.tables).flat_map(|t| &t.references) {
            referenced.entry((&fk.ref_schema, &fk.ref_table)).or_default().extend(fk.ref_columns.iter().map(String::as_str));
        }
        for s in schemas {
            for t in s.tables.iter().filter(|t| matches!(t.kind, TableKind::Table | TableKind::ForeignTable)) {
                let foreign: BTreeSet<&str> = t.references.iter().flat_map(|fk| &fk.columns).map(String::as_str).collect();
                let targets = referenced.get(&(s.name.as_str(), t.name.as_str()));
                let is_key = |c: &crate::schema::Column| c.primary_key || foreign.contains(c.name.as_str()) || targets.is_some_and(|r| r.contains(c.name.as_str()));
                let mut others = ROWS.saturating_sub(t.columns.iter().filter(|c| is_key(c)).count());
                let shown = t.columns.iter().filter(|c| {
                    let room = others > 0;
                    if room && !is_key(c) {
                        others -= 1;
                    }
                    room || is_key(c)
                });
                let columns: Vec<Column> = shown
                    .map(|c| Column { name: c.name.clone(), data_type: c.data_type.clone(), primary_key: c.primary_key, foreign_key: foreign.contains(c.name.as_str()) })
                    .collect();
                let more = t.columns.len() - columns.len();
                graph.add(Table { schema: s.name.clone(), name: t.name.clone(), columns, more, found: true });
            }
        }
        for s in schemas {
            for t in &s.tables {
                let Some(from) = graph.find(&s.name, &t.name) else { continue };
                for fk in &t.references {
                    let to = graph.find(&fk.ref_schema, &fk.ref_table).unwrap_or_else(|| {
                        graph.add(Table { schema: fk.ref_schema.clone(), name: fk.ref_table.clone(), columns: vec![], more: 0, found: false })
                    });
                    let pairs = fk.columns.iter().zip(&fk.ref_columns).filter_map(|(a, b)| Some((graph.row(from, a)?, graph.row(to, b)?)));
                    let columns = pairs.collect();
                    if from != to {
                        graph.neighbors[from].insert(to);
                        graph.neighbors[to].insert(from);
                    }
                    graph.links.push(Link { name: fk.name.clone(), from, to, columns });
                }
            }
        }
        graph
    }

    fn add(&mut self, table: Table) -> usize {
        let i = self.tables.len();
        self.by_name.insert((table.schema.clone(), table.name.clone()), i);
        self.tables.push(table);
        self.neighbors.push(BTreeSet::new());
        i
    }

    /// The row of a table's `column`. One that isn't in the catalog gets the rows
    /// that keys point to.
    fn row(&mut self, table: usize, column: &str) -> Option<usize> {
        let table = &mut self.tables[table];
        let at = table.columns.iter().position(|c| c.name == column);
        if at.is_none() && !table.found {
            table.columns.push(Column { name: column.into(), data_type: String::new(), primary_key: false, foreign_key: false });
            return Some(table.columns.len() - 1);
        }
        at
    }

    pub fn find(&self, schema: &str, table: &str) -> Option<usize> {
        self.by_name.get(&(schema.to_string(), table.to_string())).copied()
    }

    /// The most connected first, then by name.
    fn ranked(&self, tables: impl Iterator<Item = usize>) -> Vec<usize> {
        let mut all: Vec<usize> = tables.collect();
        all.sort_by_key(|&i| (std::cmp::Reverse(self.neighbors[i].len()), &self.tables[i].schema, &self.tables[i].name));
        all
    }

    /// What to show of `schema` at first: all of it and what it references, or,
    /// when that's a lot, its most connected tables.
    pub fn start(&self, schema: &str) -> BTreeSet<usize> {
        let own = self.ranked((0..self.tables.len()).filter(|&i| self.tables[i].found && self.tables[i].schema == schema));
        if own.len() > WHOLE {
            return own.into_iter().take(SOME).collect();
        }
        let mut shown: BTreeSet<usize> = own.iter().copied().collect();
        // Those in other schemas, or that can't be seen.
        let referenced: BTreeSet<usize> = self.links.iter().filter(|l| own.contains(&l.from) && !shown.contains(&l.to)).map(|l| l.to).collect();
        shown.extend(self.ranked(referenced.into_iter()).into_iter().take(WHOLE - own.len()));
        shown
    }

    /// `table`'s neighbors that aren't in `shown`.
    pub fn hidden(&self, table: usize, shown: &BTreeSet<usize>) -> usize {
        self.neighbors[table].difference(shown).count()
    }

    /// Adds `table` and its neighbors to `shown`: of many, some at a time.
    pub fn expand(&self, table: usize, shown: &mut BTreeSet<usize>) {
        shown.insert(table);
        let more = self.ranked(self.neighbors[table].difference(shown).copied());
        shown.extend(more.into_iter().take(SOME));
    }

    /// The links with both ends in `shown`.
    pub fn links_among<'a>(&'a self, shown: &'a BTreeSet<usize>) -> impl Iterator<Item = &'a Link> {
        self.links.iter().filter(|l| shown.contains(&l.from) && shown.contains(&l.to))
    }

    /// "team_id → public.teams.id", or with several columns in parentheses.
    pub fn describe(&self, link: &Link) -> String {
        let names = |table: usize, side: fn(&(usize, usize)) -> usize| {
            let names: Vec<&str> = link.columns.iter().map(|pair| self.tables[table].columns[side(pair)].name.as_str()).collect();
            if names.len() == 1 { names[0].to_string() } else { format!("({})", names.join(", ")) }
        };
        let to = &self.tables[link.to];
        format!("{} → {}.{}.{}", names(link.from, |p| p.0), to.schema, to.name, names(link.to, |p| p.1))
    }
}

/// Where a table's box is, in the diagram's own units: pixels at 100%.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub table: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Places the boxes of `shown` so lines run from the tables that reference, on
/// the right, to those they reference, on the left. Tables with no line come last,
/// in a grid below. The same tables always get the same places.
pub fn layout(graph: &Graph, shown: &BTreeSet<usize>) -> Vec<Place> {
    let tables: Vec<usize> = shown.iter().copied().collect();
    let at: HashMap<usize, usize> = tables.iter().enumerate().map(|(i, t)| (*t, i)).collect();
    // By position in `tables`: whom each references, and both ways.
    let mut references = vec![BTreeSet::new(); tables.len()];
    let mut linked = references.clone();
    for link in graph.links_among(shown).filter(|l| l.from != l.to) {
        let (from, to) = (at[&link.from], at[&link.to]);
        references[from].insert(to);
        linked[from].insert(to);
        linked[to].insert(from);
    }
    let layer = layers(&references);
    let sizes: Vec<(f32, f32)> = tables.iter().map(|&t| size(&graph.tables[t])).collect();

    let mut columns: Vec<Vec<usize>> = vec![vec![]; layer.iter().max().map_or(0, |l| l + 1)];
    let (connected, alone): (Vec<usize>, Vec<usize>) = (0..tables.len()).partition(|&i| !linked[i].is_empty());
    connected.iter().for_each(|&i| columns[layer[i]].push(i));
    untangle(&mut columns, &linked);

    let mut places = vec![];
    let mut place = |i: usize, x: f32, y: f32| places.push(Place { table: tables[i], x, y, w: sizes[i].0, h: sizes[i].1 });
    let (mut x, mut bottom) = (GAP, 0f32);
    let wrapped: Vec<Vec<Vec<usize>>> = columns.iter().map(|c| wrap(c, |i| sizes[i].1)).collect();
    let height = |column: &[usize]| column.iter().map(|&i| sizes[i].1 + GAP).sum::<f32>();
    let tallest = wrapped.iter().flatten().map(|c| height(c)).fold(0., f32::max);
    for part in &wrapped {
        for (n, column) in part.iter().enumerate() {
            // Level with the middle of the others.
            let mut y = GAP + (tallest - height(column)) / 2.;
            for &i in column {
                place(i, x, y);
                y += sizes[i].1 + GAP;
            }
            bottom = bottom.max(y);
            x += column.iter().map(|&i| sizes[i].0).fold(0., f32::max) + if n + 1 == part.len() { LAYER_GAP } else { GAP };
        }
    }
    // As wide as the rest, or roughly square on its own.
    let area: f32 = alone.iter().map(|&i| (sizes[i].0 + GAP) * (sizes[i].1 + GAP)).sum();
    let width = x.max(area.sqrt() * 1.4);
    let (mut x, mut y, mut tall) = (GAP, bottom.max(GAP), 0f32);
    for i in alone {
        if x > GAP && x + sizes[i].0 > width {
            (x, y, tall) = (GAP, y + tall + GAP, 0.);
        }
        place(i, x, y);
        x += sizes[i].0 + GAP;
        tall = tall.max(sizes[i].1);
    }
    places
}

/// Each table's distance from those that reference nothing. In a cycle, the
/// reference that closes it doesn't count.
fn layers(references: &[BTreeSet<usize>]) -> Vec<usize> {
    #[derive(Clone, PartialEq)]
    enum Visit {
        New,
        Under,
        Done,
    }
    let mut layer = vec![0; references.len()];
    let mut visits = vec![Visit::New; references.len()];
    for start in 0..references.len() {
        if visits[start] != Visit::New {
            continue;
        }
        // Not recursive: a chain can be as long as there are tables.
        visits[start] = Visit::Under;
        let mut path = vec![(start, references[start].iter())];
        while let Some((i, rest)) = path.last_mut() {
            let i = *i;
            match rest.next() {
                Some(&next) if visits[next] == Visit::New => {
                    visits[next] = Visit::Under;
                    path.push((next, references[next].iter()));
                }
                Some(&next) if visits[next] == Visit::Done => layer[i] = layer[i].max(layer[next] + 1),
                Some(_) => {}
                None => {
                    visits[i] = Visit::Done;
                    path.pop();
                    if let Some((parent, _)) = path.last() {
                        layer[*parent] = layer[*parent].max(layer[i] + 1);
                    }
                }
            }
        }
    }
    layer
}

/// Orders each layer by where its tables' neighbors are, so fewer lines cross.
fn untangle(columns: &mut [Vec<usize>], linked: &[BTreeSet<usize>]) {
    let mut height = vec![0f32; linked.len()];
    let note = |column: &[usize], height: &mut [f32]| column.iter().enumerate().for_each(|(n, &i)| height[i] = (n as f32 + 0.5) / column.len() as f32);
    columns.iter().for_each(|c| note(c, &mut height));
    for round in 0..6 {
        let order: Vec<usize> = if round % 2 == 0 { (0..columns.len()).collect() } else { (0..columns.len()).rev().collect() };
        for c in order {
            let middle = |i: &usize| linked[*i].iter().map(|&n| height[n]).sum::<f32>() / linked[*i].len().max(1) as f32;
            // Stable, so ties stay by name.
            columns[c].sort_by(|a, b| middle(a).total_cmp(&middle(b)));
            note(&columns[c], &mut height);
        }
    }
}

/// `column` in parts no taller than [`TALLEST`], unless one box alone is.
fn wrap(column: &[usize], height: impl Fn(usize) -> f32) -> Vec<Vec<usize>> {
    let mut parts: Vec<Vec<usize>> = vec![];
    let mut used = 0.;
    for &i in column {
        if parts.is_empty() || used + height(i) > TALLEST {
            parts.push(vec![]);
            used = 0.;
        }
        used += height(i) + GAP;
        parts.last_mut().expect("one was just added if there was none").push(i);
    }
    parts
}

/// The text of a box's last row, when not all columns show.
pub fn more_label(table: &Table) -> Option<String> {
    (table.more > 0).then(|| format!("+{} more {}", table.more, if table.more == 1 { "column" } else { "columns" }))
}

/// Said in the box of a table that isn't in the catalog.
pub const NOT_FOUND: &str = "Not visible to this user";

fn size(table: &Table) -> (f32, f32) {
    let title = table.name.chars().count() + table.schema.chars().count() + 8;
    let widest = table.columns.iter().map(|c| c.name.chars().count() + c.data_type.chars().count() + 6).max().unwrap_or(0);
    let note = if table.found { 0 } else { NOT_FOUND.len() };
    let rows = table.columns.len() + usize::from(table.more > 0) + usize::from(!table.found);
    ((title.max(widest).max(note) as f32 * 7.).clamp(180., 340.), HEADER + rows as f32 * ROW + 6.)
}

/// The far corner of the diagram.
pub fn extent(places: &[Place]) -> (f32, f32) {
    let far = |f: fn(&Place) -> f32| places.iter().map(f).fold(0., f32::max) + GAP;
    (far(|p| p.x + p.w), far(|p| p.y + p.h))
}

/// A line from a column to the one it references: its ends and the points it
/// bends toward, for a cubic curve.
pub fn curve(from: &Place, to: &Place, (a, b): (usize, usize)) -> [(f32, f32); 4] {
    let row = |p: &Place, n: usize| p.y + HEADER + (n as f32 + 0.5) * ROW;
    let (y1, y2) = (row(from, a), row(to, b));
    // Out of the sides that face each other; both on the right when one box is
    // above the other, or it's a table's own key.
    let (x1, x2, out1, out2) = if from.x > to.x + to.w {
        (from.x, to.x + to.w, -1., 1.)
    } else if to.x > from.x + from.w {
        (from.x + from.w, to.x, 1., -1.)
    } else {
        (from.x + from.w, to.x + to.w, 1., 1.)
    };
    let bend = if out1 == out2 { 40. } else { ((x1 - x2).abs() / 2.).clamp(24., 160.) };
    [(x1, y1), (x1 + out1 * bend, y1), (x2 + out2 * bend, y2), (x2, y2)]
}

/// The picture's colors, as CSS has them.
#[derive(Clone, Debug)]
pub struct Colors {
    pub background: String,
    pub surface: String,
    pub text: String,
    pub muted: String,
    pub border: String,
    pub line: String,
}

/// The diagram as an SVG file.
pub fn svg(graph: &Graph, places: &[Place], colors: &Colors) -> String {
    let (w, h) = extent(places);
    let Colors { background, surface, text, muted, border, line } = colors;
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\" font-family=\"sans-serif\" font-size=\"12\">\n<rect width=\"100%\" height=\"100%\" fill=\"{background}\"/>\n"
    );
    // Writing to a string can't fail.
    let shown: BTreeSet<usize> = places.iter().map(|p| p.table).collect();
    let at: HashMap<usize, &Place> = places.iter().map(|p| (p.table, p)).collect();
    for link in graph.links_among(&shown) {
        for &pair in &link.columns {
            let [a, b, c, d] = curve(at[&link.from], at[&link.to], pair);
            let _ = writeln!(
                out,
                "<path d=\"M{} {}C{} {} {} {} {} {}\" fill=\"none\" stroke=\"{line}\" stroke-width=\"1.5\"/><circle cx=\"{}\" cy=\"{}\" r=\"3\" fill=\"{line}\"/>",
                a.0, a.1, b.0, b.1, c.0, c.1, d.0, d.1, d.0, d.1
            );
        }
    }
    for p in places {
        let table = &graph.tables[p.table];
        let dash = if table.found { "" } else { " stroke-dasharray=\"4 3\"" };
        let Place { x, y, w, h, .. } = *p;
        let _ = writeln!(out, "<rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" rx=\"6\" fill=\"{surface}\" stroke=\"{border}\"{dash}/>");
        let room = ((w - 20.) / 7.) as usize;
        let name = elide(&table.name, room);
        let schema = elide(&table.schema, room.saturating_sub(name.chars().count() + 1));
        let _ = writeln!(
            out,
            "<text x=\"{}\" y=\"{}\" fill=\"{text}\" font-weight=\"600\">{}<tspan dx=\"6\" fill=\"{muted}\" font-weight=\"400\">{}</tspan></text>",
            x + 10., y + 18., escape(&name), escape(&schema)
        );
        let _ = writeln!(out, "<path d=\"M{x} {}H{}\" stroke=\"{border}\"/>", y + HEADER, x + w);
        let mut baseline = y + HEADER + 14.;
        for c in &table.columns {
            let key = key_label(c);
            let name = elide(&c.name, room.saturating_sub(3));
            let data_type = elide(&c.data_type, room.saturating_sub(name.chars().count() + 4));
            let _ = writeln!(
                out,
                "<text x=\"{}\" y=\"{baseline}\" fill=\"{muted}\" font-size=\"9\">{key}</text><text x=\"{}\" y=\"{baseline}\" fill=\"{text}\">{}</text><text x=\"{}\" y=\"{baseline}\" fill=\"{muted}\" text-anchor=\"end\">{}</text>",
                x + 10., x + 30., escape(&name), x + w - 10., escape(&data_type)
            );
            baseline += ROW;
        }
        let note = if table.found { more_label(table) } else { Some(NOT_FOUND.into()) };
        if let Some(note) = note {
            let _ = writeln!(out, "<text x=\"{}\" y=\"{baseline}\" fill=\"{muted}\">{note}</text>", x + 10.);
        }
    }
    out + "</svg>\n"
}

/// "PK", "FK" or nothing; a primary key that's also a foreign one is told by its line.
pub fn key_label(column: &Column) -> &'static str {
    match (column.primary_key, column.foreign_key) {
        (true, _) => "PK",
        (_, true) => "FK",
        _ => "",
    }
}

fn elide(text: &str, room: usize) -> String {
    if text.chars().count() <= room { text.into() } else { text.chars().take(room.saturating_sub(1)).chain(['…']).collect() }
}

/// Text for SVG, less what XML can't hold.
fn escape(text: &str) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{self, ForeignKey};

    fn table(name: &str, columns: &[&str], references: &[(&[&str], &str, &str, &[&str])]) -> schema::Table {
        let strings = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        schema::Table {
            name: name.into(),
            kind: TableKind::Table,
            columns: columns.iter().map(|c| schema::Column { name: c.to_string(), data_type: "int".into(), nullable: true, primary_key: *c == "id" }).collect(),
            indexes: vec![],
            foreign_keys: vec![],
            triggers: vec![],
            references: references
                .iter()
                .map(|(columns, s, t, to)| ForeignKey { name: format!("{name}_fk"), columns: strings(columns), ref_schema: s.to_string(), ref_table: t.to_string(), ref_columns: strings(to) })
                .collect(),
        }
    }

    fn schema(name: &str, tables: Vec<schema::Table>) -> Schema {
        Schema { name: name.into(), tables, functions: vec![] }
    }

    /// A hub with `n` tables that reference it.
    fn star(n: usize) -> Graph {
        let mut tables = vec![table("hub", &["id"], &[])];
        tables.extend((0..n).map(|i| table(&format!("t{i:04}"), &["id", "hub_id"], &[(&["hub_id"], "s", "hub", &["id"])])));
        Graph::new(&[schema("s", tables)])
    }

    fn overlaps(places: &[Place]) -> bool {
        places.iter().enumerate().any(|(i, a)| places[i + 1..].iter().any(|b| a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h))
    }

    #[test]
    fn links_composite_cross_schema_and_unseen_tables() {
        let graph = Graph::new(&[
            schema("app", vec![
                table("lines", &["id", "order_id", "order_day"], &[(&["order_id", "order_day"], "sales", "orders", &["id", "day"])]),
                table("audit", &["id", "who"], &[(&["who"], "secret", "people", &["code"])]),
            ]),
            schema("sales", vec![table("orders", &["id", "day"], &[])]),
        ]);
        let people = graph.find("secret", "people").unwrap();
        assert!(!graph.tables[people].found);
        assert_eq!(graph.links[0].columns, [(1, 0), (2, 1)]);
        assert_eq!(graph.describe(&graph.links[0]), "(order_id, order_day) → sales.orders.(id, day)");
        assert_eq!(graph.describe(&graph.links[1]), "who → secret.people.code");
        // Both of the other schemas' tables come along.
        assert_eq!(graph.start("app").len(), 4);
        assert_eq!(graph.start("sales").len(), 1);
        assert_eq!(graph.hidden(graph.find("sales", "orders").unwrap(), &graph.start("sales")), 1);
    }

    #[test]
    fn a_wide_table_shows_its_keys_and_says_how_many_more() {
        let mut names: Vec<String> = (0..50).map(|i| format!("c{i}")).collect();
        names.push("team".into());
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let graph = Graph::new(&[schema("s", vec![table("wide", &names, &[(&["team"], "s", "teams", &["code"])]), table("teams", &["code"], &[])])]);
        let wide = &graph.tables[0];
        assert_eq!((wide.columns.len(), wide.more), (ROWS, 51 - ROWS));
        assert_eq!(wide.columns.last().map(|c| (c.name.as_str(), key_label(c))), Some(("team", "FK")));
        assert_eq!(graph.links[0].columns, [(ROWS - 1, 0)]);
    }

    #[test]
    fn a_large_schema_starts_small_and_grows() {
        let graph = star(500);
        let mut shown = graph.start("s");
        assert_eq!(shown.len(), SOME);
        let hub = graph.find("s", "hub").unwrap();
        assert!(shown.contains(&hub), "the most connected");
        let hidden = graph.hidden(hub, &shown);
        graph.expand(hub, &mut shown);
        assert_eq!(graph.hidden(hub, &shown), hidden - SOME);
        assert_eq!(star(WHOLE - 1).start("s").len(), WHOLE);
    }

    #[test]
    fn references_run_one_way_even_around_a_cycle() {
        let graph = Graph::new(&[schema("s", vec![
            table("a", &["id", "b"], &[(&["b"], "s", "b", &["id"])]),
            table("b", &["id", "c"], &[(&["c"], "s", "c", &["id"])]),
            table("c", &["id", "a", "c"], &[(&["a"], "s", "a", &["id"]), (&["c"], "s", "c", &["id"])]),
            table("d", &["id", "a"], &[(&["a"], "s", "a", &["id"])]),
            table("alone", &["id"], &[]),
        ])]);
        let places = layout(&graph, &graph.start("s"));
        assert_eq!(places.len(), 5);
        assert!(!overlaps(&places));
        let x = |name: &str| places.iter().find(|p| graph.tables[p.table].name == name).unwrap().x;
        assert!(x("c") < x("b") && x("b") < x("a") && x("a") < x("d"));
        let alone = places.iter().find(|p| graph.tables[p.table].name == "alone").unwrap();
        assert!(places.iter().all(|p| p.table == alone.table || p.y + p.h <= alone.y), "below the rest");
    }

    #[test]
    fn everything_at_once_fits_without_overlapping() {
        let graph = star(3000);
        let all = (0..graph.tables.len()).collect();
        let started = std::time::Instant::now();
        let places = layout(&graph, &all);
        assert!(started.elapsed().as_secs() < 2, "{:?}", started.elapsed());
        assert_eq!(places.len(), 3001);
        assert!(!overlaps(&places));
        assert!(extent(&places).1 < TALLEST * 1.5);
        // A chain as long as it gets.
        let chain = (0..5000).map(|i| table(&format!("t{i:04}"), &["id", "next"], &[(&["next"], "s", &format!("t{:04}", i + 1), &["id"])])).collect();
        let graph = Graph::new(&[schema("s", chain)]);
        assert_eq!(layout(&graph, &(0..graph.tables.len()).collect()).len(), 5001);
    }

    #[test]
    fn svg_has_every_box_and_line_and_escapes_names() {
        let graph = Graph::new(&[schema("s", vec![table("a<b>&\u{1}", &["id", "x"], &[(&["x"], "gone", "t", &["id"])])])]);
        let places = layout(&graph, &graph.start("s"));
        let color = || "#123456".to_string();
        let colors = Colors { background: color(), surface: color(), text: color(), muted: color(), border: color(), line: color() };
        let svg = svg(&graph, &places, &colors);
        assert!(svg.contains("a&lt;b&gt;&amp;<tspan"), "{svg}");
        assert_eq!((svg.matches("rx=\"6\"").count(), svg.matches("<circle").count(), svg.matches("stroke-dasharray").count()), (2, 1, 1));
        assert!(svg.contains(NOT_FOUND));
    }
}
