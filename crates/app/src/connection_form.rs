//! The connection form's values, apart from its widgets: filled from a saved
//! connection, and checked and turned back into one.

use std::path::Path;

use yadbc_core::access::Access;
use yadbc_core::connections::{COLORS, Confirm, Connection, Kind, ServerSettings, SslMode};
use yadbc_core::mask;
use yadbc_core::settings::Guard;
use yadbc_core::ssh::SshSettings;
use yadbc_core::{ClientCert, Trust};

pub const POSTGRES: &str = "PostgreSQL";
pub const MYSQL: &str = "MySQL";
pub const SQLITE: &str = "SQLite";
pub const SSL_MODES: [(&str, SslMode); 3] = [("Prefer", SslMode::Prefer), ("Require", SslMode::Require), ("Disable", SslMode::Disable)];
pub const TRUST_SYSTEM: &str = "Trusted CAs";
pub const TRUST_FILE: &str = "Certificate file";
pub const TRUST_NONE: &str = "Don't verify (insecure)";
pub const DIRECT: &str = "Direct";
pub const THROUGH_SSH: &str = "Through SSH";
pub const PW_SAVED: &str = "Saved password";
pub const PW_COMMAND: &str = "A command's output";
pub const CONFIRMS: [(&str, Confirm); 2] = [("Updates and deletes without WHERE", Confirm::Unfiltered), ("All writes and schema changes", Confirm::Writes)];
/// A connection without its own agent access; the other choices are [`Access`]'s labels.
pub const AGENTS_FOLLOW: &str = "Use global setting";
pub const WRITE_WARNING: &str = "Writes take effect immediately. Use only with disposable databases.";
/// The colour choices: "None", then core's [`COLORS`] capitalized.
pub const COLOR_LABELS: [&str; 7] = ["None", "Red", "Yellow", "Green", "Cyan", "Blue", "Magenta"];

/// A server driver's usual port and user, as the form's text.
pub fn defaults(driver: &str) -> (&'static str, &'static str) {
    if driver == MYSQL { ("3306", "root") } else { ("5432", "postgres") }
}

/// What an imported connection still needs before it can be opened.
pub fn login_prompt(server: &ServerSettings) -> String {
    let what = if server.user.is_empty() { "user and password" } else { "password" };
    let ssh = match &server.ssh {
        Some(ssh) if ssh.user.is_empty() => " Its SSH tunnel needs a user, and maybe a passphrase or password.",
        Some(_) => " Its SSH tunnel may need a passphrase or password.",
        None => "",
    };
    format!("Imported. Enter the {what}, then connect.{ssh}")
}

/// What the form's fields hold: text as typed, choices by their label.
/// Passwords aren't here; they live in the keyring.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectionForm {
    pub driver: &'static str,
    pub name: String,
    pub host: String,
    pub port: String,
    pub user: String,
    pub database: String,
    pub ssl_mode: &'static str,
    pub trust: &'static str,
    pub ca_file: String,
    pub client_cert: String,
    pub client_key: String,
    pub password_from: &'static str,
    pub password_command: String,
    pub sqlite_path: String,
    pub route: &'static str,
    pub ssh_host: String,
    pub ssh_port: String,
    pub ssh_user: String,
    pub ssh_key: String,
    /// The masking rules, separated by commas.
    pub masks: String,
    pub color: &'static str,
    pub confirm: &'static str,
    /// In seconds; empty for no limit.
    pub timeout: String,
    pub agents: &'static str,
    pub read_only: bool,
    /// The group's id, kept as is: the view picks it.
    pub group: Option<String>,
}

