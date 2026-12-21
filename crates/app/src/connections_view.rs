//! Saved connections: a list on the left, the selected one's settings on the right.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::Session;
use yadbc_core::connections::{self, Connection, Kind, ServerSettings};

use crate::connection_form::*;

type Choice = Entity<SelectState<Vec<&'static str>>>;

/// A session is open; the shell switches to the query screen.
pub struct Connected {
    pub session: Session,
    /// The saved connection it was opened from.
    pub connection: Connection,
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
    color: Choice,
    read_only: bool,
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
            input("5432 (MySQL: 3306)"),
            input("postgres (MySQL: root)"),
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
        let driver = choice(vec![POSTGRES, MYSQL, SQLITE]);
        let ssl_mode = choice(SSL_MODES.iter().map(|(label, _)| *label).collect());
        let trust = choice(vec![TRUST_SYSTEM, TRUST_FILE, TRUST_NONE]);
        let route = choice(vec![DIRECT, THROUGH_SSH]);
        let password_from = choice(vec![PW_SAVED, PW_COMMAND]);
        let color = choice(COLOR_LABELS.to_vec());
        // The form shows different fields per driver and trust choice.
        let rerender = |this: &mut Self, _: &Choice, _: &SelectEvent<Vec<&'static str>>, _: &mut Window, cx: &mut Context<Self>| {
            this.status = None;
            cx.notify()
        };
        let subscriptions = vec![
            // A server's usual port and user follow the driver, unless changed.
            cx.subscribe_in(&driver, window, |this: &mut Self, _: &Choice, _: &SelectEvent<Vec<&'static str>>, window, cx| {
                let (port, user) = defaults(Self::chosen(&this.driver, cx));
                let all = [defaults(POSTGRES), defaults(MYSQL)];
                for (input, new, old) in [(&this.port, port, all.map(|d| d.0)), (&this.user, user, all.map(|d| d.1))] {
                    if old.contains(&input.read(cx).value().as_ref()) {
                        input.update(cx, |s, cx| s.set_value(new, window, cx));
                    }
                }
                this.status = None;
                cx.notify()
            }),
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
            color,
            read_only: false,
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
        let defaults = Connection::new(String::new(), Kind::Postgres(ServerSettings::default()));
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
        self.fill(&imported.connection, window, cx);
        self.password.update(cx, |input, cx| {
            input.set_masked(true, window, cx);
            input.set_value(imported.password, window, cx);
        });
        self.set_status(Ok("Review the imported connection before saving or connecting.".into()), cx);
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
        let form = ConnectionForm::from(conn);
        for (input, value) in self.inputs().into_iter().zip(form.texts()) {
            input.update(cx, |s, cx| s.set_value(value.clone(), window, cx));
        }
        for (choice, value) in self.choices().into_iter().zip(form.choices()) {
            Self::choose(choice, value, window, cx);
        }
        self.read_only = form.read_only;
        for secret in [&self.password, &self.ssh_secret] {
            secret.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Reads and checks the form.
    fn form(&self, cx: &App) -> Result<Connection, String> {
        let mut form = ConnectionForm::default();
        for (input, value) in self.inputs().into_iter().zip(form.texts_mut()) {
            *value = input.read(cx).value().to_string();
        }
        for (choice, value) in self.choices().into_iter().zip(form.choices_mut()) {
            *value = Self::chosen(choice, cx);
        }
        form.read_only = self.read_only;
        form.to_connection(self.selected.as_deref(), &std::env::var("USER").unwrap_or_default())
    }

    /// The text inputs, in [`ConnectionForm::texts`] order.
    fn inputs(&self) -> [&Entity<InputState>; 14] {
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
        ]
    }

    /// The choices, in [`ConnectionForm::choices`] order.
    fn choices(&self) -> [&Choice; 6] {
        [&self.driver, &self.ssl_mode, &self.trust, &self.password_from, &self.route, &self.color]
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let conn = match self.form(cx) {
            Ok(conn) => conn,
            Err(e) => return self.set_status(Err(e), cx),
        };
        let password = self.password.read(cx).value().to_string();
        let ssh_secret = self.ssh_secret.read(cx).value().to_string();
        self.save_connection(&conn, password, ssh_secret, cx);
    }

    // Rebuilding the form after connecting would generate a second id for a new connection.
    fn save_connection(&mut self, conn: &Connection, password: String, ssh_secret: String, cx: &mut Context<Self>) -> bool {
        let saved = with_connection(self.saved.clone(), conn);
        if let Err(e) = connections::save(&self.file, &saved) {
            self.set_status(Err(format!("Couldn't save: {e}")), cx);
            return false;
        }
        self.saved = saved;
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
                let _ = this.update(cx, |this, cx| this.set_status(Err(format!("Saved, but the password wasn't: {e}")), cx));
            }
        })
        .detach();
        true
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else { return };
        let saved: Vec<_> = self.saved.iter().filter(|c| c.id != id).cloned().collect();
        if let Err(e) = connections::save(&self.file, &saved) {
            return self.set_status(Err(format!("Couldn't delete: {e}")), cx);
        }
        self.saved = saved;
        cx.background_spawn(async move {
            let _ = connections::forget_password(&id);
            let _ = connections::forget_password(&connections::ssh_secret_id(&id));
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

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.saved.iter().map(|conn| {
            let id = conn.id.clone();
            let detail = match (&conn.kind, conn.kind.server()) {
                (_, Some(s)) => match &s.ssh {
                    Some(ssh) => format!("{} · {}:{} via {}", conn.kind.label(), s.host, s.port, ssh.host),
                    None => format!("{} · {}:{}", conn.kind.label(), s.host, s.port),
                },
                (Kind::Sqlite { path }, None) => format!("SQLite · {path}"),
                (_, None) => conn.kind.label().to_string(),
            };
            ListItem::new(SharedString::from(format!("conn-{}", conn.id)))
                .accessibility_label(conn.name.clone())
                .selected(self.selected.as_deref() == Some(conn.id.as_str()))
                .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)))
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
                                }),
                        )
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
                h_flex().gap_1().p_2().border_t_1().border_color(cx.theme().border)
                    .child(
                        Button::new("new-connection")
                            .flex_1()
                            .icon(IconName::Plus)
                            .label("Add connection")
                            .on_click(cx.listener(|this, _, window, cx| this.edit_new(window, cx))),
                    )
                    .child(
                        Button::new("paste-url")
                            .label("Paste URL")
                            .tooltip("New connection from a PostgreSQL, MySQL or SQLite URL")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.paste_url(window, cx))),
                    ),
            )
    }
}

impl Render for ConnectionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sqlite = Self::chosen(&self.driver, cx) == SQLITE;
        let pgpass = Self::chosen(&self.driver, cx) == POSTGRES;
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
                            .when(pgpass, |field| field.description("Empty: ~/.pgpass, if a line matches."))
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
        let read_only = self.read_only;
        form = form
            .child(
                Field::new()
                    .label("Color")
                    .description("Shown across the top of its tabs, to tell production apart at a glance.")
                    .child(Select::new(&self.color).accessibility_label("Color")),
            )
            .child(
                Field::new()
                    .description("Every transaction is read-only, so the database refuses writes; tables can't be edited.")
                    .child(
                        Switch::new("read-only")
                            .label("Read-only")
                            .checked(read_only)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.read_only = *checked;
                                cx.notify();
                            })),
                    ),
            );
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
