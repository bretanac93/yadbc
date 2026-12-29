//! Sidebar: the database's schemas, tables and columns, with a filter. Indexes,
//! foreign keys, triggers and functions show in groups of their own, when there are any.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::*;
use gpui_kit::*;
use yadbc_core::Session;
use yadbc_core::schema::{Object, Schema, Table, TableKind};

use crate::history_panel::OpenSql;

/// A table was double-clicked: show its rows.
pub struct OpenTable {
    pub schema: String,
    pub table: String,
}

/// Show the diagram of the tables and their foreign keys.
pub struct ShowDiagram;

/// The catalog, or whether it's current, changed.
pub struct CatalogChanged;

/// How the latest read of the catalog is going. What the tree shows meanwhile, or
/// after a failure, is the last one that was read.
#[derive(Debug, PartialEq)]
enum Reading {
    /// The tables shown, if any, may be out of date.
    Tables,
    /// The tables and columns are in; their indexes, foreign keys and functions aren't.
    Objects,
    Done,
    /// The tables and columns are in, but some of the rest couldn't be read.
    Partly(String),
    Failed(String),
}

/// Ends a read of the catalog that failed: `shown` is what's on screen.
fn fail(shown: &mut Option<Result<Vec<Schema>, String>>, error: String) -> Reading {
    if !matches!(shown, Some(Ok(_))) {
        *shown = Some(Err(error.clone()));
    }
    Reading::Failed(error)
}

