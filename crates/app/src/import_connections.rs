//! Choosing which connections of DBeaver and TablePlus to import.
//! [`yadbc_core::import`] reads and converts them; the connections screen,
//! which shows this in place of its form, saves the ones chosen.

use std::path::PathBuf;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::{Connection, Kind, Saved};
use yadbc_core::import::{self, App as Source, Found};

pub enum ImportEvent {
    /// Back to the form.
    Close,
    Import(Vec<Found>),
}

pub struct ImportConnections {
    focus: FocusHandle,
    /// To tell which entries are there already.
    saved: Saved,
    files: Vec<File>,
    loading: bool,
    error: Option<String>,
}

struct File {
    path: PathBuf,
    /// Whose it is and its entries, or why it couldn't be read.
    entries: Result<(Source, Vec<Row>), String>,
}

struct Row {
    found: Found,
    /// Already among the saved connections. It can still be imported, as another one.
    is_saved: bool,
    chosen: bool,
}

fn read(path: PathBuf, saved: &Saved) -> File {
    let entries = import::read(&path).map(|(source, found)| (source, rows(found, saved)));
    File { path, entries }
}

/// Everything new is chosen at first, so importing again adds only what's missing.
fn rows(found: Vec<Found>, saved: &Saved) -> Vec<Row> {
    let row = |found: Found| {
        let is_saved = found.connection.as_ref().is_ok_and(|c| import::is_saved(saved, c));
        Row { chosen: found.connection.is_ok() && !is_saved, is_saved, found }
    };
    found.into_iter().map(row).collect()
}

fn detail(conn: &Connection) -> String {
    match &conn.kind {
        Kind::Postgres(s) | Kind::Mysql(s) => {
            let user = if s.user.is_empty() { String::new() } else { format!("{}@", s.user) };
            let database = if s.database.is_empty() { String::new() } else { format!("/{}", s.database) };
            let via = s.ssh.as_ref().map_or(String::new(), |ssh| format!(" via {}", ssh.host));
            format!("{} · {user}{}:{}{database}{via}", conn.kind.label(), s.host, s.port)
        }
        Kind::Sqlite { path } => format!("SQLite · {path}"),
    }
}

impl EventEmitter<ImportEvent> for ImportConnections {}

impl ImportConnections {
    pub fn new(saved: Saved, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self { focus, saved, files: vec![], loading: false, error: None };
        this.load(|| import::files().into_iter().map(|(_, path)| path).collect(), cx);
        this
    }

    /// Reads files off the UI thread and lists them, one already listed anew.
    fn load(&mut self, paths: impl FnOnce() -> Vec<PathBuf> + Send + 'static, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();
        let saved = self.saved.clone();
        let read = cx.background_spawn(async move { paths().into_iter().map(|path| read(path, &saved)).collect::<Vec<_>>() });
        cx.spawn(async move |this, cx| {
            let files = read.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                this.files.retain(|old| files.iter().all(|new| new.path != old.path));
                this.files.extend(files);
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Choose".into()) });
        cx.spawn(async move |this, cx| {
            let result = chosen.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(Ok(Some(paths))) => this.load(move || paths, cx),
                Ok(Err(e)) => this.fail(format!("Couldn't open the file dialog: {e}"), cx),
                _ => {} // canceled
            });
        })
        .detach();
    }

