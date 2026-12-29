//! Connections saved by DBeaver and TablePlus, read from the files those apps
//! keep. Passwords are never read: the apps store them apart, and a file that
//! does hold one, as old DBeaver versions wrote, has it ignored. An imported
//! server therefore asks for its login the first time it's opened.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::connections::{COLORS, Connection, Kind, Saved, ServerSettings, SslMode};
use crate::ssh::{SshSettings, expand};
use crate::{ClientCert, Trust};

/// The apps whose connections can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum App {
    DBeaver,
    TablePlus,
}

impl App {
    pub fn label(self) -> &'static str {
        match self {
            App::DBeaver => "DBeaver",
            App::TablePlus => "TablePlus",
        }
    }
}

/// An entry of another app's list.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    /// The folder it was in; nested ones are joined with " / ".
    pub group: Option<String>,
    /// Or why yadbc can't use it.
    pub connection: Result<Connection, String>,
    /// Settings that didn't come over, or need a look.
    pub notes: Vec<String>,
}

/// Far more than any list of connections takes; a larger file is something else.
const MAX_BYTES: u64 = 16 << 20;

const CHECKED: &str = "yadbc always checks the server's certificate. If it's self-signed, choose its file under Security.";
const TLS_MODE: &str = "Check the TLS setting: TablePlus's was set to require TLS here, to be safe.";
const MARIADB: &str = "MariaDB is used as MySQL, and isn't tested.";

/// The connection files of the DBeaver and TablePlus installed here.
pub fn files() -> Vec<(App, PathBuf)> {
    match (dirs::home_dir(), dirs::data_dir()) {
        (Some(home), Some(data)) => files_in(&home, &data),
        _ => vec![],
    }
}

fn files_in(home: &Path, data: &Path) -> Vec<(App, PathBuf)> {
    // On macOS DBeaver skips "Application Support"; the last two are its Flatpak and Snap.
    let workspaces = [
        data.join("DBeaverData"),
        home.join("Library/DBeaverData"),
        home.join(".var/app/io.dbeaver.DBeaverCommunity/data/DBeaverData"),
        home.join("snap/dbeaver-ce/current/.local/share/DBeaverData"),
    ];
    let mut found: Vec<_> = workspaces
        .iter()
        // One folder per project.
        .filter_map(|dir| std::fs::read_dir(dir.join("workspace6")).ok())
        .flat_map(|projects| projects.flatten().map(|p| (App::DBeaver, p.path().join(".dbeaver/data-sources.json"))))
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found.extend(
        [
            data.join("com.tinyapp.TablePlus/Data/Connections.plist"),
            data.join("com.tinyapp.TablePlus-setapp/Data/Connections.plist"),
            home.join(".tableplus/settings/connections.json"),
        ]
        .map(|path| (App::TablePlus, path)),
    );
    found.retain(|(_, path)| path.is_file());
    found
}

/// Reads a connection file of either app, told apart by what's in it.
///
/// # Errors
/// When the file can't be read or isn't one of theirs. The message never
/// quotes the file, which may hold a password.
pub fn read(path: &Path) -> Result<(App, Vec<Found>), String> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("tableplusconnection") => {
            return Err("TablePlus encrypts its exports. Choose the Connections.plist (connections.json on Linux) in its data folder instead.".into());
        }
        Some("dbp") => return Err("Choose the data-sources.json in the DBeaver project's .dbeaver folder instead of an exported project.".into()),
        _ => {}
    }
    let root = parse(path)?;
    if let Some(connections) = root.get("connections").and_then(Value::as_object) {
        return Ok((App::DBeaver, connections.values().map(|c| dbeaver(c, &root["connection-types"])).collect()));
    }
    let Some(entries) = objects(&root) else {
        return Err(format!("{}: not a list of DBeaver or TablePlus connections", path.display()));
    };
    let beside = path.with_file_name(if root.is_array() { "ConnectionGroups.plist" } else { "connection_groups.json" });
    // TablePlus writes it once there is a group.
    let groups = if beside.is_file() { parse(&beside)? } else { Value::Null };
    let groups: HashMap<String, &Value> = objects(&groups).into_iter().flatten().map(|g| (text(g, &["ID", "id"]), g)).collect();
    Ok((App::TablePlus, entries.iter().map(|e| tableplus(e, &groups)).collect()))
}

