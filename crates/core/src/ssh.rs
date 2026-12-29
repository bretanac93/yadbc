//! Postgres through an SSH tunnel: a local port whose connections are forwarded
//! over one SSH session, like `ssh -L`. Every connection a session opens (tabs,
//! cancel requests) goes through it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use russh::client;
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, check_known_hosts_path, load_secret_key};
use serde::{Deserialize, Serialize};

use crate::query::RT;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SshSettings {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    /// Private key file; empty tries the SSH agent, then `~/.ssh/id_*`.
    #[serde(default)]
    pub key: String,
}

fn default_port() -> u16 {
    22
}

/// The forwarding: dropping the last handle stops accepting new connections.
pub struct Tunnel {
    pub port: u16,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Keys of servers not in known_hosts, by (host, port), as they were presented: what
/// `trust_host` adds once the user has seen the fingerprint. Never a changed key.
static UNKNOWN: LazyLock<Mutex<HashMap<(String, u16), PublicKey>>> = LazyLock::new(Default::default);

/// The fingerprint of the key `host:port` showed on the last refused connect, if it
/// was refused only for being unknown.
pub fn unknown_host(host: &str, port: u16) -> Option<String> {
    UNKNOWN.lock().unwrap().get(&(host.to_string(), port)).map(|k| k.fingerprint(Default::default()).to_string())
}

/// Adds the key `unknown_host` showed to `~/.ssh/known_hosts`, as answering yes to ssh's prompt does.
pub fn trust_host(host: &str, port: u16) -> Result<(), String> {
    trust_host_in(host, port, &known_hosts_path())
}

fn trust_host_in(host: &str, port: u16, known_hosts: &Path) -> Result<(), String> {
    let key = UNKNOWN.lock().unwrap().remove(&(host.to_string(), port)).ok_or("No new host key to trust; connect first.")?;
    russh::keys::known_hosts::learn_known_hosts_path(host, port, &key, known_hosts).map_err(|e| format!("Couldn't add the key to {}: {e}", known_hosts.display()))
}

fn known_hosts_path() -> PathBuf {
    home().join(".ssh").join("known_hosts")
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

struct Client {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    /// Why the server's key was refused, for the error message.
    refused: Arc<Mutex<Option<String>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key: PublicKey = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(c) => PublicKey::new(c.public_key().clone(), ""),
        };
        let fingerprint = key.fingerprint(Default::default());
        let target = if self.port == 22 { self.host.clone() } else { format!("[{}]:{}", self.host, self.port) };
        let problem = match check_known_hosts_path(&self.host, self.port, &key, &self.known_hosts) {
            Ok(true) => return Ok(true),
            Ok(false) => {
                UNKNOWN.lock().unwrap().insert((self.host.clone(), self.port), key.clone());
                format!(
                    "Unknown SSH host {target}. Verify {fingerprint} with the server administrator before trusting this key."
                )
            }
            Err(russh::keys::Error::KeyChanged { line }) => format!(
                "SSH host key mismatch for {target} ({} line {line}). The key changed or the connection was intercepted. Connection blocked.",
                self.known_hosts.display()
            ),
            Err(e) => format!("Couldn't check {target} against {}: {e}", self.known_hosts.display()),
        };
        *self.refused.lock().unwrap() = Some(problem);
        Ok(false)
    }
}

/// Opens the SSH session and a local port forwarding to `target_host:target_port`
/// as seen from the SSH server. `secret` is the key's passphrase or the password.
pub async fn open(ssh: &SshSettings, secret: Option<String>, target_host: String, target_port: u16) -> Result<Tunnel, String> {
    open_with(ssh.clone(), secret, target_host, target_port, known_hosts_path()).await
}

async fn open_with(
    ssh: SshSettings,
    secret: Option<String>,
    target_host: String,
    target_port: u16,
    known_hosts: PathBuf,
) -> Result<Tunnel, String> {
    let task = RT.spawn(async move {
        let mut handle = Arc::new(log_in(&ssh, secret.as_deref(), &known_hosts).await?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| format!("SSH tunnel: {e}"))?;
        let port = listener.local_addr().map_err(|e| format!("SSH tunnel: {e}"))?.port();
        let accept = tokio::spawn(async move {
            while let Ok((mut socket, from)) = listener.accept().await {
                // The server dropped the session, or the network did: without a
                // new one, no tab could connect again.
                if handle.is_closed() {
                    match log_in(&ssh, secret.as_deref(), &known_hosts).await {
                        Ok(new) => handle = Arc::new(new),
                        Err(e) => {
                            eprintln!("ssh tunnel: {e}");
                            continue;
                        }
                    }
                }
                let (handle, host) = (handle.clone(), target_host.clone());
                tokio::spawn(async move {
                    match handle.channel_open_direct_tcpip(host, target_port.into(), from.ip().to_string(), from.port().into()).await {
                        Ok(channel) => {
                            let mut stream = channel.into_stream();
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                        }
                        Err(e) => eprintln!("ssh tunnel: couldn't reach the database: {e}"),
                    }
                });
            }
        });
        Ok(Tunnel { port, accept })
    });
    task.await.map_err(|e| e.to_string())?
}

