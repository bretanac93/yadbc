//! What the keyboard palette can open and how a search ranks it. No GPUI here.

use std::path::PathBuf;
use std::rc::Rc;

use yadbc_core::schema::{Schema, TableKind};

/// What an item is. The order breaks ties between equally good matches, and
/// is the order things are listed in before anything is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Command,
    Connection,
    Script,
    Table,
    View,
    Function,
    Database,
    Schema,
    History,
    Theme,
}

impl Kind {
    /// The kind in words, for people who don't see the icon.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Command => "command",
            Kind::Connection => "connection",
            Kind::Script => "script",
            Kind::Table => "table",
            Kind::View => "view",
            Kind::Function => "function",
            Kind::Database => "database",
            Kind::Schema => "schema",
            Kind::History => "history",
            Kind::Theme => "theme",
        }
    }
}

/// What opening an item does.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// Runs the palette's command at this index.
    Command(usize),
    /// Shows the open connection the item belongs to.
    Connection,
    /// Connects to the saved connection with this id.
    Saved(String),
    Database(String),
    Schema(String),
    Table { schema: String, table: String },
    Script(PathBuf),
    /// Puts SQL in a new tab, to review: a function's definition, a past statement.
    Sql(String),
    /// Applies and saves a theme; `None` follows the system.
    Theme(Option<String>),
}

/// Where items are: shared by every item there, as a catalog has thousands.
#[derive(Debug, Default, PartialEq)]
pub struct Place {
    /// Connection, database and schema, as shown beside the name.
    pub text: String,
    lower: String,
    schema: Option<String>,
}

impl Place {
    /// `parts` are joined for showing; `schema` also matches a typed `schema.table`.
    pub fn new(parts: &[&str], schema: Option<&str>) -> Rc<Self> {
        let mut parts: Vec<&str> = parts.iter().copied().chain(schema).filter(|p| !p.is_empty()).collect();
        // MySQL's schemas are its databases: don't say it twice.
        parts.dedup();
        let text = parts.join(" · ");
        Rc::new(Self { lower: text.to_lowercase(), schema: schema.map(str::to_lowercase), text })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    lower: String,
    pub place: Rc<Place>,
    /// The open connection it belongs to, by position in the palette's list of them.
    pub source: Option<usize>,
    pub target: Target,
}

impl Item {
    pub fn new(kind: Kind, name: impl Into<String>, place: &Rc<Place>, source: Option<usize>, target: Target) -> Self {
        let name = name.into();
        Self { kind, lower: name.to_lowercase(), name, place: place.clone(), source, target }
    }

    /// A past statement: shown on one line, cut short, but found by any of its text.
    pub fn statement(sql: String, place: &Rc<Place>, source: usize) -> Self {
        let line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        let name = line.chars().take(200).collect();
        Self { kind: Kind::History, lower: line.to_lowercase(), name, place: place.clone(), source: Some(source), target: Target::Sql(sql) }
    }
}

/// Added per tier of match, so no difference within a tier outweighs a better one.
const TIER: u32 = 1000;

/// How well `word` matches `name`, both lowercase; lower is better. Whole
/// name, its start, the start of a word in it, anywhere in it, then its
/// letters in order (`oi` for `order_items`), in as few pieces as possible.
fn fuzzy(name: &str, word: &str) -> Option<u32> {
    if name == word {
        return Some(0);
    }
    if name.starts_with(word) {
        return Some(TIER);
    }
    if let Some(tier) = contains(name, word) {
        return Some(tier);
    }
    let mut rest = name.chars();
    let mut pieces = 0;
    for wanted in word.chars() {
        let mut skipped = 0;
        loop {
            if rest.next()? == wanted {
                break;
            }
            skipped += 1;
        }
        if skipped > 0 {
            pieces += 1;
        }
    }
    Some(5 * TIER + pieces.min(TIER - 1))
}

/// The cost of `word` appearing in `text`, less at the start of a word.
fn contains(text: &str, word: &str) -> Option<u32> {
    let mut found = None;
    for (at, _) in text.match_indices(word) {
        if !text[..at].chars().next_back().is_some_and(char::is_alphanumeric) {
            return Some(2 * TIER);
        }
        found = Some(3 * TIER);
    }
    found
}

/// How well one word of the search matches `item`, by its name or its place.
fn word_cost(item: &Item, word: &str) -> Option<u32> {
    // The letters of a word turn up in order in nearly any long statement, so
    // history needs the word itself, and comes after names that have it.
    if item.kind == Kind::History {
        return contains(&item.lower, word).map(|_| 4 * TIER).or_else(|| place_cost(item, word));
    }
    let qualified = || {
        let (schema, name) = word.split_once('.')?;
        item.place.schema.as_ref().filter(|s| s.contains(schema))?;
        fuzzy(&item.lower, name)
    };
    fuzzy(&item.lower, word).or_else(qualified).or_else(|| place_cost(item, word))
}

fn place_cost(item: &Item, word: &str) -> Option<u32> {
    item.place.lower.contains(word).then_some(6 * TIER)
}

/// The best `limit` of `items` for `query`, best first, as positions in
/// `items`. Every word must match the name or the place. Equal matches put
/// the shorter name first, then go by [`Kind`], then keep their order.
pub fn rank(items: &[Item], query: &str, limit: usize) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(u32, usize, Kind, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let cost = words.iter().try_fold(0, |sum, word| Some(sum + word_cost(item, word)?))?;
            // Nothing typed: nothing to compare names by. Statements stay newest first.
            let length = if words.is_empty() || item.kind == Kind::History { 0 } else { item.lower.len() };
            Some((cost, length, item.kind, i))
        })
        .collect();
    // One letter matches most of a large catalog; only what shows needs sorting.
    if found.len() > limit {
        found.select_nth_unstable(limit);
        found.truncate(limit);
    }
    found.sort_unstable();
    found.into_iter().map(|(.., i)| i).collect()
}