/// TablePlus's lists: an array on macOS and Windows, `{"objects": […]}` on Linux.
fn objects(root: &Value) -> Option<&Vec<Value>> {
    root.as_array().or_else(|| root.get("objects")?.as_array()).filter(|list| list.iter().all(Value::is_object))
}

fn parse(path: &Path) -> Result<Value, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if std::fs::metadata(path).map_err(|e| err(&e))?.len() > MAX_BYTES {
        return Err(err(&"too large for a list of connections"));
    }
    let bytes = std::fs::read(path).map_err(|e| err(&e))?;
    let start = bytes.trim_ascii_start();
    if start.starts_with(b"bplist") || start.starts_with(b"<") || start.starts_with(b"\xef\xbb\xbf<") {
        let value = plist::Value::from_reader(std::io::Cursor::new(bytes)).map_err(|_| err(&"not a readable property list"))?;
        return Ok(json(value));
    }
    serde_json::from_slice(start.strip_prefix(b"\xef\xbb\xbf").unwrap_or(start)).map_err(|_| err(&"not a readable list of connections"))
}

/// So both formats are read the same way. Dates and raw data, which no
/// setting read here uses, are left out.
fn json(value: plist::Value) -> Value {
    match value {
        plist::Value::Array(items) => items.into_iter().map(json).collect(),
        plist::Value::Dictionary(dict) => Value::Object(dict.into_iter().map(|(k, v)| (k, json(v))).collect()),
        plist::Value::Boolean(on) => on.into(),
        plist::Value::Integer(n) => n.as_signed().into(),
        plist::Value::String(s) => s.into(),
        _ => Value::Null,
    }
}

