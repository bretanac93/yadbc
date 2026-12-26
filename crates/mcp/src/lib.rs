//! yadbc's MCP server over stdio, for the connections saved in yadbc; run as
//! `yadbc mcp` or `yadbc-mcp`.
//!
//! What an agent may do is set per connection, or by the global setting
//! ([`access::resolve`]), and read again on every call. By default, reads run
//! in a read-only transaction that is rolled back (SQLite: the file opened
//! read-only), and SQL that changes anything goes to the app as a proposal
//! instead, for the person to approve, edit or decline. A connection closed to
//! agents is never used, and nothing here says it exists.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use serde_json::{Value, json};
use yadbc_core::Event;
use yadbc_core::Session;
use yadbc_core::access::{self, Access};
use yadbc_core::connections::{self, Confirm, Connection, Kind};
use yadbc_core::schema::TableKind;
use yadbc_core::settings::{self, Guard};
use yadbc_core::activity::{self, Entry, Outcome};
use yadbc_core::{Query, ResultSet, handoff, history, log, mask, proposals};
use yadbc_sql::{caution::caution, redact};

const DEFAULT_ROWS: u64 = 100;
const MAX_ROWS: u64 = 5000;

struct Server {
    rt: tokio::runtime::Runtime,
    /// Open sessions by connection id and database, reused between calls while
    /// agents may do as much as when each was last used (see [`reusable`]).
    sessions: HashMap<(String, Option<String>), (Connection, Access, Session)>,
    /// Who's asking, as the client introduced itself: names the activity log's
    /// entries and the scratchpad's comments.
    client: String,
    /// The connection and database this agent last used, which a call that
    /// names none keeps to: clicking another tab in the app mid-task mustn't
    /// move its queries.
    pinned: Option<Pinned>,
    /// What the current call resolved to, for its answer and the log.
    used: Option<Target>,
}

/// A saved connection as last used, on a database the app switched it to, if any.
#[derive(Clone, Debug, PartialEq)]
struct Pinned {
    connection: Connection,
    database: Option<String>,
}

/// What a call works on.
#[derive(Clone, Debug, PartialEq)]
struct Target {
    connection: Connection,
    database: Option<String>,
    /// Never [`Access::Disabled`]: those can't be chosen.
    access: Access,
}

impl Target {
    fn label(&self) -> String {
        match &self.database {
            Some(d) => format!("{}, database {d}", self.connection.name),
            None => self.connection.name.clone(),
        }
    }
}

/// Why a call failed: what the agent is told, and what the log says, which
/// leaves out anything a database wrote.
#[derive(Debug, PartialEq)]
struct Failure {
    message: String,
    logged: String,
}

impl Failure {
    /// In yadbc's own words.
    fn ours(message: String) -> Self {
        Self { logged: message.clone(), message }
    }

    fn database(message: String, code: Option<&str>) -> Self {
        Self { message, logged: activity::database_error(code) }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::ours(message.into())
    }
}

