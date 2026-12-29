//! Saved connections: settings in a TOML file, passwords in the OS keyring.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::access::Access;
use crate::ssh::SshSettings;
use crate::{ClientCert, Trust};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// Stable key for the keyring entry; never shown.
    pub id: String,
    pub name: String,
    /// Tells this connection apart, such as red for production: one of [`COLORS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Refuse writes: every transaction is read-only, and tables can't be edited.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// The [`Group`] it is filed under, by id; `None` is ungrouped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Columns whose values are hidden, as `schema.table.column`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masks: Vec<crate::mask::Rule>,
    /// Which SQL waits for a confirmation before it runs.
    #[serde(default, skip_serializing_if = "Confirm::is_default", deserialize_with = "Confirm::read")]
    pub confirm: Confirm,
    /// Seconds a run, save or import may wait for the database; `None` is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "read_timeout")]
    pub timeout: Option<NonZeroU32>,
    /// What AI agents may do here; `None` follows the global setting.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "Access::read")]
    pub agents: Option<Access>,
    /// Imported from another app without its password, and maybe without its
    /// user: opening it asks for them first. Saving the form clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_login: bool,
    #[serde(flatten)]
    pub kind: Kind,
}

/// Which SQL waits for a confirmation before it runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confirm {
    /// An update or delete with no `where`.
    #[default]
    Unfiltered,
    /// Everything that isn't certain to only read.
    Writes,
}

impl Confirm {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// A value this version doesn't know asks about every write: failing
    /// instead would make every connection unreadable.
    fn read<'de, D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(toml::Value::deserialize(d)?.try_into().unwrap_or(Confirm::Writes))
    }
}

/// Zero, or anything else that isn't a number of seconds, is no limit.
fn read_timeout<'de, D: Deserializer<'de>>(d: D) -> Result<Option<NonZeroU32>, D::Error> {
    Ok(toml::Value::deserialize(d)?.try_into().ok())
}

/// A named set of connections, such as a project's local, staging and production.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// Stable; connections refer to it, so renaming keeps them in place.
    pub id: String,
    pub name: String,
}

/// The colours a connection can be tagged with.
pub const COLORS: [&str; 6] = ["red", "yellow", "green", "cyan", "blue", "magenta"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant, reason = "a few per app, read from a file")]
pub enum Kind {
    Postgres(ServerSettings),
    Mysql(ServerSettings),
    Sqlite { path: String },
}

impl Kind {
    /// How to reach the database server; None for a database file.
    pub fn server(&self) -> Option<&ServerSettings> {
        match self {
            Kind::Postgres(s) | Kind::Mysql(s) => Some(s),
            Kind::Sqlite { .. } => None,
        }
    }

    /// The SQL it speaks, known before connecting.
    pub fn dialect(&self) -> crate::Dialect {
        match self {
            Kind::Postgres(_) => crate::Dialect::POSTGRES,
            Kind::Mysql(_) => crate::Dialect::MYSQL,
            Kind::Sqlite { .. } => crate::Dialect::SQLITE,
        }
    }

    /// The database's product name, as people know it.
    pub fn label(&self) -> &'static str {
        match self {
            Kind::Postgres(_) => "PostgreSQL",
            Kind::Mysql(_) => "MySQL",
            Kind::Sqlite { .. } => "SQLite",
        }
    }
}

/// A database server's address, login and how to reach it: TLS, an SSH tunnel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub ssl_mode: SslMode,
    #[serde(default)]
    pub trust: Trust,
    /// Reach the server through an SSH tunnel; `host` is then as seen from the SSH server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshSettings>,
    /// Presented when the server asks for a client certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<ClientCert>,
    /// Prints the password, run at each connect: cloud IAM tokens, password managers.
    /// Unset: the keyring's password, else `~/.pgpass`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_command: Option<String>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            user: "postgres".into(),
            database: String::new(),
            ssl_mode: SslMode::default(),
            trust: Trust::default(),
            ssh: None,
            client_cert: None,
            password_command: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SslMode {
    Disable,
    /// TLS if the server offers it.
    #[default]
    Prefer,
    Require,
}

/// A new id, unique enough for one person's list: the time in nanoseconds.
fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{nanos:x}")
}

