//! yadbc's MCP server over stdio, for the connections saved in yadbc; run as
//! `yadbc mcp` or `yadbc-mcp`.
//!
//! What an agent may run follows the `agents` setting ([`Guard`]): in the
//! default mode, reads run in a read-only transaction that is rolled back
//! (SQLite: the file opened read-only), and SQL that changes anything goes to
//! the person's scratchpad in the app instead, to review and run.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use serde_json::{Value, json};
use yadbc_core::Event;
use yadbc_core::Session;
use yadbc_core::connections::{self, Connection, Kind};
use yadbc_core::schema::TableKind;
use yadbc_core::settings::{self, Guard};
use yadbc_core::{handoff, history, log, scripts};

const DEFAULT_ROWS: u64 = 100;
const MAX_ROWS: u64 = 5000;

struct Server {
    rt: tokio::runtime::Runtime,
    /// Open sessions by connection id, reused between calls.
    sessions: HashMap<String, Session>,
    /// Who's asking, as the client introduced itself: names the activity log's
    /// entries and the scratchpad's comments.
    client: String,
}

/// Answers MCP requests on stdin until it closes.
pub fn serve() {
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");
    let mut server = Server { rt, sessions: HashMap::new(), client: "An agent".into() };
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})),
            // No id: a notification, which gets no answer.
            Ok(msg) => msg.get("id").cloned().map(|id| match server.handle(&msg) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
            }),
        };
        if let Some(reply) = reply {
            let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
        }
    }
}

