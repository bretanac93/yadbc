//! Turn a pasted database URL into an unsaved connection and a separate password.

use percent_encoding::percent_decode_str;
use url::{Host, Url};
use yadbc_core::connections::{Connection, Kind, ServerSettings, SslMode};

pub(super) struct Imported {
    pub connection: Connection,
    pub password: String,
}

impl std::fmt::Debug for Imported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Imported").field("driver", &self.connection.kind.label()).finish_non_exhaustive()
    }
}

const INVALID: &str = "Copy a valid PostgreSQL, MySQL or SQLite URL and try again.";
const OPTIONS: &str = "Unsupported URL options. Use sslmode for servers or mode=ro for SQLite.";

fn decode(value: &str) -> Result<String, &'static str> {
    let decoded = percent_decode_str(value).decode_utf8().map_err(|_| INVALID)?;
    if decoded.chars().any(char::is_control) {
        return Err(INVALID);
    }
    Ok(decoded.into_owned())
}

/// Errors are static because even a malformed URL can contain credentials.
pub(super) fn parse(text: &str) -> Result<Imported, &'static str> {
    let text = text.trim();
    if text.contains('#') || text.chars().any(char::is_control) {
        return Err(INVALID);
    }
    for (i, _) in text.match_indices('%') {
        if !text.as_bytes()[i + 1..].get(..2).is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)) {
            return Err("Invalid URL escape. Encode a literal % as %25.");
        }
    }

    let (scheme, rest) = text.split_once(':').ok_or(INVALID)?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "sqlite" || scheme == "file" {
        return sqlite(&scheme, rest);
    }
    let mysql = match scheme.as_str() {
        "postgres" | "postgresql" => false,
        "mysql" => true,
        _ => return Err(INVALID),
    };
    let url = Url::parse(text).map_err(|_| INVALID)?;
    let host = match url.host().ok_or("Include a host in the database URL.")? {
        Host::Domain(name) => decode(name)?,
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    if host.contains(['/', '@', '?', '#', ',']) || host.chars().any(char::is_whitespace) || url.port() == Some(0) {
        return Err(INVALID);
    }
    // URL parsers normalize dot segments. Never silently change the target database.
    let before_query = rest.split('?').next().unwrap_or_default();
    let authority = before_query.strip_prefix("//").ok_or(INVALID)?;
    let database = authority.split_once('/').map_or("", |(_, path)| path);
    if database.contains('/') {
        return Err("Use a single database name. Encode a slash in the name as %2F.");
    }
    let database = decode(database)?;
    let user = decode(url.username())?;
    if user.trim() != user || database.trim() != database {
        return Err("Enter a user and database without leading or trailing spaces.");
    }
    let mut tls = None;
    for (key, value) in url.query_pairs() {
        if tls.is_some() || !(key == "sslmode" || mysql && matches!(key.as_ref(), "ssl-mode" | "sslMode")) {
            return Err(OPTIONS);
        }
        tls = Some(match value.to_ascii_lowercase().as_str() {
            "disable" | "disabled" => SslMode::Disable,
            "prefer" | "preferred" => SslMode::Prefer,
            "require" | "required" | "verify-full" | "verify-ca" | "verify_identity" | "verify_ca" => SslMode::Require,
            _ => return Err("Unsupported TLS mode. Choose disable, prefer or require."),
        });
    }
    let defaults = if mysql {
        ServerSettings { port: 3306, user: "root".into(), ..ServerSettings::default() }
    } else {
        ServerSettings::default()
    };
    let server = ServerSettings {
        host,
        port: url.port().unwrap_or(defaults.port),
        user: if user.is_empty() { defaults.user } else { user },
        database,
        ssl_mode: tls.unwrap_or_default(),
        ..defaults
    };
    let kind = if mysql { Kind::Mysql(server) } else { Kind::Postgres(server) };
    Ok(Imported {
        connection: Connection::new(String::new(), kind),
        password: decode(url.password().unwrap_or_default())?,
    })
}

