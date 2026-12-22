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
use yadbc_core::{Query, ResultSet, handoff, history, log, mask, scripts};

const DEFAULT_ROWS: u64 = 100;
const MAX_ROWS: u64 = 5000;

struct Server {
    rt: tokio::runtime::Runtime,
    /// Open sessions by connection id and database, reused between calls.
    sessions: HashMap<(String, Option<String>), (Connection, Session)>,
    /// Who's asking, as the client introduced itself: names the activity log's
    /// entries and the scratchpad's comments.
    client: String,
    /// The connection and database this agent last used, which a call that
    /// names none keeps to: clicking another tab in the app mid-task mustn't
    /// move its queries.
    pinned: Option<Pinned>,
    /// The connection the current call resolved to, for its answer and the log.
    used: Option<String>,
}

/// A saved connection as last used, on a database the app switched it to, if any.
#[derive(Clone, Debug, PartialEq)]
struct Pinned {
    connection: Connection,
    database: Option<String>,
}

/// Answers MCP requests on stdin until it closes.
pub fn serve() {
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");
    let mut server = Server { rt, sessions: HashMap::new(), client: "An agent".into(), pinned: None, used: None };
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
                self.used = None;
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
                let mut content = vec![json!({"type": "text", "text": text})];
                // Says where it ran, so neither agent nor person has to guess.
                if let (false, "list_tables" | "run_query", Some(used)) = (is_error, tool, &self.used) {
                    content.push(json!({"type": "text", "text": format!("Connection: {used}")}));
                }
                Ok(json!({"content": content, "isError": is_error}))
            }
            method => Err(json!({"code": -32601, "message": format!("Unknown method {method}")})),
        }
    }

    /// Writes the call to the activity log, which Settings shows.
    fn note(&self, tool: &str, args: &Value, result: &Result<String, String>) {
        let mut text = format!("{} · {tool}", self.client);
        if let Some(connection) = self.used.as_deref().or(args["connection"].as_str()) {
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

    /// The open session for the connection the call means (see [`choose`]),
    /// on the database the app has it on, connecting on first use.
    fn session(&mut self, args: &Value) -> Result<&Session, String> {
        let (conn, database) = self.connection(args)?;
        let key = (conn.id.clone(), database.clone());
        if self.sessions.get(&key).is_none_or(|(saved, session)| saved != &conn || session.is_closed()) {
            // Keyring errors mean no saved secret; the server then says what it wants.
            let password = connections::password(&conn.id).ok().flatten();
            let ssh = connections::password(&connections::ssh_secret_id(&conn.id)).ok().flatten();
            let mut session = self.rt.block_on(Session::open(&conn, password, ssh))?;
            if let Some(database) = &database {
                session = self.rt.block_on(session.with_database(database))?;
            }
            self.sessions.insert(key.clone(), (conn, session));
        }
        Ok(&self.sessions[&key].1)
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
        mask::refuse_placeholder(&sql)?;
        let max = args["max_rows"].as_u64().unwrap_or(DEFAULT_ROWS).min(MAX_ROWS);
        let session = self.session(args)?;
        if yadbc_sql::statements(&sql, session.dialect()).len() > 1 {
            return Err("Run one statement at a time.".into());
        }
        let query = if guard == Guard::Off { session.query(sql) } else { session.query_read_only(sql) };
        answer(&query, max as usize).map_err(|e| match guard {
            Guard::Reads if e != CANCELED => {
                format!("{e}\n(Queries here can't change anything. To change data or schema, use add_to_scratchpad: the person reviews and runs it.)")
            }
            _ => e,
        })
    }

    /// Appends SQL to the person's scratchpad: the open tab when the app is
    /// running on that connection, else the connection's latest script, and
    /// starts the app if it's closed.
    fn add_to_scratchpad(&mut self, args: &Value) -> Result<String, String> {
        let sql = args["sql"].as_str().filter(|s| !s.trim().is_empty()).ok_or("Give the sql to add.")?;
        mask::refuse_placeholder(sql)?;
        let (conn, database) = self.connection(args)?;
        let text = handoff::entry(&self.client, args["title"].as_str(), sql);
        let inbox = handoff::inbox();
        let open = handoff::open_in_app(&inbox);
        let current = open.iter().find(|o| o.id == conn.id);
        if !handoff::matches_database(database.as_deref(), current) {
            return Err(format!("The database for {} changed. Switch back to the intended database or name the connection to use its current database.", conn.name));
        }
        if current.is_some() || handoff::app_running(&inbox) {
            handoff::send(&inbox, &conn.id, database.as_deref(), &text)?;
            return Ok(format!("Queued for the scratchpad for {} in yadbc. The person reviews and runs it.", conn.name));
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

const CANCELED: &str = "Canceled.";

/// Waits for `query` and gives its results as JSON, each with up to `max` rows.
fn answer(query: &Query, max: usize) -> Result<String, String> {
    let (mut results, mut stopped) = (Vec::<ResultSet>::new(), false);
    let mut left_out = false;
    while let Ok(ev) = query.events.recv_blocking() {
        match ev {
            // Already on its way when we stopped.
            Event::Columns(_) if stopped => left_out = true,
            Event::Columns(rs) => results.push(rs),
            Event::Rows(chunk) => {
                let Some(last) = results.last_mut() else { continue };
                if !stopped {
                    last.append(chunk);
                }
                if last.rows() > max && !stopped {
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
            // Our own stop at `max`: the rows so far are the answer.
            Event::Canceled | Event::Error { .. } if stopped => break,
            Event::Canceled => return Err(CANCELED.into()),
            Event::Error { message, .. } => return Err(message),
        }
    }
    let mut results: Vec<Value> = results.iter().map(|rs| result(rs, max)).collect();
    if left_out && let Some(last) = results.last_mut() {
        last["later_results"] = json!("Left out: this result reached max_rows.");
    }
    serde_json::to_string(&results).map_err(|e| e.to_string())
}

/// A result as the agent sees it; `masked` names the columns whose values are hidden.
fn result(rs: &ResultSet, max: usize) -> Value {
    let columns = 0..rs.columns.len();
    let rows: Vec<Vec<Option<&str>>> = (0..rs.rows().min(max)).map(|r| columns.clone().map(|c| rs.shown(r, c)).collect()).collect();
    let mut result = json!({"columns": rs.columns, "rows": rows});
    let hidden: Vec<&String> = columns.filter(|&c| rs.is_masked(c)).map(|c| &rs.columns[c]).collect();
    if !hidden.is_empty() {
        result["masked"] = json!(hidden);
    }
    if rs.rows() > max {
        result["more_rows"] = json!(true);
    }
    result
}

/// The current setting, read on each call so a change in the app applies at once.
fn guard() -> Guard {
    settings::load(&settings::default_path()).agents
}

impl Server {
    /// The connection a call means and its database, which later calls
    /// that name none keep to.
    fn connection(&mut self, args: &Value) -> Result<(Connection, Option<String>), String> {
        let saved = connections::load(&connections::default_path())?.connections;
        let open = handoff::open_in_app(&handoff::inbox());
        let (conn, database) = choose(requested(args)?, self.pinned.as_ref(), &saved, &open)?;
        self.pinned = Some(Pinned { connection: conn.clone(), database: database.clone() });
        self.used = Some(match &database {
            Some(d) => format!("{}, database {d}", conn.name),
            None => conn.name.clone(),
        });
        Ok((conn, database))
    }
}

/// Only an omitted name may use the default target.
fn requested(args: &Value) -> Result<Option<&str>, String> {
    match args.get("connection") {
        None => Ok(None),
        Some(Value::String(name)) if !name.trim().is_empty() => Ok(Some(name)),
        Some(_) => Err("Give a non-empty connection name from list_connections.".into()),
    }
}

/// Which saved connection a call means: the one it names; else the one this
/// agent last used; else the one showing in the app; else the only one open
/// there; else the only one saved. With it, the database: the pinned one, or
/// the one the app has switched it to.
fn choose(
    asked: Option<&str>,
    pinned: Option<&Pinned>,
    saved: &[Connection],
    open: &[handoff::Open],
) -> Result<(Connection, Option<String>), String> {
    // Open connections since deleted from the saved list don't count.
    let open: Vec<(&Connection, &handoff::Open)> = open.iter().filter_map(|o| Some((saved.iter().find(|c| c.id == o.id)?, o))).collect();
    let with_database = |c: &Connection| (c.clone(), open.iter().find(|(s, _)| s.id == c.id).and_then(|(_, o)| o.database.clone()));
    if let Some(name) = asked {
        let found = saved.iter().find(|c| c.name == name);
        return found.map(with_database).ok_or_else(|| format!("No connection named {name:?}. Saved: {}", names(saved)));
    }
    if let Some(pin) = pinned {
        if !saved.contains(&pin.connection) {
            return Err(format!("The last connection changed or was deleted. Name a connection from list_connections. Saved: {}", names(saved)));
        }
        return Ok((pin.connection.clone(), pin.database.clone()));
    }
    if let Some((c, _)) = open.iter().find(|(_, o)| o.active) {
        return Ok(with_database(c));
    }
    match (open.as_slice(), saved) {
        ([(c, _)], _) => Ok(with_database(c)),
        ([], [c]) => Ok(with_database(c)),
        ([], []) => Err("No saved connections. Add them in the yadbc app.".into()),
        ([], _) => Err(format!("Give a connection: yadbc has none open. Saved: {}", names(saved))),
        (many, _) => {
            let open: Vec<String> = many.iter().map(|(c, _)| format!("{:?}", c.name)).collect();
            Err(format!("Give a connection: several are open in yadbc and none is showing: {}", open.join(", ")))
        }
    }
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
    yadbc_core::update::spawn_detached(&mut std::process::Command::new(app))
}

fn instructions(guard: Guard) -> &'static str {
    match guard {
        Guard::Strict => {
            "Reads the databases saved in the yadbc SQL client. Start with list_connections: it marks the connections open in yadbc and the one showing, which the other tools use when no connection is given; after that they keep to the one you last used. Then list_tables. Queries don't run here: write them with add_to_scratchpad, and the person runs them in yadbc."
        }
        Guard::Reads => {
            "Reads the databases saved in the yadbc SQL client. Start with list_connections: it marks the connections open in yadbc and the one showing, which the other tools use when no connection is given; after that they keep to the one you last used. Then list_tables, then run_query, which can't change anything. For SQL that changes data or schema, use add_to_scratchpad: the person reviews and runs it in yadbc."
        }
        Guard::Off => {
            "Works with the databases saved in the yadbc SQL client. Start with list_connections: it marks the connections open in yadbc and the one showing, which the other tools use when no connection is given; after that they keep to the one you last used. Then list_tables, then run_query, which runs anything, writes included: be careful, and name the connection for writes. add_to_scratchpad leaves SQL for the person to run instead."
        }
    }
}

fn names(conns: &[Connection]) -> String {
    conns.iter().map(|c| format!("{:?}", c.name)).collect::<Vec<_>>().join(", ")
}

fn list_connections() -> Result<String, String> {
    let conns = connections::load(&connections::default_path())?.connections;
    Ok(describe(&conns, &handoff::open_in_app(&handoff::inbox())))
}

/// One line per saved connection, saying which are open in the app and
/// which one is showing: the one a call without a connection uses.
fn describe(conns: &[Connection], open: &[handoff::Open]) -> String {
    if conns.is_empty() {
        return "No saved connections. Add them in the yadbc app.".into();
    }
    conns
        .iter()
        .map(|c| {
            let line = match (&c.kind, c.kind.server()) {
                (_, Some(s)) => {
                    let via = if s.ssh.is_some() { ", through SSH" } else { "" };
                    format!("{}: {}, {}@{}:{}/{}{via}", c.name, c.kind.label(), s.user, s.host, s.port, s.database)
                }
                (Kind::Sqlite { path }, None) => format!("{}: SQLite, {path}", c.name),
                (_, None) => format!("{}: {}", c.name, c.kind.label()),
            };
            match open.iter().find(|o| o.id == c.id) {
                None => line,
                Some(o) => {
                    let on = o.database.as_ref().map_or(String::new(), |d| format!(" on database {d}"));
                    let showing = if o.active { ", showing" } else { "" };
                    format!("{line} [open in yadbc{on}{showing}]")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tools(guard: Guard) -> Value {
    let connection = json!({"type": "string", "description": "A connection's name, as list_connections gives it. Left out: the one you last used, or at first the one showing in yadbc."});
    let mut tools = vec![
        json!({
            "name": "list_connections",
            "description": "The database connections saved in yadbc: name, kind, where it points, and whether it's open in the yadbc app and showing there.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        }),
        json!({
            "name": "list_tables",
            "description": "Tables and views of a connection, with each column's type, primary key and nullability.",
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "schema": {"type": "string", "description": "Only this schema (a database, on MySQL; SQLite has \"main\")."}
            }},
            "annotations": {"readOnlyHint": true}
        }),
    ];
    let run = |description: &str, read_only: bool| {
        json!({
            "name": "run_query",
            "description": format!("{description} Returns JSON: a list of results, each with columns and rows (null for SQL NULL), more_rows when cut at max_rows, later_results when results after it were left out, and masked: the columns whose values the person hid, given as {}.", mask::PLACEHOLDER),
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "sql": {"type": "string"},
                "max_rows": {"type": "integer", "description": format!("Rows to return, {DEFAULT_ROWS} by default, at most {MAX_ROWS}.")}
            }, "required": ["sql"]},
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
        }, "required": ["sql"]},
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

    fn saved(id: &str) -> Connection {
        Connection { id: id.into(), name: format!("{id}-prod"), color: None, read_only: false, group: None, masks: vec![], kind: Kind::Sqlite { path: format!("/{id}.db") } }
    }

    #[test]
    fn the_agent_gets_every_value_but_the_masked_ones() {
        let path = std::env::temp_dir().join(format!("yadbc-mcp-{}.db", std::process::id()));
        // An empty file is an empty SQLite database.
        std::fs::write(&path, "").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut conn = Connection { kind: Kind::Sqlite { path: path.to_string_lossy().into() }, ..saved("a") };
        let mut run = |masks: &str, sql: &str, max| {
            conn.masks = mask::parse(masks).unwrap();
            let session = rt.block_on(Session::open(&conn, None, None)).unwrap();
            answer(&session.query(sql.into()), max).map(|text| serde_json::from_str::<Value>(&text).unwrap_or(json!(text)))
        };
        let setup = "create table u (id int, email text); insert into u values (1, 'ana@example.com'), (2, null)";
        assert_eq!(run("", setup, 9), Ok(json!("Done: 2 rows affected.")));
        let sql = "select id, email as x from u";
        assert_eq!(run("", sql, 9), Ok(json!([{"columns": ["id", "x"], "rows": [["1", "ana@example.com"], ["2", null]]}])));
        let hidden = json!([{"columns": ["id", "x"], "rows": [["1", "••••••"], ["2", null]], "masked": ["x"]}]);
        assert_eq!(run("u.email", sql, 9), Ok(hidden));
        assert_eq!(run("", sql, 1), Ok(json!([{"columns": ["id", "x"], "rows": [["1", "ana@example.com"]], "more_rows": true}])));
        assert_eq!(run("", "select id from u where id > 9", 9), Ok(json!([{"columns": ["id"], "rows": []}])));
        let cut = json!([{"columns": ["id"], "rows": [["1"]], "more_rows": true, "later_results": "Left out: this result reached max_rows."}]);
        assert_eq!(run("", "select id from u; select email from u", 1), Ok(cut));
        assert!(run("", "select nope from u", 9).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    fn open(id: &str, database: Option<&str>, active: bool) -> handoff::Open {
        handoff::Open { id: id.into(), database: database.map(Into::into), active }
    }

    fn chosen(asked: Option<&str>, saved: &[Connection], open: &[handoff::Open]) -> Result<(String, Option<String>), String> {
        choose(asked, None, saved, open).map(|(c, d)| (c.name, d))
    }

    #[test]
    fn without_a_name_it_keeps_to_the_last_one_used() {
        let all = [saved("billing"), saved("orders")];
        let pin = Pinned { connection: saved("billing"), database: Some("archive".into()) };
        // The person clicked over to orders since: the agent stays put.
        let app = [open("billing", None, false), open("orders", None, true)];
        let got = choose(None, Some(&pin), &all, &app).map(|(c, d)| (c.name, d));
        assert_eq!(got, Ok(("billing-prod".into(), Some("archive".into()))));
        // Naming one still wins.
        let got = choose(Some("orders-prod"), Some(&pin), &all, &app).map(|(c, d)| (c.name, d));
        assert_eq!(got, Ok(("orders-prod".into(), None)));
        assert!(choose(None, Some(&pin), &all[1..], &app).is_err());
        let mut edited = all.clone();
        edited[0].kind = Kind::Sqlite { path: "/other.db".into() };
        assert!(choose(None, Some(&pin), &edited, &app).is_err());
        assert_eq!(choose(Some("orders-prod"), Some(&pin), &all[1..], &app).unwrap().0, all[1]);
    }

    #[test]
    fn only_a_missing_name_can_default() {
        assert_eq!(requested(&json!({})), Ok(None));
        assert_eq!(requested(&json!({"connection": "orders"})), Ok(Some("orders")));
        for bad in [json!(42), json!(null), json!(" "), json!([]), json!(false)] {
            assert!(requested(&json!({"connection": bad})).is_err());
        }
    }

    #[test]
    fn a_named_connection_wins_on_the_database_the_app_has_it_on() {
        let all = [saved("billing"), saved("orders")];
        let app = [open("billing", None, true), open("orders", Some("analytics"), false)];
        assert_eq!(chosen(Some("orders-prod"), &all, &app), Ok(("orders-prod".into(), Some("analytics".into()))));
        assert_eq!(chosen(Some("billing-prod"), &all, &[]), Ok(("billing-prod".into(), None)));
        assert!(chosen(Some("nope"), &all, &app).unwrap_err().contains("\"billing-prod\", \"orders-prod\""));
    }

    #[test]
    fn without_a_name_the_one_showing_then_the_only_one() {
        let all = [saved("billing"), saved("orders"), saved("scratch")];
        let showing = [open("billing", None, false), open("orders", None, true)];
        assert_eq!(chosen(None, &all, &showing), Ok(("orders-prod".into(), None)));
        assert_eq!(chosen(None, &all, &[open("scratch", None, false)]), Ok(("scratch-prod".into(), None)), "the only one open");
        assert_eq!(chosen(None, &all[..1], &[]), Ok(("billing-prod".into(), None)), "the only one saved");
    }

    #[test]
    fn without_a_name_and_no_clear_choice_it_asks() {
        let all = [saved("billing"), saved("orders")];
        let picking = [open("billing", None, false), open("orders", None, false)];
        let e = chosen(None, &all, &picking).unwrap_err();
        assert!(e.contains("several are open") && e.contains("\"orders-prod\""), "{e}");
        assert!(chosen(None, &all, &[]).unwrap_err().contains("none open"));
        assert!(chosen(None, &[], &[]).unwrap_err().contains("No saved connections"));
        // Open but deleted since: not a choice.
        assert!(chosen(None, &all, &[open("gone", None, true), open("billing", None, false)]).is_ok_and(|(n, _)| n == "billing-prod"));
    }

    #[test]
    fn the_list_marks_what_is_open_and_showing() {
        let all = [saved("billing"), saved("orders")];
        let text = describe(&all, &[open("billing", Some("archive"), false), open("orders", None, true)]);
        assert_eq!(
            text,
            "billing-prod: SQLite, /billing.db [open in yadbc on database archive]\norders-prod: SQLite, /orders.db [open in yadbc, showing]"
        );
    }
}