/// The first of `keys` that is there, as text; empty when none is. Both apps
/// write some numbers as text.
fn text(value: &Value, keys: &[&str]) -> String {
    match keys.iter().find_map(|k| value.get(k)) {
        Some(Value::String(s)) => s.trim().into(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// On, however it's written: `true`, `1` or `"true"`.
fn on(value: &Value, keys: &[&str]) -> bool {
    match keys.iter().find_map(|k| value.get(k)) {
        Some(Value::Bool(on)) => *on,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn port(text: &str, default: u16) -> Result<u16, String> {
    match text {
        "" | "0" => Ok(default),
        text => text.parse().map_err(|_| "Its port isn't a number from 1 to 65535.".into()),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Engine {
    Postgres,
    Mysql,
    Sqlite,
}

/// The tag closest to a colour; `None` for greys, white included.
fn tag([r, g, b]: [u8; 3]) -> Option<String> {
    let [r, g, b] = [r, g, b].map(f32::from);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let spread = max - min;
    if spread < 16. {
        return None;
    }
    let sixth = match max {
        _ if max == r => (g - b) / spread,
        _ if max == g => (b - r) / spread + 2.,
        _ => (r - g) / spread + 4.,
    };
    // COLORS goes around the colour wheel in the same six steps, from red.
    Some(COLORS[sixth.round().rem_euclid(6.) as usize].into())
}

fn entry(name: String, group: String, notes: Vec<String>, connection: Result<Connection, String>) -> Found {
    let name = if name.is_empty() { "Unnamed".to_string() } else { name };
    let connection = connection.map(|c| Connection { name: name.clone(), needs_login: c.kind.server().is_some(), ..c });
    Found { name, group: Some(group).filter(|g| !g.is_empty()), connection, notes }
}

/// A certificate and its key, which only work together.
fn client_cert(cert: String, key: String, notes: &mut Vec<String>) -> Option<ClientCert> {
    if cert.is_empty() != key.is_empty() {
        notes.push("Its client certificate or key is missing, so neither was imported.".into());
    }
    (!cert.is_empty() && !key.is_empty()).then(|| ClientCert { cert: full(&cert), key: full(&key) })
}

/// `~` spelled out: only SSH keys may use it in yadbc.
fn full(path: &str) -> String {
    expand(path).to_string_lossy().into_owned()
}

fn trust(ca: &str) -> Trust {
    if ca.is_empty() { Trust::System } else { Trust::CaFile(full(ca)) }
}

fn dbeaver(entry_: &Value, types: &Value) -> Found {
    let mut notes = vec![];
    let connection = dbeaver_connection(entry_, types, &mut notes);
    entry(text(entry_, &["name"]), text(entry_, &["folder"]).replace('/', " / "), notes, connection)
}

fn dbeaver_connection(entry: &Value, types: &Value, notes: &mut Vec<String>) -> Result<Connection, String> {
    let (provider, driver) = (text(entry, &["provider"]), text(entry, &["driver"]));
    let engine = match (provider.as_str(), driver.as_str()) {
        (_, "sqlite_jdbc") | ("sqlite", "") => Engine::Sqlite,
        ("postgresql", "" | "postgres-jdbc" | "postgresql" | "postgres-timescale-jdbc") => Engine::Postgres,
        ("mysql", "" | "mysql5" | "mysql8") => Engine::Mysql,
        ("mysql" | "mariadb", "mariaDB" | "") => {
            notes.push(MARIADB.into());
            Engine::Mysql
        }
        _ => return Err(format!("yadbc doesn't support {}.", if driver.is_empty() { provider } else { driver })),
    };
    let config = &entry["configuration"];
    let url = text(config, &["url"]);
    let kind = if engine == Engine::Sqlite {
        let path = match text(config, &["database"]) {
            path if path.is_empty() => url.strip_prefix("jdbc:sqlite:").unwrap_or_default().to_string(),
            path => path,
        };
        sqlite(path)?
    } else {
        let mut host = text(config, &["host"]);
        let mut port_text = text(config, &["port"]);
        let mut database = text(config, &["database"]);
        if host.is_empty() || text(config, &["configurationType"]) == "URL" {
            let url = jdbc(&url).ok_or("yadbc can't read its JDBC URL. Add the connection by hand.")?;
            (host, port_text, database) = (url.host, url.port, url.database);
            if url.options {
                notes.push("The options in its JDBC URL weren't imported.".into());
            }
        }
        if !matches!(text(config, &["auth-model"]).as_str(), "" | "native") {
            notes.push("Its way of signing in wasn't imported. Use a password or a command under Security.".into());
        }
        if !text(config, &["config-profile"]).is_empty() {
            notes.push("It uses a DBeaver network profile. Check its TLS and SSH settings.".into());
        }
        let handlers = config.get("handlers").and_then(Value::as_object);
        let mut ssh = None;
        let (mut ssl_mode, mut ca, mut cert) = (SslMode::Prefer, String::new(), None);
        for (id, handler) in handlers.into_iter().flatten().filter(|(_, h)| on(h, &["enabled"])) {
            let props = &handler["properties"];
            match id.as_str() {
                "ssh_tunnel" => ssh = Some(dbeaver_ssh(handler, notes)?),
                "postgre_ssl" | "mysql_ssl" => {
                    let mode = text(props, &["sslMode"]);
                    ssl_mode = match mode.as_str() {
                        "disable" => SslMode::Disable,
                        "require" | "verify-ca" | "verify-full" => SslMode::Require,
                        _ if on(props, &["ssl.require"]) || on(props, &["ssl.verify.server"]) => SslMode::Require,
                        _ => SslMode::Prefer,
                    };
                    if text(props, &["ssl.method"]) == "KEYSTORE" {
                        notes.push("Its Java keystore wasn't imported. Use PEM files under Security.".into());
                    }
                    ca = text(props, &["ssl.ca.cert", "rootCert"]);
                    cert = client_cert(text(props, &["ssl.client.cert", "clientCert"]), text(props, &["ssl.client.key", "clientKey"]), notes);
                    if ssl_mode == SslMode::Require && ca.is_empty() && mode != "verify-full" {
                        notes.push(CHECKED.into());
                    }
                }
                other => return Err(format!("It connects through “{other}”, which yadbc doesn't support.")),
            }
        }
        // Current versions keep the user with the password, in a file that isn't read.
        let user = text(config, &["user"]);
        server(engine, host, &port_text, ServerSettings { user, database, ssl_mode, trust: trust(&ca), ssh, client_cert: cert, ..Default::default() })?
    };
    let mut connection = Connection::new(String::new(), kind);
    connection.read_only = on(entry, &["read-only"]);
    let kind_of_use = text(config, &["type"]);
    let rgb = |s: String| {
        let parts: Vec<u8> = s.split(',').filter_map(|n| n.trim().parse().ok()).collect();
        <[u8; 3]>::try_from(parts).ok()
    };
    connection.color = match rgb(text(config, &["color"])).or_else(|| rgb(text(types.get(&kind_of_use)?, &["color"]))) {
        Some(color) => tag(color),
        // The colours DBeaver gives its own connection types.
        None => match kind_of_use.as_str() {
            "prod" => Some("red".into()),
            "test" => Some("green".into()),
            _ => None,
        },
    };
    Ok(connection)
}

fn dbeaver_ssh(handler: &Value, notes: &mut Vec<String>) -> Result<SshSettings, String> {
    let props = &handler["properties"];
    if on(props, &["jumpServer0.enabled"]) {
        return Err("It goes through an SSH jump server, which yadbc doesn't support.".into());
    }
    let mut key = String::new();
    if text(props, &["authType"]) == "PUBLIC_KEY" {
        key = text(props, &["keyPath"]);
        if key.is_empty() {
            notes.push("Its SSH key is kept inside DBeaver. Choose the key's file under SSH tunnel.".into());
        }
    }
    ssh(text(props, &["host"]), &text(props, &["port"]), text(handler, &["user"]), key)
}

fn ssh(host: String, port_text: &str, user: String, key: String) -> Result<SshSettings, String> {
    if host.is_empty() {
        return Err("Its SSH tunnel has no host.".into());
    }
    Ok(SshSettings { host, port: port(port_text, 22)?, user, key })
}

fn sqlite(path: String) -> Result<Kind, String> {
    match path.as_str() {
        "" => Err("It has no database file.".into()),
        ":memory:" => Err("It's an in-memory database.".into()),
        _ => Ok(Kind::Sqlite { path: full(&path) }),
    }
}

/// Fills in where the server is. An empty host is refused rather than taken
/// for this computer: the connection may have meant another one.
fn server(engine: Engine, host: String, port_text: &str, settings: ServerSettings) -> Result<Kind, String> {
    if host.is_empty() {
        return Err("It has no host.".into());
    }
    let mysql = engine == Engine::Mysql;
    let settings = ServerSettings { host, port: port(port_text, if mysql { 3306 } else { 5432 })?, ..settings };
    Ok(if mysql { Kind::Mysql(settings) } else { Kind::Postgres(settings) })
}

struct Jdbc {
    host: String,
    port: String,
    database: String,
    options: bool,
}

/// `jdbc:driver://host:port/database?options`. `None` for anything more: a
/// login, several hosts, escapes.
fn jdbc(url: &str) -> Option<Jdbc> {
    let (_, rest) = url.strip_prefix("jdbc:")?.split_once("://")?;
    let (place, options) = rest.split_once('?').map_or((rest, ""), |(place, options)| (place, options));
    let (address, database) = place.split_once('/').unwrap_or((place, ""));
    if place.contains(['@', ',', '%', '{']) || database.contains('/') {
        return None;
    }
    let (host, port) = match address.strip_prefix('[') {
        Some(ipv6) => ipv6.split_once(']').map(|(host, port)| (host, port.trim_start_matches(':')))?,
        None => address.split_once(':').unwrap_or((address, "")),
    };
    (!host.is_empty()).then(|| Jdbc { host: host.into(), port: port.into(), database: database.into(), options: !options.is_empty() })
}

/// Each key is macOS and Windows's, then Linux's.
fn tableplus(entry_: &Value, groups: &HashMap<String, &Value>) -> Found {
    let mut path = vec![];
    let mut next = text(entry_, &["GroupID", "group-id"]);
    // As many levels as there are groups: more is a loop.
    while let Some(group) = groups.get(&next).filter(|_| path.len() < groups.len()) {
        path.insert(0, text(group, &["Name", "name"]));
        next = text(group, &["GroupID", "group-id"]);
    }
    let mut notes = vec![];
    let connection = tableplus_connection(entry_, &mut notes);
    entry(text(entry_, &["ConnectionName", "name"]), path.join(" / "), notes, connection)
}

fn tableplus_connection(entry: &Value, notes: &mut Vec<String>) -> Result<Connection, String> {
    let driver = text(entry, &["Driver", "db-driver"]);
    let engine = match driver.to_lowercase().as_str() {
        "postgresql" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        "mariadb" => {
            notes.push(MARIADB.into());
            Engine::Mysql
        }
        "sqlite" => Engine::Sqlite,
        _ => return Err(format!("yadbc doesn't support {}.", if driver.is_empty() { "its database" } else { &driver })),
    };
    let over_ssh = on(entry, &["isOverSSH", "use-ssh-tunnel"]);
    let host = text(entry, &["DatabaseHost", "db-host"]);
    let kind = if engine == Engine::Sqlite {
        if over_ssh {
            return Err("It's a SQLite file on another computer, which yadbc can't open.".into());
        }
        // Windows keeps the file where the host goes.
        sqlite(Some(text(entry, &["DatabasePath", "db-path"])).filter(|p| !p.is_empty()).unwrap_or(host))?
    } else {
        if on(entry, &["isUseSocket"]) {
            return Err("It connects through a Unix socket.".into());
        }
        let ssh = if over_ssh { Some(tableplus_ssh(entry, notes)?) } else { None };
        // Which number is which mode depends on TablePlus's version and
        // engine, except that 0 is its default, TLS if offered, and that
        // Linux has -1 for none. Never end up with less than was asked for.
        let ssl_mode = match text(entry, &["tLSMode", "ssl-mode"]).as_str() {
            "" | "0" | "-1" => SslMode::Prefer,
            _ => {
                notes.push(TLS_MODE.into());
                SslMode::Require
            }
        };
        let file = |i: usize, linux: &str| match entry.get("TlsKeyPaths") {
            Some(paths) => paths.get(i).and_then(Value::as_str).unwrap_or_default().trim().to_string(),
            None => text(entry, &[linux]),
        };
        let client_cert = client_cert(file(1, "ssl-key-path-2"), file(0, "ssl-key-path-1"), notes);
        if text(entry, &["DatabasePasswordMode"]) == "3" || on(entry, &["db-use-command-line-password"]) {
            notes.push("Its password command wasn't imported. Set it under Security.".into());
        }
        let settings = ServerSettings {
            user: text(entry, &["DatabaseUser", "db-user"]),
            database: text(entry, &["DatabaseName", "db-name"]),
            ssl_mode,
            trust: trust(&file(2, "ssl-key-path-3")),
            ssh,
            client_cert,
            ..Default::default()
        };
        server(engine, host, &text(entry, &["DatabasePort", "db-port"]), settings)?
    };
    let mut connection = Connection::new(String::new(), kind);
    let hex = text(entry, &["statusColor"]);
    let rgb = hex.strip_prefix('#').filter(|h| h.len() == 6).and_then(|h| u32::from_str_radix(h, 16).ok());
    connection.color = rgb.and_then(|n| tag([(n >> 16) as u8, (n >> 8) as u8, n as u8]));
    Ok(connection)
}

fn tableplus_ssh(entry: &Value, notes: &mut Vec<String>) -> Result<SshSettings, String> {
    let mut key = text(entry, &["ServerPrivateKeyName", "ssh-key-path"]);
    // Linux has no switch: a key's path is the choice to use it.
    if entry.get("isUsePrivateKey").is_some() && !on(entry, &["isUsePrivateKey"]) {
        key.clear();
    }
    // A bare name is a key in ~/.ssh, or the text of a button not yet used.
    if !key.is_empty() && !key.contains(['/', '\\']) {
        key = format!("~/.ssh/{key}");
        if !expand(&key).is_file() {
            key.clear();
            notes.push("Its SSH key wasn't found. Choose the key's file under SSH tunnel.".into());
        }
    }
    ssh(text(entry, &["ServerAddress", "ssh-host"]), &text(entry, &["ServerPort", "ssh-port"]), text(entry, &["ServerUser", "ssh-user"]), key)
}

/// Whether a saved connection already goes to the same place. A user that
/// isn't known, as in most DBeaver files, may be any.
pub fn is_saved(saved: &Saved, conn: &Connection) -> bool {
    let same = |a: &ServerSettings, b: &ServerSettings| {
        let through = |s: &ServerSettings| s.ssh.as_ref().map(|ssh| (ssh.host.to_lowercase(), ssh.port));
        a.host.eq_ignore_ascii_case(&b.host)
            && (a.port, &a.database, through(a)) == (b.port, &b.database, through(b))
            && (a.user == b.user || a.user.is_empty() || b.user.is_empty())
    };
    saved.connections.iter().any(|c| match (&c.kind, &conn.kind) {
        (Kind::Postgres(a), Kind::Postgres(b)) | (Kind::Mysql(a), Kind::Mysql(b)) => same(a, b),
        (Kind::Sqlite { path: a }, Kind::Sqlite { path: b }) => a == b,
        _ => false,
    })
}

/// `saved` with the connections of `chosen` added after its own, which stay
/// as they are. Folders become groups, joining one of the same name. Returns
/// the ids of the added ones too.
pub fn add<'a>(saved: &Saved, chosen: impl IntoIterator<Item = &'a Found>) -> (Saved, Vec<String>) {
    let (mut saved, mut ids) = (saved.clone(), vec![]);
    for found in chosen {
        let Ok(conn) = &found.connection else { continue };
        let mut conn = conn.clone();
        // Made within the same clock tick, two connections share an id, and with it their passwords.
        while saved.connections.iter().any(|c| c.id == conn.id) {
            conn.id.push('0');
        }
        conn.group = found.group.as_ref().map(|name| match saved.groups.iter().find(|g| g.name == *name) {
            Some(group) => group.id.clone(),
            None => saved.add_group(name.clone()),
        });
        ids.push(conn.id.clone());
        saved.connections.push(conn);
    }
    (saved, ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<Found> {
        read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/import").join(name)).unwrap().1
    }

    fn named<'a>(found: &'a [Found], name: &str) -> &'a Found {
        found.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("no {name}"))
    }

    fn settings(found: &Found) -> &ServerSettings {
        found.connection.as_ref().unwrap().kind.server().unwrap()
    }

    #[test]
    fn dbeaver_settings_come_over() {
        let found = fixture("dbeaver/data-sources.json");
        let prod = named(&found, "Shop production");
        let conn = prod.connection.as_ref().unwrap();
        assert!(matches!(conn.kind, Kind::Postgres(_)));
        assert_eq!((conn.color.as_deref(), conn.read_only, conn.needs_login), (Some("red"), true, true));
        assert_eq!(prod.group.as_deref(), Some("Shop / Live"));
        assert_eq!(prod.notes, [""; 0]);
        let s = settings(prod);
        assert_eq!((s.host.as_str(), s.port, s.user.as_str(), s.database.as_str()), ("db.internal", 5433, "", "shop"));
        assert_eq!((s.ssl_mode, &s.trust), (SslMode::Require, &Trust::CaFile("/certs/ca.pem".into())));
        assert_eq!(s.client_cert, Some(ClientCert { cert: "/certs/client.pem".into(), key: "/certs/client.key".into() }));
        assert_eq!(s.ssh, Some(SshSettings { host: "bastion.example.com".into(), port: 2222, user: String::new(), key: "/home/dev/.ssh/id_ed25519".into() }));

        let maria = named(&found, "Maria");
        assert!(matches!(maria.connection.as_ref().unwrap().kind, Kind::Mysql(_)));
        assert_eq!((settings(maria).port, maria.notes.as_slice()), (3306, [MARIADB.to_string()].as_slice()));

        let cache = named(&found, "Cache").connection.as_ref().unwrap();
        assert_eq!((&cache.kind, cache.needs_login), (&Kind::Sqlite { path: "/home/dev/cache.db".into() }, false));

        let url = named(&found, "By URL");
        assert_eq!((settings(url).host.as_str(), settings(url).port, settings(url).database.as_str()), ("::1", 6000, "books"));
        assert_eq!(url.notes, ["The options in its JDBC URL weren't imported."]);
    }

    #[test]
    fn what_yadbc_cant_open_says_why() {
        let found = fixture("dbeaver/data-sources.json");
        assert_eq!(named(&found, "Old ERP").connection, Err("yadbc doesn't support oracle_thin.".into()));
        assert!(named(&found, "Two hops").connection.as_ref().unwrap_err().contains("jump server"));
        assert!(named(&found, "Login in URL").connection.is_err());
        let found = fixture("tableplus/Connections.plist");
        assert_eq!(named(&found, "Cache").connection, Err("yadbc doesn't support Redis.".into()));
        assert!(named(&found, "Socket").connection.is_err());
    }

    #[test]
    fn passwords_in_a_file_are_never_kept() {
        for file in ["dbeaver/data-sources.json", "tableplus/Connections.plist", "tableplus-linux/connections.json"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/import").join(file);
            assert!(std::fs::read_to_string(&path).unwrap().contains("hunter2"), "{file} should hold a password to ignore");
            let found = read(&path).unwrap().1;
            let (saved, _) = add(&Saved::default(), &found);
            assert!(!format!("{found:?}").contains("hunter2"), "{file}");
            assert!(!toml::to_string(&saved).unwrap().contains("hunter2"), "{file}");
        }
    }

    #[test]
    fn a_broken_file_is_not_quoted() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [("a.json", r#"{"connections": hunter2"#), ("b.plist", "<plist><string>hunter2"), ("c.json", r#"["hunter2"]"#)] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let e = read(&path).unwrap_err();
            assert!(e.contains(name) && !e.contains("hunter2"), "{e}");
        }
    }

    #[test]
    fn tableplus_settings_come_over() {
        let found = fixture("tableplus/Connections.plist");
        let prod = named(&found, "Shop production");
        let conn = prod.connection.as_ref().unwrap();
        assert_eq!((conn.color.as_deref(), conn.needs_login, prod.group.as_deref()), (Some("red"), true, Some("Shop / Live")));
        let s = settings(prod);
        assert_eq!((s.host.as_str(), s.port, s.user.as_str(), s.database.as_str()), ("db.internal", 5433, "app", "shop"));
        assert_eq!(s.ssh, Some(SshSettings { host: "bastion.example.com".into(), port: 2222, user: "deploy".into(), key: "/keys/id_ed25519".into() }));
        assert_eq!(s.trust, Trust::CaFile("/certs/ca.pem".into()));
        assert_eq!(s.client_cert, Some(ClientCert { cert: "/certs/client.pem".into(), key: "/certs/client.key".into() }));
        // A mode that isn't certain asks for more, not less.
        assert_eq!((s.ssl_mode, prod.notes.as_slice()), (SslMode::Require, [TLS_MODE.to_string()].as_slice()));

        // Windows writes 0 and 1, and a file's path as the host.
        let local = named(&found, "Local file").connection.as_ref().unwrap();
        assert_eq!((&local.kind, &local.group), (&Kind::Sqlite { path: r"C:\data\local.db".into() }, &None));
    }

    #[test]
    fn tableplus_on_linux_comes_over() {
        let found = fixture("tableplus-linux/connections.json");
        let staging = named(&found, "Staging");
        assert_eq!(staging.group.as_deref(), Some("Shop"));
        let s = settings(staging);
        assert!(matches!(staging.connection.as_ref().unwrap().kind, Kind::Mysql(_)));
        assert_eq!((s.host.as_str(), s.port, s.user.as_str(), s.database.as_str(), s.ssl_mode), ("10.0.0.5", 3307, "app", "shop", SslMode::Prefer));
        assert_eq!(s.ssh, Some(SshSettings { host: "bastion.example.com".into(), port: 22, user: "deploy".into(), key: "/keys/id_rsa".into() }));
    }

    #[test]
    fn importing_twice_finds_the_first_and_changes_nothing_saved() {
        let found = fixture("dbeaver/data-sources.json");
        let mut before = Saved::default();
        before.add_group("Shop / Live".into());
        before.connections.push(Connection::new("Shop production".into(), Kind::Sqlite { path: "/mine.db".into() }));
        let (mut after, ids) = add(&before, &found);
        assert_eq!(after.connections[0], before.connections[0]);
        assert_eq!(after.connections.len(), 1 + ids.len());
        assert_eq!(after.groups, before.groups, "the folder joins the group of its name");
        let unique: std::collections::HashSet<_> = after.connections.iter().map(|c| &c.id).collect();
        assert_eq!(unique.len(), after.connections.len());

        let importable: Vec<_> = found.iter().filter_map(|f| f.connection.as_ref().ok()).collect();
        assert!(importable.iter().all(|c| !is_saved(&before, c)));
        // Entering the user afterwards doesn't make it another connection.
        for conn in &mut after.connections {
            if let Kind::Postgres(s) | Kind::Mysql(s) = &mut conn.kind
                && s.user.is_empty()
            {
                s.user = "me".into();
            }
        }
        assert!(importable.iter().all(|c| is_saved(&after, c)));
    }

    #[test]
    fn another_user_is_another_connection() {
        let conn = |user: &str| Connection::new(String::new(), Kind::Postgres(ServerSettings { user: user.into(), ..Default::default() }));
        let saved = Saved { connections: vec![conn("app")], ..Default::default() };
        assert!(is_saved(&saved, &conn("app")) && !is_saved(&saved, &conn("admin")));
    }

    #[test]
    fn colors_go_to_the_nearest_tag() {
        let tags = [([255, 0, 0], Some("red")), ([250, 207, 207], Some("red")), ([230, 220, 50], Some("yellow")), ([0, 127, 61], Some("green")), ([178, 213, 255], Some("blue")), ([255, 0, 40], Some("red")), ([150, 50, 200], Some("magenta")), ([128, 128, 128], None), ([255, 255, 255], None)];
        for (rgb, expected) in tags {
            assert_eq!(tag(rgb).as_deref(), expected, "{rgb:?}");
        }
    }

    #[test]
    fn finds_the_files_of_each_app() {
        let dir = tempfile::tempdir().unwrap();
        let (home, data) = (dir.path().join("home"), dir.path().join("data"));
        assert_eq!(files_in(&home, &data), []);
        let paths = [
            (App::DBeaver, data.join("DBeaverData/workspace6/General/.dbeaver/data-sources.json")),
            (App::DBeaver, data.join("DBeaverData/workspace6/Work/.dbeaver/data-sources.json")),
            (App::TablePlus, home.join(".tableplus/settings/connections.json")),
        ];
        for (_, path) in &paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        // A project without connections.
        std::fs::create_dir_all(data.join("DBeaverData/workspace6/.metadata")).unwrap();
        assert_eq!(files_in(&home, &data), paths);
    }

    #[test]
    fn an_imported_connection_opens_only_once_its_login_is_entered() {
        let found = fixture("dbeaver/data-sources.json");
        let conn = named(&found, "Shop production").connection.clone().unwrap();
        let written = toml::to_string(&Saved { connections: vec![conn], ..Default::default() }).unwrap();
        let conn = toml::from_str::<Saved>(&written).unwrap().connections.remove(0);
        let e = crate::query::RT.block_on(crate::Session::open(&conn, None, None)).err().unwrap();
        assert!(e.contains("without its password"), "{e}");
    }
}
