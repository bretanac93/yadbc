//! Runs the server as a client does, changing what agents may do between calls.
//!
//! Not on Windows: the config folder there comes from the system, whatever the
//! environment says, so the server would read the person's own connections.
#![cfg(not(windows))]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use yadbc_core::handoff;

fn log(inbox: &Path) -> PathBuf {
    inbox.with_file_name("logs").join("mcp.log")
}

struct Client {
    root: PathBuf,
    config: PathBuf,
    inbox: PathBuf,
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
}

impl Client {
    fn start(name: &str) -> Self {
        Self::start_with(name, &[])
    }

    fn start_with(name: &str, env: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("yadbc-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Where `dirs` looks under this HOME.
        let (config, data) = match cfg!(target_os = "macos") {
            true => (root.join("Library/Application Support"), root.join("Library/Application Support")),
            false => (root.join("config"), root.join("data")),
        };
        let (config, inbox) = (config.join("yadbc"), data.join("yadbc/inbox"));
        std::fs::create_dir_all(&config).unwrap();
        for db in ["prod", "local"] {
            // An empty file is an empty SQLite database.
            std::fs::write(root.join(format!("{db}.db")), "").unwrap();
        }
        // A log from a version that let everyone read it.
        let log = log(&inbox);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_yadbc-mcp"))
            .envs(env.iter().copied())
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(root.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        let (to, from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        Self { root, config, inbox, child, to, from }
    }

    /// Saves both connections, each with its own `agents` line, if any.
    fn save(&self, prod: &str, local: &str) {
        let entry = |name: &str, agents: &str| {
            let path = self.root.join(format!("{name}.db"));
            format!("[[connection]]\nid = \"{name}-id\"\nname = \"{name}\"\n{agents}\ndriver = \"sqlite\"\npath = {path:?}\n")
        };
        std::fs::write(self.config.join("connections.toml"), entry("prod", prod) + &entry("local", local)).unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        // The app counts as running, so nothing starts it.
        handoff::mark_alive(&self.inbox);
        writeln!(self.to, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].take()
    }

    fn call(&mut self, tool: &str, args: Value) -> Result<String, String> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": args}));
        let text = result["content"].as_array().unwrap().iter().map(|c| c["text"].as_str().unwrap()).collect::<Vec<_>>().join("\n");
        if result["isError"] == true { Err(text) } else { Ok(text) }
    }

    fn offers_queries(&mut self) -> bool {
        self.request("tools/list", json!({}))["tools"].as_array().unwrap().iter().any(|t| t["name"] == "run_query")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn every_call_follows_the_files() {
    let mut c = Client::start("access");
    let insert = json!({"sql": "insert into t values (1)"});
    let count = json!({"sql": "select count(*) from t"});

    // A file from before per-connection access: the global default, reads only.
    c.save("", "");
    assert!(c.call("run_query", json!({"connection": "local", "sql": "create table t (a int)"})).is_err());
    assert_eq!(c.call("list_connections", json!({})).unwrap().matches("[read only]").count(), 2);

    // Writes on one connection only.
    c.save("agents = \"read-only\"", "agents = \"read-write\"");
    c.call("run_query", json!({"connection": "local", "sql": "create table t (a int)"})).unwrap();
    assert!(c.call("run_query", json!({"connection": "prod", "sql": "create table t (a int)"})).is_err());
    c.call("run_query", json!({"connection": "local", "sql": "insert into t values (0)"})).unwrap();

    // Pinned to local with its session open, then downgraded step by step.
    c.call("run_query", insert.clone()).unwrap();
    // It leaves a transaction open, which must neither commit nor keep the file locked.
    c.call("run_query", json!({"sql": "begin"})).unwrap();
    c.call("run_query", insert.clone()).unwrap();
    c.save("", "read_only = true\nagents = \"read-write\"");
    assert!(c.call("run_query", json!({"connection": "local", "sql": insert["sql"]})).is_err(), "the read-only flag wins");
    c.save("", "agents = \"read-only\"");
    c.call("run_query", json!({"connection": "local", "sql": count["sql"]})).unwrap();
    assert!(c.call("run_query", insert.clone()).is_err());
    assert!(c.call("run_query", count.clone()).unwrap().contains("\"2\""), "only the writes made while allowed");

    c.save("agents = \"scratchpad\"", "agents = \"scratchpad\"");
    assert!(!c.offers_queries());
    assert!(c.call("run_query", count.clone()).unwrap_err().contains("add_to_scratchpad"));
    assert!(c.call("list_tables", json!({})).unwrap().contains("main.t"));
    c.call("add_to_scratchpad", count.clone()).unwrap();
    let sent = || handoff::pending(&c.inbox).len();
    assert_eq!(sent(), 1);

    // Disabled, or a value this version doesn't know: gone from every tool.
    for closed in ["agents = \"disabled\"", "agents = \"read-mostly\""] {
        c.save("", closed);
        for args in [json!({}), json!({"connection": "local"})] {
            for tool in ["list_tables", "run_query", "add_to_scratchpad"] {
                let mut args = args.clone();
                args["sql"] = count["sql"].clone();
                let e = c.call(tool, args).unwrap_err();
                assert!(e.contains("Available: \"prod\""), "{tool}: {e}");
            }
        }
        assert!(!c.call("list_connections", json!({})).unwrap().contains("local"));
    }
    assert_eq!(handoff::pending(&c.inbox).len(), 1, "nothing more reached the scratchpad");

    // A broken file: the parser would quote the line, and with it the name.
    std::fs::write(c.config.join("connections.toml"), "[[connection]]\nname = \"local\nid = 1").unwrap();
    for tool in ["list_connections", "list_tables", "run_query", "add_to_scratchpad"] {
        let e = c.call(tool, count.clone()).unwrap_err();
        assert!(!e.contains("local"), "{tool}: {e}");
    }
    // Clients read stderr too.
    let stderr = std::fs::read_to_string(c.root.join("stderr")).unwrap();
    assert!(stderr.contains("Couldn't read saved connections") && !stderr.contains("local"), "{stderr}");
}

#[test]
fn a_masking_rule_applies_from_the_next_call() {
    let mut c = Client::start("masks");
    c.save("", "agents = \"read-write\"");
    for sql in ["create table u (id int, email text)", "insert into u values (1, 'ana@example.com')"] {
        c.call("run_query", json!({"connection": "local", "sql": sql})).unwrap();
    }
    let read = json!({"connection": "local", "sql": "select id, email as x from u"});
    assert!(c.call("run_query", read.clone()).unwrap().contains("ana@example.com"));
    // Its session is open, without the rule.
    for access in ["read-write", "read-only"] {
        c.save("", &format!("agents = \"{access}\"\nmasks = [\"u.email\"]"));
        let hidden = c.call("run_query", read.clone()).unwrap();
        assert!(hidden.contains("••••••") && !hidden.contains("ana@"), "{access}: {hidden}");
        let e = c.call("add_to_scratchpad", json!({"connection": "local", "sql": "delete from u where email = '••••••'"})).unwrap_err();
        assert!(e.contains("masked value"), "{e}");
    }
    assert_eq!(handoff::pending(&c.inbox).len(), 0);
    // Nor does the log keep a value: an agent that knows one, or a refusal.
    let known = json!({"connection": "local", "sql": "select count(*) from u where email = 'ana@example.com'"});
    c.call("run_query", known).unwrap();
    let log = std::fs::read_to_string(log(&c.inbox)).unwrap();
    assert!(log.contains("masked value") && !log.contains("ana@"), "{log}");
}

#[test]
fn an_open_transaction_doesnt_outlive_write_access() {
    let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
    // postgres://user:password@host:port/database
    let parts: Vec<&str> = url.trim_start_matches("postgres://").split([':', '@', '/']).collect();
    let [user, password, host, port, database] = parts[..] else { panic!("YADBC_TEST_PG isn't a full URL") };
    let mut c = Client::start_with("transaction", &[("YADBC_TEST_PASSWORD", password)]);
    let save = |c: &Client, more: &str| {
        let text = format!(
            "[[connection]]\nid = \"pg-id\"\nname = \"pg\"\ndriver = \"postgres\"\nhost = \"{host}\"\nport = {port}\nuser = \"{user}\"\ndatabase = \"{database}\"\npassword_command = 'printenv YADBC_TEST_PASSWORD'\n{more}"
        );
        std::fs::write(c.config.join("connections.toml"), text).unwrap();
    };
    save(&c, "");
    let allow = |c: &Client, agents: &str| std::fs::write(c.config.join("settings.toml"), format!("agents = \"{agents}\"\n")).unwrap();
    let table = format!("agent_left_open_{}", std::process::id());
    allow(&c, "off");
    c.call("run_query", json!({"sql": "begin"})).unwrap();
    c.call("run_query", json!({"sql": format!("create table {table} (a int)")})).unwrap();
    allow(&c, "default");
    // Whether this succeeds doesn't matter, only what it leaves.
    let _ = c.call("run_query", json!({"sql": "commit"}));
    let found = c.call("run_query", json!({"sql": format!("select count(*) from pg_class where relname = '{table}'")})).unwrap();
    assert!(found.contains(r#""rows":[["0"]]"#), "{found}");

    // But it does outlive a change that takes nothing away.
    allow(&c, "off");
    c.call("run_query", json!({"sql": "begin"})).unwrap();
    c.call("run_query", json!({"sql": format!("create table {table} (a int)")})).unwrap();
    save(&c, "agents = \"read-write\"\n");
    c.call("run_query", json!({"sql": "commit"})).unwrap();
    c.call("run_query", json!({"sql": format!("drop table {table}")})).expect("it was committed");
}

#[test]
fn an_old_log_is_private_once_the_server_starts() {
    let mut client = Client::start("old-log");
    // Answered after the start, and logs nothing.
    client.request("initialize", json!({}));
    let mode = std::fs::metadata(log(&client.inbox)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}