impl From<&Connection> for ConnectionForm {
    fn from(conn: &Connection) -> Self {
        let (driver, sqlite_path, pg) = match &conn.kind {
            Kind::Postgres(pg) => (POSTGRES, String::new(), pg.clone()),
            Kind::Mysql(my) => (MYSQL, String::new(), my.clone()),
            Kind::Sqlite { path } => (SQLITE, path.clone(), ServerSettings::default()),
        };
        let (trust, ca_file) = match pg.trust {
            Trust::System => (TRUST_SYSTEM, String::new()),
            Trust::CaFile(path) => (TRUST_FILE, path),
            Trust::Insecure => (TRUST_NONE, String::new()),
        };
        let cert = pg.client_cert.unwrap_or(ClientCert { cert: String::new(), key: String::new() });
        let route = if pg.ssh.is_some() { THROUGH_SSH } else { DIRECT };
        let ssh = pg.ssh.unwrap_or(SshSettings { host: String::new(), port: 22, user: String::new(), key: String::new() });
        Self {
            driver,
            name: conn.name.clone(),
            host: pg.host,
            port: pg.port.to_string(),
            user: pg.user,
            database: pg.database,
            ssl_mode: SSL_MODES.iter().find(|(_, m)| *m == pg.ssl_mode).map_or("Prefer", |(l, _)| *l),
            trust,
            ca_file,
            client_cert: cert.cert,
            client_key: cert.key,
            password_from: if pg.password_command.is_some() { PW_COMMAND } else { PW_SAVED },
            password_command: pg.password_command.unwrap_or_default(),
            sqlite_path,
            route,
            ssh_host: ssh.host,
            ssh_port: ssh.port.to_string(),
            ssh_user: ssh.user,
            ssh_key: ssh.key,
            masks: mask::to_text(&conn.masks),
            color: COLOR_LABELS.into_iter().find(|l| conn.color.as_deref().is_some_and(|c| l.eq_ignore_ascii_case(c))).unwrap_or("None"),
            confirm: CONFIRMS.iter().find(|(_, c)| *c == conn.confirm).map_or("", |(l, _)| *l),
            timeout: conn.timeout.map_or(String::new(), |t| t.to_string()),
            agents: conn.agents.map_or(AGENTS_FOLLOW, Access::label),
            read_only: conn.read_only,
            group: conn.group.clone(),
        }
    }
}

