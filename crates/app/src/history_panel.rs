//! The sidebar's History view: statements run on this connection, newest first.

use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::*;
use yadbc_core::history::{self, Entry, History};

/// Entries shown; the search box reaches older ones.
const SHOWN: usize = 200;

/// Where a tab writes the statements it runs.
#[derive(Clone)]
pub struct Recorder {
    pub history: Arc<History>,
    pub connection: String,
}

impl Recorder {
    pub fn record(&self, entry: &Entry) {
        // ponytail: a synchronous write on the UI thread; WAL keeps it well under a millisecond.
        if let Err(e) = self.history.record(&self.connection, entry) {
            crate::report(format!("couldn't record the query: {e}"));
        }
    }
}

/// Open this SQL in a new tab.
pub struct OpenSql(pub String);

pub struct HistoryPanel {
    history: Arc<History>,
    connection: String,
    search: Entity<InputState>,
    entries: Result<Vec<Entry>, String>,
    _subscription: Subscription,
}

impl EventEmitter<OpenSql> for HistoryPanel {}

impl HistoryPanel {
    pub fn new(history: Arc<History>, connection: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let _subscription = cx.subscribe(&search, |this, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                this.reload(cx);
            }
        });
        let mut this = Self { history, connection, search, entries: Ok(vec![]), _subscription };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let filter = self.search.read(cx).value().to_string();
        self.entries = self.history.search(&self.connection, filter.trim(), SHOWN).map_err(|e| e.to_string());
        cx.notify();
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, hover) = (theme.muted_foreground, theme.danger, theme.list_hover);
        let mono = theme.mono_font_family.clone();
        let now = history::now();
        let body = match &self.entries {
            Err(e) => div().p_3().text_color(danger).child(format!("Couldn't read the history: {e}")).into_any_element(),
            Ok(entries) if entries.is_empty() => div().p_3().text_color(muted).child("Nothing yet.").into_any_element(),
            Ok(entries) => v_flex()
                .id("history-entries")
                .role(Role::List)
                .children(entries.iter().enumerate().map(|(i, e)| {
                    let first = e.sql.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
                    let first: String = first.chars().take(120).collect();
                    let outcome = match (&e.error, e.rows) {
                        (Some(err), _) => err.lines().next().unwrap_or("").to_string(),
                        (None, Some(rows)) => format!("{rows} {}", if rows == 1 { "row" } else { "rows" }),
                        (None, None) => "Canceled".into(),
                    };
                    let meta = format!("{} · {} ms · {outcome}", ago(now.saturating_sub(e.ran_at)), e.elapsed.as_millis());
                    let sql = e.sql.clone();
                    v_flex()
                        .id(("history", i))
                        .role(Role::Button)
                        .aria_label(SharedString::from(first.clone()))
                        .px_3()
                        .py_1p5()
                        .gap_0p5()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .tooltip({
                            let sql = SharedString::from(sql.chars().take(2000).collect::<String>());
                            move |window, cx| Tooltip::new(sql.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenSql(sql.clone()))))
                        .child(div().font_family(mono.clone()).text_xs().truncate().child(first))
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(if e.error.is_some() { danger } else { muted })
                                .child(meta),
                        )
                        // Exposes the role and label to the UI test driver too.
                        .test_support()
                }))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(div().p_2().child(Input::new(&self.search).small().cleanable(true).aria_label("Search history")))
            .child(div().id("history-list").flex_1().min_h_0().overflow_y_scroll().child(body))
    }
}

pub fn ago(secs: u64) -> String {
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}