/// What a tree row stands for, looked up by the row's id while drawing it.
enum Node {
    Schema,
    Table { schema: String, table: String, kind: TableKind },
    Column { data_type: SharedString, primary_key: bool },
    /// "Indexes", "Foreign keys", "Triggers" or "Functions".
    Group,
    Object { icon: &'static str, detail: SharedString, definition: String },
}

/// A group of `objects` under `parent`, or nothing when there are none. As with a
/// table, what's in it is only made while it's open: a large database has over a
/// hundred thousand rows, and each keystroke in the filter makes the tree again.
fn group(
    parent: &str,
    label: &str,
    icon: &'static str,
    objects: &[Object],
    open: impl Fn(&SharedString, bool) -> bool,
    nodes: &mut HashMap<SharedString, Node>,
) -> Option<TreeItem> {
    if objects.is_empty() {
        return None;
    }
    let id = SharedString::from(format!("{parent}\u{1f}#{label}"));
    let is_open = open(&id, false);
    let shown = if is_open { objects } else { &[] };
    let children: Vec<TreeItem> = shown
        .iter()
        .map(|o| {
            let child = SharedString::from(format!("{id}\u{1f}{}", o.name));
            nodes.insert(child.clone(), Node::Object { icon, detail: o.detail.clone().into(), definition: o.definition.clone() });
            TreeItem::new(child, o.name.clone())
        })
        .collect();
    nodes.insert(id.clone(), Node::Group);
    Some(TreeItem::new(id.clone(), label.to_string()).folder(true).expanded(is_open).children(children))
}

/// The rows under the table `t`: its columns, then its other objects.
fn inside(id: &SharedString, t: &Table, open: impl Fn(&SharedString, bool) -> bool + Copy, nodes: &mut HashMap<SharedString, Node>) -> Vec<TreeItem> {
    let columns = t.columns.iter().map(|c| {
        let col_id = SharedString::from(format!("{id}\u{1f}{}", c.name));
        nodes.insert(col_id.clone(), Node::Column { data_type: c.data_type.clone().into(), primary_key: c.primary_key });
        TreeItem::new(col_id, c.name.clone())
    });
    let mut children: Vec<TreeItem> = columns.collect();
    children.extend(group(id, "Indexes", "list", &t.indexes, open, nodes));
    children.extend(group(id, "Foreign keys", "link", &t.foreign_keys, open, nodes));
    children.extend(group(id, "Triggers", "zap", &t.triggers, open, nodes));
    children
}

pub struct SchemaTree {
    session: Session,
    /// `None` until first loaded. Kept while it's read again, so it can be out of
    /// date: ask [`SchemaTree::is_current`] before relying on it for a write.
    pub(crate) schemas: Option<Result<Vec<Schema>, String>>,
    reading: Reading,
    tree: Entity<TreeState>,
    /// The rows opened or closed since the filter last changed, by id.
    toggled: HashMap<SharedString, bool>,
    nodes: Rc<HashMap<SharedString, Node>>,
    filter: Entity<InputState>,
    _load: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OpenTable> for SchemaTree {}
impl EventEmitter<OpenSql> for SchemaTree {}
impl EventEmitter<ShowDiagram> for SchemaTree {}
impl EventEmitter<CatalogChanged> for SchemaTree {}

impl SchemaTree {
    pub fn new(session: Session, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tables"));
        let refilter = cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.toggled.clear();
                this.rebuild(cx);
            }
        });
        let tree = cx.new(|cx| TreeState::new(cx));
        let toggle = cx.subscribe(&tree, |this: &mut Self, _, event: &TreeEvent, cx| {
            let (id, open) = match event {
                TreeEvent::Expanded(id) => (id, true),
                TreeEvent::Collapsed(id) => (id, false),
            };
            this.toggled.insert(id.clone(), open);
            this.rebuild(cx);
        });
        let mut this = Self {
            session,
            schemas: None,
            reading: Reading::Tables,
            tree,
            toggled: HashMap::new(),
            nodes: Rc::default(),
            filter,
            _load: None,
            _subscriptions: vec![refilter, toggle],
        };
        this.reload(cx);
        this
    }

    /// Whether the tables shown are the database's, as far as we know: not while
    /// they're read again, as after a change to the schema, nor once that failed.
    pub fn is_current(&self) -> bool {
        matches!(self.reading, Reading::Objects | Reading::Done | Reading::Partly(_))
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.reading, Reading::Tables | Reading::Objects)
    }

    /// Why what's shown isn't all there is, or may be out of date.
    pub fn failure(&self) -> Option<String> {
        match (&self.reading, &self.schemas) {
            (Reading::Failed(e), Some(Ok(_))) => Some(format!("Couldn't refresh the schema, so this may be out of date: {e}")),
            (Reading::Partly(e), _) => Some(format!("Couldn't load all indexes, foreign keys, triggers and functions: {e}")),
            _ => None,
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.reading = Reading::Tables;
        // Only a catalog is worth keeping on screen, not an error.
        self.schemas.take_if(|s| s.is_err());
        // Replacing the task drops a read under way, which may predate the change.
        let session = self.session.clone();
        self._load = Some(cx.spawn(async move |this, cx| {
            let (session, tables) = session.tables_again().await;
            let mut tables = match tables {
                Ok(tables) => Some(tables),
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        let reading = fail(&mut this.schemas, e);
                        this.now(reading, cx);
                    });
                    return;
                }
            };
            // In place of nothing, the tables show before the rest is in. In place of
            // a whole catalog they'd make its indexes and functions go and come back.
            let shown = this.update(cx, |this, cx| {
                this.session = session.clone();
                if this.schemas.is_none() {
                    this.schemas = tables.take().map(Ok);
                    this.now(Reading::Objects, cx);
                }
            });
            if shown.is_err() {
                return;
            }
            let objects = session.objects().await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tables) = tables {
                    this.schemas = Some(Ok(tables));
                }
                let Some(Ok(schemas)) = &mut this.schemas else { return };
                let reading = objects.attach(schemas).map_or(Reading::Done, Reading::Partly);
                this.now(reading, cx);
            });
        }));
        cx.emit(CatalogChanged);
        cx.notify();
    }

    /// The read of the catalog got to `reading`; `schemas` has what came of it.
    fn now(&mut self, reading: Reading, cx: &mut Context<Self>) {
        self.reading = reading;
        self.rebuild(cx);
        cx.emit(CatalogChanged);
    }

    /// Opens `schema` in the tree and selects it. A database's only schema has
    /// no row of its own; its tables already show.
    pub fn reveal_schema(&mut self, schema: &str, window: &mut Window, cx: &mut Context<Self>) {
        // The filter could be hiding it.
        self.filter.update(cx, |f, cx| f.set_value("", window, cx));
        self.rebuild(cx);
        let id = SharedString::from(format!("s\u{1f}{schema}"));
        let table = match &self.schemas {
            Some(Ok(all)) => all.iter().find(|s| s.name == schema).and_then(|s| s.tables.first()),
            _ => None,
        };
        // Revealing a row opens those above it.
        let child = match table {
            Some(t) => format!("t\u{1f}{schema}\u{1f}{}", t.name),
            None => format!("{id}\u{1f}#Functions"),
        };
        self.tree.update(cx, |tree, cx| {
            tree.reveal_item(&child.into(), ScrollStrategy::Top, cx);
            tree.set_selected_item(Some(&TreeItem::new(id.clone(), "")), cx);
            tree.reveal_item(&id, ScrollStrategy::Top, cx);
            tree.focus(window, cx);
        });
    }

    /// Rebuilds the tree from the loaded schemas and the filter text, keeping the
    /// selection and the rows that were open.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(schemas)) = &self.schemas else {
            self.tree.update(cx, |t, cx| t.set_items(vec![], cx));
            return cx.notify();
        };
        let toggled = &self.toggled;
        let open = |id: &SharedString, default| toggled.get(id).copied().unwrap_or(default);
        let needle = self.filter.read(cx).value().trim().to_lowercase();
        let mut nodes = HashMap::new();
        // One schema (SQLite's "main", or only "public") needs no level of its own.
        let flat = schemas.len() == 1;
        let mut top = vec![];
        for schema in schemas {
            let tables: Vec<TreeItem> = schema
                .tables
                .iter()
                .filter(|t| needle.is_empty() || t.name.to_lowercase().contains(&needle))
                .map(|t| {
                    let id = SharedString::from(format!("t\u{1f}{}\u{1f}{}", schema.name, t.name));
                    let is_open = open(&id, false);
                    let children = if is_open { inside(&id, t, open, &mut nodes) } else { vec![] };
                    let has_any = !(t.columns.is_empty() && t.indexes.is_empty() && t.foreign_keys.is_empty() && t.triggers.is_empty());
                    let item = TreeItem::new(id.clone(), t.name.clone()).folder(has_any).expanded(is_open).children(children);
                    nodes.insert(id, Node::Table { schema: schema.name.clone(), table: t.name.clone(), kind: t.kind });
                    item
                })
                .collect();
            let functions: Vec<Object> =
                schema.functions.iter().filter(|f| needle.is_empty() || f.name.to_lowercase().contains(&needle)).cloned().collect();
            let mut tables = tables;
            tables.extend(group(&format!("s\u{1f}{}", schema.name), "Functions", "square-function", &functions, open, &mut nodes));
            if flat {
                top = tables;
            } else if !tables.is_empty() {
                let id = SharedString::from(format!("s\u{1f}{}", schema.name));
                nodes.insert(id.clone(), Node::Schema);
                // Expand "public", and everything while filtering.
                let expanded = open(&id, !needle.is_empty() || schema.name == "public");
                top.push(TreeItem::new(id, schema.name.clone()).expanded(expanded).children(tables));
            }
        }
        self.nodes = Rc::new(nodes);
        self.tree.update(cx, |t, cx| {
            let selected = t.selected_item().map(|item| item.id.clone());
            t.set_items(top, cx);
            t.set_selected_index(selected.and_then(|id| t.index_of(&id)), cx);
        });
        cx.notify();
    }
}