/// A database's schemas, and the tables, views and functions in them. `place`
/// is the connection and database they're in.
pub fn objects(schemas: &[Schema], place: &[&str], source: usize) -> Vec<Item> {
    let mut items = vec![];
    let outside = Place::new(place, None);
    for schema in schemas {
        let inside = Place::new(place, Some(&schema.name));
        items.push(Item::new(Kind::Schema, &schema.name, &outside, Some(source), Target::Schema(schema.name.clone())));
        items.extend(schema.tables.iter().map(|t| {
            let kind = match t.kind {
                TableKind::Table | TableKind::ForeignTable => Kind::Table,
                TableKind::View | TableKind::MaterializedView => Kind::View,
            };
            Item::new(kind, &t.name, &inside, Some(source), Target::Table { schema: schema.name.clone(), table: t.name.clone() })
        }));
        items.extend(schema.functions.iter().map(|f| Item::new(Kind::Function, &f.name, &inside, Some(source), Target::Sql(f.definition.clone()))));
    }
    items
}

/// The themes to choose from, the `current` one first: the list opens on it, so
/// opening changes nothing.
pub fn themes(names: impl Iterator<Item = String>, current: Option<&str>) -> Vec<Item> {
    let (elsewhere, here) = (Place::new(&[], None), Place::new(&["Current"], None));
    let mut items: Vec<Item> = std::iter::once(None)
        .chain(names.map(Some))
        .map(|theme| {
            let place = if theme.as_deref() == current { &here } else { &elsewhere };
            let name = theme.clone().unwrap_or("System light or dark".into());
            Item::new(Kind::Theme, name, place, None, Target::Theme(theme))
        })
        .collect();
    // Stable: the rest keep their order.
    items.sort_by_key(|i| !Rc::ptr_eq(&i.place, &here));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str, place: &Rc<Place>, source: usize) -> Item {
        let target = Target::Table { schema: "public".into(), table: name.into() };
        Item::new(Kind::Table, name, place, Some(source), target)
    }

    fn names<'a>(items: &'a [Item], query: &str) -> Vec<&'a str> {
        rank(items, query, 50).into_iter().map(|i| items[i].name.as_str()).collect()
    }

    fn catalog(names: &[&str]) -> Vec<Item> {
        let place = Place::new(&["local", "shop"], Some("public"));
        names.iter().map(|n| table(n, &place, 0)).collect()
    }

    #[test]
    fn better_matches_come_first() {
        let items = catalog(&["o_r_d_e_r_s", "reorders", "old_orders", "orders_archive", "customers", "Orders"]);
        assert_eq!(names(&items, "orders"), ["Orders", "orders_archive", "old_orders", "reorders", "o_r_d_e_r_s"]);
    }

    #[test]
    fn letters_in_order_match_in_fewest_pieces() {
        let items = catalog(&["overdue_bills", "order_items", "items"]);
        assert_eq!(names(&items, "ordit"), ["order_items"]);
        assert_eq!(names(&items, "oi"), ["order_items", "overdue_bills"]);
        assert!(names(&items, "smeti").is_empty());
    }

    #[test]
    fn same_name_on_two_connections_is_told_apart_by_place() {
        let local = Place::new(&["local", "shop"], Some("public"));
        let production = Place::new(&["production", "shop"], Some("public"));
        let items = [table("orders", &local, 0), table("orders", &production, 1)];
        // Equal matches keep their order: the active connection's come first.
        assert_eq!(rank(&items, "orders", 50), [0, 1]);
        assert_ne!(items[0].place.text, items[1].place.text);
        assert_eq!(rank(&items, "orders prod", 50), [1]);
        assert_eq!(rank(&items, "local orders", 50), [0]);
    }

    #[test]
    fn a_schema_can_qualify_the_name() {
        let (public, audit) = (Place::new(&["local"], Some("public")), Place::new(&["local"], Some("audit")));
        let items = [table("orders", &public, 0), table("orders", &audit, 0)];
        assert_eq!(rank(&items, "audit.ord", 50), [1]);
        assert_eq!(rank(&items, "public.", 50), [0]);
    }

    #[test]
    fn history_needs_the_word_and_follows_names() {
        let place = Place::new(&["local"], None);
        let sql = |s: &str| Item::statement(s.into(), &place, 0);
        let items = [sql("select id, total from orders"), sql("select old, rd, ers from x"), table("reorders", &place, 0), sql("table orders")];
        assert_eq!(rank(&items, "orders", 50), [2, 0, 3]);
    }

    #[test]
    fn a_statement_is_one_short_line_found_by_all_its_text() {
        let place = Place::new(&["local"], None);
        let sql = format!("select\n  {}\nfrom orders", "a, ".repeat(100));
        let items = [Item::statement(sql.clone(), &place, 0)];
        assert_eq!(rank(&items, "orders", 50), [0]);
        assert!(items[0].name.starts_with("select a, a,") && items[0].name.chars().count() == 200);
        assert_eq!(items[0].target, Target::Sql(sql));
    }

    #[test]
    fn nothing_typed_lists_by_kind_and_keeps_the_order() {
        let place = Place::new(&["local"], None);
        let connection = |name: &str| Item::new(Kind::Connection, name, &place, Some(0), Target::Connection);
        let items = [table("a", &place, 0), connection("long name"), connection("b")];
        assert_eq!(rank(&items, "  ", 50), [1, 2, 0]);
    }

    #[test]
    fn large_catalogs_keep_the_best_and_only_as_many_as_asked() {
        let place = Place::new(&["local", "shop"], Some("public"));
        let mut items: Vec<Item> = (0..50_000).map(|i| table(&format!("orders_{i:05}"), &place, 0)).collect();
        items.push(table("orders", &place, 0));
        let found = rank(&items, "orders", 50);
        assert_eq!(found.len(), 50);
        assert_eq!(found[..3], [50_000, 0, 1]);
        assert!(rank(&[], "orders", 50).is_empty());
    }

    #[test]
    fn matches_beyond_ascii() {
        let items = catalog(&["Über_Straße", "名前テーブル"]);
        assert_eq!(names(&items, "über"), ["Über_Straße"]);
        assert_eq!(names(&items, "名テ"), ["名前テーブル"]);
    }

    #[test]
    fn a_catalog_lists_schemas_tables_views_and_functions() {
        use yadbc_core::schema::{Object, Table};
        let table = |name: &str, kind| Table {
            name: name.into(),
            kind,
            columns: vec![],
            indexes: vec![],
            foreign_keys: vec![],
            triggers: vec![],
            references: vec![],
        };
        let total = Object { name: "total".into(), detail: String::new(), definition: "create function total()".into() };
        let schemas = [Schema {
            name: "public".into(),
            tables: vec![table("orders", TableKind::Table), table("sales", TableKind::MaterializedView)],
            functions: vec![total],
        }];
        let items = objects(&schemas, &["local", "shop"], 3);
        let got: Vec<_> = items.iter().map(|i| (i.kind, i.name.as_str(), i.place.text.as_str(), i.source)).collect();
        assert_eq!(
            got,
            [
                (Kind::Schema, "public", "local · shop", Some(3)),
                (Kind::Table, "orders", "local · shop · public", Some(3)),
                (Kind::View, "sales", "local · shop · public", Some(3)),
                (Kind::Function, "total", "local · shop · public", Some(3)),
            ]
        );
        assert_eq!(items[3].target, Target::Sql("create function total()".into()));
    }

    #[test]
    fn themes_start_with_the_current_one() {
        let list = |current| themes(["Ayu", "Nord", "Nord Light"].map(String::from).into_iter(), current);
        assert_eq!(names(&list(Some("Nord")), ""), ["Nord", "System light or dark", "Ayu", "Nord Light"]);
        assert_eq!(names(&list(None), ""), ["System light or dark", "Ayu", "Nord", "Nord Light"]);
        // A theme whose file is gone: nothing to put first.
        assert_eq!(names(&list(Some("Gone")), ""), ["System light or dark", "Ayu", "Nord", "Nord Light"]);
        let nord = list(Some("Nord"));
        assert_eq!((nord[0].place.text.as_str(), nord[1].place.text.as_str()), ("Current", ""));
        assert_eq!(nord[1].target, Target::Theme(None));
    }

    #[test]
    fn a_place_names_a_mysql_database_once() {
        assert_eq!(Place::new(&["local", "shop"], Some("shop")).text, "local · shop");
        assert_eq!(Place::new(&["local", ""], Some("public")).text, "local · public");
    }
}