    pub fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.files.iter().filter_map(|f| f.entries.as_ref().ok()).flat_map(|(_, rows)| rows)
    }

    fn render_row(&self, file: usize, ix: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, warning) = (theme.muted_foreground, theme.warning);
        let found = &row.found;
        let (detail, color) = match &found.connection {
            Ok(conn) => (detail(conn), conn.color.as_deref().and_then(|c| crate::theme::tag(c, cx))),
            Err(why) => (why.clone(), None),
        };
        let usable = found.connection.is_ok();
        let read_only = found.connection.as_ref().is_ok_and(|c| c.read_only);
        let small = |text: &str, color| div().flex_shrink_0().text_xs().text_color(color).child(text.to_string());
        h_flex()
            .id(("import-row", file << 32 | ix))
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_shrink_0().w(px(20.)).pt_0p5().when(usable, |cell| {
                let toggle = cx.listener(move |this, on: &bool, _, cx| {
                    if let Some(Ok((_, rows))) = this.files.get_mut(file).map(|f| &mut f.entries) {
                        rows[ix].chosen = *on;
                    }
                    cx.notify();
                });
                cell.child(Checkbox::new(("import", file << 32 | ix)).checked(row.chosen).accessibility_label(format!("Import {}", found.name)).on_click(toggle))
            }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .children(color.map(|color| div().flex_shrink_0().size_2().rounded_full().bg(color)))
                            .child(div().min_w_0().truncate().when(!usable, |name| name.text_color(muted)).child(found.name.clone()))
                            .children(found.group.as_ref().map(|group| div().min_w_0().truncate().text_xs().text_color(muted).child(group.clone())))
                            .when(read_only, |line| line.child(small("read-only", muted)))
                            .when(row.is_saved, |line| line.child(small("already saved", warning))),
                    )
                    .child(div().w_full().text_xs().text_color(muted).child(detail))
                    .when(usable, |col| col.children(found.notes.iter().map(|note| div().w_full().text_xs().text_color(warning).child(note.clone())))),
            )
            .test_support()
            .into_any_element()
    }

    fn render_file(&self, ix: usize, file: &File, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let path = file.path.display().to_string();
        let title = file.entries.as_ref().map_or("Unreadable file", |(source, _)| source.label());
        let body: Vec<AnyElement> = match &file.entries {
            Err(e) => vec![div().px_3().pb_2().text_color(danger).child(e.clone()).into_any_element()],
            Ok((_, rows)) if rows.is_empty() => vec![div().px_3().pb_2().text_color(muted).child("No connections.").into_any_element()],
            Ok((_, rows)) => rows.iter().enumerate().map(|(i, row)| self.render_row(ix, i, row, cx)).collect(),
        };
        v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .child(div().flex_shrink_0().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(path)),
            )
            .children(body)
            .into_any_element()
    }
}

impl Render for ImportConnections {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (border, muted, danger) = (cx.theme().border, cx.theme().muted_foreground, cx.theme().danger);
        let count = self.rows().filter(|r| r.chosen).count();
        let files: Vec<AnyElement> = self.files.iter().enumerate().map(|(i, f)| self.render_file(i, f, cx)).collect();
        let empty = match self.loading {
            true => Some("Reading connections…"),
            false if self.files.is_empty() => {
                Some("No DBeaver or TablePlus connections found on this computer. Choose DBeaver's data-sources.json, or TablePlus's Connections.plist (connections.json on Linux).")
            }
            false => None,
        };
        v_flex()
            .size_full()
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.emit(ImportEvent::Close);
                    cx.stop_propagation();
                }
            }))
            .child(crate::tool_header("Import connections", cx.listener(|_, _, _, cx| cx.emit(ImportEvent::Close)), cx))
            .child(
                v_flex()
                    .id("import-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(empty.map(|text| div().p_3().text_color(muted).child(text)))
                    .children(files),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .px_3()
                    .py_3()
                    .border_t_1()
                    .border_color(border)
                    .children(self.error.clone().map(|e| div().text_color(danger).child(e)))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().min_w_0().text_color(muted).child("Passwords aren't imported. You enter them when you first connect."))
                            .child(Button::new("import-file").label("Choose file…").on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))))
                            .child(
                                Button::new("import-chosen")
                                    .primary()
                                    .label(if count == 0 { "Import".to_string() } else { format!("Import {count}") })
                                    .disabled(count == 0 || self.loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let chosen = this.rows().filter(|r| r.chosen).map(|r| r.found.clone()).collect();
                                        cx.emit(ImportEvent::Import(chosen));
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Connection, Found, Kind, Saved, import, rows};
    use yadbc_core::connections::ServerSettings;

    #[test]
    fn a_retry_chooses_only_what_is_missing() {
        let found = |name: &str, host: &str| Found {
            name: name.into(),
            group: None,
            connection: Ok(Connection::new(name.into(), Kind::Postgres(ServerSettings { host: host.into(), ..Default::default() }))),
            notes: vec![],
        };
        let unsupported = Found { connection: Err("Redis".into()), ..found("cache", "c") };
        let list = vec![found("one", "a"), found("two", "b"), unsupported];
        let chosen = |saved: &Saved| rows(list.clone(), saved).iter().map(|r| r.chosen).collect::<Vec<_>>();
        assert_eq!(chosen(&Saved::default()), [true, true, false]);
        let (saved, _) = import::add(&Saved::default(), &list[..1]);
        assert_eq!(chosen(&saved), [false, true, false]);
    }
}
