//! The diagram of a database's tables and foreign keys, in place of the tabs.
//! [`yadbc_core::diagram`] decides what shows first and where boxes go; this
//! draws the part in view, moves and zooms it, and saves it as an image.

use std::collections::BTreeSet;
use std::path::Path;
use std::rc::Rc;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::diagram::{self, Colors, Graph, HEADER, Place, ROW};
use yadbc_core::fmt_count;

use crate::schema_tree::{CatalogChanged, SchemaTree};

const ZOOM: std::ops::RangeInclusive<f32> = 0.05..=2.;
/// What opens is legible, even if it doesn't all fit.
const LEGIBLE: f32 = 0.6;
/// Smaller than this, boxes show only the table's name.
const DETAILED: f32 = 0.45;
/// A zoom step of a button or key.
const STEP: f32 = 1.25;
/// The widest or tallest an exported PNG gets, in pixels.
const LARGEST_PNG: f32 = 8000.;

pub enum DiagramEvent {
    /// Back to the tabs.
    Close,
    /// Open the table's rows, or its SQL if `definition`.
    Open { schema: String, table: String, definition: bool },
}

/// A table to find: its place in the graph, and its name with the schema's.
#[derive(Clone)]
struct Found(usize, SharedString);

impl SearchableListItem for Found {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.1.clone()
    }

    fn value(&self) -> &usize {
        &self.0
    }
}

type Tables = Entity<SelectState<SearchableVec<Found>>>;
type Schemas = Entity<SelectState<Vec<SharedString>>>;

pub struct DiagramView {
    focus: FocusHandle,
    sidebar: Entity<SchemaTree>,
    graph: Rc<Graph>,
    shown: BTreeSet<usize>,
    places: Rc<Vec<Place>>,
    selected: Option<usize>,
    schema: Option<SharedString>,
    pick_schema: Schemas,
    schemas: usize,
    find: Tables,
    /// Whether the person chose what shows. Until then, the catalog's next part
    /// to load can change it.
    chosen: bool,
    zoom: f32,
    /// Where the diagram's corner is, from the view's.
    pan: Point<Pixels>,
    /// The view's place in the window; empty until first drawn.
    bounds: Bounds<Pixels>,
    /// What to bring into view once the size is known.
    aim: Option<Aim>,
    dragging: Option<Point<Pixels>>,
    notice: Option<Result<String, String>>,
    saving: Option<Task<()>>,
    _subscriptions: [Subscription; 3],
}

#[derive(Clone, Copy)]
enum Aim {
    /// Everything, but no smaller than this.
    All { at_least: f32 },
    Table(usize),
}

#[derive(Clone, Copy)]
enum Format {
    Png,
    Svg,
}

impl EventEmitter<DiagramEvent> for DiagramView {}

impl Focusable for DiagramView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The pan that keeps what's at `at` in place when the zoom changes.
fn zoomed(pan: Point<Pixels>, at: Point<Pixels>, from: f32, to: f32) -> Point<Pixels> {
    let keep = |pan: Pixels, at: Pixels| at - (at - pan) * (to / from);
    point(keep(pan.x, at.x), keep(pan.y, at.y))
}

/// Where a place is in the view.
fn on_screen(p: &Place, pan: Point<Pixels>, zoom: f32) -> Bounds<Pixels> {
    Bounds::new(point(pan.x + px(p.x * zoom), pan.y + px(p.y * zoom)), size(px(p.w * zoom), px(p.h * zoom)))
}

/// Writes `svg` as a PNG, twice its size unless that's too large.
fn save_png(renderer: &SvgRenderer, svg: &str, (w, h): (f32, f32), path: &Path) -> Result<(), String> {
    let scale = (LARGEST_PNG / w.max(h)).min(2.);
    let parsed = renderer.parse_svg(svg.as_bytes()).map_err(|e| e.to_string())?;
    let exact = size(DevicePixels((w * scale) as i32), DevicePixels((h * scale) as i32));
    let drawn = renderer.render_parsed(&parsed, SvgSize::ExactSize(exact)).map_err(|e| e.to_string())?;
    let (size, mut pixels) = (drawn.size(0), drawn.as_bytes(0).unwrap_or_default().to_vec());
    // It's drawn for the screen, which has blue first.
    pixels.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
    let picture = image::RgbaImage::from_raw(size.width.0 as u32, size.height.0 as u32, pixels).ok_or("the picture came out incomplete")?;
    picture.save_with_format(path, image::ImageFormat::Png).map_err(|e| e.to_string())
}

