//! AI clients that can use yadbc's MCP server, and adding it to their config.
//! Only the `yadbc` entry is touched; the rest of a config stays as it was.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// The name the server is registered under in every client.
const NAME: &str = "yadbc";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
    Codex,
    Opencode,
}

/// Where clients keep their config: the home and the platform's config folder.
#[derive(Clone, Debug)]
pub struct Places {
    pub home: PathBuf,
    pub config: PathBuf,
}

impl Places {
    pub fn here() -> Places {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Places { config: dirs::config_dir().unwrap_or_else(|| home.join(".config")), home }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// The client doesn't seem to be on this computer.
    Absent,
    NotInstalled,
    Installed,
    /// Installed, but starting another program (an older copy of yadbc).
    Elsewhere(String),
}

impl Client {
    pub const ALL: [Client; 5] = [Client::ClaudeCode, Client::ClaudeDesktop, Client::Cursor, Client::Codex, Client::Opencode];

    pub fn label(self) -> &'static str {
        match self {
            Client::ClaudeCode => "Claude Code",
            Client::ClaudeDesktop => "Claude Desktop",
            Client::Cursor => "Cursor",
            Client::Codex => "Codex",
            Client::Opencode => "opencode",
        }
    }

    /// The config file holding the server's entry.
    pub fn config(self, at: &Places) -> PathBuf {
        match self {
            Client::ClaudeCode => at.home.join(".claude.json"),
            Client::ClaudeDesktop => at.config.join("Claude").join("claude_desktop_config.json"),
            Client::Cursor => at.home.join(".cursor").join("mcp.json"),
            Client::Codex => at.home.join(".codex").join("config.toml"),
            // opencode reads ~/.config/opencode on every platform.
            Client::Opencode => at.home.join(".config").join("opencode").join("opencode.json"),
        }
    }

    pub fn status(self, at: &Places, program: &Path) -> Status {
        let path = self.config(at);
        let present = match self {
            Client::ClaudeCode => path.exists() || on_path("claude"),
            _ => path.parent().is_some_and(Path::is_dir),
        };
        if !present {
            return Status::Absent;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        match self.command_in(&text) {
            None => Status::NotInstalled,
            Some(command) if command == program.to_string_lossy() => Status::Installed,
            Some(command) => Status::Elsewhere(command),
        }
    }

    /// The program the config's entry starts, if it has one.
    fn command_in(self, text: &str) -> Option<String> {
        if self == Client::Codex {
            let doc: toml_edit::DocumentMut = text.parse().ok()?;
            return doc.get("mcp_servers")?.get(NAME)?.get("command")?.as_str().map(String::from);
        }
        let config: Value = serde_json::from_str(text).ok()?;
        let entry = match self {
            Client::Opencode => config["mcp"].get(NAME).or_else(|| config["mcp"]["servers"].get(NAME))?,
            _ => config["mcpServers"].get(NAME)?,
        };
        match &entry["command"] {
            Value::Array(parts) => parts.first()?.as_str().map(String::from),
            command => command.as_str().map(String::from),
        }
    }

    /// Adds the server, started as `program mcp`, replacing an older entry.
    pub fn install(self, at: &Places, program: &Path) -> Result<(), String> {
        let program = program.to_string_lossy();
        if self == Client::ClaudeCode {
            // Claude Code rewrites its file as it runs: let it make the change.
            let _ = claude(&["mcp", "remove", "--scope", "user", NAME]);
            return claude(&["mcp", "add", "--scope", "user", NAME, "--", &program, "mcp"]);
        }
        self.edit(at, |text| add(self, text, &program))
    }

    pub fn remove(self, at: &Places) -> Result<(), String> {
        if self == Client::ClaudeCode {
            return claude(&["mcp", "remove", "--scope", "user", NAME]);
        }
        self.edit(at, |text| remove(self, text))
    }

    /// What to add by hand when the button can't: a command or a config snippet.
    pub fn by_hand(self, program: &Path) -> String {
        let program = program.to_string_lossy();
        match self {
            Client::ClaudeCode => format!("claude mcp add --scope user {NAME} -- \"{program}\" mcp"),
            Client::Codex => format!("[mcp_servers.{NAME}]\ncommand = {}\nargs = [\"mcp\"]", Value::from(program.as_ref())),
            Client::Opencode => {
                serde_json::to_string_pretty(&json!({"mcp": {NAME: {"type": "local", "command": [program, "mcp"], "enabled": true}}})).unwrap_or_default()
            }
            Client::ClaudeDesktop | Client::Cursor => {
                serde_json::to_string_pretty(&json!({"mcpServers": {NAME: {"command": program, "args": ["mcp"]}}})).unwrap_or_default()
            }
        }
    }

    fn edit(self, at: &Places, change: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
        let path = self.config(at);
        let text = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            r => r.map_err(|e| format!("Couldn't read {}: {e}", path.display()))?,
        };
        let new = change(&text).map_err(|e| format!("Couldn't change {}: {e}. Add it by hand instead.", path.display()))?;
        crate::connections::replace_file(&path, &new).map_err(|e| format!("Couldn't write {e}"))
    }
}