/// Answers MCP requests on stdin until it closes.
pub fn serve() {
    // One from a version that let everyone read it.
    if let Err(e) = log::make_private(&log::path("mcp")) {
        eprintln!("couldn't make the activity log private: {e}");
    }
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
                    "instructions": INSTRUCTIONS
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                // Unreadable connections: the tools that run nothing.
                let most = saved().map_or(Access::Scratchpad, |saved| most(guard(), &saved));
                Ok(json!({"tools": tools(most)}))
            }
            "tools/call" => {
                let args = &params["arguments"];
                let tool = params["name"].as_str().unwrap_or("");
                self.used = None;
                let text = match tool {
                    "list_connections" => list_connections().map_err(Failure::ours),
                    "list_tables" => self.list_tables(args),
                    "run_query" => self.run_query(args),
                    "add_to_scratchpad" => self.add_to_scratchpad(args),
                    name => Err(Failure::ours(format!("No tool named {name}."))),
                };
                self.note(tool, args, &text);
                let (text, is_error) = match text {
                    Ok(t) => (t, false),
                    Err(e) => (e.message, true),
                };
                let mut content = vec![json!({"type": "text", "text": text})];
                // Says where it ran, so neither agent nor person has to guess.
                if let (false, "list_tables" | "run_query", Some(used)) = (is_error, tool, &self.used) {
                    content.push(json!({"type": "text", "text": format!("Connection: {}", used.label())}));
                }
                Ok(json!({"content": content, "isError": is_error}))
            }
            method => Err(json!({"code": -32601, "message": format!("Unknown method {method}")})),
        }
    }

    /// Writes the call to the activity log, which Settings shows.
    fn note(&self, tool: &str, args: &Value, result: &Result<String, Failure>) {
        let entry = logged(&self.client, tool, args, self.used.as_ref(), result);
        if let Err(e) = activity::append(&log::path("mcp"), history::now(), &entry) {
            eprintln!("couldn't write the activity log: {e}");
        }
    }

    /// A session on `target` to use right away, connecting on first use. What
    /// agents may do is checked again once it's open, which can take a while;
    /// `target.access` is lowered if it went down.
    fn session(&mut self, target: &mut Target) -> Result<Session, Failure> {
        let key = (target.connection.id.clone(), target.database.clone());
        // Each turn lowers the access, so this ends.
        loop {
            let session = self.open(&key, target)?;
            let now = recheck(&target.connection, target.access);
            if now == Ok(target.access) {
                return Ok(session);
            }
            self.sessions.remove(&key);
            target.access = now.map_err(Failure::ours)?;
        }
    }

    fn open(&mut self, key: &(String, Option<String>), target: &Target) -> Result<Session, Failure> {
        let Target { connection: conn, database, access } = target;
        if self.sessions.get(key).is_none_or(|(saved, _, session)| !same_but_access(saved, conn) || session.is_closed()) {
            let failed = |message| Failure { message, logged: "Couldn't connect.".into() };
            // Keyring errors mean no saved secret; the server then says what it wants.
            let password = connections::password(&conn.id).ok().flatten();
            let ssh = connections::password(&connections::ssh_secret_id(&conn.id)).ok().flatten();
            let mut session = self.rt.block_on(Session::open(conn, password, ssh)).map_err(failed)?;
            if let Some(database) = database {
                session = self.rt.block_on(session.with_database(database)).map_err(failed)?;
            }
            self.sessions.insert(key.clone(), (conn.clone(), *access, session));
        }
        let (_, used, session) = self.sessions.get_mut(key).expect("just opened");
        *used = *access;
        Ok(session.clone())
    }

    fn list_tables(&mut self, args: &Value) -> Result<String, Failure> {
        let only = args["schema"].as_str();
        let mut target = self.target(args).map_err(Failure::ours)?;
        let session = self.session(&mut target)?;
        let mut out = String::new();
        for schema in self.rt.block_on(session.tables(only)).map_err(|e| Failure::database(e, None))? {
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

    fn run_query(&mut self, args: &Value) -> Result<String, Failure> {
        let sql = args["sql"].as_str().ok_or("Give the sql to run.")?.to_string();
        let max = args["max_rows"].as_u64().unwrap_or(DEFAULT_ROWS).min(MAX_ROWS);
        let mut target = self.target(args).map_err(Failure::ours)?;
        mask::refuse_placeholder(&sql).map_err(Failure::ours)?;
        let runs = |target: &Target| match target.access {
            Access::ReadOnly | Access::ReadWrite => Ok(target.access),
            _ => Err(Failure::ours(format!("Agents don't run queries on {}. Use add_to_scratchpad; the person decides whether to run it.", target.connection.name))),
        };
        runs(&target)?;
        if yadbc_sql::statements(&sql, target.connection.kind.dialect()).len() > 1 {
            return Err("Run one statement at a time.".into());
        }
        // Last, as it checks access again: nothing slow may come between that and the query.
        let session = self.session(&mut target)?;
        let access = runs(&target)?;
        run(&session, access, sql, max as usize).map_err(|mut e| {
            if access < Access::ReadWrite && e.message != CANCELED {
                e.message += "\n(Queries here can't change anything. To change data or schema, use add_to_scratchpad: the person reviews and runs it.)";
            }
            e
        })
    }

    /// Leaves SQL for the person to review in the app, starting it if it's closed.
    fn add_to_scratchpad(&mut self, args: &Value) -> Result<String, Failure> {
        let sql = args["sql"].as_str().map(tidy).filter(|s| !s.is_empty()).ok_or("Give the sql to add.")?;
        let target = self.target(args).map_err(Failure::ours)?;
        let note = proposal(&self.client, args["title"].as_str(), sql.clone(), &target).map_err(Failure::ours)?;
        let inbox = handoff::inbox();
        proposals::room(&inbox, &proposals::default_path(), &sql).map_err(Failure::ours)?;
        handoff::send(&inbox, &note).map_err(Failure::ours)?;
        let state = if handoff::app_running(&inbox) {
            "It's pending in yadbc under Proposals"
        } else {
            match handoff::app_program().map(|app| start(&app)) {
                Some(Ok(())) => {
                    handoff::mark_alive(&inbox);
                    "yadbc started. The SQL is pending under Proposals"
                }
                failed => {
                    if let Some(Err(e)) = failed {
                        eprintln!("couldn't start yadbc: {e}");
                    }
                    "Open yadbc to review the SQL under Proposals"
                }
            }
        };
        Ok(format!("Proposed for {}, not run. {state}. The person approves, edits or declines it, so ask them what happened.", target.label()))
    }
}

/// Whether nothing but what agents may do differs. A session, and the
/// transaction in it, outlives such a change.
fn same_but_access(a: &Connection, b: &Connection) -> bool {
    Connection { agents: b.agents, ..a.clone() } == *b
}

/// SQL as it's kept, shown and run: the editor has only `\n` line breaks.
fn tidy(sql: &str) -> String {
    sql.replace("\r\n", "\n").trim().to_string()
}

/// # Errors
/// When the SQL holds a masked value's placeholder, which approving it would write.
fn proposal(client: &str, title: Option<&str>, sql: String, target: &Target) -> Result<handoff::Note, String> {
    mask::refuse_placeholder(&sql)?;
    let title = title.map(|t| one_line(t, 200)).filter(|t| !t.is_empty());
    Ok(handoff::Note {
        connection: target.connection.id.clone(),
        database: target.database.clone(),
        text: handoff::entry(client, title.as_deref(), &sql),
        proposal: Some(handoff::Proposed {
            client: client.into(),
            title,
            sql,
            target: target.connection.clone(),
            at: history::now(),
        }),
    })
}

/// The activity log's entry for a call. SQL is only logged for a connection
/// that was found: how to tell its values apart depends on the database.
fn logged(client: &str, tool: &str, args: &Value, used: Option<&Target>, result: &Result<String, Failure>) -> Entry {
    let sql = used.zip(args["sql"].as_str()).map(|(t, sql)| redact::sql(sql, t.connection.kind.dialect()));
    // Until a connection is found, errors can list the others.
    let error = |e: &Failure| if used.is_some() { e.logged.clone() } else { "No such connection, or none given.".into() };
    let outcome = match (result, tool) {
        (Err(_), _) => Outcome::Failed,
        (Ok(_), "add_to_scratchpad") => Outcome::Proposed,
        (Ok(_), _) => Outcome::Succeeded,
    };
    Entry {
        client: client.into(),
        tool: one_line(tool, 64),
        // Not found: what the agent asked for, whether or not it exists.
        connection: used.map(|t| t.connection.name.clone()).or_else(|| args["connection"].as_str().map(|name| one_line(name, 200))),
        database: used.and_then(|t| t.connection.database(t.database.as_deref())),
        outcome,
        sql: sql.map(|sql| one_line(&sql, 300)),
        error: result.as_ref().err().map(|e| one_line(&error(e), 300)),
    }
}

/// The first `max` characters, any run of white space as one space.
fn one_line(text: &str, max: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

const CANCELED: &str = "Canceled.";

/// Runs `sql` and gives its results as JSON, each with up to `max` rows.
fn run(session: &Session, access: Access, sql: String, max: usize) -> Result<String, Failure> {
    if access < Access::ReadWrite {
        return answer(&session.query_read_only(sql), max, true);
    }
    // Canceling undoes a write, and in Postgres the transaction around a read.
    let cut = caution(Confirm::Writes, &sql, session.dialect()).is_none() && !session.transaction().may_be_open();
    answer(&session.query(sql), max, cut)
}

/// Waits for `query` and gives its results as JSON, each with up to `max` rows.
/// `cut`: cancel it at `max`, rather than let it finish and drop the rest.
fn answer(query: &Query, max: usize, cut: bool) -> Result<String, Failure> {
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
                    stopped = true;
                    if cut {
                        query.cancel();
                    }
                }
            }
            Event::Done { rows, .. } => {
                if results.is_empty() {
                    return Ok(format!("{} affected.", yadbc_core::row_count(rows)));
                }
                break;
            }
            // Our own stop at `max`: the rows so far are the answer.
            Event::Canceled | Event::Error { .. } if stopped && cut => break,
            // Its sessions have no limit.
            Event::Canceled | Event::TimedOut { .. } => return Err(CANCELED.into()),
            Event::Error { message, code, .. } => return Err(Failure::database(message, code.as_deref())),
        }
    }
    let mut results: Vec<Value> = results.iter().map(|rs| result(rs, max)).collect();
    if left_out && let Some(last) = results.last_mut() {
        last["later_results"] = json!("Left out: this result reached max_rows.");
    }
    serde_json::to_string(&results).map_err(|e| Failure::ours(e.to_string()))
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