impl DiagramView {
    pub fn new(sidebar: Entity<SchemaTree>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pick_schema = cx.new(|cx| SelectState::new(vec![], None, window, cx));
        let find = cx.new(|cx| SelectState::new(SearchableVec::new(vec![]), None, window, cx).searchable(true));
        let subscriptions = [
            cx.subscribe_in(&sidebar, window, |this, _, _: &CatalogChanged, window, cx| this.load(window, cx)),
            cx.subscribe_in(&pick_schema, window, |this, _, ev: &SelectEvent<Vec<SharedString>>, _, cx| {
                let SelectEvent::Confirm(Some(schema)) = ev else { return };
                this.schema = Some(schema.clone());
                this.reset(cx);
            }),
            cx.subscribe_in(&find, window, |this, _, ev: &SelectEvent<SearchableVec<Found>>, window, cx| {
                let SelectEvent::Confirm(Some(table)) = ev else { return };
                this.find.update(cx, |f, cx| f.set_selected_index(None, window, cx));
                this.go_to(*table, cx);
                this.focus.focus(window, cx);
            }),
        ];
        let mut this = Self {
            focus: cx.focus_handle(),
            sidebar,
            graph: Rc::default(),
            shown: BTreeSet::new(),
            places: Rc::default(),
            selected: None,
            schema: None,
            pick_schema,
            schemas: 0,
            find,
            chosen: false,
            zoom: 1.,
            pan: Point::default(),
            bounds: Bounds::default(),
            aim: None,
            dragging: None,
            notice: None,
            saving: None,
            _subscriptions: subscriptions,
        };
        this.load(window, cx);
        this
    }