async fn log_in(ssh: &SshSettings, secret: Option<&str>, known_hosts: &Path) -> Result<client::Handle<Client>, String> {
    let refused = Arc::new(Mutex::new(None));
    let handler = Client { host: ssh.host.clone(), port: ssh.port, known_hosts: known_hosts.into(), refused: refused.clone() };
    let mut config = client::Config::default();
    config.nodelay = true;
    // Keeps idle tunnels alive through NAT and firewalls.
    config.keepalive_interval = Some(Duration::from_secs(30));
    let connect = client::connect(Arc::new(config), (ssh.host.as_str(), ssh.port), handler);
    let mut handle = match tokio::time::timeout(Duration::from_secs(15), connect).await {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => {
            return Err(refused.lock().unwrap().take().unwrap_or_else(|| format!("SSH to {}:{}: {e}", ssh.host, ssh.port)));
        }
        Err(_) => return Err(format!("SSH to {}:{} timed out.", ssh.host, ssh.port)),
    };
    authenticate(&mut handle, ssh, secret).await?;
    Ok(handle)
}

/// Tries, in order: the key file if one is set; else the agent and `~/.ssh/id_*`; then the password.
async fn authenticate(handle: &mut client::Handle<Client>, ssh: &SshSettings, secret: Option<&str>) -> Result<(), String> {
    let user = ssh.user.as_str();
    let rsa_hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();
    let with_key = async |handle: &mut client::Handle<Client>, path: &Path| -> Result<bool, String> {
        let key = load_secret_key(path, secret).map_err(|e| format!("Couldn't use the key {}: {e}", path.display()))?;
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
        Ok(handle.authenticate_publickey(user, key).await.is_ok_and(|r| r.success()))
    };
    if !ssh.key.trim().is_empty() {
        let path = expand(ssh.key.trim());
        return match with_key(handle, &path).await? {
            true => Ok(()),
            false => Err(format!("The SSH server didn't accept {} for {user}.", path.display())),
        };
    }
    // Windows' own OpenSSH agent listens on this pipe; SSH_AUTH_SOCK isn't set there.
    #[cfg(windows)]
    let agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await;
    #[cfg(not(windows))]
    let agent = AgentClient::connect_env().await;
    if let Ok(mut agent) = agent
        && let Ok(identities) = agent.request_identities().await
    {
        for id in identities {
            let key = id.public_key().into_owned();
            if handle.authenticate_publickey_with(user, key, rsa_hash, &mut agent).await.is_ok_and(|r| r.success()) {
                return Ok(());
            }
        }
    }
    for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        let path = home().join(".ssh").join(name);
        // A key that needs a passphrase we don't have is skipped, not an error.
        if path.is_file() && with_key(handle, &path).await.unwrap_or(false) {
            return Ok(());
        }
    }
    if let Some(password) = secret
        && handle.authenticate_password(user, password).await.is_ok_and(|r| r.success())
    {
        return Ok(());
    }
    Err(format!("The SSH server accepted none of the agent's keys, ~/.ssh keys or the password for {user}."))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{Event, Pg, Trust};

    /// `YADBC_TEST_SSH` names a folder with `id_test` (an authorized key for user
    /// `tunnel`, password `sshpass`), `known_hosts` for 127.0.0.1:52222, and `pgip`,
    /// the test Postgres address as the SSH server sees it.
    fn setup() -> Option<(PathBuf, SshSettings, String)> {
        let dir = PathBuf::from(std::env::var("YADBC_TEST_SSH").ok()?);
        let pg = std::fs::read_to_string(dir.join("pgip")).ok()?.trim().to_string();
        let ssh = SshSettings { host: "127.0.0.1".into(), port: 52222, user: "tunnel".into(), key: dir.join("id_test").display().to_string() };
        Some((dir, ssh, pg))
    }

    fn pg_config() -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();
        config.host("localhost").user("postgres").password("test").ssl_mode(tokio_postgres::config::SslMode::Disable);
        config
    }

    pub(crate) fn one_value(pg: &Pg, sql: &str) -> Result<String, String> {
        let q = pg.query(sql.into());
        let mut value = None;
        while let Ok(ev) = q.events.recv_blocking() {
            match ev {
                Event::Rows(chunk) => value = chunk.get(0, 0).map(String::from),
                Event::Error { message, .. } => return Err(message),
                _ => {}
            }
        }
        value.ok_or("no rows".into())
    }

    #[test]
    fn tunnels_postgres_over_ssh() {
        let Some((dir, ssh, pg_host)) = setup() else { return };
        let open = |ssh: &SshSettings, secret: Option<&str>, known: PathBuf| {
            RT.block_on(open_with(ssh.clone(), secret.map(String::from), pg_host.clone(), 5432, known))
        };

        // Unknown: refused, then trusted on request, then accepted.
        let fresh = dir.join(format!("known_hosts.{}", std::process::id()));
        let _ = std::fs::remove_file(&fresh);
        let unknown = open(&ssh, None, fresh.clone()).err().unwrap();
        assert!(unknown.contains("Unknown SSH host") && unknown.contains("SHA256:"), "{unknown}");
        let fingerprint = unknown_host(&ssh.host, ssh.port).expect("key remembered");
        assert!(unknown.contains(&fingerprint));
        trust_host_in(&ssh.host, ssh.port, &fresh).unwrap();
        assert!(std::fs::read_to_string(&fresh).unwrap().trim_start().starts_with("[127.0.0.1]:52222 ssh-"));
        drop(open(&ssh, None, fresh.clone()).expect("trusted now"));
        assert!(trust_host_in(&ssh.host, ssh.port, &fresh).is_err(), "nothing left to trust");
        // A changed key is refused, and isn't offered for trust.
        let line = std::fs::read_to_string(&fresh).unwrap().trim_start().to_string();
        let other_key = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        std::fs::write(&fresh, format!("{} ssh-ed25519 {other_key}\n", line.split(' ').next().unwrap())).unwrap();
        let changed = open(&ssh, None, fresh.clone()).err().unwrap();
        assert!(changed.contains("key mismatch"), "{changed}");
        assert_eq!(unknown_host(&ssh.host, ssh.port), None);
        let _ = std::fs::remove_file(&fresh);

        let tunnel = open(&ssh, None, dir.join("known_hosts")).unwrap();
        let pg = RT.block_on(Pg::connect_via(pg_config(), &Trust::System, None, tunnel)).unwrap();
        assert_eq!(one_value(&pg, "select 40 + 2").unwrap(), "42");
        // Another connection, as a new tab opens, and a cancel, both through the tunnel.
        let other = RT.block_on(pg.reconnect()).unwrap();
        let slow = other.query("select pg_sleep(10)".into());
        std::thread::sleep(Duration::from_millis(300));
        slow.cancel();
        let canceled = std::iter::from_fn(|| slow.events.recv_blocking().ok()).any(|e| matches!(e, Event::Canceled | Event::Error { .. }));
        assert!(canceled);
        assert_eq!(one_value(&pg, "select 'still fine'").unwrap(), "still fine");

        // A result nobody reads on, as a grid at its row cap leaves it, holds up only
        // itself: far more rows than the SSH window and the sockets can hold.
        let paused = other.query("select repeat('x', 1000) from generate_series(1, 60000)".into());
        let read = |events: &mut dyn Iterator<Item = Event>| {
            events.map(|ev| match ev { Event::Rows(chunk) => chunk.rows(), Event::Error { message, .. } => panic!("{message}"), _ => 0 }).sum::<usize>()
        };
        let first = read(&mut paused.events.recv_blocking().into_iter());
        std::thread::sleep(Duration::from_secs(1));
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let open_tab = one_value(&pg, "select 'open tab'");
            let new_tab = RT.block_on(pg.reconnect()).and_then(|pg| one_value(&pg, "select 'new tab'"));
            let _ = answered.send((open_tab, new_tab));
        });
        let (open_tab, new_tab) = answer.recv_timeout(Duration::from_secs(10)).expect("a paused result blocked the other tabs");
        assert_eq!((open_tab.unwrap().as_str(), new_tab.unwrap().as_str()), ("open tab", "new tab"));
        assert_eq!(first + read(&mut std::iter::from_fn(|| paused.events.recv_blocking().ok())), 60000, "and none of its rows are lost");

        // The SSH session drops: here, a relay in front of the server hangs up.
        let relay = RT.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let through = SshSettings { port: relay.local_addr().unwrap().port(), ..ssh.clone() };
        let drop_session = Arc::new(tokio::sync::Notify::new());
        let (hang_up, server) = (drop_session.clone(), ssh.port);
        RT.spawn(async move {
            while let Ok((mut from, _)) = relay.accept().await {
                let mut to = tokio::net::TcpStream::connect(("127.0.0.1", server)).await.unwrap();
                tokio::select! { _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}, _ = hang_up.notified() => {} }
            }
        });
        let known = dir.join(format!("known_hosts.relay.{}", std::process::id()));
        assert!(open(&through, None, known.clone()).is_err(), "unknown at first");
        trust_host_in(&through.host, through.port, &known).unwrap();
        let tunnel = open(&through, None, known.clone()).unwrap();
        let pg = RT.block_on(Pg::connect_via(pg_config(), &Trust::System, None, tunnel)).unwrap();
        drop_session.notify_one();
        let ended = std::time::Instant::now();
        while !pg.is_closed() && ended.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pg.is_closed());
        let again = RT.block_on(pg.reconnect()).expect("over a new SSH session");
        assert_eq!(one_value(&again, "select 'back'").unwrap(), "back");
        let _ = std::fs::remove_file(&known);

        let by_password = SshSettings { key: String::new(), ..ssh.clone() };
        let tunnel = open(&by_password, Some("sshpass"), dir.join("known_hosts")).unwrap();
        let pg = RT.block_on(Pg::connect_via(pg_config(), &Trust::System, None, tunnel)).unwrap();
        assert_eq!(one_value(&pg, "select current_user").unwrap(), "postgres");
        assert!(open(&by_password, Some("wrong"), dir.join("known_hosts")).is_err());
    }
}