impl Server {
    fn handle(&mut self, msg: &Value) -> Result<Value, Value> {
        let params = &msg["params"];
        match msg["method"].as_str().unwrap_or("") {
            "initialize" => {
                if let Some(name) = params["clientInfo"]["name"].as_str().filter(|n| !n.trim().is_empty()) {
                    self.client = client_label(name);
                }
                Ok(json!({
                    "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "yadbc", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": instructions(guard())
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools(guard())})),
            "tools/call" => {
                let args = &params["arguments"];
                let tool = params["name"].as_str().unwrap_or("");
                let text = match tool {
                    "list_connections" => list_connections(),
                    "list_tables" => self.list_tables(args),
                    "run_query" => self.run_query(args),
                    "add_to_scratchpad" => self.add_to_scratchpad(args),
                    name => Err(format!("No tool named {name}.")),
                };
                self.note(tool, args, &text);
                let (text, is_error) = match text {
                    Ok(t) => (t, false),
                    Err(e) => (e, true),
                };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
            }
            method => Err(json!({"code": -32601, "message": format!("Unknown method {method}")})),
        }
    }

    /// Writes the call to the activity log, which Settings shows.
    fn note(&self, tool: &str, args: &Value, result: &Result<String, String>) {
        let mut text = format!("{} · {tool}", self.client);
        if let Some(connection) = args["connection"].as_str() {
            text += &format!(" · {connection}");
        }
        if let Some(sql) = args["sql"].as_str() {
            text += &format!(" · {}", sql.chars().take(300).collect::<String>());
        }
        if let Err(e) = result {
            text += &format!(" · failed: {e}");
        }
        if let Err(e) = log::append(&log::path("mcp"), history::now(), &text) {
            eprintln!("couldn't write the activity log: {e}");
        }
    }

    /// The open session for the `connection` argument, connecting on first use.
    fn session(&mut self, args: &Value) -> Result<&Session, String> {
        let conn = connection(args)?;
        if self.sessions.get(&conn.id).is_none_or(Session::is_closed) {
            // Keyring errors mean no saved secret; the server then says what it wants.
            let password = connections::password(&conn.id).ok().flatten();
            let ssh = connections::password(&connections::ssh_secret_id(&conn.id)).ok().flatten();
            let session = self.rt.block_on(Session::open(&conn, password, ssh))?;
            self.sessions.insert(conn.id.clone(), session);
        }
        Ok(&self.sessions[&conn.id])
    }

    fn list_tables(&mut self, args: &Value) -> Result<String, String> {
        let only = args["schema"].as_str();
        let session = self.session(args)?.clone();
        let mut out = String::new();
        for schema in self.rt.block_on(session.schema())? {
            if only.is_some_and(|s| s != schema.name) {
                continue;
            }
            for table in schema.tables {
                let kind = match table.kind {
                    TableKind::Table => "",
                    TableKind::View => " (view)",
                    TableKind::MaterializedView => " (materialized view)",
                    TableKind::ForeignTable => " (foreign table)",
                };
                out += &format!("{}.{}{kind}\n", schema.name, table.name);
                for c in table.columns {
                    let pk = if c.primary_key { " primary key" } else { "" };
                    let null = if c.nullable { "" } else { " not null" };
                    out += &format!("  {} {}{pk}{null}\n", c.name, c.data_type);
                }
            }
        }
        Ok(if out.is_empty() { "No tables.".into() } else { out })
    }

    fn run_query(&mut self, args: &Value) -> Result<String, String> {
        let guard = guard();
        if guard == Guard::Strict {
            return Err("yadbc is in strict mode: agents don't run queries. Use add_to_scratchpad; the person runs it.".into());
        }
        let sql = args["sql"].as_str().ok_or("Give the sql to run.")?.to_string();
        let max = args["max_rows"].as_u64().unwrap_or(DEFAULT_ROWS).min(MAX_ROWS);
        let session = self.session(args)?;
        if yadbc_sql::statements(&sql, session.dialect()).len() > 1 {
            return Err("Run one statement at a time.".into());
        }
        let query = if guard == Guard::Off { session.query(sql) } else { session.query_read_only(sql) };
        let (mut results, mut stopped) = (Vec::<Value>::new(), false);
        while let Ok(ev) = query.events.recv_blocking() {
            match ev {
                Event::Columns(columns) => results.push(json!({"columns": columns, "rows": []})),
                Event::Rows(chunk) => {
                    let Some(last) = results.last_mut() else { continue };
                    let cols = last["columns"].as_array().map_or(0, Vec::len);
                    let rows = last["rows"].as_array_mut().expect("rows is an array");
                    let room = (max as usize).saturating_sub(rows.len());
                    rows.extend((0..chunk.rows().min(room)).map(|r| (0..cols).map(|c| chunk.get(r, c)).collect::<Value>()));
                    if chunk.rows() > room && !stopped {
                        last["more_rows"] = json!(true);
                        query.cancel();
                        stopped = true;
                    }
                }
                Event::Done { rows, .. } => {
                    if results.is_empty() {
                        return Ok(format!("Done: {rows} rows affected."));
                    }
                    break;
                }
                // Our own stop at max_rows: the rows so far are the answer.
                Event::Canceled | Event::Error { .. } if stopped => break,
                Event::Canceled => return Err("Canceled.".into()),
                Event::Error { message, .. } if guard == Guard::Reads => {
                    return Err(format!("{message}\n(Queries here can't change anything. To change data or schema, use add_to_scratchpad: the person reviews and runs it.)"));
                }
                Event::Error { message, .. } => return Err(message),
            }
        }
        serde_json::to_string(&results).map_err(|e| e.to_string())
    }

    /// Appends SQL to the person's scratchpad: the open tab when the app is
    /// running on that connection, else the connection's latest script, and
    /// starts the app if it's closed.
    fn add_to_scratchpad(&mut self, args: &Value) -> Result<String, String> {
        let sql = args["sql"].as_str().filter(|s| !s.trim().is_empty()).ok_or("Give the sql to add.")?;
        let conn = connection(args)?;
        let text = handoff::entry(&self.client, args["title"].as_str(), sql);
        let inbox = handoff::inbox();
        if handoff::app_running(&inbox) {
            handoff::send(&inbox, &conn.id, &text)?;
            return Ok(format!("Added to the scratchpad for {} in yadbc. The person reviews and runs it.", conn.name));
        }
        let path = handoff::append_to_latest(&scripts::dir(&conn.id), &text)?;
        let opened = match handoff::app_program() {
            Some(app) => start(&app)
                .map(|()| {
                    handoff::mark_alive(&inbox);
                    "yadbc wasn't open, so it was started"
                })
                .unwrap_or_else(|e| {
                    eprintln!("couldn't start yadbc: {e}");
                    "yadbc isn't open"
                }),
            None => "yadbc isn't open",
        };
        Ok(format!(
            "{opened}. The SQL is at the end of the script {:?}, which opens when the person connects to {}; they review and run it.",
            scripts::name(&path),
            conn.name
        ))
    }
}

/// The current setting, read on each call so a change in the app applies at once.
fn guard() -> Guard {
    settings::load(&settings::default_path()).agents
}

/// The saved connection the `connection` argument names.
fn connection(args: &Value) -> Result<Connection, String> {
    let name = args["connection"].as_str().ok_or("Give a connection: one of the names list_connections returns.")?;
    let conns = connections::load(&connections::default_path())?;
    let found = conns.iter().find(|c| c.name == name).cloned();
    found.ok_or_else(|| format!("No connection named {name:?}. Saved: {}", names(&conns)))
}

/// A friendlier name for clients that introduce themselves by package name.
fn client_label(name: &str) -> String {
    match name {
        "claude-code" => "Claude Code",
        "claude-ai" => "Claude Desktop",
        "codex-mcp-client" | "codex" => "Codex",
        "cursor-vscode" | "cursor" => "Cursor",
        "opencode" => "opencode",
        other => other,
    }
    .to_string()
}

/// Starts the app on its own, so it outlives this server and the client
/// that started it.
fn start(app: &std::path::Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new(app);
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0008); // DETACHED_PROCESS
    command.spawn().map(drop)
}