/// `text` with the server's entry added or replaced.
fn add(client: Client, text: &str, program: &str) -> Result<String, String> {
    if client == Client::Codex {
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| e.to_string())?;
        let servers = doc.entry("mcp_servers").or_insert(toml_edit::table());
        let servers = servers.as_table_mut().ok_or("mcp_servers isn't a table")?;
        servers.set_implicit(true);
        let mut entry = toml_edit::Table::new();
        entry["command"] = toml_edit::value(program);
        entry["args"] = toml_edit::value(toml_edit::Array::from_iter(["mcp"]));
        servers.insert(NAME, toml_edit::Item::Table(entry));
        return Ok(doc.to_string());
    }
    let mut config = json_object(text)?;
    match client {
        // opencode 2 nests servers under mcp.servers; 1 puts them under mcp.
        Client::Opencode if opencode_v2(&config) => {
            config["mcp"]["servers"][NAME] = json!({"type": "local", "command": [program, "mcp"]});
        }
        Client::Opencode => config["mcp"][NAME] = json!({"type": "local", "command": [program, "mcp"], "enabled": true}),
        _ => config["mcpServers"][NAME] = json!({"command": program, "args": ["mcp"]}),
    }
    serde_json::to_string_pretty(&config).map(|s| s + "\n").map_err(|e| e.to_string())
}

/// `text` without the server's entry.
fn remove(client: Client, text: &str) -> Result<String, String> {
    if client == Client::Codex {
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| e.to_string())?;
        if let Some(servers) = doc.get_mut("mcp_servers").and_then(|s| s.as_table_like_mut()) {
            servers.remove(NAME);
        }
        return Ok(doc.to_string());
    }
    let mut config = json_object(text)?;
    for path in ["/mcpServers", "/mcp/servers"] {
        if let Some(servers) = config.pointer_mut(path).and_then(Value::as_object_mut) {
            servers.remove(NAME);
        }
    }
    if client == Client::Opencode
        && let Some(mcp) = config["mcp"].as_object_mut()
    {
        mcp.remove(NAME);
    }
    serde_json::to_string_pretty(&config).map(|s| s + "\n").map_err(|e| e.to_string())
}

fn json_object(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    // Comments (JSONC) aren't JSON: refuse rather than drop them.
    let config: Value = serde_json::from_str(text).map_err(|e| format!("it isn't plain JSON ({e})"))?;
    if config.is_object() { Ok(config) } else { Err("it isn't a JSON object".into()) }
}

fn opencode_v2(config: &Value) -> bool {
    config["mcp"]["servers"].is_object() || config["$schema"].as_str().is_some_and(|s| s.contains("/v2/"))
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join(program).is_file() || dir.join(format!("{program}.exe")).is_file())
    })
}