    /// Reads the sidebar's catalog again, keeping what shows.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sidebar = self.sidebar.read(cx);
        let Some(Ok(schemas)) = &sidebar.schemas else { return cx.notify() };
        let graph = Graph::new(schemas);
        let names: Vec<SharedString> = schemas.iter().filter(|s| graph.tables.iter().any(|t| t.found && t.schema == s.name)).map(|s| s.name.clone().into()).collect();
        let again = |i: usize| graph.find(&self.graph.tables[i].schema, &self.graph.tables[i].name);
        (self.shown, self.selected) = (self.shown.iter().filter_map(|&i| again(i)).collect(), self.selected.and_then(again));
        if self.schema.as_ref().is_none_or(|s| !names.contains(s)) {
            self.schema = names.first().cloned();
        }
        let aim = if self.chosen && !self.shown.is_empty() {
            None
        } else {
            self.shown = self.schema.as_ref().map(|s| graph.start(s)).unwrap_or_default();
            Some(Aim::All { at_least: LEGIBLE })
        };
        let mut found: Vec<Found> = graph
            .tables
            .iter()
            .enumerate()
            .map(|(i, t)| Found(i, if names.len() > 1 || !t.found { format!("{}.{}", t.schema, t.name) } else { t.name.clone() }.into()))
            .collect();
        found.sort_by(|a, b| a.1.cmp(&b.1));
        self.schemas = names.len();
        self.pick_schema.update(cx, |p, cx| {
            p.set_items(names, window, cx);
            if let Some(schema) = &self.schema {
                p.set_selected_value(schema, window, cx);
            }
        });
        self.find.update(cx, |f, cx| f.set_items(SearchableVec::new(found), window, cx));
        self.graph = Rc::new(graph);
        self.arrange(aim, cx);
    }

    /// Lays out what shows, then brings `aim` into view, if given.
    fn arrange(&mut self, aim: Option<Aim>, cx: &mut Context<Self>) {
        self.places = Rc::new(diagram::layout(&self.graph, &self.shown));
        self.aim = aim.or(self.aim);
        self.take_aim();
        cx.notify();
    }

    fn take_aim(&mut self) {
        if self.bounds.is_empty() {
            return;
        }
        let (w, h) = (f32::from(self.bounds.size.width), f32::from(self.bounds.size.height));
        match self.aim.take() {
            Some(Aim::All { at_least }) => {
                let (width, height) = diagram::extent(&self.places);
                self.zoom = (w / width).min(h / height).min(1.).max(at_least);
                // In the middle, or from the corner when there's more than fits.
                let start = |view: f32, whole: f32| px(((view - whole * self.zoom) / 2.).max(0.));
                self.pan = point(start(w, width), start(h, height));
            }
            Some(Aim::Table(table)) => {
                self.zoom = self.zoom.max(LEGIBLE);
                if let Some(p) = self.place(table) {
                    let middle = |view: f32, from: f32, size: f32| px(view / 2. - (from + size / 2.) * self.zoom);
                    self.pan = point(middle(w, p.x, p.w), middle(h, p.y, p.h));
                }
            }
            None => {}
        }
    }

    fn place(&self, table: usize) -> Option<Place> {
        self.places.iter().find(|p| p.table == table).copied()
    }

    /// Selects `table` in the middle of the view, with its neighbors if it wasn't there.
    fn go_to(&mut self, table: usize, cx: &mut Context<Self>) {
        self.selected = Some(table);
        self.aim = Some(Aim::Table(table));
        if self.shown.contains(&table) {
            self.take_aim();
            return cx.notify();
        }
        self.chosen = true;
        self.graph.expand(table, &mut self.shown);
        self.arrange(None, cx);
    }

    /// Like [`Self::go_to`], by name; nothing if the diagram doesn't have it, as with a view.
    pub fn reveal(&mut self, schema: &str, table: &str, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.graph.find(schema, table) {
            self.go_to(i, cx);
        }
    }

    /// Shows more of what's related to `table`, which stays where it is.
    fn expand(&mut self, table: usize, cx: &mut Context<Self>) {
        let before = self.place(table);
        (self.selected, self.chosen) = (Some(table), true);
        self.graph.expand(table, &mut self.shown);
        self.arrange(None, cx);
        if let (Some(a), Some(b)) = (before, self.place(table)) {
            self.pan += point(px((a.x - b.x) * self.zoom), px((a.y - b.y) * self.zoom));
        }
    }

    /// Shows `table` and what's related to it, and nothing else.
    fn isolate(&mut self, table: usize, cx: &mut Context<Self>) {
        self.shown.clear();
        self.chosen = true;
        self.graph.expand(table, &mut self.shown);
        self.arrange(Some(Aim::All { at_least: LEGIBLE }), cx);
    }

    fn hide(&mut self, table: usize, cx: &mut Context<Self>) {
        self.shown.remove(&table);
        (self.selected, self.chosen) = (None, true);
        self.arrange(None, cx);
    }

    /// Zooms by `factor` around `at`, a point of the view, or its middle.
    fn zoom_by(&mut self, factor: f32, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let at = at.unwrap_or_else(|| point(self.bounds.size.width / 2., self.bounds.size.height / 2.));
        let to = (self.zoom * factor).clamp(*ZOOM.start(), *ZOOM.end());
        self.pan = zoomed(self.pan, at, self.zoom, to);
        self.zoom = to;
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        let Some(schema) = &self.schema else { return };
        self.shown = self.graph.start(schema);
        self.selected = None;
        self.chosen = false;
        self.arrange(Some(Aim::All { at_least: LEGIBLE }), cx);
    }

    fn fit(&mut self, cx: &mut Context<Self>) {
        self.aim = Some(Aim::All { at_least: *ZOOM.start() });
        self.take_aim();
        cx.notify();
    }

    fn open(&self, table: usize, definition: bool, cx: &mut Context<Self>) {
        let t = &self.graph.tables[table];
        if t.found {
            cx.emit(DiagramEvent::Open { schema: t.schema.clone(), table: t.name.clone(), definition });
        }
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Not while typing in a picker, which is inside.
        if !self.focus.is_focused(window) || ev.keystroke.modifiers.alt {
            return;
        }
        let step = px(60.);
        match ev.keystroke.key.as_str() {
            "escape" if self.selected.is_some() => self.selected = None,
            "escape" => cx.emit(DiagramEvent::Close),
            "+" | "=" => self.zoom_by(STEP, None, cx),
            "-" => self.zoom_by(1. / STEP, None, cx),
            "0" => self.fit(cx),
            "left" => self.pan.x += step,
            "right" => self.pan.x -= step,
            "up" => self.pan.y += step,
            "down" => self.pan.y -= step,
            "enter" => match self.selected {
                Some(table) => self.open(table, false, cx),
                None => return,
            },
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Saves everything the diagram shows, also what's out of view, to a file the
    /// person picks.
    fn export(&mut self, format: Format, cx: &mut Context<Self>) {
        let theme = cx.theme();
        let colors = Colors {
            background: theme.background.to_hex(),
            surface: theme.popover.to_hex(),
            text: theme.foreground.to_hex(),
            muted: theme.muted_foreground.to_hex(),
            border: theme.border.to_hex(),
            line: theme.muted_foreground.to_hex(),
        };
        let (graph, places) = (self.graph.clone(), self.places.clone());
        let (svg, whole) = (diagram::svg(&graph, &places, &colors), diagram::extent(&places));
        let name: String = self.schema.as_deref().unwrap_or("diagram").chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
        let extension = match format {
            Format::Png => "png",
            Format::Svg => "svg",
        };
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| ".".into());
        let chosen = cx.prompt_for_new_path(&dir, Some(&format!("{name}.{extension}")));
        let renderer = cx.svg_renderer();
        self.notice = None;
        self.saving = Some(cx.spawn(async move |this, cx| {
            let notice = match chosen.await {
                Ok(Ok(Some(path))) => {
                    let to = path.clone();
                    let saved = cx.background_executor().spawn(async move {
                        match format {
                            Format::Png => save_png(&renderer, &svg, whole, &to),
                            Format::Svg => std::fs::write(&to, svg).map_err(|e| e.to_string()),
                        }
                    });
                    Some(saved.await.map(|()| format!("Saved to {}.", path.display())).map_err(|e| format!("Couldn't save the diagram: {e}")))
                }
                Ok(Err(e)) => Some(Err(format!("Couldn't open the save dialog: {e}"))),
                _ => None,
            };
            let _ = this.update(cx, |this, cx| {
                (this.notice, this.saving) = (notice, None);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.muted_foreground);
        let total = self.graph.tables.iter().filter(|t| t.found).count();
        let shown = self.shown.iter().filter(|&&i| self.graph.tables[i].found).count();
        let view = cx.entity().downgrade();
        let empty = self.shown.is_empty();
        h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(border)
            .when(self.schemas > 1, |bar| bar.child(div().w(px(150.)).child(Select::new(&self.pick_schema).small().accessibility_label("Schema"))))
            .child(div().flex_1().min_w(px(130.)).max_w(px(220.)).child(Select::new(&self.find).small().placeholder("Find a table").search_placeholder("Table name").accessibility_label("Find a table")))
            .child(div().id("diagram-count").test_support().text_xs().text_color(muted).child(format!("{} of {} {}", fmt_count(shown as u64), fmt_count(total as u64), if total == 1 { "table" } else { "tables" })))
            .child(div().flex_1())
            .child(Button::new("reset-diagram").ghost().small().label("Reset").tooltip("Restore the initial tables and zoom").on_click(cx.listener(|this, _, _, cx| this.reset(cx))))
            .child(
                h_flex()
                    .gap_0p5()
                    .child(Button::new("zoom-out").ghost().small().icon(IconName::Minus).tooltip("Zoom out (−)").accessibility_label("Zoom out").on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / STEP, None, cx))))
                    .child(div().id("diagram-zoom").test_support().w(px(40.)).text_xs().text_center().text_color(muted).child(format!("{:.0}%", self.zoom * 100.)))
                    .child(Button::new("zoom-in").ghost().small().icon(IconName::Plus).tooltip("Zoom in (+)").accessibility_label("Zoom in").on_click(cx.listener(|this, _, _, cx| this.zoom_by(STEP, None, cx))))
                    .child(Button::new("zoom-fit").ghost().small().label("Fit").tooltip("Show the whole diagram (0)").on_click(cx.listener(|this, _, _, cx| this.fit(cx)))),
            )
            .child(
                Button::new("export-diagram").ghost().small().label("Export").dropdown_caret(true).disabled(empty || self.saving.is_some()).dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    [("PNG image", Format::Png), ("SVG image", Format::Svg)].into_iter().fold(menu, |menu, (label, format)| {
                        let view = view.clone();
                        menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.export(format, cx));
                        }))
                    })
                }),
            )
    }

    /// The selected table's keys in words, and what can be done with it.
    fn render_selected(&self, table: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (graph, muted) = (&self.graph, theme.muted_foreground);
        let t = &graph.tables[table];
        let hidden = graph.hidden(table, &self.shown);
        let links = graph.links.iter().filter(|l| l.from == table || l.to == table).take(100).enumerate().map(|(i, l)| {
            let from = &graph.tables[l.from];
            div().id(("diagram-link", i)).flex_shrink_0().truncate().child(format!("{}.{}.{}  ({})", from.schema, from.name, graph.describe(l), l.name))
        });
        let links: Vec<_> = links.collect();
        v_flex()
            .flex_shrink_0()
            .gap_1()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(div().id("diagram-selected").test_support().flex_1().min_w(px(160.)).truncate().font_weight(FontWeight::MEDIUM).child(format!("{}.{}", t.schema, t.name)))
                    .when(hidden > 0, |bar| bar.child(Button::new("expand").small().ghost().label(format!("Show related ({hidden})")).on_click(cx.listener(move |this, _, _, cx| this.expand(table, cx)))))
                    .child(Button::new("isolate").small().ghost().label("Isolate related tables").on_click(cx.listener(move |this, _, _, cx| this.isolate(table, cx))))
                    .child(Button::new("hide-table").small().ghost().label("Hide table").on_click(cx.listener(move |this, _, _, cx| this.hide(table, cx))))
                    .when(t.found, |bar| {
                        bar.child(Button::new("open-definition").small().label("Open definition").on_click(cx.listener(move |this, _, _, cx| this.open(table, true, cx))))
                            .child(Button::new("open-table").small().primary().label("Open table").on_click(cx.listener(move |this, _, _, cx| this.open(table, false, cx))))
                    }),
            )
            .child(
                v_flex()
                    .id("diagram-links")
                    .max_h(px(96.))
                    .overflow_y_scroll()
                    .text_xs()
                    .text_color(muted)
                    .when(!t.found, |el| el.child("The referenced table is missing or inaccessible."))
                    .when(links.is_empty(), |el| el.child("No foreign keys."))
                    .children(links),
            )
    }

    fn render_box(&self, p: &Place, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (zoom, table) = (self.zoom, p.table);
        let t = &self.graph.tables[table];
        let at = on_screen(p, self.pan, zoom);
        let selected = self.selected == Some(table);
        let detailed = zoom >= DETAILED;
        let hidden = self.graph.hidden(table, &self.shown);
        let (muted, primary) = (theme.muted_foreground, theme.primary);
        let row = || h_flex().flex_shrink_0().h(px(ROW * zoom)).px(px(10. * zoom)).gap(px(6. * zoom)).overflow_hidden();
        let note = if t.found { diagram::more_label(t) } else { Some(diagram::NOT_FOUND.into()) };
        let full = format!("{}.{}", t.schema, t.name);
        v_flex()
            .id(("diagram-table", table))
            .test_support()
            .absolute()
            .left(at.origin.x)
            .top(at.origin.y)
            .w(at.size.width)
            .h(at.size.height)
            .overflow_hidden()
            .rounded(px(6. * zoom))
            .border_1()
            .when(!t.found, |b| b.border_dashed())
            .border_color(if selected { primary } else { theme.border })
            .bg(theme.popover)
            .text_size(px((12. * zoom).max(if detailed { 0. } else { 8. })))
            .cursor_pointer()
            // Its name can be cut, or too small to read.
            .when(!detailed || full.chars().count() > 28, |b| b.tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                this.selected = Some(table);
                this.focus.focus(window, cx);
                if ev.click_count() == 2 {
                    this.open(table, false, cx);
                }
                cx.notify();
            }))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(HEADER * zoom))
                    .px(px(10. * zoom))
                    .gap(px(6. * zoom))
                    .when(detailed, |h| h.border_b_1().border_color(theme.border))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(t.name.clone()))
                    .when(detailed, |h| h.child(div().flex_1().min_w_0().truncate().text_color(muted).child(t.schema.clone())))
                    .when(detailed && hidden > 0, |h| {
                        h.child(
                            div()
                                .id(("diagram-expand", table))
                                .test_support()
                                .flex_shrink_0()
                                .px(px(5. * zoom))
                                .rounded(px(4. * zoom))
                                .bg(theme.secondary)
                                .text_color(theme.secondary_foreground)
                                .hover(|b| b.bg(theme.secondary_hover))
                                .tooltip(move |window, cx| Tooltip::new(format!("Show related tables: {hidden} hidden")).build(window, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.expand(table, cx);
                                }))
                                .child(format!("+{hidden}")),
                        )
                    }),
            )
            .when(detailed, |b| {
                b.children(t.columns.iter().map(|c| {
                    row()
                        .child(div().flex_shrink_0().w(px(16. * zoom)).text_size(px(9. * zoom)).text_color(muted).child(diagram::key_label(c)))
                        .child(div().flex_1().min_w_0().truncate().child(c.name.clone()))
                        .child(div().max_w(relative(0.5)).truncate().text_color(muted).child(c.data_type.clone()))
                }))
                .children(note.map(|note| row().text_color(muted).child(note)))
            })
            .into_any_element()
    }

    /// The lines, the selected table's standing out; or, for `over` the boxes, only
    /// those, faint enough to read through. And where the view is, for the next frame.
    fn render_lines(&self, over: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (graph, places, shown) = (self.graph.clone(), self.places.clone(), self.shown.clone());
        let (pan, zoom, selected) = (self.pan, self.zoom, self.selected);
        let (plain, lit) = (cx.theme().muted_foreground.opacity(0.6), cx.theme().primary.opacity(if over { 0.25 } else { 1. }));
        let view = cx.entity().downgrade();
        let before = self.bounds;
        canvas(
            move |bounds, _, cx| {
                if bounds != before {
                    // A view can't ask to be drawn again while it's being drawn.
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.bounds = bounds;
                            this.take_aim();
                            cx.notify();
                        });
                    });
                }
            },
            move |bounds, _, window, _| {
                let at: std::collections::HashMap<usize, &Place> = places.iter().map(|p| (p.table, p)).collect();
                let origin = bounds.origin + pan;
                let to_window = |(x, y): (f32, f32)| point(origin.x + px(x * zoom), origin.y + px(y * zoom));
                let is_lit = |l: &diagram::Link| selected.is_some_and(|s| l.from == s || l.to == s);
                for link in graph.links_among(&shown).filter(|l| !over || is_lit(l)) {
                    let (color, width) = if is_lit(link) { (lit, 2.) } else { (plain, 1.25) };
                    for &pair in &link.columns {
                        let [a, b, c, d] = diagram::curve(at[&link.from], at[&link.to], pair).map(to_window);
                        // The curve stays within its points.
                        let (left, right) = (a.x.min(b.x).min(c.x).min(d.x), a.x.max(b.x).max(c.x).max(d.x));
                        if right < bounds.left() || left > bounds.right() || a.y.max(d.y) < bounds.top() || a.y.min(d.y) > bounds.bottom() {
                            continue;
                        }
                        let mut path = PathBuilder::stroke(px(width));
                        path.move_to(a);
                        path.cubic_bezier_to(d, b, c);
                        if let Ok(path) = path.build() {
                            window.paint_path(path, color);
                        }
                        let r = px((3.5 * zoom).max(1.5));
                        window.paint_quad(fill(Bounds::centered_at(d, size(r * 2., r * 2.)), color).corner_radii(r));
                    }
                }
            },
        )
        .absolute()
        .size_full()
    }

    fn render_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = Bounds::new(Point::default(), self.bounds.size);
        let places = self.places.clone();
        let boxes: Vec<AnyElement> = places.iter().filter(|p| on_screen(p, self.pan, self.zoom).intersects(&view)).map(|p| self.render_box(p, cx)).collect();
        div()
            .id("diagram")
            .test_support()
            .relative()
            .size_full()
            .overflow_hidden()
            .cursor(if self.dragging.is_some() { CursorStyle::ClosedHand } else { CursorStyle::OpenHand })
            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                this.dragging = Some(ev.position);
                this.focus.focus(window, cx);
                cx.notify();
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let Some(from) = this.dragging else { return };
                if ev.pressed_button == Some(MouseButton::Left) {
                    this.pan += ev.position - from;
                    this.dragging = Some(ev.position);
                } else {
                    // Let go outside the view.
                    this.dragging = None;
                }
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.dragging = None;
                cx.notify();
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                let delta = ev.delta.pixel_delta(window.line_height());
                if ev.modifiers.secondary(cx) {
                    this.zoom_by((f32::from(delta.y) / 200.).exp(), Some(ev.position - this.bounds.origin), cx);
                } else {
                    this.pan += delta;
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .on_pinch(cx.listener(|this, ev: &PinchEvent, _, cx| this.zoom_by(1. + ev.delta, Some(ev.position - this.bounds.origin), cx)))
            .child(self.render_lines(false, cx))
            .children(boxes)
            // To follow them past the boxes in between.
            .when(self.selected.is_some(), |view| view.child(self.render_lines(true, cx)))
    }
}