impl Connection {
    pub fn new(name: String, kind: Kind) -> Self {
        Self { id: new_id(), name, color: None, read_only: false, group: None, confirm: Confirm::default(), timeout: None, agents: None, needs_login: false, masks: vec![], kind }
    }
}

impl Connection {
    /// What a session opened from it keeps to: where it points, and what asks
    /// first or times out there. Not what it's called, how it's filed or what
    /// agents may do.
    fn target(&self) -> Connection {
        Connection { name: String::new(), color: None, group: None, agents: None, needs_login: false, ..self.clone() }
    }

    /// The database SQL runs on: the one `switched` to, else the connection's
    /// own. SQLite's is its file; `None` for a MySQL connection that picks none.
    pub fn database(&self, switched: Option<&str>) -> Option<String> {
        if let Some(database) = switched {
            return Some(database.into());
        }
        match &self.kind {
            // As Postgres does without one.
            Kind::Postgres(s) if s.database.is_empty() => Some(s.user.clone()),
            Kind::Postgres(s) | Kind::Mysql(s) => Some(s.database.clone()),
            Kind::Sqlite { path } => Some(Path::new(path).file_name().map_or(path.clone(), |f| f.to_string_lossy().into_owned())),
        }
        .filter(|d| !d.is_empty())
    }

    /// Whether a session opened from `self` is still one to `saved`.
    pub fn same_target(&self, saved: &Connection) -> bool {
        self.target() == saved.target()
    }

    /// Tells targets apart across processes, without giving their settings away.
    pub fn fingerprint(&self) -> String {
        use sha2::Digest;
        let text = toml::to_string(&self.target()).expect("a connection is written as TOML");
        sha2::Sha256::digest(text).iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Everything in the connections file: the groups, in the order they're
/// listed, and the connections.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default, rename = "group", skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<Group>,
    #[serde(default, rename = "connection")]
    pub connections: Vec<Connection>,
}

impl Saved {
    /// Adds a group at the end and returns its id.
    pub fn add_group(&mut self, name: String) -> String {
        let mut id = new_id();
        // Two groups made within the same clock tick would share an id.
        while self.groups.iter().any(|g| g.id == id) {
            id.push('0');
        }
        self.groups.push(Group { id: id.clone(), name });
        id
    }

    pub fn rename_group(&mut self, id: &str, name: String) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == id) {
            group.name = name;
        }
    }

    /// Moves a group one place up (`-1`) or down (`1`) the list; at an end it stays.
    pub fn move_group(&mut self, id: &str, by: isize) {
        let Some(from) = self.groups.iter().position(|g| g.id == id) else { return };
        if let Some(to) = from.checked_add_signed(by).filter(|to| *to < self.groups.len()) {
            self.groups.swap(from, to);
        }
    }

    /// Removes a group; its connections stay, ungrouped, with their ids,
    /// so their history, scripts and keyring entries stay theirs.
    pub fn remove_group(&mut self, id: &str) {
        self.groups.retain(|g| g.id != id);
        for conn in self.connections.iter_mut().filter(|c| c.group.as_deref() == Some(id)) {
            conn.group = None;
        }
    }

    /// The group a connection is filed under, if it still exists.
    pub fn group_of(&self, conn: &Connection) -> Option<&Group> {
        conn.group.as_deref().and_then(|id| self.groups.iter().find(|g| g.id == id))
    }
}

/// `~/.config/yadbc/connections.toml` on Linux; the platform's config dir elsewhere.
pub fn default_path() -> PathBuf {
    crate::settings::config_dir().join("connections.toml")
}

/// A missing file is an empty list. A connection filed under a group that
/// isn't there, as after editing the file by hand, loads ungrouped.
pub fn load(path: &Path) -> Result<Saved, String> {
    Ok(load_existing(path)?.unwrap_or_default())
}

/// As [`load`], but `None` when there's no file.
pub(crate) fn load_existing(path: &Path) -> Result<Option<Saved>, String> {
    let mut saved = match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str::<Saved>(&text).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let groups: Vec<String> = saved.groups.iter().map(|g| g.id.clone()).collect();
    for conn in &mut saved.connections {
        conn.group = conn.group.take().filter(|id| groups.contains(id));
    }
    Ok(Some(saved))
}

