//! Saved connections: a list on the left, the selected one's settings on the right.

use std::path::PathBuf;

use gpui_kit::component::accordion::Accordion;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::{Session, import, settings};
use yadbc_core::access::Access;
use yadbc_core::connections::{self, Connection, Kind, Saved, ServerSettings};

use crate::connection_form::*;
use crate::connection_list;
use crate::import_connections::{ImportConnections, ImportEvent};

type Choice = Entity<SelectState<Vec<&'static str>>>;
/// "No group", then the groups' names in order.
type GroupChoice = Entity<SelectState<Vec<SharedString>>>;

const NO_GROUP: &str = "No group";

/// A session is open; the shell switches to the query screen.
pub struct Connected {
    pub session: Session,
    /// The saved connection it was opened from.
    pub connection: Connection,
}

pub struct ConnectionsView {
    /// Where `saved` is written, or why it can't be: when the file couldn't be
    /// read, `saved` lacks its connections, even if the file is repaired since.
    file: Result<PathBuf, String>,
    saved: Saved,
    global: settings::Guard,
    /// Filters the list by name, group, engine, host, database or file.
    search: Entity<InputState>,
    /// The group the connection being edited is filed under.
    group: GroupChoice,
    /// The group being renamed, and its name box.
    renaming: Option<(String, Entity<InputState>)>,
    _rename: Option<Subscription>,
    /// The saved connection being edited; `None` while editing a new one.
    selected: Option<String>,
    driver: Choice,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    ssl_mode: Choice,
    trust: Choice,
    ca_file: Entity<InputState>,
    client_cert: Entity<InputState>,
    client_key: Entity<InputState>,
    password_from: Choice,
    password_command: Entity<InputState>,
    sqlite_path: Entity<InputState>,
    route: Choice,
    color: Choice,
    confirm: Choice,
    timeout: Entity<InputState>,
    agents: Choice,
    read_only: bool,
    /// The folded sections that are open.
    open: Vec<Section>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    masks: Entity<InputState>,
    /// The SSH key's passphrase or the SSH password; kept in the keyring.
    ssh_secret: Entity<InputState>,
    /// Outcome of the last action, shown under the form.
    status: Option<Result<String, String>>,
    /// After an SSH server was refused for being unknown: its (host, port), and
    /// whether to connect (not just test) once it's trusted.
    untrusted: Option<(String, u16, bool)>,
    busy: bool,
    /// Choosing connections of another app, in place of the form.
    import: Option<(Entity<ImportConnections>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Connected> for ConnectionsView {}

impl ConnectionsView {
    pub fn refresh_access(&mut self, cx: &mut Context<Self>) {
        self.global = settings::load(&settings::default_path()).agents;
        cx.notify();
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let file = connections::default_path();
        let (saved, file, status) = match connections::load(&file) {
            Ok(saved) => (saved, Ok(file), None),
            Err(e) => {
                let blocked = format!("{} couldn't be read, and saving would erase its connections. Repair the file, then restart yadbc.", file.display());
                (Saved::default(), Err(blocked), Some(Err(format!("Couldn't read saved connections: {e}"))))
            }
        };
        let mut input = |placeholder: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let (name, host, port, user, database, ca_file, sqlite_path) = (
            input("My database"),
            input("localhost"),
            input("5432 (MySQL: 3306)"),
            input("postgres (MySQL: root)"),
            input("Same as user"),
            input("/path/to/server-or-ca.pem"),
            input("/path/to/file.db"),
        );
        let (ssh_host, ssh_port, ssh_user, ssh_key) =
            (input("bastion.example.com"), input("22"), input("Your SSH user"), input("Blank uses the SSH agent, then ~/.ssh keys"));
        let (client_cert, client_key) = (input("Optional"), input("/path/to/client.key"));
        let masks = input("public.users.email, users.phone, ssn");
        let password_command = input("aws rds generate-db-auth-token --hostname … --port 5432 --username …");
        let timeout = input("No limit");
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let ssh_secret = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("If the key or server needs one"));
        let mut choice = |items: Vec<&'static str>| {
            cx.new(|cx| SelectState::new(items, Some(IndexPath::default()), window, cx))
        };
        let driver = choice(vec![POSTGRES, MYSQL, SQLITE]);
        let ssl_mode = choice(SSL_MODES.iter().map(|(label, _)| *label).collect());
        let trust = choice(vec![TRUST_SYSTEM, TRUST_FILE, TRUST_NONE]);
        let route = choice(vec![DIRECT, THROUGH_SSH]);
        let password_from = choice(vec![PW_SAVED, PW_COMMAND]);
        let color = choice(COLOR_LABELS.to_vec());
        let confirm = choice(CONFIRMS.map(|(label, _)| label).to_vec());
        let agents = choice(std::iter::once(AGENTS_FOLLOW).chain(Access::ALL.map(Access::label)).collect());
        let group = cx.new(|cx| SelectState::new(group_items(&saved), Some(IndexPath::default()), window, cx));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search connections"));
        // The form shows different fields per driver and trust choice.
        let rerender = |this: &mut Self, _: &Choice, _: &SelectEvent<Vec<&'static str>>, _: &mut Window, cx: &mut Context<Self>| {
            this.status = None;
            cx.notify()
        };
        let subscriptions = vec![
            cx.subscribe_in(&trust, window, rerender),
            cx.subscribe_in(&password_from, window, rerender),
            cx.subscribe_in(&ssl_mode, window, rerender),
            cx.subscribe_in(&agents, window, rerender),
            cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify()
                }
            }),
        ];
        let mut this = Self {
            global: settings::load(&settings::default_path()).agents,
            file,
            saved,
            search,
            group,
            renaming: None,
            _rename: None,
            selected: None,
            driver,
            name,
            host,
            port,
            user,
            password,
            database,
            ssl_mode,
            trust,
            ca_file,
            client_cert,
            client_key,
            password_from,
            password_command,
            sqlite_path,
            route,
            color,
            confirm,
            timeout,
            agents,
            read_only: false,
            open: vec![],
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_key,
            masks,
            ssh_secret,
            status,
            untrusted: None,
            busy: false,
            import: None,
            _subscriptions: subscriptions,
        };
        match this.saved.connections.first().map(|c| c.id.clone()) {
            Some(id) => this.load(id, false, window, cx),
            None => this.edit_new(None, window, cx),
        }
        this
    }

    /// Picks the driver. A server's usual port and user follow it, unless changed.
    fn pick_driver(&mut self, driver: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        Self::choose(&self.driver, driver, window, cx);
        let (port, user) = defaults(driver);
        let all = [defaults(POSTGRES), defaults(MYSQL)];
        for (input, new, old) in [(&self.port, port, all.map(|d| d.0)), (&self.user, user, all.map(|d| d.1))] {
            if old.contains(&input.read(cx).value().as_ref()) {
                input.update(cx, |s, cx| s.set_value(new, window, cx));
            }
        }
        self.status = None;
        cx.notify()
    }

    /// Opens the sections holding settings, as after a failed check: the
    /// setting it names is in one of them.
    fn open_customized(&mut self, cx: &App) {
        let draft = self.draft(cx);
        for section in Section::for_driver(draft.driver) {
            if draft.customized(*section) && !self.open.contains(section) {
                self.open.push(*section);
            }
        }
    }

    fn chosen(choice: &Choice, cx: &App) -> &'static str {
        choice.read(cx).selected_value().copied().unwrap_or_default()
    }

    fn choose(choice: &Choice, value: &'static str, window: &mut Window, cx: &mut App) {
        choice.update(cx, |state, cx| state.set_selected_value(&value, window, cx));
    }

    fn open_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| ImportConnections::new(self.saved.clone(), window, cx));
        let events = cx.subscribe_in(&view, window, |this, view, ev: &ImportEvent, window, cx| match ev {
            ImportEvent::Close => {
                this.import = None;
                cx.notify();
            }
            ImportEvent::Import(chosen) => {
                let (saved, ids) = import::add(&this.saved, chosen);
                if let Err(e) = this.persist(saved) {
                    return view.update(cx, |view, cx| view.fail(format!("Nothing imported. {e}"), cx));
                }
                this.refresh_groups(window, cx);
                if let Some(first) = ids.into_iter().next() {
                    this.load(first, false, window, cx);
                }
            }
        });
        self.import = Some((view, events));
        cx.notify();
    }

    /// Starts a new connection, filed under `group`.
    fn edit_new(&mut self, group: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = None;
        self.import = None;
        (self.status, self.untrusted) = (None, None);
        let mut defaults = Connection::new(String::new(), Kind::Postgres(ServerSettings::default()));
        defaults.group = group;
        self.fill(&defaults, window, cx);
    }

    fn paste_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        let imported = match crate::connection_url::parse(&text) {
            Ok(imported) => imported,
            Err(message) => return self.set_status(Err(message.into()), cx),
        };
        // A pasted URL always starts a new draft, even when a saved entry was selected.
        self.selected = None;
        self.untrusted = None;
        self.import = None;
        self.fill(&imported.connection, window, cx);
        self.password.update(cx, |input, cx| {
            input.set_masked(true, window, cx);
            input.set_value(imported.password, window, cx);
        });
        self.set_status(Ok("Review the imported connection before saving or connecting.".into()), cx);
    }

    /// Selects a saved connection and connects to it, unless one is already connecting.
    pub fn connect(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy {
            self.load(id, true, window, cx);
        }
    }

    /// Puts a saved connection in the form, then its secrets; with
    /// `then_connect`, connects once they're there.
    fn load(&mut self, id: String, then_connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.saved.connections.iter().find(|c| c.id == id).cloned() else { return };
        self.selected = Some(id.clone());
        self.import = None;
        (self.status, self.untrusted) = (None, None);
        self.fill(&conn, window, cx);
        // Nothing is in the keyring for it yet.
        if conn.needs_login {
            return self.ask_login(&conn, window, cx);
        }
        // The keyring talks to a daemon over D-Bus: keep it off the UI thread.
        let lookup = cx.background_spawn(async move {
            let ssh = connections::password(&connections::ssh_secret_id(&id));
            connections::password(&id).and_then(|pw| Ok((pw, ssh?)))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = lookup.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Ignore a late answer for a connection that is no longer selected.
                if this.selected.as_deref() != Some(conn.id.as_str()) {
                    return;
                }
                match result {
                    Ok((pw, ssh)) => {
                        this.password.update(cx, |s, cx| s.set_value(pw.unwrap_or_default(), window, cx));
                        this.ssh_secret.update(cx, |s, cx| s.set_value(ssh.unwrap_or_default(), window, cx));
                    }
                    // A database file has no password to miss.
                    Err(_) if then_connect && conn.kind.server().is_none() => {}
                    Err(e) => {
                        this.status = Some(Err(e));
                        return cx.notify();
                    }
                }
                if then_connect && !this.busy {
                    this.open(true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After an import: says what to enter, and puts the cursor there.
    fn ask_login(&mut self, conn: &Connection, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = conn.kind.server() else { return };
        let first = if server.user.is_empty() { &self.user } else { &self.password };
        first.update(cx, |input, cx| input.focus(window, cx));
        self.set_status(Ok(login_prompt(server)), cx);
    }

    /// Puts `conn` into the form. The password is filled in separately.
    fn fill(&mut self, conn: &Connection, window: &mut Window, cx: &mut Context<Self>) {
        let form = ConnectionForm::from(conn);
        for (input, value) in self.inputs().into_iter().zip(form.texts()) {
            input.update(cx, |s, cx| s.set_value(value.clone(), window, cx));
        }
        for (choice, value) in self.choices().into_iter().zip(form.choices()) {
            Self::choose(choice, value, window, cx);
        }
        self.read_only = form.read_only;
        self.choose_group(form.group.as_deref(), window, cx);
        self.open = Section::for_driver(form.driver).iter().copied().filter(|s| form.customized(*s)).collect();
        for secret in [&self.password, &self.ssh_secret] {
            secret.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Reads and checks the form.
    fn form(&self, cx: &App) -> Result<Connection, String> {
        self.draft(cx).to_connection(self.selected.as_deref(), &std::env::var("USER").unwrap_or_default())
    }

    /// The form's values as typed.
    fn draft(&self, cx: &App) -> ConnectionForm {
        let mut form = ConnectionForm::default();
        for (input, value) in self.inputs().into_iter().zip(form.texts_mut()) {
            *value = input.read(cx).value().to_string();
        }
        for (choice, value) in self.choices().into_iter().zip(form.choices_mut()) {
            *value = Self::chosen(choice, cx);
        }
        form.read_only = self.read_only;
        form.group = self.chosen_group(cx);
        form
    }

    /// The text inputs, in [`ConnectionForm::texts`] order.
    fn inputs(&self) -> [&Entity<InputState>; 16] {
        [
            &self.name,
            &self.host,
            &self.port,
            &self.user,
            &self.database,
            &self.ca_file,
            &self.client_cert,
            &self.client_key,
            &self.password_command,
            &self.sqlite_path,
            &self.ssh_host,
            &self.ssh_port,
            &self.ssh_user,
            &self.ssh_key,
            &self.masks,
            &self.timeout,
        ]
    }

    /// The choices, in [`ConnectionForm::choices`] order.
    fn choices(&self) -> [&Choice; 8] {
        [&self.driver, &self.ssl_mode, &self.trust, &self.password_from, &self.route, &self.color, &self.confirm, &self.agents]
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let conn = match self.form(cx) {
            Ok(conn) => conn,
            Err(e) => {
                self.open_customized(cx);
                return self.set_status(Err(e), cx);
            }
        };
        let password = self.password.read(cx).value().to_string();
        let ssh_secret = self.ssh_secret.read(cx).value().to_string();
        self.save_connection(&conn, password, ssh_secret, cx);
    }

    // Rebuilding the form after connecting would generate a second id for a new connection.
    fn save_connection(&mut self, conn: &Connection, password: String, ssh_secret: String, cx: &mut Context<Self>) -> bool {
        let saved = Saved { connections: with_connection(self.saved.connections.clone(), conn), ..self.saved.clone() };
        if let Err(e) = self.persist(saved) {
            self.set_status(Err(format!("Couldn't save: {e}")), cx);
            return false;
        }
        self.selected = Some(conn.id.clone());
        self.set_status(Ok(format!("Saved “{}”.", conn.name)), cx);
        // With a password command nothing is kept: the command gives a fresh one each time.
        let password = match conn.kind.server() {
            Some(s) if s.password_command.is_some() => String::new(),
            _ => password,
        };
        let id = conn.id.clone();
        let store = cx.background_spawn(async move {
            connections::set_password(&id, &password)?;
            connections::set_password(&connections::ssh_secret_id(&id), &ssh_secret)
        });
        cx.spawn(async move |this, cx| {
            if let Err(e) = store.await {
                let _ = this.update(cx, |this, cx| this.set_status(Err(format!("Connection saved. Couldn't save credentials: {e}")), cx));
            }
        })
        .detach();
        true
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let mut saved = self.saved.clone();
        saved.connections.retain(|c| c.id != id);
        if let Err(e) = self.persist(saved) {
            return self.set_status(Err(format!("Couldn't delete: {e}")), cx);
        }
        cx.background_spawn(async move {
            let _ = connections::forget_password(&id);
            let _ = connections::forget_password(&connections::ssh_secret_id(&id));
        })
        .detach();
        self.edit_new(None, window, cx);
    }

    /// Writes the file, then keeps `saved`; on failure nothing changes.
    fn persist(&mut self, saved: Saved) -> Result<(), String> {
        connections::save(self.file.as_ref().map_err(Clone::clone)?, &saved)?;
        self.saved = saved;
        Ok(())
    }

    /// Changes the groups, keeping the form's group choice in step.
    fn change_groups(&mut self, change: impl FnOnce(&mut Saved), window: &mut Window, cx: &mut Context<Self>) {
        let chosen = self.chosen_group(cx);
        let mut saved = self.saved.clone();
        change(&mut saved);
        if let Err(e) = self.persist(saved) {
            return self.set_status(Err(format!("Couldn't save the groups: {e}")), cx);
        }
        self.refresh_groups(window, cx);
        // A removed group's connections are ungrouped, and so is the form.
        let chosen = chosen.filter(|id| self.saved.groups.iter().any(|g| g.id == *id));
        self.choose_group(chosen.as_deref(), window, cx);
        cx.notify();
    }

    fn refresh_groups(&self, window: &mut Window, cx: &mut Context<Self>) {
        let items = group_items(&self.saved);
        self.group.update(cx, |state, cx| state.set_items(items, window, cx));
    }

    fn new_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut id = String::new();
        self.change_groups(|saved| id = saved.add_group("New group".into()), window, cx);
        if self.saved.groups.iter().any(|g| g.id == id) {
            self.start_rename(id, window, cx);
        }
    }

    fn start_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(group) = self.saved.groups.iter().find(|g| g.id == id) else { return };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(group.name.clone()));
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all_from_edit_menu(window, cx);
        });
        let renamed = id.clone();
        self._rename = Some(cx.subscribe_in(&input, window, move |this, input, ev: &InputEvent, window, cx| match ev {
            // Leaving the box keeps the name typed, as Enter does; an empty one keeps the old name.
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                let name = input.read(cx).value().trim().to_string();
                this.renaming = None;
                if !name.is_empty() {
                    let id = renamed.clone();
                    this.change_groups(|saved| saved.rename_group(&id, name), window, cx);
                }
                cx.notify();
            }
            _ => {}
        }));
        self.renaming = Some((id, input));
        cx.notify();
    }

    fn chosen_group(&self, cx: &App) -> Option<String> {
        let ix = self.group.read(cx).selected_index(cx)?.row;
        ix.checked_sub(1).and_then(|i| self.saved.groups.get(i)).map(|g| g.id.clone())
    }

    fn choose_group(&self, id: Option<&str>, window: &mut Window, cx: &mut App) {
        let row = id.and_then(|id| self.saved.groups.iter().position(|g| g.id == id)).map_or(0, |i| i + 1);
        self.group.update(cx, |state, cx| state.set_selected_index(Some(IndexPath::default().row(row)), window, cx));
    }

    /// Opens a session from the form. `then_connect` switches to it; otherwise
    /// it is only a test and the session is dropped.
    fn open(&mut self, then_connect: bool, cx: &mut Context<Self>) {
        let conn = match self.form(cx) {
            Ok(conn) => conn,
            Err(e) => {
                self.open_customized(cx);
                return self.set_status(Err(e), cx);
            }
        };
        let password = self.password.read(cx).value().to_string();
        let password = (!password.is_empty()).then_some(password);
        let ssh_secret = self.ssh_secret.read(cx).value().to_string();
        let ssh_secret = (!ssh_secret.is_empty()).then_some(ssh_secret);
        self.busy = true;
        self.untrusted = None;
        let ssh = conn.kind.server().and_then(|s| s.ssh.as_ref()).map(|s| (s.host.clone(), s.port));
        self.set_status(Ok("Connecting…".into()), cx);
        cx.spawn(async move |this, cx| {
            let result = Session::open(&conn, password.clone(), ssh_secret.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(session) if then_connect => {
                        // A connection that worked is worth keeping, password included.
                        if this.save_connection(&conn, password.unwrap_or_default(), ssh_secret.unwrap_or_default(), cx) {
                            cx.emit(Connected { session, connection: conn });
                        }
                    }
                    Ok(_) => this.set_status(Ok("Connection works.".into()), cx),
                    Err(e) => {
                        this.untrusted = ssh.filter(|(host, port)| yadbc_core::ssh::unknown_host(host, *port).is_some()).map(|(h, p)| (h, p, then_connect));
                        this.set_status(Err(e), cx)
                    }
                }
            });
        })
        .detach();
    }

    /// Adds the SSH server's key to known_hosts, then tries again.
    fn trust_host(&mut self, cx: &mut Context<Self>) {
        let Some((host, port, then_connect)) = self.untrusted.take() else { return };
        match yadbc_core::ssh::trust_host(&host, port) {
            Ok(()) => self.open(then_connect, cx),
            Err(e) => self.set_status(Err(e), cx),
        }
    }

    fn set_status(&mut self, status: Result<String, String>, cx: &mut Context<Self>) {
        self.status = Some(status);
        cx.notify();
    }

    fn render_connection(&self, conn: &Connection, cx: &mut Context<Self>) -> AnyElement {
        let id = conn.id.clone();
        let detail = match &conn.kind {
            Kind::Postgres(s) | Kind::Mysql(s) => match &s.ssh {
                Some(ssh) => format!("{} · {}:{} via {}", conn.kind.label(), s.host, s.port, ssh.host),
                None => format!("{} · {}:{}", conn.kind.label(), s.host, s.port),
            },
            Kind::Sqlite { path } => format!("SQLite · {path}"),
        };
        // The group is in the name people hear, so "local" in two projects can be told apart.
        let label = match self.saved.group_of(conn) {
            Some(group) => format!("{} in {}", conn.name, group.name),
            None => conn.name.clone(),
        };
        ListItem::new(SharedString::from(format!("conn-{}", conn.id)))
            .accessibility_label(label)
            .selected(self.selected.as_deref() == Some(conn.id.as_str()))
            .on_click(cx.listener(move |this, _, window, cx| this.load(id.clone(), false, window, cx)))
            .child(
                v_flex()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .when_some(conn.color.as_deref().and_then(|c| crate::theme::tag(c, cx)), |row, color| {
                                row.child(div().flex_shrink_0().size_2().rounded_full().bg(color))
                            })
                            .child(div().truncate().child(conn.name.clone()))
                            .when(conn.read_only, |row| {
                                row.child(div().flex_shrink_0().text_xs().text_color(cx.theme().muted_foreground).child("read-only"))
                            })
                            .when(conn.needs_login, |row| {
                                row.child(div().flex_shrink_0().text_xs().text_color(cx.theme().warning).child("needs sign-in"))
                            }),
                    )
                    .child(div().truncate().text_xs().text_color(cx.theme().muted_foreground).child(detail)),
            )
            .into_any_element()
    }

    /// A group's name with its menu, or its name box while renaming.
    fn render_group_header(&self, ix: usize, group: &connections::Group, cx: &mut Context<Self>) -> AnyElement {
        if let Some((_, input)) = self.renaming.as_ref().filter(|(id, _)| *id == group.id) {
            return div().px_1().pt_2().child(Input::new(input).small().aria_label("Group name")).into_any_element();
        }
        let view = cx.entity().downgrade();
        let (id, last) = (group.id.clone(), ix + 1 == self.saved.groups.len());
        h_flex()
            .pl_2()
            .pt_2()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child(group.name.clone()),
            )
            .child(
                Button::new(("group-menu", ix))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Ellipsis)
                    .accessibility_label(format!("{} group actions", group.name))
                    .tooltip("Group actions")
                    .dropdown_menu(move |menu, _, _| {
                        let action = |f: fn(&mut Self, String, &mut Window, &mut Context<Self>)| {
                            let (view, id) = (view.clone(), id.clone());
                            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                                let _ = view.update(cx, |this, cx| f(this, id.clone(), window, cx));
                            }
                        };
                        menu.item(PopupMenuItem::new("Add connection").on_click(action(|this, id, window, cx| this.edit_new(Some(id), window, cx))))
                            .item(PopupMenuItem::new("Rename").on_click(action(Self::start_rename)))
                            .item(PopupMenuItem::new("Move up").disabled(ix == 0).on_click(action(|this, id, window, cx| {
                                this.change_groups(|saved| saved.move_group(&id, -1), window, cx)
                            })))
                            .item(PopupMenuItem::new("Move down").disabled(last).on_click(action(|this, id, window, cx| {
                                this.change_groups(|saved| saved.move_group(&id, 1), window, cx)
                            })))
                            .separator()
                            .item(PopupMenuItem::new("Remove group, keep connections").on_click(action(|this, id, window, cx| {
                                this.change_groups(|saved| saved.remove_group(&id), window, cx)
                            })))
                    }),
            )
            .into_any_element()
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_string();
        let sections = connection_list::sections(&self.saved, &query);
        let muted = cx.theme().muted_foreground;
        let mut rows: Vec<AnyElement> = vec![];
        for section in &sections {
            if let Some(group) = section.group {
                let ix = self.saved.groups.iter().position(|g| g.id == group.id).expect("a section's group is saved");
                rows.push(self.render_group_header(ix, group, cx));
                if section.connections.is_empty() {
                    rows.push(div().px_2().pb_1().text_xs().text_color(muted).child("No connections").into_any_element());
                }
            }
            for conn in &section.connections {
                rows.push(self.render_connection(conn, cx));
            }
        }
        let empty = match () {
            _ if self.saved.connections.is_empty() && self.saved.groups.is_empty() => Some("No saved connections."),
            _ if sections.is_empty() => Some("No matching connections."),
            _ => None,
        };
        v_flex()
            .w(px(280.))
            .h_full()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_1()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().flex_1().min_w_0().child(Input::new(&self.search).small().cleanable(true).aria_label("Search connections")))
                    .child(
                        Button::new("new-group")
                            .ghost()
                            .small()
                            .label("New group")
                            .on_click(cx.listener(|this, _, window, cx| this.new_group(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("saved-connections")
                    .flex_1()
                    .p_2()
                    .gap_1()
                    .overflow_y_scroll()
                    .children(empty.map(|text| div().p_2().text_color(muted).child(text)))
                    .children(rows),
            )
            .child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("new-connection")
                            .w_full()
                            .icon(IconName::Plus)
                            .label("Add connection")
                            .on_click(cx.listener(|this, _, window, cx| this.edit_new(None, window, cx))),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("paste-url")
                                    .flex_1()
                                    .label("Paste URL")
                                    .tooltip("Paste a PostgreSQL, MySQL or SQLite URL")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.paste_url(window, cx))),
                            )
                            .child(
                                Button::new("import-connections")
                                    .flex_1()
                                    .label("Import")
                                    .tooltip("Import connections from DBeaver or TablePlus")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, window, cx| this.open_import(window, cx))),
                            ),
                    ),
            )
    }
}