fn claude(args: &[&str]) -> Result<(), String> {
    let out = Command::new("claude").args(args).output().map_err(|e| format!("Couldn't run claude: {e}. Run the command by hand instead."))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("claude {}: {}", args[..2].join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/opt/yadbc";

    #[test]
    fn json_configs_keep_other_servers_and_settings() {
        let before = r#"{"theme": "dark", "mcpServers": {"other": {"command": "x"}}}"#;
        let after = add(Client::Cursor, before, P).unwrap();
        let config: Value = serde_json::from_str(&after).unwrap();
        assert_eq!(config["mcpServers"]["yadbc"], json!({"command": P, "args": ["mcp"]}));
        assert_eq!(config["mcpServers"]["other"], json!({"command": "x"}));
        assert!(after.find("theme").unwrap() < after.find("mcpServers").unwrap(), "key order kept");
        assert_eq!(Client::Cursor.command_in(&after).as_deref(), Some(P));
        let back: Value = serde_json::from_str(&remove(Client::Cursor, &after).unwrap()).unwrap();
        assert_eq!(back, serde_json::from_str::<Value>(before).unwrap());
        assert_eq!(Client::ClaudeDesktop.command_in(&add(Client::ClaudeDesktop, "", P).unwrap()).as_deref(), Some(P));
        assert!(add(Client::Cursor, "// a comment\n{}", P).unwrap_err().contains("plain JSON"));
    }

    #[test]
    fn opencode_follows_the_files_schema() {
        let v1 = add(Client::Opencode, r#"{"model": "x"}"#, P).unwrap();
        let config: Value = serde_json::from_str(&v1).unwrap();
        assert_eq!(config["mcp"]["yadbc"], json!({"type": "local", "command": [P, "mcp"], "enabled": true}));
        assert_eq!(Client::Opencode.command_in(&v1).as_deref(), Some(P));
        let v2 = add(Client::Opencode, r#"{"$schema": "https://opencode.ai/v2/config.json"}"#, P).unwrap();
        let config: Value = serde_json::from_str(&v2).unwrap();
        assert_eq!(config["mcp"]["servers"]["yadbc"], json!({"type": "local", "command": [P, "mcp"]}));
        assert_eq!(Client::Opencode.command_in(&v2).as_deref(), Some(P));
        assert_eq!(Client::Opencode.command_in(&remove(Client::Opencode, &v2).unwrap()), None);
        assert_eq!(Client::Opencode.command_in(&remove(Client::Opencode, &v1).unwrap()), None);
    }

    #[test]
    fn codex_toml_keeps_comments() {
        let before = "# mine\nmodel = \"o5\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        let after = add(Client::Codex, before, P).unwrap();
        assert!(after.starts_with("# mine\nmodel = \"o5\"\n"), "{after}");
        assert!(after.contains("[mcp_servers.yadbc]\ncommand = \"/opt/yadbc\"\nargs = [\"mcp\"]"), "{after}");
        assert_eq!(Client::Codex.command_in(&after).as_deref(), Some(P));
        assert_eq!(remove(Client::Codex, &after).unwrap(), before);
        assert_eq!(Client::Codex.command_in(&add(Client::Codex, "", "/new").unwrap()).as_deref(), Some("/new"));
    }

    #[test]
    fn status_and_install_in_a_scratch_home() {
        let root = std::env::temp_dir().join(format!("yadbc-clients-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let at = Places { home: root.clone(), config: root.join(".config") };
        let program = Path::new(P);
        assert_eq!(Client::Cursor.status(&at, program), Status::Absent);
        std::fs::create_dir_all(root.join(".cursor")).unwrap();
        assert_eq!(Client::Cursor.status(&at, program), Status::NotInstalled);
        Client::Cursor.install(&at, Path::new("/old")).unwrap();
        assert_eq!(Client::Cursor.status(&at, program), Status::Elsewhere("/old".into()));
        Client::Cursor.install(&at, program).unwrap();
        assert_eq!(Client::Cursor.status(&at, program), Status::Installed);
        #[cfg(unix)]
        {
            // It can hold keys, and be a link into a dotfiles folder.
            let (config, kept) = (root.join(".cursor/mcp.json"), root.join("dotfiles.json"));
            std::fs::rename(&config, &kept).unwrap();
            std::os::unix::fs::symlink(&kept, &config).unwrap();
            crate::private::restrict(&kept).unwrap();
            Client::Cursor.install(&at, Path::new("/new")).unwrap();
            assert!(config.is_symlink());
            assert!(std::fs::read_to_string(&kept).unwrap().contains("/new"));
            crate::private::assert_private(&kept);
        }
        Client::Cursor.remove(&at).unwrap();
        assert_eq!(Client::Cursor.status(&at, program), Status::NotInstalled);
        let _ = std::fs::remove_dir_all(&root);
    }
}