/// Writes to a temporary file and renames it over the old one, so neither a
/// crash nor another process reading ever meets a truncated file. Keeps the
/// old one's permissions, and a link, as dotfile managers make, stays one.
///
/// # Errors
/// When the file can't be written, or is marked read-only.
pub(crate) fn replace_file(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let target = link_target(path).map_err(err)?;
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(err)?;
    let existing = match std::fs::metadata(&target) {
        Ok(meta) if meta.permissions().readonly() => return Err(format!("{}: the file is read-only", path.display())),
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(err(e)),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(".yadbc-");
    // A new file gets what the umask allows, not tempfile's owner-only.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    let mut tmp = builder.tempfile_in(dir).map_err(err)?;
    if let Some(permissions) = existing {
        tmp.as_file().set_permissions(permissions).map_err(err)?;
    }
    tmp.write_all(text.as_bytes()).map_err(err)?;
    // Not tempfile's own rename: on Windows it fails while someone reads the old file.
    let (_, tmp) = tmp.keep().map_err(|e| err(e.error))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err(e)
    })
}

/// Where `path` ends up after following links, even if nothing is there yet.
fn link_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    // As many as Linux follows; more is a loop.
    for _ in 0..40 {
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_symlink() => {
                let link = std::fs::read_link(&target)?;
                target = target.parent().unwrap_or(Path::new("")).join(link);
            }
            Ok(_) => return Ok(target),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(target),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many links"))
}

/// Replaces the file whole.
///
/// # Errors
/// When the file can't be written, or when the one already there can't be
/// read: replacing it would lose the connections in it.
pub fn save(path: &Path, saved: &Saved) -> Result<(), String> {
    load(path)?;
    replace_file(path, &toml::to_string(saved).map_err(|e| e.to_string())?)
}

const KEYRING_SERVICE: &str = "yadbc";

/// The keyring entry for a connection's SSH passphrase or password.
pub fn ssh_secret_id(id: &str) -> String {
    format!("{id}.ssh")
}

/// Blocking (talks to the keyring daemon): call off the UI thread.
pub fn password(id: &str) -> Result<Option<String>, String> {
    match keyring::Entry::new(KEYRING_SERVICE, id).and_then(|e| e.get_password()) {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring: {e}")),
    }
}

/// Stores `password`, or removes the entry when it's empty. Blocking.
pub fn set_password(id: &str, password: &str) -> Result<(), String> {
    if password.is_empty() {
        return forget_password(id);
    }
    keyring_result(keyring_entry(id)?.set_password(password))
}

/// Removes the password saved under `id`, if there is one.
pub fn forget_password(id: &str) -> Result<(), String> {
    keyring_result(keyring_entry(id)?.delete_credential())
}

fn keyring_entry(id: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, id).map_err(|e| format!("keyring: {e}"))
}