impl Render for DiagramView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let sidebar = self.sidebar.read(cx);
        let (loading, failure) = (sidebar.is_loading(), sidebar.failure());
        let nothing = match &sidebar.schemas {
            Some(Err(e)) => Some((format!("Couldn't load the schema: {e}"), danger)),
            None => Some(("Loading…".into(), muted)),
            Some(Ok(_)) if self.graph.tables.is_empty() => Some(("No tables.".into(), muted)),
            Some(Ok(_)) if self.shown.is_empty() => Some(("All tables are hidden. Find a table or reset the diagram.".into(), muted)),
            _ => None,
        };
        let notes = failure
            .map(|e| (e, danger))
            .or(loading.then(|| ("Loading foreign keys…".to_string(), muted)).filter(|_| nothing.is_none()))
            .into_iter()
            .chain(self.notice.clone().map(|n| n.map_or_else(|e| (e, danger), |ok| (ok, muted))));
        let notes: Vec<_> = notes.map(|(text, color)| div().flex_shrink_0().px_3().py_1().text_xs().text_color(color).child(text)).collect();
        v_flex()
            .size_full()
            .text_sm()
            .track_focus(&self.focus)
            .key_context("Diagram")
            .on_key_down(cx.listener(Self::key))
            .child(crate::tool_header("Schema diagram", cx.listener(|_, _, _, cx| cx.emit(DiagramEvent::Close)), cx))
            .child(self.render_bar(cx))
            .children(notes)
            .child(div().flex_1().min_h_0().child(match nothing {
                Some((text, color)) => div().p_3().text_color(color).child(text).into_any_element(),
                None => self.render_view(cx).into_any_element(),
            }))
            .children(self.selected.map(|table| self.render_selected(table, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{point, px, save_png, zoomed};

    #[test]
    fn zooming_keeps_whats_under_the_pointer() {
        let (pan, at) = (point(px(10.), px(-40.)), point(px(200.), px(100.)));
        let after = zoomed(pan, at, 0.5, 1.);
        // The diagram's point under the pointer, before and after.
        assert_eq!(f32::from(at.x - pan.x) / 0.5, f32::from(at.x - after.x));
        assert_eq!(f32::from(at.y - pan.y) / 0.5, f32::from(at.y - after.y));
    }

    #[gpui_kit::test]
    fn png_has_the_colors_of_the_svg(cx: &mut gpui_kit::TestAppContext) {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="100%" height="100%" fill="#0a141e"/></svg>"##;
        let path = std::env::temp_dir().join(format!("yadbc-diagram-{}.png", std::process::id()));
        let renderer = cx.update(|cx| cx.svg_renderer());
        save_png(&renderer, svg, (20., 10.), &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let picture = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!((picture.dimensions(), picture.get_pixel(5, 5).0), ((40, 20), [0x0a, 0x14, 0x1e, 0xff]));
    }
}