/// Whether a session last used with one access may be used with another. Not
/// with less: the agent may have left a transaction open in it, and its writes
/// could still be committed.
fn reusable(used: Access, now: Access) -> bool {
    now > Access::Disabled && now >= used
}

/// What the agent may still do on `connection`. Opening a session can take
/// long enough for the person to change their mind.
fn recheck(connection: &Connection, access: Access) -> Result<Access, String> {
    let now = access::current(&connections::default_path(), &settings::default_path(), &connection.id);
    access::recheck(connection, access, &now).ok_or_else(|| "The connection changed or is no longer available. Name a connection from list_connections.".into())
}

/// The saved connections, read on each call. The parser's message quotes the
/// file, which can name connections closed to agents, so it goes nowhere, not
/// even to stderr, which the client reads.
fn saved() -> Result<Vec<Connection>, String> {
    connections::load(&connections::default_path()).map(|saved| saved.connections).map_err(|_| {
        let message = "Couldn't read saved connections. Open yadbc to see why.";
        eprintln!("{message}");
        message.to_string()
    })
}

/// The most agents may do on any connection. With none they can use, what a new
/// one would allow: a closed one mustn't show in which tools there are.
fn most(guard: Guard, saved: &[Connection]) -> Access {
    saved.iter().map(|c| access::resolve(guard, c)).filter(|a| *a > Access::Disabled).max().unwrap_or(guard.into())
}