impl ConnectionForm {
    /// The text fields, in a fixed order the view pairs its inputs with.
    pub fn texts(&self) -> [&String; 16] {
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

    pub fn texts_mut(&mut self) -> [&mut String; 16] {
        [
            &mut self.name,
            &mut self.host,
            &mut self.port,
            &mut self.user,
            &mut self.database,
            &mut self.ca_file,
            &mut self.client_cert,
            &mut self.client_key,
            &mut self.password_command,
            &mut self.sqlite_path,
            &mut self.ssh_host,
            &mut self.ssh_port,
            &mut self.ssh_user,
            &mut self.ssh_key,
            &mut self.masks,
            &mut self.timeout,
        ]
    }

    /// The choices, in a fixed order the view pairs its selects with.
    pub fn choices(&self) -> [&'static str; 8] {
        [self.driver, self.ssl_mode, self.trust, self.password_from, self.route, self.color, self.confirm, self.agents]
    }

    pub fn choices_mut(&mut self) -> [&mut &'static str; 8] {
        [&mut self.driver, &mut self.ssl_mode, &mut self.trust, &mut self.password_from, &mut self.route, &mut self.color, &mut self.confirm, &mut self.agents]
    }

    /// Checks the form and builds the connection: `id` when it updates a saved
    /// one, `os_user` the SSH user when none is given. Empty fields take their
    /// defaults; the error says what to fix.
    pub fn to_connection(&self, id: Option<&str>, os_user: &str) -> Result<Connection, String> {
        let text = |s: &String| s.trim().to_string();
        let or = |s: String, default: &str| if s.is_empty() { default.to_string() } else { s };
        let kind = if self.driver == SQLITE {
            let path = text(&self.sqlite_path);
            if path.is_empty() {
                return Err("Choose the database file.".into());
            }
            Kind::Sqlite { path }
        } else {
            let port = text(&self.port);
            let mysql = self.driver == MYSQL;
            let (default_port, default_user) = defaults(self.driver);
            let port = if port.is_empty() { default_port.parse().expect("a port") } else { port.parse().map_err(|_| "Enter a port from 1 to 65535.")? };
            let trust = match self.trust {
                TRUST_FILE => match text(&self.ca_file) {
                    path if path.is_empty() => return Err("Choose the certificate file to trust.".into()),
                    path => Trust::CaFile(path),
                },
                TRUST_NONE => Trust::Insecure,
                _ => Trust::System,
            };
            let ssl_mode = SSL_MODES.iter().find(|(l, _)| *l == self.ssl_mode).map_or(SslMode::Prefer, |(_, m)| *m);
            let ssh = if self.route == THROUGH_SSH {
                let host = text(&self.ssh_host);
                if host.is_empty() {
                    return Err("Enter the SSH host.".into());
                }
                let port = text(&self.ssh_port);
                let port = if port.is_empty() { 22 } else { port.parse().map_err(|_| "Enter an SSH port from 1 to 65535.")? };
                let user = or(text(&self.ssh_user), os_user);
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
                (cert, key) if cert.is_empty() || key.is_empty() => return Err("Provide both the client certificate and its key.".into()),
                (cert, key) => Some(ClientCert { cert, key }),
            };
            let password_command = match self.password_from {
                PW_COMMAND => match text(&self.password_command) {
                    command if command.is_empty() => return Err("Enter the command that prints the password.".into()),
                    command => Some(command),
                },
                _ => None,
            };
            let settings = ServerSettings {
                host: or(text(&self.host), "localhost"),
                port,
                user: or(text(&self.user), default_user),
                database: text(&self.database),
                ssl_mode,
                trust,
                ssh,
                client_cert,
                password_command,
            };
            if mysql { Kind::Mysql(settings) } else { Kind::Postgres(settings) }
        };
        let timeout = match text(&self.timeout) {
            t if t.is_empty() => None,
            t => Some(t.parse().map_err(|_| "Enter a whole number of seconds above zero, or leave blank for no limit.")?),
        };
        let name = match text(&self.name) {
            name if !name.is_empty() => name,
            _ => match &kind {
                Kind::Postgres(s) | Kind::Mysql(s) => format!("{}@{}", if s.database.is_empty() { &s.user } else { &s.database }, s.host),
                Kind::Sqlite { path } => Path::new(path).file_name().map_or(path.clone(), |f| f.to_string_lossy().into_owned()),
            },
        };
        let mut conn = Connection::new(name, kind);
        conn.color = COLORS.into_iter().find(|c| c.eq_ignore_ascii_case(self.color)).map(String::from);
        conn.read_only = self.read_only;
        // A choice that isn't there asks about everything.
        conn.confirm = CONFIRMS.iter().find(|(l, _)| *l == self.confirm).map_or(Confirm::Writes, |(_, c)| *c);
        conn.timeout = timeout;
        conn.agents = self.agent_override();
        conn.group = self.group.clone();
        conn.masks = mask::parse(&self.masks)?;
        if let Some(id) = id {
            conn.id = id.to_string();
        }
        Ok(conn)
    }
}

/// The form's folded parts, below the fields every connection needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// TLS, the server's certificate, a client certificate, where the password comes from.
    Security,
    Ssh,
    /// Columns whose values are hidden.
    Masking,
    /// Group and read-only.
    Organize,
    /// What asks before it runs, how long it may take, and what AI agents may do.
    Safety,
}

impl Section {
    /// The sections a driver shows, in order: a database file has no TLS or SSH.
    pub fn for_driver(driver: &str) -> &'static [Section] {
        if driver == SQLITE {
            &[Section::Masking, Section::Organize, Section::Safety]
        } else {
            &[Section::Security, Section::Ssh, Section::Masking, Section::Organize, Section::Safety]
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Section::Security => "Security",
            Section::Ssh => "SSH tunnel",
            Section::Masking => "Masking",
            Section::Organize => "Organize",
            Section::Safety => "Safety",
        }
    }
}