fn instructions(guard: Guard) -> &'static str {
    match guard {
        Guard::Strict => {
            "Reads the databases saved in the yadbc SQL client. Start with list_connections, then list_tables. Queries don't run here: write them with add_to_scratchpad, and the person runs them in yadbc."
        }
        Guard::Reads => {
            "Reads the databases saved in the yadbc SQL client. Start with list_connections, then list_tables, then run_query, which can't change anything. For SQL that changes data or schema, use add_to_scratchpad: the person reviews and runs it in yadbc."
        }
        Guard::Off => {
            "Works with the databases saved in the yadbc SQL client. Start with list_connections, then list_tables, then run_query, which runs anything, writes included: be careful. add_to_scratchpad leaves SQL for the person to run instead."
        }
    }
}

fn names(conns: &[Connection]) -> String {
    conns.iter().map(|c| format!("{:?}", c.name)).collect::<Vec<_>>().join(", ")
}

fn list_connections() -> Result<String, String> {
    let conns = connections::load(&connections::default_path())?;
    if conns.is_empty() {
        return Ok("No saved connections. Add them in the yadbc app.".into());
    }
    Ok(conns
        .iter()
        .map(|c| match (&c.kind, c.kind.server()) {
            (_, Some(s)) => {
                let via = if s.ssh.is_some() { ", through SSH" } else { "" };
                format!("{}: {}, {}@{}:{}/{}{via}", c.name, c.kind.label(), s.user, s.host, s.port, s.database)
            }
            (Kind::Sqlite { path }, None) => format!("{}: SQLite, {path}", c.name),
            (_, None) => format!("{}: {}", c.name, c.kind.label()),
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn tools(guard: Guard) -> Value {
    let connection = json!({"type": "string", "description": "A connection's name, as list_connections gives it."});
    let mut tools = vec![
        json!({
            "name": "list_connections",
            "description": "The database connections saved in yadbc: name, kind, and where it points.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        }),
        json!({
            "name": "list_tables",
            "description": "Tables and views of a connection, with each column's type, primary key and nullability.",
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "schema": {"type": "string", "description": "Only this schema (a database, on MySQL; SQLite has \"main\")."}
            }, "required": ["connection"]},
            "annotations": {"readOnlyHint": true}
        }),
    ];
    let run = |description: &str, read_only: bool| {
        json!({
            "name": "run_query",
            "description": format!("{description} Returns JSON: a list of results, each with columns and rows (null for SQL NULL), and more_rows when cut at max_rows."),
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "sql": {"type": "string"},
                "max_rows": {"type": "integer", "description": format!("Rows to return, {DEFAULT_ROWS} by default, at most {MAX_ROWS}.")}
            }, "required": ["connection", "sql"]},
            "annotations": {"readOnlyHint": read_only, "destructiveHint": !read_only}
        })
    };
    match guard {
        Guard::Strict => {}
        Guard::Reads => tools.push(run(
            "Runs one SQL statement that can't change anything (Postgres, MySQL: in a read-only transaction, rolled back; SQLite: the file opened read-only). For changes, use add_to_scratchpad.",
            true,
        )),
        Guard::Off => tools.push(run("Runs one SQL statement, writes and schema changes included: they take effect at once.", false)),
    }
    tools.push(json!({
        "name": "add_to_scratchpad",
        "description": "Appends SQL to the person's scratchpad for this connection in the yadbc app, under a comment naming you and the title, for them to review and run; it isn't run here. Starts yadbc if it's closed.",
        "inputSchema": {"type": "object", "properties": {
            "connection": connection,
            "sql": {"type": "string"},
            "title": {"type": "string", "description": "A few words on what the SQL does."}
        }, "required": ["connection", "sql"]},
        "annotations": {"readOnlyHint": false, "destructiveHint": false}
    }));
    Value::Array(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(guard: Guard) -> Vec<String> {
        tools(guard).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn each_mode_offers_its_tools() {
        assert_eq!(names(Guard::Strict), ["list_connections", "list_tables", "add_to_scratchpad"]);
        assert_eq!(names(Guard::Reads), ["list_connections", "list_tables", "run_query", "add_to_scratchpad"]);
        let off = tools(Guard::Off);
        let run = off.as_array().unwrap().iter().find(|t| t["name"] == "run_query").unwrap();
        assert_eq!(run["annotations"]["destructiveHint"], true);
        assert_eq!(client_label("claude-code"), "Claude Code");
        assert_eq!(client_label("some-new-client"), "some-new-client");
    }
}
