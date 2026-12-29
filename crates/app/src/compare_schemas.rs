//! Comparing two schemas of the open connections, and choosing what goes in the
//! script that makes one match the other. [`yadbc_core::migrate`] decides what
//! differs and writes the SQL; nothing runs from here. Shown over the screen, as
//! Settings is.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::EditorState;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::migrate::{self, Change, Difference, Progress, What};
use yadbc_core::{Dialect, Session, fmt_count};

use crate::workspace::Workspace;

pub enum SchemasEvent {
    /// Back to whatever was showing.
    Close,
    /// Put the script in an editor of the target's connection, not run.
    Open { workspace: WeakEntity<Workspace>, sql: String },
}

/// A schema of an open connection.
#[derive(Clone)]
pub struct Place {
    pub workspace: WeakEntity<Workspace>,
    pub session: Session,
    /// Schema, connection and database.
    pub name: SharedString,
    /// Tells it from every other: two connections can have the same name.
    pub id: (EntityId, String),
}

impl SearchableListItem for Place {
    type Value = (EntityId, String);

    fn title(&self) -> SharedString {
        self.name.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

type Picker = Entity<SelectState<SearchableVec<Place>>>;

pub struct CompareSchemas {
    focus: FocusHandle,
    places: Vec<Place>,
    pick_source: Picker,
    pick_target: Picker,
    source: Option<Place>,
    target: Option<Place>,
    state: State,
    /// Indexes of the differences that go in the script.
    chosen: HashSet<usize>,
    /// The script for `chosen`, read-only: it's edited where it will run.
    script: Entity<EditorState>,
    scroll: UniformListScrollHandle,
    /// Connections whose schemas are still loading, so they may be missing.
    loading: bool,
    _subscriptions: [Subscription; 2],
}

enum State {
    /// Nothing compared yet, or something else was picked since.
    Idle,
    Reading { progress: [Arc<Progress>; 2], _task: Task<()> },
    Failed(String),
    Ready { differences: Arc<[Difference]>, dialect: Dialect },
}

impl EventEmitter<SchemasEvent> for CompareSchemas {}

impl Focusable for CompareSchemas {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// What the script starts with: everything it can do without losing data.
fn safe(differences: &[Difference]) -> HashSet<usize> {
    differences.iter().enumerate().filter(|(_, d)| d.risk.is_none() && d.unsupported().is_none()).map(|(i, _)| i).collect()
}

/// "Reading 12 of 80 tables…", over both sides.
fn reading(progress: &[Arc<Progress>; 2]) -> String {
    let (done, total) = progress.iter().map(|p| p.get()).fold((0, 0), |(done, total), (d, t)| (done + d, total + t));
    if total == 0 { "Connecting…".into() } else { format!("Reading {} of {} tables…", fmt_count(done as u64), fmt_count(total as u64)) }
}

/// "3 differences · 2 selected · 1 manual".
fn summary(differences: &[Difference], chosen: usize) -> String {
    let by_hand = differences.iter().filter(|d| d.unsupported().is_some()).count();
    let count = |n: usize| fmt_count(n as u64);
    let mut text = format!("{} {} · {} selected", count(differences.len()), if differences.len() == 1 { "difference" } else { "differences" }, count(chosen));
    if by_hand > 0 {
        text += &format!(" · {} manual", count(by_hand));
    }
    text
}

impl CompareSchemas {
    /// `source`: the index in `places` of the schema to start from. `loading`:
    /// some connections' schemas aren't in yet; see [`Self::set_places`].
    pub fn new(places: Vec<Place>, source: Option<usize>, loading: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut picker = |at: Option<usize>| cx.new(|cx| SelectState::new(SearchableVec::new(places.clone()), at.map(IndexPath::new), window, cx).searchable(true));
        let (pick_source, pick_target) = (picker(source), picker(None));
        let subscriptions = [
            cx.subscribe_in(&pick_source, window, |this, _, ev: &SelectEvent<SearchableVec<Place>>, window, cx| {
                let SelectEvent::Confirm(id) = ev;
                this.source = this.places.iter().find(|p| Some(&p.id) == id.as_ref()).cloned();
                this.set(State::Idle, window, cx);
            }),
            cx.subscribe_in(&pick_target, window, |this, _, ev: &SelectEvent<SearchableVec<Place>>, window, cx| {
                let SelectEvent::Confirm(id) = ev;
                this.target = this.places.iter().find(|p| Some(&p.id) == id.as_ref()).cloned();
                this.set(State::Idle, window, cx);
            }),
        ];
        Self {
            focus: cx.focus_handle(),
            source: source.and_then(|i| places.get(i)).cloned(),
            target: None,
            places,
            pick_source,
            pick_target,
            state: State::Idle,
            chosen: HashSet::new(),
            script: cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true)),
            scroll: UniformListScrollHandle::new(),
            loading,
            _subscriptions: subscriptions,
        }
    }

    /// The open connections' schemas, once more of them are in.
    pub fn set_places(&mut self, places: Vec<Place>, loading: bool, window: &mut Window, cx: &mut Context<Self>) {
        (self.places, self.loading) = (places, loading);
        for (picker, chosen) in [(&self.pick_source, &self.source), (&self.pick_target, &self.target)] {
            picker.update(cx, |p, cx| {
                p.set_items(SearchableVec::new(self.places.clone()), window, cx);
                if let Some(chosen) = chosen {
                    p.set_selected_value(&chosen.id, window, cx);
                }
            });
        }
        cx.notify();
    }

    /// Moves to `state`, with the script it starts with.
    fn set(&mut self, state: State, window: &mut Window, cx: &mut Context<Self>) {
        self.chosen = match &state {
            State::Ready { differences, .. } => safe(differences),
            _ => HashSet::new(),
        };
        self.state = state;
        self.write_script(window, cx);
    }

    fn write_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = match (&self.state, &self.source, &self.target) {
            (State::Ready { differences, dialect }, Some(source), Some(target)) => {
                let chosen = differences.iter().enumerate().filter(|(i, _)| self.chosen.contains(i)).map(|(_, d)| d);
                migrate::script(chosen, &source.name, &target.name, *dialect)
            }
            _ => String::new(),
        };
        self.script.update(cx, |e, cx| e.set_value(sql, window, cx));
        cx.notify();
    }

    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(source), Some(target)) = (self.source.clone(), self.target.clone()) else { return };
        let progress: [Arc<Progress>; 2] = Default::default();
        let [of_source, of_target] = progress.clone();
        let dialect = target.session.dialect();
        let task = cx.spawn_in(window, async move |this, cx| {
            // Same engine, or there's nothing to read.
            let work = cx.background_executor().spawn(async move {
                if source.session.dialect() != dialect {
                    return Err("Source and target are different database engines. Choose two of the same kind.".to_string());
                }
                let source = async { migrate::read(&source.session, &source.id.1, &of_source).await.map_err(|e| format!("Couldn't read {}: {e}", source.name)) };
                let target = async { migrate::read(&target.session, &target.id.1, &of_target).await.map_err(|e| format!("Couldn't read {}: {e}", target.name)) };
                // One after the other: they can be on the same small server.
                migrate::compare(&source.await?, &target.await?)
            });
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let state = match result {
                    Ok(differences) => State::Ready { differences: differences.into(), dialect },
                    Err(e) => State::Failed(e),
                };
                this.set(state, window, cx);
            });
        });
        self.set(State::Reading { progress, _task: task }, window, cx);
        // Draws how far it has got while it reads.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let going = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.state, State::Reading { .. })
                });
                if !going.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn choose(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chosen.remove(&i) {
            self.chosen.insert(i);
        }
        self.write_script(window, cx);
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        let sql = self.script.read(cx).value().to_string();
        if let Some(target) = self.target.as_ref().filter(|_| !sql.is_empty()) {
            cx.emit(SchemasEvent::Open { workspace: target.workspace.clone(), sql });
        }
    }

    fn render_pickers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let side = |label: &'static str, hint: &'static str, picker: &Picker| {
            h_flex()
                .flex_1()
                .min_w(px(280.))
                .gap_2()
                .child(div().flex_shrink_0().text_color(muted).child(label))
                .child(div().flex_1().min_w_0().child(Select::new(picker).small().placeholder(hint).search_placeholder("Filter schemas").accessibility_label(label)))
        };
        let same = self.source.as_ref().zip(self.target.as_ref()).is_some_and(|(s, t)| s.id == t.id);
        let ready = self.source.is_some() && self.target.is_some() && !same && !matches!(self.state, State::Reading { .. });
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(side("Source", "Choose a source schema", &self.pick_source))
            .child(Icon::new(IconName::ArrowRight).small().text_color(muted))
            .child(side("Target", "Choose a target schema", &self.pick_target))
            .child(
                Button::new("compare")
                    .small()
                    .primary()
                    .label("Compare")
                    .disabled(!ready)
                    .when(same, |b| b.tooltip("Choose two different schemas"))
                    .on_click(cx.listener(|this, _, window, cx| this.compare(window, cx))),
            )
    }

    fn render_differences(&self, differences: Arc<[Difference]>, cx: &mut Context<Self>) -> impl IntoElement {
        let (view, chosen, count) = (cx.entity().downgrade(), self.chosen.clone(), differences.len());
        uniform_list("differences", count, move |range, _, cx| {
            range
                .map(|i| {
                    let view = view.clone();
                    let choose = move |_: &bool, window: &mut Window, cx: &mut App| {
                        let _ = view.update(cx, |this, cx| this.choose(i, window, cx));
                    };
                    render_difference(i, &differences[i], chosen.contains(&i), choose, cx)
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
    }

    fn render_result(&self, differences: &Arc<[Difference]>, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let header = || h_flex().flex_shrink_0().gap_2().px_3().h(px(36.)).border_b_1().border_color(border);
        let read_only = self.target.as_ref().is_some_and(|t| t.session.is_read_only());
        let list = v_flex()
            .size_full()
            .child(
                header()
                    .child(div().id("schema-summary").test_support().flex_1().min_w_0().truncate().child(summary(differences, self.chosen.len())))
                    .child(Button::new("reset-changes").xsmall().ghost().label("Reset").tooltip("Restore the default selection without destructive changes").on_click(cx.listener(|this, _, window, cx| {
                        if let State::Ready { differences, .. } = &this.state {
                            this.chosen = safe(differences);
                        }
                        this.write_script(window, cx);
                    })))
                    .child(Button::new("choose-none").xsmall().ghost().label("Clear").tooltip("Deselect all changes").disabled(self.chosen.is_empty()).on_click(cx.listener(|this, _, window, cx| {
                        this.chosen.clear();
                        this.write_script(window, cx);
                    }))),
            )
            .child(div().flex_1().min_h_0().child(self.render_differences(differences.clone(), cx)));
        let script = v_flex()
            .size_full()
            .child(
                header()
                    .child(div().flex_1().min_w_0().truncate().child("Migration script"))
                    .when(read_only, |bar| bar.child(div().flex_shrink_0().text_xs().text_color(cx.theme().warning).child("Read-only target")))
                    .child(
                        Button::new("open-script")
                            .small()
                            .primary()
                            .label("Open in editor")
                            .tooltip("Open a new tab on the target without running the script")
                            .disabled(self.chosen.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.open(cx))),
                    ),
            )
            .child(div().flex_1().min_h_0().child(match self.chosen.is_empty() {
                true => div().p_3().text_color(cx.theme().muted_foreground).child("Choose the changes to include.").into_any_element(),
                false => crate::fonts::editor(&self.script, cx).bordered(false).readonly(true).aria_label("Migration script").size_full().into_any_element(),
            }));
        h_resizable("schema-comparison")
            .child(resizable_panel().size_range(px(320.)..px(1600.)).child(list.into_any_element()))
            .child(resizable_panel().size_range(px(320.)..px(2000.)).child(script.into_any_element()))
            .into_any_element()
    }
}

/// One difference: whether it's in the script, what it does, and its definition
/// now and after; then what it loses, or why it's left to a person.
fn render_difference(i: usize, d: &Difference, chosen: bool, choose: impl Fn(&bool, &mut Window, &mut App) + 'static, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (verb, color) = match d.change {
        Change::Add => ("Add", theme.success),
        Change::Remove => ("Remove", theme.danger),
        Change::Change => ("Change", theme.warning),
    };
    let object = match (d.what, d.name.is_empty()) {
        (What::Table | What::View, _) => d.table.clone(),
        (_, true) => d.table.clone(),
        (_, false) => format!("{}.{}", d.table, d.name),
    };
    let title = format!("{verb} {} {object}", d.what.label().to_lowercase());
    let flat = |sql: &Option<String>| sql.as_deref().map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
    let definition = match (flat(&d.target), flat(&d.source)) {
        (Some(now), Some(then)) => format!("{now} → {then}"),
        (now, then) => now.or(then).unwrap_or_default(),
    };
    let note = d.unsupported().map(|why| (why.to_string(), theme.muted_foreground)).or(d.risk.map(|risk| (risk.to_string(), theme.danger)));
    let full = [Some(title.clone()), Some(definition.clone()).filter(|s| !s.is_empty()), note.as_ref().map(|(text, _)| text.clone())].into_iter().flatten().collect::<Vec<_>>().join("\n");
    h_flex()
        .id(("difference", i))
        .h(px(46.))
        .w_full()
        .gap_2()
        .px_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div().flex_shrink_0().w(px(20.)).when(d.unsupported().is_none(), |cell| cell.child(Checkbox::new(("choose-difference", i)).checked(chosen).accessibility_label(title).on_click(choose))),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(div().flex_shrink_0().text_color(color).child(format!("{verb} {}", d.what.label().to_lowercase())))
                        .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(object))
                        .children(note.map(|(text, color)| div().flex_1().min_w_0().truncate().text_xs().text_color(color).child(text))),
                )
                .child(div().w_full().truncate().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(definition.chars().take(400).collect::<String>())),
        )
        .tooltip(move |window, cx| Tooltip::new(full.chars().take(2000).collect::<String>()).build(window, cx))
        .test_support()
        .into_any_element()
}