impl ConnectionForm {
    /// One line on what a folded section holds, so nothing in it hides
    /// silently. `group` is the chosen group's name.
    pub fn summary(&self, section: Section, group: Option<&str>, global: Guard) -> String {
        let mut parts: Vec<String> = vec![];
        match section {
            Section::Security => {
                let tls = self.ssl_mode != "Disable";
                parts.push(match self.ssl_mode {
                    "Require" => "TLS required",
                    "Disable" => "No TLS",
                    _ => "TLS if offered",
                }.into());
                if tls {
                    parts.push(match self.trust {
                        TRUST_FILE => "certificate file",
                        TRUST_NONE => "not verified",
                        _ => "trusted CAs",
                    }.into());
                    if !self.client_cert.trim().is_empty() {
                        parts.push("client certificate".into());
                    }
                }
                if self.password_from == PW_COMMAND {
                    parts.push("password from a command".into());
                }
            }
            Section::Ssh => parts.push(match (self.route, self.ssh_host.trim()) {
                (THROUGH_SSH, "") => "On".into(),
                (THROUGH_SSH, host) => format!("Via {host}"),
                _ => "Off".into(),
            }),
            Section::Masking => parts.push(match self.masks.trim() {
                "" => "Off".into(),
                rules => rules.into(),
            }),
            Section::Organize => {
                parts.push(group.unwrap_or("No group").into());
                if self.read_only {
                    parts.push("read-only".into());
                }
            }
            Section::Safety => {
                parts.push(if self.read_only { "Read-only connection" } else if self.asks_about_writes() { "Confirm all writes" } else { "Confirm without WHERE" }.into());
                parts.push(match self.timeout.trim() {
                    "" => "no time limit".into(),
                    t => format!("{t} s limit"),
                });
                parts.push(format!("Agents: {}", self.access(global).label().to_lowercase()));
            }
        }
        parts.join(" · ")
    }

    /// Whether a section holds anything but its defaults, so it starts open:
    /// what someone set on purpose stays in view, and so does what Save
    /// complains about, since only a changed setting can fail its check.
    pub fn customized(&self, section: Section) -> bool {
        match section {
            Section::Security => {
                self.ssl_mode != "Prefer" || self.trust != TRUST_SYSTEM || !self.client_cert.trim().is_empty() || self.password_from == PW_COMMAND
            }
            Section::Ssh => self.route == THROUGH_SSH,
            Section::Masking => !self.masks.trim().is_empty(),
            // Its summary says all it holds.
            Section::Organize => false,
            Section::Safety => self.asks_about_writes() || !self.timeout.trim().is_empty(),
        }
    }

    fn agent_override(&self) -> Option<Access> {
        Access::ALL.into_iter().find(|a| a.label() == self.agents)
    }

    pub fn access(&self, global: Guard) -> Access {
        yadbc_core::access::effective(global, self.agent_override(), self.read_only)
    }

    pub fn agents_hint(&self, global: Guard) -> Option<&'static str> {
        match self.access(global) {
            Access::ReadWrite => Some(WRITE_WARNING),
            _ if self.agents == AGENTS_FOLLOW => None,
            Access::Disabled => Some("Agents can't see or use this connection."),
            Access::Scratchpad => Some("Agents can see tables. Only you can run SQL."),
            Access::ReadOnly if self.read_only => None,
            Access::ReadOnly => Some("Agents can read. Writes need your approval."),
        }
    }

    pub fn asks_about_writes(&self) -> bool {
        self.confirm != CONFIRMS[0].0
    }
}