// Preserve relative paths and dot segments, which URL normalization can change.
fn sqlite(scheme: &str, rest: &str) -> Result<Imported, &'static str> {
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = path.strip_prefix("//").unwrap_or(path);
    if scheme == "file" && rest.starts_with("//") && !path.starts_with('/') {
        return Err("Use a local file URL such as file:///tmp/shop.db.");
    }
    // Split before decoding: a %2F in a password doesn't end the part that holds it.
    let first = decode(path.split('/').next().unwrap_or_default())?;
    let path = decode(path)?;
    if path.is_empty() || path.trim() != path || path == ":memory:" || path.starts_with("//") || path.starts_with("file:") {
        return Err("Include a local SQLite database file path.");
    }
    // The @ may come later, after a slash someone left unencoded in a password.
    // Two characters are a Windows drive, as in C:/Users/me@work/shop.db.
    if first.contains(':') && first.len() > 2 && path.contains('@') {
        return Err("SQLite URLs must use a local path without credentials.");
    }
    #[cfg(windows)]
    let path = if path.starts_with('/') && path.as_bytes().get(2) == Some(&b':') { path[1..].to_owned() } else { path };
    let mut connection = Connection::new(String::new(), Kind::Sqlite { path });
    connection.read_only = match query {
        "" => false,
        "mode=ro" => true,
        _ => return Err(OPTIONS),
    };
    Ok(Imported { connection, password: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_form::ConnectionForm;

    #[test]
    fn credentials_are_decoded_once_and_kept_out_of_the_form_and_debug_output() {
        let imported = parse("postgresql://a%40b:private%2B%2540@[::1]:5433/my%20db?sslmode=verify-full").unwrap();
        let form = ConnectionForm::from(&imported.connection);
        assert_eq!(form.host, "::1");
        assert_eq!(form.port, "5433");
        assert_eq!(form.user, "a@b");
        assert_eq!(form.database, "my db");
        assert_eq!(form.ssl_mode, "Require");
        assert_eq!(imported.password, "private+%40");
        assert!(!format!("{imported:?} {form:?}").contains("private"));
    }

    #[test]
    fn server_defaults_and_mysql_tls() {
        let pg = parse("postgres://localhost").unwrap();
        assert_eq!(pg.connection.kind, Kind::Postgres(ServerSettings::default()));
        let my = parse("mysql://db/shop?ssl-mode=REQUIRED").unwrap();
        let form = ConnectionForm::from(&my.connection);
        assert_eq!(form.driver, "MySQL");
        assert_eq!(form.port, "3306");
        assert_eq!(form.user, "root");
        assert_eq!(form.ssl_mode, "Require");
        assert_eq!(form.to_connection(None, "").unwrap().kind, my.connection.kind);
    }

    #[test]
    fn sqlite_paths_and_read_only_mode() {
        let local = parse("sqlite://shop%20data.db?mode=ro").unwrap();
        assert_eq!(local.connection.kind, Kind::Sqlite { path: "shop data.db".into() });
        assert!(local.connection.read_only);
        for url in ["sqlite:///tmp/shop.db", "file:///tmp/shop.db", "sqlite:/tmp/shop.db"] {
            assert_eq!(parse(url).unwrap().connection.kind, Kind::Sqlite { path: "/tmp/shop.db".into() });
        }
        // An @ or a : in a path isn't a credential by itself.
        for path in ["/tmp/a:b/me@work.db", "me@work/shop.db", "C:/Users/me@work/shop.db"] {
            assert_eq!(parse(&format!("sqlite://{path}")).unwrap().connection.kind, Kind::Sqlite { path: path.into() });
        }
    }

    #[test]
    fn invalid_urls_and_unsupported_options_never_echo_the_input() {
        for url in [
            "postgres://me:private@host:99999/db", "mysql://me:private@host:0", "postgres:///private",
            "postgres://host/db?password=private", "mysql://host?sslmode=private",
            "postgres://private@host?sslmode=require&sslmode=disable", "sqlite://private?mode=rw",
            "file://private/db", "sqlite://me:private@host/db", "sqlite://",
            "sqlite://me:private%2Fword@host/db", "sqlite://me:private/word@host/db", "sqlite://m%2Fe:private@host/db", "postgres://private%ZZ@host",
            "sqlite://private%00.db", "postgres://db/private/../other", "mysql://db/%20private",
        ] {
            assert!(!parse(url).unwrap_err().contains("private"));
        }
    }
}