fn keyring_result(result: keyring::Result<()>) -> Result<(), String> {
    match result {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yadbc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("connections.toml")
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = tmp("roundtrip");
        assert_eq!(load(&path).unwrap(), Saved::default()); // missing file is an empty list
        let connections = vec![
            Connection::new("local".into(), Kind::Postgres(ServerSettings::default())),
            Connection::new(
                "staging".into(),
                Kind::Postgres(ServerSettings {
                    ssl_mode: SslMode::Require,
                    trust: Trust::CaFile("/etc/ca.pem".into()),
                    ..Default::default()
                }),
            ),
            Connection::new("insecure".into(), Kind::Postgres(ServerSettings { trust: Trust::Insecure, ..Default::default() })),
            Connection::new("file".into(), Kind::Sqlite { path: "/tmp/x.db".into() }),
        ];
        let mut saved = Saved { groups: vec![], connections };
        let shop = saved.add_group("shop".into());
        saved.connections[1].group = Some(shop);
        saved.connections[1].masks = crate::mask::parse("public.users.email, ssn").unwrap();
        save(&path, &saved).unwrap();
        assert_eq!(load(&path).unwrap(), saved);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("driver = \"postgres\"") && !text.contains("password"), "{text}");
    }

    #[test]
    fn files_from_before_groups_load_ungrouped() {
        let path = tmp("before-groups");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = "[[connection]]\nid = \"1\"\nname = \"local\"\ndriver = \"sqlite\"\npath = \"/a.db\"\n";
        std::fs::write(&path, old).unwrap();
        let saved = load(&path).unwrap();
        assert_eq!((saved.groups.len(), saved.connections[0].group.as_deref()), (0, None));
        // No groups: the file is written as before.
        save(&path, &saved).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    }

    #[test]
    fn an_unreadable_file_is_never_replaced() {
        let path = tmp("unreadable");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let broken = "[[connection]]\nid = \"1\"\nname = \"prod\ndriver = \"sqlite\"\npath = \"/a.db\"\n";
        std::fs::write(&path, broken).unwrap();
        let mut saved = Saved::default();
        saved.add_group("New group".into());
        assert!(save(&path, &saved).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_links_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let path = tmp("link");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        // Relative and nested, with nothing at the end yet.
        symlink("middle.toml", &path).unwrap();
        symlink("dotfiles/real.toml", dir.join("middle.toml")).unwrap();
        let real = dir.join("dotfiles/real.toml");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        replace_file(&path, "one").unwrap();
        assert!(path.is_symlink() && dir.join("middle.toml").is_symlink());
        std::fs::set_permissions(&real, PermissionsExt::from_mode(0o600)).unwrap();
        replace_file(&path, "two").unwrap();
        assert_eq!((std::fs::read_to_string(&real).unwrap().as_str(), mode(&real)), ("two", 0o600));
        std::fs::set_permissions(&real, PermissionsExt::from_mode(0o400)).unwrap();
        assert!(replace_file(&path, "three").is_err());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "two");
        // A new file is as readable as any other the person makes.
        let (new, plain) = (dir.join("new.toml"), dir.join("plain"));
        replace_file(&new, "").unwrap();
        std::fs::write(&plain, "").unwrap();
        assert_eq!(mode(&new), mode(&plain));
        symlink("loop.toml", dir.join("loop.toml")).unwrap();
        assert!(replace_file(&dir.join("loop.toml"), "").is_err());
        assert_eq!(std::fs::read_dir(dir.join("dotfiles")).unwrap().count(), 1, "no temporary files left");
    }

    #[test]
    fn the_database_is_always_named() {
        let on = |database: &str| ServerSettings { user: "app".into(), database: database.into(), ..ServerSettings::default() };
        let name = |kind: Kind, switched| Connection::new("x".into(), kind).database(switched);
        assert_eq!(name(Kind::Postgres(on("billing")), None).as_deref(), Some("billing"));
        assert_eq!(name(Kind::Postgres(on("billing")), Some("archive")).as_deref(), Some("archive"));
        assert_eq!(name(Kind::Postgres(on("")), None).as_deref(), Some("app"));
        assert_eq!(name(Kind::Mysql(on("shop")), None).as_deref(), Some("shop"));
        assert_eq!(name(Kind::Mysql(on("")), None), None);
        assert_eq!(name(Kind::Sqlite { path: "/data/shop.db".into() }, None).as_deref(), Some("shop.db"));
    }

    #[test]
    fn a_fingerprint_changes_only_with_the_target() {
        let conn = Connection { id: "1".into(), ..Connection::new("prod".into(), Kind::Postgres(ServerSettings::default())) };
        let relabeled = Connection { name: "x".into(), color: Some("red".into()), group: Some("g".into()), agents: Some(Access::Disabled), ..conn.clone() };
        assert_eq!(conn.fingerprint(), relabeled.fingerprint());
        let moved = Kind::Postgres(ServerSettings { host: "elsewhere".into(), ..ServerSettings::default() });
        // Masking rules count: a session opened without one shows what it hides.
        let masked = Connection { masks: crate::mask::parse("email").unwrap(), ..conn.clone() };
        // What asks first and times out is the session's too: it keeps what it was opened with.
        let safer = [Connection { confirm: Confirm::Writes, ..conn.clone() }, Connection { timeout: NonZeroU32::new(5), ..conn.clone() }];
        for other in [Connection { kind: moved, ..conn.clone() }, Connection { read_only: true, ..conn.clone() }].into_iter().chain(safer).chain([masked]) {
            assert_ne!(conn.fingerprint(), other.fingerprint());
        }
    }

    #[test]
    fn a_missing_group_loads_ungrouped() {
        let path = tmp("missing-group");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "[[connection]]\nid = \"1\"\nname = \"x\"\ngroup = \"gone\"\ndriver = \"sqlite\"\npath = \"/a.db\"\n";
        std::fs::write(&path, text).unwrap();
        assert_eq!(load(&path).unwrap().connections[0].group, None);
    }

    #[test]
    fn unknown_safety_settings_ask_and_spare_the_other_connections() {
        let path = tmp("safety");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entry = |id: &str, settings: &str| format!("[[connection]]\nid = \"{id}\"\nname = \"{id}\"\n{settings}driver = \"sqlite\"\npath = \"/a.db\"\n");
        let file = entry("1", "confirm = \"writes\"\ntimeout = 30\n");
        std::fs::write(&path, &file).unwrap();
        let saved = load(&path).unwrap();
        assert_eq!((saved.connections[0].confirm, saved.connections[0].timeout.map(NonZeroU32::get)), (Confirm::Writes, Some(30)));
        save(&path, &saved).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
        for bad in ["\"never\"", "\"Unfiltered\"", "\"\"", "false", "0", "[]", "{ writes = 1 }"] {
            std::fs::write(&path, entry("1", &format!("confirm = {bad}\n")) + &entry("2", "")).unwrap();
            let saved = load(&path).unwrap();
            assert_eq!((saved.connections[0].confirm, saved.connections[1].confirm), (Confirm::Writes, Confirm::Unfiltered), "{bad}");
        }
        for bad in ["0", "-5", "\"30\"", "1.5", "99999999999"] {
            std::fs::write(&path, entry("1", &format!("timeout = {bad}\n"))).unwrap();
            assert_eq!(load(&path).unwrap().connections[0].timeout, None, "{bad}");
        }
    }

    #[test]
    fn an_unknown_agent_access_shuts_agents_out_and_spares_the_rest() {
        let path = tmp("agent-access");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entry = |id: &str, agents: &str| format!("[[connection]]\nid = \"{id}\"\nname = \"{id}\"\n{agents}driver = \"sqlite\"\npath = \"/a.db\"\n");
        let known = [("disabled", Access::Disabled), ("scratchpad", Access::Scratchpad), ("read-only", Access::ReadOnly), ("read-write", Access::ReadWrite)];
        for (text, access) in known {
            let file = entry("1", &format!("agents = \"{text}\"\n"));
            std::fs::write(&path, &file).unwrap();
            let saved = load(&path).unwrap();
            assert_eq!(saved.connections[0].agents, Some(access));
            save(&path, &saved).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap().replace("\n\n", "\n"), file);
        }
        for bad in ["\"readwrite\"", "\"Read-Write\"", "\"\"", "true", "3", "[\"read-write\"]", "{ read-write = 1 }"] {
            std::fs::write(&path, entry("1", &format!("agents = {bad}\n")) + &entry("2", "")).unwrap();
            let saved = load(&path).unwrap();
            assert_eq!(saved.connections[0].agents, Some(Access::Disabled), "{bad}");
            assert_eq!(saved.connections[1].agents, None);
        }
    }

    fn with_two_groups() -> (Saved, String, String) {
        let mut saved = Saved::default();
        let (a, b) = (saved.add_group("a".into()), saved.add_group("b".into()));
        assert_ne!(a, b, "groups made in the same tick still differ");
        let mut conn = Connection::new("prod".into(), Kind::Sqlite { path: "/p.db".into() });
        (conn.group, conn.color, conn.read_only) = (Some(a.clone()), Some("red".into()), true);
        saved.connections.push(conn);
        (saved, a, b)
    }

    #[test]
    fn groups_rename_and_reorder() {
        let (mut saved, a, b) = with_two_groups();
        saved.rename_group(&a, "shop".into());
        saved.move_group(&a, 1);
        let names = |s: &Saved| s.groups.iter().map(|g| g.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&saved), ["b", "shop"]);
        saved.move_group(&a, 1); // already last
        saved.move_group(&b, -1); // already first
        assert_eq!(names(&saved), ["b", "shop"]);
        assert_eq!(saved.group_of(&saved.connections[0]).map(|g| g.name.as_str()), Some("shop"));
    }

    #[test]
    fn removing_a_group_keeps_its_connections() {
        let (mut saved, a, _) = with_two_groups();
        let before = saved.connections[0].clone();
        saved.remove_group(&a);
        assert_eq!(saved.groups.len(), 1);
        let after = &saved.connections[0];
        assert_eq!(after.group, None);
        assert_eq!((&after.id, &after.color, after.read_only), (&before.id, &before.color, before.read_only));
    }
}