/// The saved list after adding or updating the exact connection opened by the form.
pub(super) fn with_connection(mut saved: Vec<Connection>, connection: &Connection) -> Vec<Connection> {
    match saved.iter_mut().find(|c| c.id == connection.id) {
        Some(existing) => *existing = connection.clone(),
        None => saved.push(connection.clone()),
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_uses_the_opened_id_for_new_and_edited_connections() {
        let mut opened = Connection::new("local".into(), Kind::Sqlite { path: "a.db".into() });
        let saved = with_connection(vec![], &opened);
        assert_eq!(saved[0].id, opened.id);
        opened.kind = Kind::Sqlite { path: "b.db".into() };
        assert_eq!(with_connection(saved, &opened), [opened]);
    }

    fn blank_pg() -> ConnectionForm {
        ConnectionForm::from(&Connection::new(String::new(), Kind::Postgres(ServerSettings::default())))
    }

    #[test]
    fn saved_connections_survive_the_form() {
        let pg = ServerSettings {
            host: "db".into(),
            port: 6432,
            user: "me".into(),
            database: "shop".into(),
            ssl_mode: SslMode::Require,
            trust: Trust::CaFile("/ca.pem".into()),
            ssh: Some(SshSettings { host: "bastion".into(), port: 2222, user: "ops".into(), key: "/k".into() }),
            client_cert: Some(ClientCert { cert: "/c.pem".into(), key: "/c.key".into() }),
            password_command: Some("pass db".into()),
        };
        let mut prod = Connection::new("prod".into(), Kind::Postgres(pg));
        (prod.color, prod.read_only, prod.group) = (Some("red".into()), true, Some("shop".into()));
        prod.masks = mask::parse("public.users.email, ssn").unwrap();
        (prod.confirm, prod.timeout) = (Confirm::Writes, std::num::NonZeroU32::new(30));
        let my = Connection::new("my".into(), Kind::Mysql(ServerSettings { port: 3307, ..ServerSettings::default() }));
        let agents = Access::ALL.map(|a| Connection { agents: Some(a), ..my.clone() });
        for conn in [prod, my, Connection::new("local".into(), Kind::Sqlite { path: "/x.db".into() })].into_iter().chain(agents) {
            let back = ConnectionForm::from(&conn).to_connection(Some(&conn.id), "").unwrap();
            assert_eq!(format!("{back:?}"), format!("{conn:?}"));
        }
    }

    #[test]
    fn empty_fields_take_defaults() {
        let Kind::Postgres(pg) = blank_pg().to_connection(None, "").unwrap().kind else { panic!() };
        assert_eq!((pg.host.as_str(), pg.port, pg.user.as_str()), ("localhost", 5432, "postgres"));
        let conn = ConnectionForm { route: THROUGH_SSH, ssh_host: "b".into(), ssh_port: " ".into(), ..blank_pg() }.to_connection(None, "me").unwrap();
        assert_eq!(conn.name, "postgres@localhost");
        let Kind::Postgres(ServerSettings { ssh: Some(ssh), .. }) = conn.kind else { panic!() };
        assert_eq!((ssh.port, ssh.user.as_str()), (22, "me"));
        let my = ConnectionForm { driver: MYSQL, port: String::new(), user: String::new(), ..blank_pg() }.to_connection(None, "").unwrap();
        let Kind::Mysql(s) = &my.kind else { panic!("{my:?}") };
        assert_eq!((s.port, s.user.as_str(), my.name.as_str()), (3306, "root", "root@localhost"));
        let lite = ConnectionForm { driver: SQLITE, sqlite_path: "/data/app.db".into(), ..blank_pg() };
        assert_eq!(lite.to_connection(None, "").unwrap().name, "app.db");
        // Client cert fields are ignored with TLS off.
        let off = ConnectionForm { ssl_mode: "Disable", client_cert: "/c.pem".into(), ..blank_pg() };
        assert!(off.to_connection(None, "").is_ok());
    }

    #[test]
    fn summaries_say_what_a_folded_section_holds() {
        let pg = blank_pg();
        assert_eq!(pg.summary(Section::Security, None, Guard::Reads), "TLS if offered · trusted CAs");
        assert_eq!(pg.summary(Section::Ssh, None, Guard::Reads), "Off");
        assert_eq!(pg.summary(Section::Masking, None, Guard::Reads), "Off");
        assert_eq!(pg.summary(Section::Organize, None, Guard::Reads), "No group");
        assert_eq!(pg.summary(Section::Safety, None, Guard::Reads), "Confirm without WHERE · no time limit · Agents: read only");
        let safe = ConnectionForm { confirm: CONFIRMS[1].0, timeout: " 30 ".into(), agents: "Read only", ..blank_pg() };
        assert_eq!(safe.summary(Section::Safety, None, Guard::Reads), "Confirm all writes · 30 s limit · Agents: read only");
        let set = ConnectionForm {
            ssl_mode: "Require",
            trust: TRUST_NONE,
            client_cert: "/c.pem".into(),
            password_from: PW_COMMAND,
            route: THROUGH_SSH,
            ssh_host: " bastion ".into(),
            read_only: true,
            masks: "users.email ".into(),
            ..blank_pg()
        };
        assert_eq!(set.summary(Section::Masking, None, Guard::Reads), "users.email");
        assert_eq!(set.summary(Section::Security, None, Guard::Reads), "TLS required · not verified · client certificate · password from a command");
        assert_eq!(set.summary(Section::Ssh, None, Guard::Reads), "Via bastion");
        assert_eq!(set.summary(Section::Organize, Some("Shop"), Guard::Reads), "Shop · read-only");
        let off = ConnectionForm { ssl_mode: "Disable", client_cert: "/c.pem".into(), ..blank_pg() };
        assert_eq!(off.summary(Section::Security, None, Guard::Reads), "No TLS", "certificates don't apply without TLS");
    }

    #[test]
    fn safety_shows_effective_access_without_changing_the_draft() {
        let mut form = blank_pg();
        let summary = |form: &ConnectionForm, global| form.summary(Section::Safety, None, global);
        assert!(summary(&form, Guard::Strict).ends_with("Agents: scratchpad only"));
        assert!(summary(&form, Guard::Off).ends_with("Agents: read and write"));
        assert_eq!(form.agents_hint(Guard::Strict), None);
        assert_eq!(form.agents_hint(Guard::Off), Some(WRITE_WARNING));
        form.read_only = true;
        assert!(summary(&form, Guard::Off).ends_with("Agents: read only"));
        assert_eq!(form.agents_hint(Guard::Off), None);
        form.confirm = CONFIRMS[1].0;
        form.agents = Access::ReadWrite.label();
        assert_eq!(summary(&form, Guard::Strict), "Read-only connection · no time limit · Agents: read only");
        assert_eq!(form.agents_hint(Guard::Strict), None);
        assert_eq!(form.to_connection(None, "").unwrap().confirm, Confirm::Writes);
        form.read_only = false;
        assert_eq!(form.agents_hint(Guard::Strict), Some(WRITE_WARNING));
        assert_eq!(summary(&form, Guard::Strict), "Confirm all writes · no time limit · Agents: read and write");
        form.agents = Access::Disabled.label();
        assert!(summary(&form, Guard::Off).ends_with("Agents: disabled"));
    }

    #[test]
    fn sections_with_settings_start_open() {
        let pg = blank_pg();
        assert!(Section::for_driver(POSTGRES).iter().all(|s| !pg.customized(*s)));
        // Each way Save can fail in a section needs a setting that opens it.
        for form in [
            ConnectionForm { trust: TRUST_FILE, ..blank_pg() },
            ConnectionForm { client_key: String::new(), client_cert: "/c.pem".into(), ..blank_pg() },
            ConnectionForm { password_from: PW_COMMAND, ..blank_pg() },
        ] {
            assert!(form.customized(Section::Security), "{form:?}");
        }
        assert!(ConnectionForm { route: THROUGH_SSH, ..blank_pg() }.customized(Section::Ssh));
        assert_eq!(Section::for_driver(SQLITE), [Section::Masking, Section::Organize, Section::Safety]);
        assert!(ConnectionForm { masks: "users.".into(), ..blank_pg() }.customized(Section::Masking));
        for form in [ConnectionForm { timeout: "x".into(), ..blank_pg() }, ConnectionForm { confirm: CONFIRMS[1].0, ..blank_pg() }] {
            assert!(form.customized(Section::Safety), "{form:?}");
        }
    }

    #[test]
    fn says_what_to_fix() {
        let err = |form: ConnectionForm| form.to_connection(None, "").unwrap_err();
        assert_eq!(err(ConnectionForm { driver: SQLITE, ..blank_pg() }), "Choose the database file.");
        assert!(err(ConnectionForm { port: "54x".into(), ..blank_pg() }).starts_with("Enter a port"));
        for timeout in ["0", "-1", "1.5", "30s"] {
            assert!(err(ConnectionForm { timeout: timeout.into(), ..blank_pg() }).starts_with("Enter a whole number"), "{timeout}");
        }
        assert_eq!(err(ConnectionForm { trust: TRUST_FILE, ..blank_pg() }), "Choose the certificate file to trust.");
        assert_eq!(err(ConnectionForm { route: THROUGH_SSH, ..blank_pg() }), "Enter the SSH host.");
        assert_eq!(err(ConnectionForm { route: THROUGH_SSH, ssh_host: "b".into(), ..blank_pg() }), "Enter the SSH user.");
        assert!(err(ConnectionForm { client_key: "/c.key".into(), ..blank_pg() }).starts_with("Provide both the client certificate"));
        assert!(err(ConnectionForm { masks: "users.".into(), ..blank_pg() }).contains("Invalid column"));
        assert_eq!(err(ConnectionForm { password_from: PW_COMMAND, ..blank_pg() }), "Enter the command that prints the password.");
    }
}
