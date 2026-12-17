extern crate gpui_kit as gpui;

use std::time::{Duration, Instant};

use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::*;
use gpui_kit::*;
use yadbc_core::{Event, Receiver, ResultSet};

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

struct Grid {
    rs: ResultSet,
    widths: Vec<Pixels>,
}

impl Grid {
    /// Estimate widths from the first rows instead of measuring every cell.
    fn fit_widths(&mut self) {
        let sample = self.rs.rows().min(200);
        self.widths = (0..self.rs.columns.len())
            .map(|c| {
                let longest = (0..sample)
                    .map(|r| self.rs.get(r, c).map_or(4, |s| s.chars().take(60).count()))
                    .chain([self.rs.columns[c].len() + 2])
                    .max()
                    .unwrap_or(8);
                // ponytail: assumes ~8.5px per char; measure with the text system if it looks off.
                px((longest as f32 * 8.5 + 24.).clamp(60., 420.))
            })
            .collect();
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        self.rs.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rs.rows()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let name = self.rs.columns[ix].clone();
        let width = self.widths.get(ix).copied().unwrap_or(px(120.));
        Column::new(SharedString::from(format!("{ix}")), name).width(width)
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match self.rs.get(row, col) {
            None => div().text_color(cx.theme().muted_foreground).child("NULL"),
            Some(s) => {
                let line = s.lines().next().unwrap_or("");
                let text: String = line.chars().take(MAX_CELL_CHARS).collect();
                div().child(text)
            }
        }
    }
}

struct Main {
    table: Entity<TableState<Grid>>,
    started: Instant,
    first_rows: Option<Duration>,
    done: Option<Duration>,
    error: Option<String>,
}

impl Main {
    fn new(rx: Receiver<Event>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let grid = Grid { rs: ResultSet::default(), widths: vec![] };
        let table = cx.new(|cx| TableState::new(grid, window, cx));
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                // Drain whatever else is queued so a burst becomes one update.
                let mut batch = vec![ev];
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                }
                if this.update(cx, |this, cx| this.apply(batch, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { table, started: Instant::now(), first_rows: None, done: None, error: None }
    }

    fn apply(&mut self, batch: Vec<Event>, cx: &mut Context<Self>) {
        for ev in batch {
            match ev {
                Event::Columns(cols) => self.table.update(cx, |t, cx| {
                    t.delegate_mut().rs = ResultSet::new(cols);
                    t.refresh(cx);
                }),
                Event::Rows(chunk) => {
                    let first = self.first_rows.is_none();
                    self.first_rows.get_or_insert(self.started.elapsed());
                    self.table.update(cx, |t, cx| {
                        let grid = t.delegate_mut();
                        grid.rs.append(chunk);
                        if first {
                            grid.fit_widths();
                            t.refresh(cx);
                        }
                        cx.notify();
                    });
                }
                Event::Done { elapsed, .. } => self.done = Some(elapsed),
                Event::Error(e) => self.error = Some(e),
            }
        }
        cx.notify();
    }
}

fn rss_mb() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096 / 1_048_576)
}

impl Render for Main {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rs = &self.table.read(cx).delegate().rs;
        let ms = |d: Option<Duration>| d.map_or("…".into(), |d| format!("{} ms", d.as_millis()));
        let status = match &self.error {
            Some(e) => format!("Error: {e}"),
            None => format!(
                "{} rows · first rows {} · total {} · cells {} MB · RSS {} MB",
                rs.rows(),
                ms(self.first_rows),
                ms(self.done),
                rs.heap_bytes() / 1_048_576,
                rss_mb().map_or("?".into(), |m| m.to_string()),
            ),
        };
        v_flex()
            .size_full()
            .font_family("monospace")
            .text_sm()
            .child(div().flex_1().min_h_0().child(DataTable::new(&self.table).stripe(true).bordered(true)))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_color(cx.theme().muted_foreground)
                    .child(status),
            )
            .child(gpui_fps::fps_monitor(window, cx))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned();
    let num = |i: usize, d: usize| arg(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let (title, rx) = match arg(0).as_deref() {
        Some("pg") => ("postgres", yadbc_core::postgres(arg(1).expect("url"), arg(2).expect("sql"))),
        Some("sqlite") => ("sqlite", yadbc_core::sqlite(arg(1).expect("path"), arg(2).expect("sql"))),
        Some("synth") | None => ("synthetic", yadbc_core::synthetic(num(1, 1_000_000), num(2, 30))),
        Some(other) => {
            eprintln!("unknown source {other}\nusage: yadbc [synth ROWS COLS | pg URL SQL | sqlite PATH SQL]");
            std::process::exit(2);
        }
    };

    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1400.), px(900.)), cx)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title(&format!("yadbc — {title}"));
            cx.new(|cx| Main::new(rx, window, cx))
        })
        .detach_and_log_err(cx);
    });
}