impl Server {
    /// The connection a call means, its database and what the agent may do
    /// there, which later calls that name none keep to.
    fn target(&mut self, args: &Value) -> Result<Target, String> {
        let (guard, saved) = (guard(), saved()?);
        self.sessions.retain(|(id, _), (_, used, _)| saved.iter().any(|c| c.id == *id && reusable(*used, access::resolve(guard, c))));
        let open = handoff::open_in_app(&handoff::inbox());
        let target = choose(requested(args)?, self.pinned.as_ref(), guard, &saved, &open)?;
        self.pinned = Some(Pinned { connection: target.connection.clone(), database: target.database.clone() });
        self.used = Some(target.clone());
        Ok(target)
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

const JUST_CHANGED: &str = "The saved connections just changed. Try again.";
const OLD_APP: &str = "Restart yadbc to finish its update, then try again.";
const NONE_AVAILABLE: &str = "No connections are available to agents. In the yadbc app, add one or allow agents on one.";

/// Which saved connection a call means: the one it names; else the one this
/// agent last used; else the one showing in the app; else the only one open
/// there; else the only one saved. With it, the database: the pinned one, or
/// the one the app has switched it to.
///
/// Connections closed to agents are left out before any of that: the choice
/// and its errors are the same as if they weren't saved or open.
fn choose(
    asked: Option<&str>,
    pinned: Option<&Pinned>,
    guard: Guard,
    saved: &[Connection],
    open: &[handoff::Open],
) -> Result<Target, String> {
    let usable: Vec<&Connection> = saved.iter().filter(|c| access::resolve(guard, c) > Access::Disabled).collect();
    if usable.is_empty() {
        return Err(NONE_AVAILABLE.into());
    }
    let names = || usable.iter().map(|c| format!("{:?}", c.name)).collect::<Vec<_>>().join(", ");
    let target = |c: &Connection, database: Option<String>| Target { connection: c.clone(), database, access: access::resolve(guard, c) };
    let as_open = |c: &Connection| match open.iter().find(|o| o.id == c.id) {
        // An older app doesn't say what the connection pointed to when this
        // database was picked. Using the default one instead could write to
        // the wrong place.
        Some(handoff::Open { database: Some(_), target: None, .. }) => Err(OLD_APP.to_string()),
        found => Ok(target(c, found.and_then(|o| o.database.clone()))),
    };
    // The app lists a connection as it was before an edit for up to a second:
    // its database there may not be the one meant on the new server.
    let outdated = |c: &Connection| open.iter().any(|o| o.outdated(c));
    if let Some(name) = asked {
        let found = usable.iter().find(|c| c.name == name);
        let c = found.ok_or_else(|| format!("No connection named {name:?}. Available: {}", names()))?;
        return if outdated(c) { Err(JUST_CHANGED.into()) } else { as_open(c) };
    }
    if let Some(pin) = pinned {
        // Changing only what agents may do keeps the pin: it's still the same database.
        return match usable.iter().find(|c| same_but_access(&pin.connection, c)) {
            Some(c) => Ok(target(c, pin.database.clone())),
            None => Err(format!("The last connection changed or is no longer available. Name a connection from list_connections. Available: {}", names())),
        };
    }
    if usable.iter().any(|c| outdated(c)) {
        return Err(JUST_CHANGED.into());
    }
    // Open connections since deleted or closed to agents don't count.
    let open: Vec<(&Connection, bool)> = open.iter().filter_map(|o| Some((*usable.iter().find(|c| c.id == o.id)?, o.active))).collect();
    if let Some((c, _)) = open.iter().find(|(_, active)| *active) {
        return as_open(c);
    }
    match (open.as_slice(), usable.as_slice()) {
        ([(c, _)], _) | ([], [c]) => as_open(c),
        ([], _) => Err(format!("Give a connection: yadbc has none open. Available: {}", names())),
        (many, _) => {
            let open: Vec<String> = many.iter().map(|(c, _)| format!("{:?}", c.name)).collect();
            Err(format!("Give a connection: several are open in yadbc and none is showing: {}", open.join(", ")))
        }
    }
}

/// A friendlier name for clients that introduce themselves by package name. One
/// line: it goes in a comment above the client's SQL.
fn client_label(name: &str) -> String {
    match name {
        "claude-code" => "Claude Code",
        "claude-ai" => "Claude Desktop",
        "codex-mcp-client" | "codex" => "Codex",
        "cursor-vscode" | "cursor" => "Cursor",
        "opencode" => "opencode",
        other => return one_line(other, 64),
    }
    .to_string()
}

/// Starts the app on its own, so it outlives this server and the client
/// that started it.
fn start(app: &std::path::Path) -> std::io::Result<()> {
    yadbc_core::update::spawn_detached(&mut std::process::Command::new(app))
}

/// Sent once, when the client connects, so it can't say what each connection
/// allows: that differs between them and changes under a running client.
const INSTRUCTIONS: &str = "Works with the databases saved in the yadbc SQL client. Start with list_connections: it marks the connections open in yadbc and the one showing, which the other tools use when no connection is given; after that they keep to the one you last used. It also says what you may do on each. Scratchpad only: list_tables works, but queries don't run; propose them with add_to_scratchpad, and the person approves, edits or declines them in yadbc. Read only: run_query works too, and can't change anything; for SQL that changes data or schema, use add_to_scratchpad. Read and write: run_query runs anything, writes included, so be careful, and name the connection for writes.";

fn list_connections() -> Result<String, String> {
    Ok(describe(guard(), &saved()?, &handoff::open_in_app(&handoff::inbox())))
}

/// One line per connection agents can use, saying what they may do on it,
/// whether it's open in the app and whether it's the one showing: the one a
/// call without a connection uses.
fn describe(guard: Guard, saved: &[Connection], open: &[handoff::Open]) -> String {
    let lines: Vec<String> = saved
        .iter()
        .map(|c| (c, access::resolve(guard, c)))
        .filter(|(_, access)| *access > Access::Disabled)
        .map(|(c, access)| {
            let line = match (&c.kind, c.kind.server()) {
                (_, Some(s)) => {
                    let via = if s.ssh.is_some() { ", through SSH" } else { "" };
                    format!("{}: {}, {}@{}:{}/{}{via}", c.name, c.kind.label(), s.user, s.host, s.port, s.database)
                }
                (Kind::Sqlite { path }, None) => format!("{}: SQLite, {path}", c.name),
                (_, None) => format!("{}: {}", c.name, c.kind.label()),
            };
            let line = format!("{line} [{}]", access.label().to_lowercase());
            match open.iter().find(|o| o.id == c.id) {
                None => line,
                Some(o) => {
                    let on = o.database.as_ref().map_or(String::new(), |d| format!(" on database {d}"));
                    let showing = if o.active { ", showing" } else { "" };
                    format!("{line} [open in yadbc{on}{showing}]")
                }
            }
        })
        .collect();
    if lines.is_empty() { NONE_AVAILABLE.into() } else { lines.join("\n") }
}

/// The tools to offer when `most` is the most any connection allows.
fn tools(most: Access) -> Value {
    let connection = json!({"type": "string", "description": "A connection's name, as list_connections gives it. Left out: the one you last used, or at first the one showing in yadbc."});
    let mut tools = vec![
        json!({
            "name": "list_connections",
            "description": "The database connections saved in yadbc: name, kind, where it points, what you may do there, and whether it's open in the yadbc app and showing there.",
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
    match most {
        Access::Disabled | Access::Scratchpad => {}
        Access::ReadOnly => tools.push(run(
            "Runs one SQL statement that can't change anything (Postgres, MySQL: in a read-only transaction, rolled back; SQLite: the file opened read-only), on connections list_connections marks read only. For changes, use add_to_scratchpad.",
            true,
        )),
        Access::ReadWrite => tools.push(run(
            "Runs one SQL statement. On connections list_connections marks read and write, writes and schema changes take effect at once; on read only ones it can't change anything, so use add_to_scratchpad for changes.",
            false,
        )),
    }
    tools.push(json!({
        "name": "add_to_scratchpad",
        "description": "Proposes SQL to the person: it waits for review in the yadbc app, with your name and the title, and they approve, edit or decline it. It isn't run here, and you aren't told the outcome. Starts yadbc if it's closed.",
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

    fn names(most: Access) -> Vec<String> {
        tools(most).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn the_tools_fit_the_most_any_connection_allows() {
        assert_eq!(names(Access::Disabled), ["list_connections", "list_tables", "add_to_scratchpad"]);
        assert_eq!(names(Access::Scratchpad), names(Access::Disabled));
        assert_eq!(names(Access::ReadOnly), ["list_connections", "list_tables", "run_query", "add_to_scratchpad"]);
        for (most, destructive) in [(Access::ReadOnly, false), (Access::ReadWrite, true)] {
            let tools = tools(most);
            let run = tools.as_array().unwrap().iter().find(|t| t["name"] == "run_query").unwrap();
            assert_eq!(run["annotations"], json!({"readOnlyHint": !destructive, "destructiveHint": destructive}));
        }
        let (prod, mut local) = (with("prod", Some(Access::Disabled)), with("local", Some(Access::ReadWrite)));
        assert_eq!(most(Guard::Strict, &[prod.clone(), local.clone()]), Access::ReadWrite, "one writable connection is enough");
        local.read_only = true;
        assert_eq!(most(Guard::Off, &[prod.clone(), local]), Access::ReadOnly);
        assert_eq!(most(Guard::Reads, &[prod]), most(Guard::Reads, &[]), "a closed connection doesn't show");
        assert_eq!(most(Guard::Reads, &[]), Access::ReadOnly);
        assert_eq!(client_label("claude-code"), "Claude Code");
        assert_eq!(client_label("some-new-client"), "some-new-client");
    }

    fn saved(id: &str) -> Connection {
        Connection { id: id.into(), ..Connection::new(format!("{id}-prod"), Kind::Sqlite { path: format!("/{id}.db") }) }
    }

    #[test]
    fn a_write_past_max_rows_is_kept() {
        let path = std::env::temp_dir().join(format!("yadbc-mcp-write-{}.db", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let check = |session: Session| {
            let run = |sql: &str| run(&session, Access::ReadWrite, sql.into(), 1).map_err(|e| e.message);
            let numbers = "with recursive g(i) as (select 1 union all select i + 1 from g where i < 50000)";
            run("drop table if exists yadbc_kept").unwrap();
            run("create table yadbc_kept (id int, a int check (a < 50000))").unwrap();
            run(&format!("insert into yadbc_kept {numbers} select i, 0 from g")).unwrap();
            let count = |a: i32| run(&format!("select count(*) from yadbc_kept where a = {a}")).unwrap();
            assert!(run("update yadbc_kept set a = 1 returning *").unwrap().contains("more_rows"));
            assert!(count(1).contains("50000"), "{}", count(1));
            // A read too, when a transaction holds an earlier write.
            for sql in ["begin", "insert into yadbc_kept values (0, 2)", "select * from yadbc_kept", "commit"] {
                run(sql).unwrap();
            }
            assert!(count(2).contains("[\"1\"]"), "{}", count(2));
            // Failing after the rows were cut is still a failure.
            assert!(run("update yadbc_kept set a = id returning *").is_err());
            assert!(count(1).contains("50000"), "{}", count(1));
            run("drop table yadbc_kept").unwrap();
        };
        check(rt.block_on(Session::open(&Connection { kind: Kind::Sqlite { path: path.to_string_lossy().into() }, ..saved("a") }, None, None)).unwrap());
        if let Ok(url) = std::env::var("YADBC_TEST_PG") {
            check(Session::Pg(rt.block_on(yadbc_core::Pg::connect_url(&url)).unwrap()));
        }
        let _ = std::fs::remove_file(&path);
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
            run(&session, Access::ReadWrite, sql.into(), max).map(|text| serde_json::from_str::<Value>(&text).unwrap_or(json!(text)))
        };
        let setup = "create table u (id int, email text); insert into u values (1, 'ana@example.com'), (2, null)";
        assert_eq!(run("", setup, 9), Ok(json!("2 rows affected.")));
        let sql = "select id, email as x from u";
        assert_eq!(run("", sql, 9), Ok(json!([{"columns": ["id", "x"], "rows": [["1", "ana@example.com"], ["2", null]]}])));
        let hidden = json!([{"columns": ["id", "x"], "rows": [["1", "••••••"], ["2", null]], "masked": ["x"]}]);
        assert_eq!(run("u.email", sql, 9), Ok(hidden));
        assert_eq!(run("", sql, 1), Ok(json!([{"columns": ["id", "x"], "rows": [["1", "ana@example.com"]], "more_rows": true}])));
        assert_eq!(run("", "select id from u where id > 9", 9), Ok(json!([{"columns": ["id"], "rows": []}])));
        let cut = json!([{"columns": ["id"], "rows": [["1"]], "more_rows": true, "later_results": "Left out: this result reached max_rows."}]);
        assert_eq!(run("", "select id from u; select email from u", 1), Ok(cut));
        assert!(run("", "select nope from u", 9).is_err());
        let _ = std::fs::remove_file(&path);
    }

    fn with(id: &str, agents: Option<Access>) -> Connection {
        Connection { agents, ..saved(id) }
    }

    fn open(id: &str, database: Option<&str>, active: bool) -> handoff::Open {
        handoff::Open { id: id.into(), database: database.map(Into::into), active, target: Some(saved(id).fingerprint()) }
    }

    fn chosen(asked: Option<&str>, saved: &[Connection], open: &[handoff::Open]) -> Result<(String, Option<String>), String> {
        choose(asked, None, Guard::Reads, saved, open).map(|t| (t.connection.name, t.database))
    }

    #[test]
    fn a_disabled_connection_is_never_chosen_or_named() {
        let all = [with("secret", Some(Access::Disabled)), saved("billing"), saved("orders")];
        let hidden = |result: Result<Target, String>| {
            let e = result.unwrap_err();
            assert!(!e.contains("secret-prod"), "{e}");
            e
        };
        let pick = |asked, pin: Option<&Pinned>, saved: &[Connection], open: &[handoff::Open]| choose(asked, pin, Guard::Off, saved, open);
        // By name: the same answer as for one that was never saved.
        let e = hidden(pick(Some("secret-prod"), None, &all, &[]).map_err(|e| e.replace("No connection named \"secret-prod\"", "")));
        assert_eq!(e, ". Available: \"billing-prod\", \"orders-prod\"");
        // Pinned while it was still allowed.
        let pin = Pinned { connection: saved("secret"), database: None };
        hidden(pick(None, Some(&pin), &all, &[]));
        // Open or showing: the same answer as when it isn't, whatever else is open.
        for others in [vec![], vec![open("billing", None, false)], vec![open("billing", None, false), open("orders", None, false)]] {
            for active in [false, true] {
                for saved in [&all[..1], &all[..2], &all[..]] {
                    let mut with = others.clone();
                    with.push(open("secret", None, active));
                    let got = pick(None, None, saved, &with);
                    assert_eq!(got, pick(None, None, &saved[1..], &others));
                    assert!(got.map_or_else(|e| !e.contains("secret-prod"), |t| t.connection.id != "secret"));
                }
            }
        }
        // The only one saved.
        assert_eq!(hidden(pick(None, None, &all[..1], &[open("secret", None, true)])), NONE_AVAILABLE);
        assert_eq!(hidden(pick(Some("secret-prod"), None, &all[..1], &[])), NONE_AVAILABLE);
        // Beside a single other one, that one is the only choice.
        assert_eq!(pick(None, None, &all[..2], &[]).unwrap().connection.id, "billing");
        assert_eq!(pick(None, None, &all, &[open("secret", None, false), open("billing", None, false)]).unwrap().connection.id, "billing");
    }

    #[test]
    fn a_database_open_before_an_edit_is_never_used() {
        let mut all = [saved("billing"), saved("orders"), with("secret", Some(Access::Disabled))];
        let app = [open("billing", Some("archive"), true), open("secret", None, false)];
        all[2].kind = Kind::Sqlite { path: "/moved.db".into() };
        assert!(chosen(None, &all, &app).is_ok(), "a closed connection's edit doesn't show");
        all[0].kind = Kind::Sqlite { path: "/moved.db".into() };
        assert_eq!(chosen(None, &all, &app).unwrap_err(), JUST_CHANGED);
        assert_eq!(chosen(Some("billing-prod"), &all, &app).unwrap_err(), JUST_CHANGED);
        assert_eq!(chosen(Some("orders-prod"), &all, &app), Ok(("orders-prod".into(), None)));
        // The app's next list leaves it out: the connection's own database.
        assert_eq!(chosen(Some("billing-prod"), &all, &[]), Ok(("billing-prod".into(), None)));
    }

    #[test]
    fn a_database_from_an_older_app_is_refused() {
        let all = [saved("billing"), saved("orders")];
        let old = |database, active| handoff::Open { target: None, ..open("billing", database, active) };
        for active in [true, false] {
            let app = [old(Some("archive"), active)];
            assert_eq!(chosen(None, &all, &app).unwrap_err(), OLD_APP);
            assert_eq!(chosen(Some("billing-prod"), &all, &app).unwrap_err(), OLD_APP);
            assert_eq!(chosen(Some("orders-prod"), &all, &app), Ok(("orders-prod".into(), None)));
            // On its own database there's nothing to mistake.
            let app = [old(None, active)];
            assert_eq!(chosen(None, &all, &app), Ok(("billing-prod".into(), None)));
            assert_eq!(chosen(Some("billing-prod"), &all, &app), Ok(("billing-prod".into(), None)));
        }
    }

    #[test]
    fn a_session_closes_when_its_access_goes_down() {
        use Access::*;
        for (used, now, keep) in [
            (ReadWrite, ReadWrite, true),
            (ReadWrite, ReadOnly, false),
            (ReadWrite, Scratchpad, false),
            (ReadOnly, ReadWrite, true),
            (ReadOnly, Scratchpad, false),
            (Scratchpad, ReadOnly, true),
            (Scratchpad, Scratchpad, true),
            (Scratchpad, Disabled, false),
        ] {
            assert_eq!(reusable(used, now), keep, "{used:?} to {now:?}");
        }
    }

    #[test]
    fn the_log_keeps_no_values_and_does_not_say_what_exists() {
        let pg = Connection { kind: Kind::Postgres(Default::default()), ..saved("shop") };
        let target = Target { connection: pg, database: Some("archive".into()), access: Access::ReadOnly };
        let args = json!({"sql": "alter role app password 'hunter2'"});
        let failed = Err(Failure::database("ERROR: token=hunter2".into(), Some("P0001")));
        let entry = logged("Codex", "run_query", &args, Some(&target), &failed);
        assert!(!format!("{entry:?}").contains("hunter2"), "{entry:?}");
        assert_eq!((entry.connection.as_deref(), entry.database.as_deref(), entry.outcome), (Some("shop-prod"), Some("archive"), Outcome::Failed));
        assert_eq!((entry.sql.as_deref(), entry.error.as_deref()), (Some("alter role …"), Some("Database error P0001.")));
        let own = Target { connection: saved("shop"), database: None, access: Access::ReadOnly };
        assert_eq!(logged("Codex", "run_query", &args, Some(&own), &Ok("".into())).database.as_deref(), Some("shop.db"));
        assert_eq!(logged("Codex", "add_to_scratchpad", &args, Some(&target), &Ok("".into())).outcome, Outcome::Proposed);

        // Closed to agents reads the same as never saved, and neither lists the others.
        let all = [with("secret", Some(Access::Disabled)), saved("billing"), saved("orders")];
        let args = json!({"connection": "secret-prod", "sql": "select 'hunter2'"});
        let log = |saved: &[Connection]| {
            let result = choose(Some("secret-prod"), None, Guard::Reads, saved, &[]).map(|_| String::new()).map_err(Failure::ours);
            logged("Codex", "run_query", &args, None, &result)
        };
        assert_eq!(log(&all), log(&all[1..]));
        assert_eq!(log(&all).sql, None);
        assert!(!format!("{:?}", log(&all)).contains("billing"));
    }

    #[test]
    fn a_proposal_is_the_sql_alone_and_names_its_target() {
        let target = Target { connection: saved("shop"), database: None, access: Access::Scratchpad };
        let sent = proposal(&client_label("x\ndrop table t; --"), Some(" Fix\nit "), tidy(" update t\r\nset a = 1; "), &target).unwrap();
        assert!(proposal("x", None, format!("update t set email = '{}'", mask::PLACEHOLDER), &target).is_err());
        let long = proposal("x", Some(&"t".repeat(1_000_000)), "select 1".into(), &target).unwrap();
        assert!(long.text.len() < 1000, "the note is as short as the title kept");
        assert_eq!(sent.text, "-- x drop table t; --: Fix it\nupdate t\nset a = 1;\n", "nothing gets out of the comment");
        let p = sent.proposal.unwrap();
        assert_eq!((p.sql.as_str(), p.title.as_deref()), ("update t\nset a = 1;", Some("Fix it")));
        assert_eq!(p.target, target.connection);
    }

    #[test]
    fn a_pin_survives_an_access_change_and_follows_it() {
        let pin = Pinned { connection: saved("billing"), database: Some("archive".into()) };
        for access in [Access::Scratchpad, Access::ReadOnly, Access::ReadWrite] {
            let got = choose(None, Some(&pin), Guard::Reads, &[with("billing", Some(access)), saved("orders")], &[]).unwrap();
            assert_eq!((got.connection.id.as_str(), got.database.as_deref(), got.access), ("billing", Some("archive"), access));
        }
    }

    #[test]
    fn without_a_name_it_keeps_to_the_last_one_used() {
        let all = [saved("billing"), saved("orders")];
        let pin = Pinned { connection: saved("billing"), database: Some("archive".into()) };
        // The person clicked over to orders since: the agent stays put.
        let app = [open("billing", None, false), open("orders", None, true)];
        let got = choose(None, Some(&pin), Guard::Reads, &all, &app).map(|t| (t.connection.name, t.database));
        assert_eq!(got, Ok(("billing-prod".into(), Some("archive".into()))));
        // Naming one still wins.
        let got = choose(Some("orders-prod"), Some(&pin), Guard::Reads, &all, &app).map(|t| (t.connection.name, t.database));
        assert_eq!(got, Ok(("orders-prod".into(), None)));
        assert!(choose(None, Some(&pin), Guard::Reads, &all[1..], &app).is_err());
        let mut edited = all.clone();
        edited[0].kind = Kind::Sqlite { path: "/other.db".into() };
        assert!(choose(None, Some(&pin), Guard::Reads, &edited, &app).is_err());
        assert_eq!(choose(Some("orders-prod"), Some(&pin), Guard::Reads, &all[1..], &app).unwrap().connection, all[1]);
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
        assert!(chosen(None, &[], &[]).unwrap_err().contains("No connections are available"));
        // Open but deleted since: not a choice.
        assert!(chosen(None, &all, &[open("gone", None, true), open("billing", None, false)]).is_ok_and(|(n, _)| n == "billing-prod"));
    }

    #[test]
    fn the_list_marks_what_is_open_and_showing() {
        let all = [saved("billing"), with("orders", Some(Access::ReadWrite)), with("secret", Some(Access::Disabled))];
        let text = describe(Guard::Reads, &all, &[open("billing", Some("archive"), false), open("orders", None, true), open("secret", None, false)]);
        assert_eq!(
            text,
            "billing-prod: SQLite, /billing.db [read only] [open in yadbc on database archive]\norders-prod: SQLite, /orders.db [read and write] [open in yadbc, showing]"
        );
        assert_eq!(describe(Guard::Reads, &all[2..], &[]), describe(Guard::Reads, &[], &[]), "all disabled reads as none saved");
    }
}
