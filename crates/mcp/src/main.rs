//! `yadbc-mcp`: an MCP server over stdio for the connections saved in yadbc.
//! Read-only: Postgres and MySQL run one statement in a read-only transaction
//! that is rolled back, SQLite files are opened read-only.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use serde_json::{Value, json};
use yadbc_core::Event;
use yadbc_core::Session;
use yadbc_core::connections::{self, Connection, Kind};
use yadbc_core::schema::TableKind;

const DEFAULT_ROWS: u64 = 100;
const MAX_ROWS: u64 = 5000;

struct Server {
    rt: tokio::runtime::Runtime,
    /// Open sessions by connection id, reused between calls.
    sessions: HashMap<String, Session>,
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");
    let mut server = Server { rt, sessions: HashMap::new() };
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
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "yadbc", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Reads the databases saved in the yadbc SQL client. Start with list_connections, then list_tables, then run_query. Queries can't change anything."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => {
                let args = &params["arguments"];
                let text = match params["name"].as_str().unwrap_or("") {
                    "list_connections" => list_connections(),
                    "list_tables" => self.list_tables(args),
                    "run_query" => self.run_query(args),
                    name => Err(format!("No tool named {name}.")),
                };
                let (text, is_error) = match text {
                    Ok(t) => (t, false),
                    Err(e) => (e, true),
                };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
            }
            method => Err(json!({"code": -32601, "message": format!("Unknown method {method}")})),
        }
    }

    /// The open session for the `connection` argument, connecting on first use.
    fn session(&mut self, args: &Value) -> Result<&Session, String> {
        let name = args["connection"].as_str().ok_or("Give a connection: one of the names list_connections returns.")?;
        let conns = connections::load(&connections::default_path())?;
        let conn = conns
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| format!("No connection named {name:?}. Saved: {}", names(&conns)))?;
        if self.sessions.get(&conn.id).is_none_or(Session::is_closed) {
            // Keyring errors mean no saved secret; the server then says what it wants.
            let password = connections::password(&conn.id).ok().flatten();
            let ssh = connections::password(&connections::ssh_secret_id(&conn.id)).ok().flatten();
            let session = self.rt.block_on(Session::open(conn, password, ssh))?;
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
        let sql = args["sql"].as_str().ok_or("Give the sql to run.")?.to_string();
        let max = args["max_rows"].as_u64().unwrap_or(DEFAULT_ROWS).min(MAX_ROWS);
        let session = self.session(args)?;
        if yadbc_sql::statements(&sql, session.dialect()).len() > 1 {
            return Err("Run one statement at a time.".into());
        }
        let query = session.query_read_only(sql);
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
                Event::Error { message, .. } => return Err(message),
            }
        }
        serde_json::to_string(&results).map_err(|e| e.to_string())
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

fn tools() -> Value {
    let connection = json!({"type": "string", "description": "A connection's name, as list_connections gives it."});
    json!([
        {
            "name": "list_connections",
            "description": "The database connections saved in yadbc: name, kind, and where it points.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "list_tables",
            "description": "Tables and views of a connection, with each column's type, primary key and nullability.",
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "schema": {"type": "string", "description": "Only this schema (a database, on MySQL; SQLite has \"main\")."}
            }, "required": ["connection"]},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "run_query",
            "description": "Runs one SQL statement that can't change anything (Postgres, MySQL: in a read-only transaction, rolled back; SQLite: the file opened read-only). Returns JSON: a list of results, each with columns and rows (null for SQL NULL), and more_rows when cut at max_rows.",
            "inputSchema": {"type": "object", "properties": {
                "connection": connection,
                "sql": {"type": "string"},
                "max_rows": {"type": "integer", "description": format!("Rows to return, {DEFAULT_ROWS} by default, at most {MAX_ROWS}.")}
            }, "required": ["connection", "sql"]},
            "annotations": {"readOnlyHint": true}
        }
    ])
}