impl Render for SchemaTree {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        // Beside a tree that's there already; without one, its place says "Loading…".
        let progress = match self.reading {
            Reading::Tables if self.schemas.is_some() => Some("Refreshing…"),
            Reading::Objects => Some("Loading…"),
            _ => None,
        };
        let header = h_flex()
            .gap_1()
            .px_2()
            .h(px(30.))
            .child(div().flex_1().child(Input::new(&self.filter).small().appearance(false).aria_label("Filter tables").cleanable(true)))
            .children(progress.map(|text| div().flex_shrink_0().text_xs().text_color(muted).child(text)))
            .child(
                Button::new("show-diagram")
                    .ghost()
                    .small()
                    .icon(Icon::empty().path("icons/workflow.svg"))
                    .tooltip("Show schema diagram")
                    .accessibility_label("Show schema diagram")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ShowDiagram))),
            )
            .child(
                Button::new("reload-schema")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Reload")
                    .accessibility_label("Reload schema")
                    .disabled(self.is_loading())
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            );
        let failure = self.failure();
        let body = match &self.schemas {
            None => div().p_3().text_color(muted).child("Loading…").into_any_element(),
            Some(Err(e)) => div().p_3().text_color(cx.theme().danger).child(format!("Couldn't load the schema: {e}")).into_any_element(),
            Some(Ok(schemas)) if schemas.iter().all(|s| s.tables.is_empty()) => {
                div().p_3().text_color(muted).child("No tables.").into_any_element()
            }
            Some(Ok(_)) => {
                let nodes = self.nodes.clone();
                let view = cx.entity().downgrade();
                tree(&self.tree, move |ix, entry, selected, _, cx| {
                    let item = entry.item();
                    let node = nodes.get(&item.id);
                    // Lucide icons bundled with gpui-kit's assets, by file name.
                    let icon = match node {
                        Some(Node::Schema | Node::Group) if entry.is_expanded() => "folder-open",
                        Some(Node::Schema | Node::Group) => "folder",
                        Some(Node::Object { icon, .. }) => icon,
                        Some(Node::Table { kind: TableKind::View, .. }) => "eye",
                        Some(Node::Table { kind: TableKind::MaterializedView, .. }) => "layers",
                        Some(Node::Table { kind: TableKind::ForeignTable, .. }) => "server",
                        Some(Node::Table { .. }) => "table",
                        Some(Node::Column { primary_key: true, .. }) => "key-round",
                        _ => "dot",
                    };
                    let icon = Icon::empty().path(format!("icons/{icon}.svg"));
                    let data_type = match node {
                        Some(Node::Column { data_type, .. }) => Some(data_type.clone()),
                        Some(Node::Object { detail, .. }) if !detail.is_empty() => Some(detail.clone()),
                        _ => None,
                    };
                    let open = match node {
                        Some(Node::Table { schema, table, .. }) => Some((schema.clone(), table.clone())),
                        _ => None,
                    };
                    let definition = match node {
                        Some(Node::Object { definition, .. }) => Some(definition.clone()),
                        _ => None,
                    };
                    let view = view.clone();
                    ListItem::new(ix)
                        .selected(selected)
                        .accessibility_label(item.label.clone())
                        .pl(px(8.) + px(14.) * entry.depth())
                        .child(
                            h_flex()
                                .gap_1p5()
                                .overflow_hidden()
                                .child(icon.small().text_color(cx.theme().muted_foreground))
                                // The name wins the room; a long description is cut first.
                                .child(div().flex_shrink_0().max_w(relative(0.8)).truncate().child(item.label.clone()))
                                .children(data_type.map(|t| div().min_w_0().truncate().text_xs().text_color(cx.theme().muted_foreground).child(t))),
                        )
                        .on_click(move |event, _, cx| {
                            if event.click_count() != 2 {
                                return;
                            }
                            if let Some((schema, table)) = &open {
                                let (schema, table) = (schema.clone(), table.clone());
                                let _ = view.update(cx, |_, cx| cx.emit(OpenTable { schema, table }));
                            } else if let Some(sql) = &definition {
                                let sql = sql.clone();
                                let _ = view.update(cx, |_, cx| cx.emit(OpenSql(sql)));
                            }
                        })
                })
                .into_any_element()
            }
        };
        v_flex().size_full().text_sm().child(header)
            .children(failure.map(|e| div().px_3().py_1().text_xs().text_color(cx.theme().danger).child(e)))
            .child(div().pt_1().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::{HashMap, Object, Reading, Schema, fail, group};

    fn catalog(schema: &str) -> Vec<Schema> {
        vec![Schema { name: schema.into(), tables: vec![], functions: vec![] }]
    }

    #[test]
    fn a_failed_reload_keeps_the_catalog_and_says_so() {
        let mut shown = None;
        assert_eq!(fail(&mut shown, "no route".into()), Reading::Failed("no route".into()));
        assert_eq!(shown, Some(Err("no route".into())), "nothing better to show");
        shown = Some(Ok(catalog("old")));
        assert_eq!(fail(&mut shown, "dropped".into()), Reading::Failed("dropped".into()));
        assert_eq!(shown, Some(Ok(catalog("old"))));
    }

    #[test]
    fn a_closed_group_opens_but_makes_no_rows() {
        let index = Object { name: "by_day".into(), detail: String::new(), definition: String::new() };
        for (is_open, rows) in [(false, 0), (true, 1)] {
            let mut nodes = HashMap::new();
            let item = group("t", "Indexes", "list", std::slice::from_ref(&index), |_, _| is_open, &mut nodes).expect("it has an index");
            assert_eq!((item.is_folder(), item.is_expanded(), item.children.len(), nodes.len()), (true, is_open, rows, rows + 1));
        }
    }
}
