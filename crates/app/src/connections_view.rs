//! Saved connections: a list on the left, the selected one's settings on the right.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::{ClientCert, Trust};
use yadbc_core::Session;
use yadbc_core::connections::{self, Connection, Kind, PgSettings, SslMode};
use yadbc_core::ssh::SshSettings;

const POSTGRES: &str = "PostgreSQL";
const SQLITE: &str = "SQLite";
const SSL_MODES: [(&str, SslMode); 3] =
    [("Prefer", SslMode::Prefer), ("Require", SslMode::Require), ("Disable", SslMode::Disable)];
const TRUST_SYSTEM: &str = "Trusted CAs";
const TRUST_FILE: &str = "Certificate file";
const TRUST_NONE: &str = "Don't verify (insecure)";
const DIRECT: &str = "Direct";
const THROUGH_SSH: &str = "Through SSH";
const PW_SAVED: &str = "Saved password";
const PW_COMMAND: &str = "A command's output";

type Choice = Entity<SelectState<Vec<&'static str>>>;

/// A session is open; the shell switches to the query screen.
pub struct Connected {
    pub session: Session,
    pub name: SharedString,
    /// The saved connection's id: history is kept per connection.
    pub id: String,
}

pub struct ConnectionsView {
    file: PathBuf,
    saved: Vec<Connection>,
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
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    /// The SSH key's passphrase or the SSH password; kept in the keyring.
    ssh_secret: Entity<InputState>,
    /// Outcome of the last action, shown under the form.
    status: Option<Result<String, String>>,
    /// After an SSH server was refused for being unknown: its (host, port), and
    /// whether to connect (not just test) once it's trusted.
    untrusted: Option<(String, u16, bool)>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Connected> for ConnectionsView {}

impl ConnectionsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let file = connections::default_path();
        let (saved, status) = match connections::load(&file) {
            Ok(saved) => (saved, None),
            Err(e) => (vec![], Some(Err(format!("Couldn't read saved connections: {e}")))),
        };
        let mut input = |placeholder: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let (name, host, port, user, database, ca_file, sqlite_path) = (
            input("My database"),
            input("localhost"),
            input("5432"),
            input("postgres"),
            input("Same as user"),
            input("/path/to/server-or-ca.pem"),
            input("/path/to/file.db"),
        );
        let (ssh_host, ssh_port, ssh_user, ssh_key) =
            (input("bastion.example.com"), input("22"), input("Your SSH user"), input("Empty: the SSH agent, then ~/.ssh keys"));
        let (client_cert, client_key) = (input("Empty: none"), input("/path/to/client.key"));
        let password_command = input("aws rds generate-db-auth-token --hostname … --port 5432 --username …");
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let ssh_secret = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("If the key or server needs one"));
        let mut choice = |items: Vec<&'static str>| {
            cx.new(|cx| SelectState::new(items, Some(IndexPath::default()), window, cx))
        };
        let driver = choice(vec![POSTGRES, SQLITE]);
        let ssl_mode = choice(SSL_MODES.iter().map(|(label, _)| *label).collect());
        let trust = choice(vec![TRUST_SYSTEM, TRUST_FILE, TRUST_NONE]);
        let route = choice(vec![DIRECT, THROUGH_SSH]);
        let password_from = choice(vec![PW_SAVED, PW_COMMAND]);
        // The form shows different fields per driver and trust choice.
        let rerender = |this: &mut Self, _: &Choice, _: &SelectEvent<Vec<&'static str>>, _: &mut Window, cx: &mut Context<Self>| {
            this.status = None;
            cx.notify()
        };
        let subscriptions = vec![
            cx.subscribe_in(&driver, window, rerender),
            cx.subscribe_in(&trust, window, rerender),
            cx.subscribe_in(&route, window, rerender),
            cx.subscribe_in(&password_from, window, rerender),
            cx.subscribe_in(&ssl_mode, window, rerender),
        ];
        let mut this = Self {
            file,
            saved,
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
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_key,
            ssh_secret,
            status,
            untrusted: None,
            busy: false,
            _subscriptions: subscriptions,
        };
        match this.saved.first().map(|c| c.id.clone()) {
            Some(id) => this.select(id, window, cx),
            None => this.edit_new(window, cx),
        }
        this
    }

    fn chosen(choice: &Choice, cx: &App) -> &'static str {
        choice.read(cx).selected_value().copied().unwrap_or_default()
    }

    fn choose(choice: &Choice, value: &'static str, window: &mut Window, cx: &mut App) {
        choice.update(cx, |state, cx| state.set_selected_value(&value, window, cx));
    }

    fn edit_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = None;
        (self.status, self.untrusted) = (None, None);
        let defaults = Connection::new(String::new(), Kind::Postgres(PgSettings::default()));
        self.fill(&defaults, window, cx);
    }

    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.saved.iter().find(|c| c.id == id).cloned() else { return };
        self.selected = Some(id.clone());
        (self.status, self.untrusted) = (None, None);
        self.fill(&conn, window, cx);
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
                    Err(e) => this.status = Some(Err(e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Puts `conn` into the form. The password is filled in separately.
    fn fill(&mut self, conn: &Connection, window: &mut Window, cx: &mut Context<Self>) {
        let set = |input: &Entity<InputState>, value: String, window: &mut Window, cx: &mut Context<Self>| {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        };
        set(&self.name, conn.name.clone(), window, cx);
        set(&self.password, String::new(), window, cx);
        set(&self.ssh_secret, String::new(), window, cx);
        let pg = match &conn.kind {
            Kind::Postgres(pg) => {
                Self::choose(&self.driver, POSTGRES, window, cx);
                pg.clone()
            }
            Kind::Sqlite { path } => {
                Self::choose(&self.driver, SQLITE, window, cx);
                set(&self.sqlite_path, path.clone(), window, cx);
                PgSettings::default()
            }
        };
        set(&self.host, pg.host, window, cx);
        set(&self.port, pg.port.to_string(), window, cx);
        set(&self.user, pg.user, window, cx);
        set(&self.database, pg.database, window, cx);
        let ssl = SSL_MODES.iter().find(|(_, m)| *m == pg.ssl_mode).map_or("Prefer", |(l, _)| *l);
        Self::choose(&self.ssl_mode, ssl, window, cx);
        let (trust, ca) = match pg.trust {
            Trust::System => (TRUST_SYSTEM, String::new()),
            Trust::CaFile(path) => (TRUST_FILE, path),
            Trust::Insecure => (TRUST_NONE, String::new()),
        };
        Self::choose(&self.trust, trust, window, cx);
        set(&self.ca_file, ca, window, cx);
        let cert = pg.client_cert.unwrap_or(ClientCert { cert: String::new(), key: String::new() });
        set(&self.client_cert, cert.cert, window, cx);
        set(&self.client_key, cert.key, window, cx);
        Self::choose(&self.password_from, if pg.password_command.is_some() { PW_COMMAND } else { PW_SAVED }, window, cx);
        set(&self.password_command, pg.password_command.unwrap_or_default(), window, cx);
        Self::choose(&self.route, if pg.ssh.is_some() { THROUGH_SSH } else { DIRECT }, window, cx);
        let ssh = pg.ssh.unwrap_or(SshSettings { host: String::new(), port: 22, user: String::new(), key: String::new() });
        set(&self.ssh_host, ssh.host, window, cx);
        set(&self.ssh_port, ssh.port.to_string(), window, cx);
        set(&self.ssh_user, ssh.user, window, cx);
        set(&self.ssh_key, ssh.key, window, cx);
        if let Kind::Postgres(_) = conn.kind {
            set(&self.sqlite_path, String::new(), window, cx);
        }
        cx.notify();
    }

    /// Reads and checks the form.
    fn form(&self, cx: &App) -> Result<Connection, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let kind = if Self::chosen(&self.driver, cx) == SQLITE {
            let path = text(&self.sqlite_path);
            if path.is_empty() {
                return Err("Choose the database file.".into());
            }
            Kind::Sqlite { path }
        } else {
            let port = text(&self.port);
            let port = if port.is_empty() { 5432 } else { port.parse().map_err(|_| format!("Port must be a number from 1 to 65535, not “{port}”."))? };
            let trust = match Self::chosen(&self.trust, cx) {
                TRUST_FILE => match text(&self.ca_file) {
                    path if path.is_empty() => return Err("Choose the certificate file to trust.".into()),
                    path => Trust::CaFile(path),
                },
                TRUST_NONE => Trust::Insecure,
                _ => Trust::System,
            };
            let chosen_ssl = Self::chosen(&self.ssl_mode, cx);
            let ssl_mode = SSL_MODES.iter().find(|(l, _)| *l == chosen_ssl).map_or(SslMode::Prefer, |(_, m)| *m);
            let or = |s: String, default: &str| if s.is_empty() { default.to_string() } else { s };
            let ssh = if Self::chosen(&self.route, cx) == THROUGH_SSH {
                let host = text(&self.ssh_host);
                if host.is_empty() {
                    return Err("Enter the SSH host.".into());
                }
                let port = text(&self.ssh_port);
                let port = if port.is_empty() { 22 } else { port.parse().map_err(|_| format!("SSH port must be a number from 1 to 65535, not “{port}”."))? };
                let user = or(text(&self.ssh_user), &std::env::var("USER").unwrap_or_default());
                if user.is_empty() {
                    return Err("Enter the SSH user.".into());
                }
                Some(SshSettings { host, port, user, key: text(&self.ssh_key) })
            } else {
                None
            };
            let client_cert = match (text(&self.client_cert), text(&self.client_key)) {
                _ if ssl_mode == SslMode::Disable => None,
                (cert, key) if cert.is_empty() && key.is_empty() => None,
                (cert, key) if cert.is_empty() || key.is_empty() => return Err("A client certificate needs both its file and its key file.".into()),
                (cert, key) => Some(ClientCert { cert, key }),
            };
            let password_command = match Self::chosen(&self.password_from, cx) {
                PW_COMMAND => match text(&self.password_command) {
                    command if command.is_empty() => return Err("Enter the command that prints the password.".into()),
                    command => Some(command),
                },
                _ => None,
            };
            Kind::Postgres(PgSettings {
                host: or(text(&self.host), "localhost"),
                port,
                user: or(text(&self.user), "postgres"),
                database: text(&self.database),
                ssl_mode,
                trust,
                ssh,
                client_cert,
                password_command,
            })
        };
        let mut name = text(&self.name);
        if name.is_empty() {
            name = match &kind {
                Kind::Postgres(pg) => format!("{}@{}", or_user_db(pg), pg.host),
                Kind::Sqlite { path } => path.rsplit('/').next().unwrap_or(path).to_string(),
            };
        }
        let mut conn = Connection::new(name, kind);
        if let Some(id) = &self.selected {
            conn.id = id.clone();
        }
        Ok(conn)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let conn = match self.form(cx) {
            Ok(conn) => conn,
            Err(e) => return self.set_status(Err(e), cx),
        };
        let mut saved = self.saved.clone();
        match saved.iter_mut().find(|c| c.id == conn.id) {
            Some(existing) => *existing = conn.clone(),
            None => saved.push(conn.clone()),
        }
        if let Err(e) = connections::save(&self.file, &saved) {
            return self.set_status(Err(format!("Couldn't save: {e}")), cx);
        }
        self.saved = saved;
        self.selected = Some(conn.id.clone());
        self.set_status(Ok(format!("Saved “{}”.", conn.name)), cx);
        // With a password command nothing is kept: the command gives a fresh one each time.
        let password = match &conn.kind {
            Kind::Postgres(pg) if pg.password_command.is_some() => String::new(),
            _ => self.password.read(cx).value().to_string(),
        };
        let ssh_secret = self.ssh_secret.read(cx).value().to_string();
        let store = cx.background_spawn(async move {
            connections::set_password(&conn.id, &password)?;
            connections::set_password(&connections::ssh_secret_id(&conn.id), &ssh_secret)
        });
        cx.spawn(async move |this, cx| {
            if let Err(e) = store.await {
                let _ = this.update(cx, |this, cx| this.set_status(Err(format!("Saved, but the password wasn't: {e}")), cx));
            }
        })
        .detach();
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let saved: Vec<_> = self.saved.iter().filter(|c| c.id != id).cloned().collect();
        if let Err(e) = connections::save(&self.file, &saved) {
            return self.set_status(Err(format!("Couldn't delete: {e}")), cx);
        }
        self.saved = saved;
        cx.background_spawn(async move {
            let _ = connections::set_password(&id, "");
            let _ = connections::set_password(&connections::ssh_secret_id(&id), "");
        })
        .detach();
        self.edit_new(window, cx);
    }

    /// Opens a session from the form. `then_connect` switches to it; otherwise
    /// it is only a test and the session is dropped.
    fn open(&mut self, then_connect: bool, cx: &mut Context<Self>) {
        let conn = match self.form(cx) {
            Ok(conn) => conn,
            Err(e) => return self.set_status(Err(e), cx),
        };
        let password = self.password.read(cx).value().to_string();
        let password = (!password.is_empty()).then_some(password);
        let ssh_secret = self.ssh_secret.read(cx).value().to_string();
        let ssh_secret = (!ssh_secret.is_empty()).then_some(ssh_secret);
        self.busy = true;
        self.untrusted = None;
        let ssh = match &conn.kind {
            Kind::Postgres(pg) => pg.ssh.as_ref().map(|s| (s.host.clone(), s.port)),
            Kind::Sqlite { .. } => None,
        };
        self.set_status(Ok("Connecting…".into()), cx);
        cx.spawn(async move |this, cx| {
            let result = Session::open(&conn, password, ssh_secret).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(session) if then_connect => {
                        // A connection that worked is worth keeping, password included.
                        this.save(cx);
                        this.status = None;
                        cx.emit(Connected { session, name: conn.name.into(), id: conn.id });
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

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.saved.iter().map(|conn| {
            let id = conn.id.clone();
            let detail = match &conn.kind {
                Kind::Postgres(pg) => match &pg.ssh {
                    Some(ssh) => format!("PostgreSQL · {}:{} via {}", pg.host, pg.port, ssh.host),
                    None => format!("PostgreSQL · {}:{}", pg.host, pg.port),
                },
                Kind::Sqlite { path } => format!("SQLite · {path}"),
            };
            ListItem::new(SharedString::from(format!("conn-{}", conn.id)))
                .accessibility_label(conn.name.clone())
                .selected(self.selected.as_deref() == Some(conn.id.as_str()))
                .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)))
                .child(
                    v_flex()
                        .overflow_hidden()
                        .child(div().truncate().child(conn.name.clone()))
                        .child(div().truncate().text_xs().text_color(cx.theme().muted_foreground).child(detail)),
                )
        });
        v_flex()
            .w(px(280.))
            .h_full()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .id("saved-connections")
                    .flex_1()
                    .p_2()
                    .gap_1()
                    .overflow_y_scroll()
                    .when(self.saved.is_empty(), |list| {
                        list.child(div().p_2().text_color(cx.theme().muted_foreground).child("No saved connections yet."))
                    })
                    .children(items),
            )
            .child(
                h_flex().gap_1().p_2().border_t_1().border_color(cx.theme().border).child(
                    Button::new("new-connection")
                        .flex_1()
                        .icon(IconName::Plus)
                        .label("New connection")
                        .on_click(cx.listener(|this, _, window, cx| this.edit_new(window, cx))),
                )
                .child(crate::theme::picker("theme-connections")),
            )
    }
}