impl Render for CompareSchemas {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, danger) = (theme.border, theme.muted_foreground, theme.danger);
        let text = |text: String, color| div().p_3().text_color(color).child(text).into_any_element();
        let body = match &self.state {
            State::Idle if !self.loading && self.places.len() < 2 => text("Open another connection with the same database engine to compare schemas.".into(), muted),
            State::Idle => text("Preview the SQL to make the target match the source. No changes are applied here.".into(), muted),
            State::Reading { progress, .. } => text(reading(progress), muted),
            State::Failed(e) => text(e.clone(), danger),
            State::Ready { differences, .. } if differences.is_empty() => text("No differences.".into(), muted),
            State::Ready { differences, .. } => {
                let differences = differences.clone();
                self.render_result(&differences, cx)
            }
        };
        v_flex()
            .size_full()
            .text_sm()
            .track_focus(&self.focus)
            .key_context("CompareSchemas")
            // Not on capture: Escape closes an open picker first.
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.emit(SchemasEvent::Close);
                    cx.stop_propagation();
                }
            }))
            .child(crate::tool_header("Compare schemas", cx.listener(|_, _, _, cx| cx.emit(SchemasEvent::Close)), cx))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(border)
                    .child(self.render_pickers(cx))
                    .when(self.loading, |el| el.child(div().text_xs().text_color(muted).child("Some connections are still loading their schemas."))),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, Progress, reading};

    #[test]
    fn resetting_the_selection_excludes_drops_and_manual_changes() {
        let path = std::env::temp_dir().join(format!("yadbc-selection-{}.db", std::process::id()));
        let db = rusqlite::Connection::open(&path).unwrap();
        let session = yadbc_core::Session::Sqlite(yadbc_core::Sqlite::new(path.to_string_lossy()));
        let read = || gpui_kit::block_on(super::migrate::read(&session, "main", &Progress::default())).unwrap();
        db.execute_batch("create table old(id integer)").unwrap();
        let target = read();
        db.execute_batch("drop table old; create table books(id integer); create view titles as select id from books").unwrap();
        let changes = super::migrate::compare(&read(), &target).unwrap();
        let selected = super::safe(&changes);
        assert_eq!(changes.len(), 3);
        assert_eq!(selected.into_iter().map(|i| changes[i].table.as_str()).collect::<Vec<_>>(), ["books"]);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn says_how_far_reading_got() {
        assert_eq!(reading(&<[Arc<Progress>; 2]>::default()), "Connecting…");
    }
}
