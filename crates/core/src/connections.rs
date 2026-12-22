//! Saved connections: settings in a TOML file, passwords in the OS keyring.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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
    /// What AI agents may do here; `None` follows the global setting.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "Access::read")]
    pub agents: Option<Access>,
    #[serde(flatten)]
    pub kind: Kind,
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
        Self { id: new_id(), name, color: None, read_only: false, group: None, agents: None, kind }
    }
}

impl Connection {
    /// Whether a session opened from `self` is still one to `saved`: only what
    /// it's called, how it's filed and what agents may do can differ.
    pub fn same_target(&self, saved: &Connection) -> bool {
        let Connection { name, color, group, agents, .. } = saved.clone();
        Connection { name, color, group, agents, ..self.clone() } == *saved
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
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("connections.toml")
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
/// crash nor another process reading ever meets a truncated file. A link, as
/// dotfile managers make, stays one: the file it points to is replaced.
pub(crate) fn replace_file(path: &Path, text: &str) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = target.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(err)?;
    std::fs::rename(&tmp, &target).map_err(err)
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
    fn saving_through_a_link_keeps_it() {
        let path = tmp("link");
        let real = path.with_file_name("dotfiles.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let mut saved = Saved::default();
        saved.add_group("shop".into());
        save(&path, &saved).unwrap();
        assert!(path.is_symlink());
        assert_eq!(load(&real).unwrap(), saved);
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