/// The form's group choices: "No group", then each group's name.
fn group_items(saved: &Saved) -> Vec<SharedString> {
    std::iter::once(NO_GROUP.into()).chain(saved.groups.iter().map(|g| g.name.clone().into())).collect()
}

impl Render for ConnectionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let driver = Self::chosen(&self.driver, cx);
        let sqlite = driver == SQLITE;
        let trust_file = Self::chosen(&self.trust, cx) == TRUST_FILE;
        let insecure = Self::chosen(&self.trust, cx) == TRUST_NONE;
        let ssh = Self::chosen(&self.route, cx) == THROUGH_SSH;
        let command = Self::chosen(&self.password_from, cx) == PW_COMMAND;
        let tls = Self::chosen(&self.ssl_mode, cx) != "Disable";
        let busy = self.busy;
        let muted = cx.theme().muted_foreground;
        let color = Self::chosen(&self.color, cx);
        let swatches = h_flex().flex_shrink_0().gap_0p5().children(COLOR_LABELS.into_iter().enumerate().map(|(i, label)| {
            let tag = crate::theme::tag(&label.to_lowercase(), cx);
            let dot = div().size(px(14.)).rounded_full().map(|d| match tag {
                Some(tag) => d.bg(tag),
                None => d.border_1().border_color(muted),
            });
            Button::new(("color", i))
                .ghost()
                .xsmall()
                .selected(color == label)
                .accessibility_label(format!("Color: {label}"))
                .tooltip(if label == "None" { "No color" } else { label })
                .child(dot)
                .on_click(cx.listener(move |this, _, window, cx| {
                    Self::choose(&this.color, label, window, cx);
                    cx.notify();
                }))
        }));
        let drivers = [POSTGRES, MYSQL, SQLITE];
        let engines = ButtonGroup::new("driver")
            .outline()
            .small()
            .children(drivers.map(|d| Button::new(d).label(d).selected(driver == d)))
            .on_click(cx.listener(move |this, clicked: &Vec<usize>, window, cx| {
                if let Some(d) = clicked.first().and_then(|i| drivers.get(*i)) {
                    this.pick_driver(d, window, cx);
                }
            }));
        let mut form = Form::new()
            .columns(4)
            .child(Field::new().col_span(4).label("Name").child(h_flex().gap_2().child(div().flex_1().child(Input::new(&self.name).aria_label("Name"))).child(swatches)))
            .child(Field::new().col_span(4).child(engines));
        form = if sqlite {
            form.child(Field::new().col_span(4).label("Database file").child(Input::new(&self.sqlite_path).aria_label("Database file")))
        } else {
            form.child(Field::new().col_span(3).label("Host").child(Input::new(&self.host).aria_label("Host")))
                .child(Field::new().label("Port").child(Input::new(&self.port).aria_label("Port")))
                .child(Field::new().col_span(if command { 4 } else { 2 }).label("User").child(Input::new(&self.user).aria_label("User")))
                .child(match command {
                    true => Field::new()
                        .col_span(4)
                        .label("Password command")
                        .description("Runs on each connection. Must print the password or token.")
                        .child(Input::new(&self.password_command).aria_label("Password command")),
                    false => Field::new().col_span(2).label("Password").child(Input::new(&self.password).aria_label("Password").mask_toggle()),
                })
                .child(Field::new().col_span(4).label("Database").child(Input::new(&self.database).aria_label("Database")))
        };
        let draft = self.draft(cx);
        let group_name = self.saved.groups.iter().find(|g| Some(&g.id) == draft.group.as_ref()).map(|g| g.name.as_str());
        let sections = Section::for_driver(driver);
        let read_only = self.read_only;
        let writes = draft.access(self.global) == Access::ReadWrite;
        let mut accordion = Accordion::new("connection-sections").multiple(true).bordered(false);
        for section in sections {
            let summary = draft.summary(*section, group_name, self.global);
            let content = match section {
                Section::Security => Form::new()
                    .columns(2)
                    .child(Field::new().label("TLS").child(Select::new(&self.ssl_mode).accessibility_label("TLS")))
                    .child(Field::new().label("Server certificate").child(Select::new(&self.trust).accessibility_label("Server certificate")))
                    .when(trust_file, |form| form.child(Field::new().col_span(2).label("Certificate file").child(Input::new(&self.ca_file).aria_label("Certificate file"))))
                    .when(tls, |form| {
                        form.child(
                            Field::new()
                                .label("Client certificate")
                                .description("Use PEM files and an unencrypted key if required by the server.")
                                .child(Input::new(&self.client_cert).aria_label("Client certificate")),
                        )
                        .child(Field::new().label("Client key").child(Input::new(&self.client_key).aria_label("Client key")))
                    })
                    .child(Field::new().col_span(2).label("Password from").child(Select::new(&self.password_from).accessibility_label("Password from")))
                    .into_any_element(),
                Section::Ssh => Form::new()
                    .columns(4)
                    .child(
                        Field::new()
                            .col_span(4)
                            .when(ssh, |f| f.description("Use the database host and port as seen from the SSH server."))
                            .child(Switch::new("through-ssh").label("Connect through an SSH server").checked(ssh).on_click(cx.listener(|this, on: &bool, window, cx| {
                                Self::choose(&this.route, if *on { THROUGH_SSH } else { DIRECT }, window, cx);
                                cx.notify();
                            }))),
                    )
                    .when(ssh, |form| {
                        form.child(Field::new().col_span(3).label("SSH host").child(Input::new(&self.ssh_host).aria_label("SSH host")))
                            .child(Field::new().label("SSH port").child(Input::new(&self.ssh_port).aria_label("SSH port")))
                            .child(Field::new().col_span(2).label("SSH user").child(Input::new(&self.ssh_user).aria_label("SSH user")))
                            .child(Field::new().col_span(2).label("SSH key file").child(Input::new(&self.ssh_key).aria_label("SSH key file")))
                            .child(
                                Field::new()
                                    .col_span(4)
                                    .label("SSH passphrase or password")
                                    .child(Input::new(&self.ssh_secret).aria_label("SSH passphrase or password").mask_toggle()),
                            )
                    })
                    .into_any_element(),
                Section::Masking => Form::new()
                    .child(
                        Field::new()
                            .label("Masked columns")
                            .description("Masks values in results, copies, exports and agent responses. Separate columns with commas.")
                            .child(Input::new(&self.masks).aria_label("Masked columns")),
                    )
                    .into_any_element(),
                Section::Organize => Form::new()
                    .columns(2)
                    .child(Field::new().label("Group").child(Select::new(&self.group).accessibility_label("Group")))
                    .child(
                        Field::new()
                            .description("Blocks writes and table edits.")
                            .child(Switch::new("read-only").label("Read-only").checked(read_only).on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.read_only = *checked;
                                cx.notify();
                            }))),
                    )
                    .into_any_element(),
                Section::Safety => {
                    let hint = |text: &'static str| div().text_sm().text_color(muted).child(text);
                    let agents_hint = draft.agents_hint(self.global);
                    Form::new()
                        .child(
                            Field::new().label("Confirm").child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(Select::new(&self.confirm).disabled(read_only).accessibility_label("Confirm"))
                                    .when(read_only, |col| col.child(hint("Read-only connection. Writes are blocked.")))
                                    .when(!read_only && draft.asks_about_writes(), |col| col.child(hint("Unrecognized statements count as writes."))),
                            ),
                        )
                        .child(
                            Field::new().label("Time limit (seconds)").child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(Input::new(&self.timeout).aria_label("Time limit (seconds)"))
                                    .child(hint("Applies to queries, saves and imports.")),
                            ),
                        )
                        .child(
                            Field::new().label("AI agents").child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(Select::new(&self.agents).accessibility_label("AI agents"))
                                    .children(agents_hint.map(|text| div().text_sm().text_color(if writes { cx.theme().danger } else { muted }).child(text))),
                            ),
                        )
                        .into_any_element()
                }
            };
            let open = self.open.contains(section);
            accordion = accordion.item(|item| {
                item.open(open)
                    .title(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .child(div().flex_shrink_0().font_weight(FontWeight::MEDIUM).child(section.title()))
                            // Open, the fields say it all.
                            .when(!open, |row| row.child(div().min_w_0().truncate().text_color(muted).child(summary))),
                    )
                    .child(div().pb_2().child(content))
            });
        }
        let view = cx.entity().downgrade();
        let accordion = accordion.on_toggle_click(move |open: &[usize], _, cx| {
            let open: Vec<Section> = open.iter().filter_map(|i| sections.get(*i).copied()).collect();
            let _ = view.update(cx, |this, cx| {
                this.open = open;
                cx.notify();
            });
        });
        // Pinned below the scrolling form, so Connect is reachable in a short window.
        let trust = self.untrusted.as_ref().map(|_| {
            Button::new("trust-host")
                .small()
                .label("Trust this host key")
                .disabled(busy)
                .on_click(cx.listener(|this, _, _, cx| this.trust_host(cx)))
        });
        let buttons = h_flex()
                .max_w(px(560.))
                .gap_2()
                .when(self.selected.is_some(), |row| {
                    row.child(
                        Button::new("delete")
                            .ghost()
                            .label("Delete")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
                    )
                })
                .children(trust)
                .child(div().flex_1())
                .child(Button::new("test").label("Test").disabled(busy).on_click(cx.listener(|this, _, _, cx| this.open(false, cx))))
                .child(Button::new("save").label("Save").disabled(busy).on_click(cx.listener(|this, _, _, cx| this.save(cx))))
                .child(
                    Button::new("connect")
                        .primary()
                        .label("Connect")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.open(true, cx))),
                );
        let status = self.status.clone().map(|status| {
            let (color, text) = match status {
                Ok(text) => (cx.theme().muted_foreground, text),
                Err(text) => (cx.theme().danger, text),
            };
            div().text_sm().text_color(color).child(text)
        });
        let screen = h_flex().size_full().bg(cx.theme().background).text_color(cx.theme().foreground).child(self.render_list(cx));
        if let Some((import, _)) = &self.import {
            return screen.child(div().flex_1().min_w_0().h_full().child(import.clone()));
        }
        screen.child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .child(
                        v_flex()
                            .id("connection-form")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_6()
                            .gap_4()
                            .child(v_flex().max_w(px(560.)).gap_4().child(form).child(accordion))
                            .when(insecure && !sqlite, |col| {
                                col.child(
                                    div()
                                        .max_w(px(560.))
                                        .text_sm()
                                        .text_color(cx.theme().warning)
                                        .child("Encryption is on. An attacker could impersonate the server."),
                                )
                            }),
                    )
                    // Pinned with the buttons, so the outcome shows however far the form scrolled.
                    .child(
                        v_flex()
                            .px_6()
                            .py_3()
                            .gap_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .children(status.map(|s| div().max_w(px(560.)).child(s)))
                            .child(buttons),
                    ),
            )
    }
}