fn or_user_db(pg: &PgSettings) -> &str {
    if pg.database.is_empty() { &pg.user } else { &pg.database }
}

impl Render for ConnectionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sqlite = Self::chosen(&self.driver, cx) == SQLITE;
        let trust_file = Self::chosen(&self.trust, cx) == TRUST_FILE;
        let insecure = Self::chosen(&self.trust, cx) == TRUST_NONE;
        let ssh = Self::chosen(&self.route, cx) == THROUGH_SSH;
        let command = Self::chosen(&self.password_from, cx) == PW_COMMAND;
        let tls = Self::chosen(&self.ssl_mode, cx) != "Disable";
        let busy = self.busy;
        let mut form = Form::new()
            .child(Field::new().label("Name").child(Input::new(&self.name).aria_label("Name")))
            .child(Field::new().label("Driver").child(Select::new(&self.driver).accessibility_label("Driver")));
        form = if sqlite {
            form.child(Field::new().label("Database file").child(Input::new(&self.sqlite_path).aria_label("Database file")))
        } else {
            form.child(Field::new().label("Host").child(Input::new(&self.host).aria_label("Host")))
                .child(Field::new().label("Port").child(Input::new(&self.port).aria_label("Port")))
                .child(Field::new().label("User").child(Input::new(&self.user).aria_label("User")))
                .child(Field::new().label("Password from").child(Select::new(&self.password_from).accessibility_label("Password from")))
                .map(|form| match command {
                    true => form.child(
                        Field::new()
                            .label("Password command")
                            .description("Runs at each connect and prints the password: AWS RDS IAM, Cloud SQL or Azure AD tokens, a password manager.")
                            .child(Input::new(&self.password_command).aria_label("Password command")),
                    ),
                    false => form.child(
                        Field::new()
                            .label("Password")
                            .description("Empty: ~/.pgpass, if a line matches.")
                            .child(Input::new(&self.password).aria_label("Password").mask_toggle()),
                    ),
                })
                .child(Field::new().label("Database").child(Input::new(&self.database).aria_label("Database")))
                .child(Field::new().label("TLS").child(Select::new(&self.ssl_mode).accessibility_label("TLS")))
                .child(Field::new().label("Server certificate").child(Select::new(&self.trust).accessibility_label("Server certificate")))
                .when(trust_file, |form| form.child(Field::new().label("Certificate file").child(Input::new(&self.ca_file).aria_label("Certificate file"))))
                .when(tls, |form| {
                    form.child(
                        Field::new()
                            .label("Client certificate")
                            .description("For servers that ask for one. PEM files; the key unencrypted.")
                            .child(Input::new(&self.client_cert).aria_label("Client certificate")),
                    )
                    .child(Field::new().label("Client key").child(Input::new(&self.client_key).aria_label("Client key")))
                })
                .child(
                    Field::new()
                        .label("Connection")
                        .when(ssh, |f| f.description("Host and port above are as the SSH server sees them, often localhost."))
                        .child(Select::new(&self.route).accessibility_label("Connection")),
                )
                .when(ssh, |form| {
                    form.child(Field::new().label("SSH host").child(Input::new(&self.ssh_host).aria_label("SSH host")))
                        .child(Field::new().label("SSH port").child(Input::new(&self.ssh_port).aria_label("SSH port")))
                        .child(Field::new().label("SSH user").child(Input::new(&self.ssh_user).aria_label("SSH user")))
                        .child(Field::new().label("SSH key file").child(Input::new(&self.ssh_key).aria_label("SSH key file")))
                        .child(
                            Field::new()
                                .label("SSH passphrase or password")
                                .child(Input::new(&self.ssh_secret).aria_label("SSH passphrase or password").mask_toggle()),
                        )
                })
        };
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
        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_list(cx))
            .child(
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
                            .child(div().max_w(px(560.)).child(form))
                            .when(insecure && !sqlite, |col| {
                                col.child(
                                    div()
                                        .max_w(px(560.))
                                        .text_sm()
                                        .text_color(cx.theme().warning)
                                        .child("The connection is encrypted, but anyone on the network path could pose as the server."),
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
