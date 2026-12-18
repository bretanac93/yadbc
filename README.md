# yadbc

A native SQL client (PostgreSQL, MySQL, SQLite) in Rust with GPUI.

```sh
cargo run --release                                          # saved connections screen
cargo run --release -- synth 1000000 30                      # benchmark: generated rows
cargo run --release -- pg 'postgres://user:pw@host/db' 'select ...'
cargo run --release -- sqlite ./file.db 'select ...'
```

Or with Nix (Linux x86_64/aarch64; the first run builds from source):

```sh
nix run github:bretanac93/yadbc                                    # the app
nix run github:bretanac93/yadbc#yadbc-mcp                          # the MCP server
nix build github:bretanac93/yadbc                                  # just installable binaries in ./result/bin
```

`nix develop` gives the nightly Rust toolchain (GPUI needs nightly) plus the native libraries the build links against.

In the editor: Ctrl+Enter runs the selection or the statement under the cursor, Ctrl+Shift+Enter runs everything (each statement that returns rows gets its own "Result N" tab above the grid), Esc cancels a running query. Errors underline the spot in the editor when the database reports one. A query loads its first 50,000 rows, then waits for Load more or Load all; the rest stays on the server until then. Format (Ctrl+Shift+F) lays out the selection, or all the SQL, one clause per line; Undo takes it back, and functions and other dollar-quoted bodies are left as written. Ctrl+Space opens autocomplete, which also pops up as you type; Up/Down or Ctrl+P/Ctrl+N move through it. It offers keywords and the loaded tables and columns, the statement's own tables first. `alias.` lists that table's columns (aliases, `schema.table` and `with` names are read with a tree-sitter SQL parse of the statement; a table without a schema is looked up along the connection's search_path).
In the editor: Ctrl+Enter runs the selection or the statement under the cursor, Ctrl+Shift+Enter runs everything (each statement that returns rows gets its own "Result N" tab above the grid), Esc cancels a running query. Errors underline the spot in the editor when the database reports one. A query loads its first 50,000 rows, then waits for Load more or Load all; the rest stays on the server until then. A browsed table's Structure view lists its columns (type, null, default, comment), constraints, indexes and triggers; its SQL view shows the statements that create them, to copy or open in a new tab. As you type, the statement under the cursor is checked by the database itself (prepared, never run, on a connection of its own) once typing pauses, and what it finds wrong is underlined: unknown tables and columns, type errors, syntax. DDL, statements with `:name` parameters, and objects the script creates before running are left for the run. Explain (Ctrl+Shift+E) shows how the database runs the selection or the statement under the cursor: the plan as a tree, each step with its own time, a bar for its share of the run, and its rows against the planner's estimate (flagged when 10× off). On Postgres it runs the statement to measure it (EXPLAIN ANALYZE) and rolls back, so a write leaves nothing behind. MySQL measures queries the same way, in a transaction that is rolled back; for an update or delete, which its EXPLAIN ANALYZE can't measure, it shows the plan's estimates. SQLite shows the plan's steps without timings. Format (Ctrl+Shift+F) lays out the selection, or all the SQL, one clause per line; Undo takes it back, and functions and other dollar-quoted bodies are left as written. Ctrl+Space opens autocomplete, which also pops up as you type; Up/Down or Ctrl+P/Ctrl+N move through it. It knows the statement's tables: after `alias.` it lists that table's columns with their types (and primary key / not null), and that works for CTEs and `from (select …) s` subqueries too, from their select lists. Resting the mouse on a table or column shows what it is: a table's columns and foreign keys, or a column's type, whether it can be null, its table, and what it references. It offers keywords and the loaded tables and columns, the statement's own tables first. `alias.` lists that table's columns (aliases, `schema.table` and `with` names are read with a tree-sitter SQL parse of the statement; a table without a schema is looked up along the connection's search_path).

The **Vim** button above the editor turns on vim keys (saved for next time; the mode shows next to it, and normal mode has a block cursor): normal, insert, visual and visual line modes, counts, `h j k l w b e 0 ^ $ gg G f t`, `d c y` with motions and `iw aw i" i' i(` text objects, `dd cc yy x D C s S p P J r o O u Ctrl+R`, `.` to repeat the last change, and `/ ? n N` search (ignoring case unless the pattern has a capital). Shortcuts with Ctrl (run, copy, autocomplete) keep working in every mode; Ctrl+Enter in visual mode runs the selection. Not there: named registers, marks, macros, `:` commands.

Double-clicking a table in the sidebar browses it 1,000 rows a page: a filter bar takes a WHERE condition, header clicks sort on the server, and the generated SQL shows in the editor. The sort and the widths of columns you resize are remembered per table, for saved connections. Each query or table opens in its own tab, with its own connection, so a slow query in one tab doesn't hold up the others (Ctrl+T new tab, Ctrl+W or middle click closes, Ctrl+Tab / Ctrl+Shift+Tab to switch). Opening a table that's already in a tab switches to it. Under each table the sidebar also lists its indexes, foreign keys and triggers, and under each schema its functions and procedures (not those of extensions), each group only when there is something in it; double-clicking one opens its definition in a new tab.

Each query tab is a scratch file, `~/.local/share/yadbc/scripts/<connection>/Script-N.sql`, written half a second after typing stops; there is nothing to save. Reconnecting reopens the scripts that had tabs. The sidebar's Scripts view lists them to open, rename or delete; closing a tab keeps its script unless it's empty.

Query parameters: write `:name` in SQL (`where category = :category`) and an input for each appears above the results when it runs. Values are kept per connection and shared by its tabs; Enter in one reruns. A value goes in as quoted text unless it's a number, `true`/`false`/`null`, already in quotes, or an expression in parentheses (`(now() - interval '1 day')`). `::casts` and anything in strings or comments are left alone. History records the SQL with the values filled in.

Export CSV (below the grid) writes the rows in the grid to a file you pick: a header row, RFC 4180 quoting, NULL as an empty field and an empty string as `""`. It writes in the background and never reruns the query; for a paused result, Load all first to get every row. Import CSV (on a browsed table) reads such a file back: the header names the columns, the rows go in as one transaction (all or none), and the table reloads.

PostgreSQL and MySQL connections can go through an SSH tunnel (Connection: Through SSH). Host and port are then as the SSH server sees the database, often `localhost`. Login tries the key file if one is set, otherwise the SSH agent and `~/.ssh/id_*`, then the password; the passphrase or password is kept in the keyring. The server's key is checked against `~/.ssh/known_hosts`. An unknown server is refused with its key's fingerprint and a "Trust this host key" button that adds that key (like answering yes to `ssh`); a changed key is always refused. Every connection the session opens, cancel requests included, goes through the tunnel.

Signing in to PostgreSQL:
- **Password**, kept in the OS keyring. Left empty, it's looked up in `~/.pgpass` (or `$PGPASSFILE`) as libpq does, and the file is ignored if others can read it.
- **A command's output**, run at every connect (new tabs too, since tokens expire), with nothing stored. Use it for AWS RDS IAM (`aws rds generate-db-auth-token --hostname … --port 5432 --username …`), Cloud SQL IAM (`gcloud sql generate-login-token`), Azure AD (`az account get-access-token --resource-type oss-rdbms --query accessToken -o tsv`) or a password manager (`op read …`, `pass show …`). Cloud tokens need TLS set to Require.
- **Client certificate** (`sslcert`/`sslkey`): PEM files, an unencrypted key, for servers whose `pg_hba.conf` says `cert` or `clientcert=verify-full`. It can be combined with either password source.
- Kerberos/GSSAPI isn't supported: the Postgres driver (tokio-postgres) doesn't implement it.

MySQL takes the same saved password, password command and client certificate; nothing like `~/.pgpass` is read. The defaults are port 3306 and user `root`.

Themes: the palette button (on the connections screen and next to the tabs) lists System, which follows the desktop's light or dark setting, plus the bundled themes: Nord, Nord Light, Catppuccin, Tokyo Night, Gruvbox, Solarized and more. The choice is kept in `~/.config/yadbc/settings.toml`. Theme files (GPUI Kit's JSON format) in `~/.config/yadbc/themes/` are added to the list and reload when they change.

Every statement run from the editor is kept in a per-connection history (`~/.local/share/yadbc/history.db`, the newest 10,000 per connection): the sidebar's History view lists it with timing and outcome, searches it, and opens an entry in a new tab. Browsing tables isn't recorded.

Tables with a primary key can be edited while browsing: double-click a cell to change it (Enter keeps it, Esc drops it), or use Add row, Delete row and Set NULL. Changes stay highlighted until Save, which applies them all in one transaction, or Discard; closing the tab or going back to Connections waits until then. Ctrl+C in the grid copies the selected cell, row (tab-separated) or column; Shift+click or Shift+arrows select a range of cells, copied as tab-separated rows that paste into a spreadsheet (values with tabs, line breaks or quotes are quoted).

Set `YADBC_FPS=1` to show the frame-time overlay.

On Postgres, a **Database** picker next to the connection's name lists the server's other databases you may connect to; picking one opens the workspace again on it, with the same credentials, TLS and SSH tunnel (and read-only, if set). Tabs, scripts and history stay with the saved connection; remembered table layouts are kept per database. On MySQL there is no picker: the server's databases are the sidebar's schemas, the connected one first.

Production safety, per connection: a **Color** draws a strip across the top of its tabs (and a dot in the list), so production stands out. **Read-only** makes the database refuse writes: Postgres connections start every transaction read-only (`default_transaction_read_only`, new tabs included), MySQL sessions are set `transaction read only` (new tabs too), SQLite files open read-only, and tables can't be edited. On any connection, an `update` or `delete` with no `where` waits for "Run anyway" before it runs.

Saved connections live in `~/.config/yadbc/connections.toml`; passwords live in the OS keyring (Secret Service on Linux), never in that file.

Server certificates are always checked. A connection can instead trust a certificate file (a private CA, or the server's own self-signed certificate), or skip the check (insecure). On MySQL the certificate must also name the host; the certificates MySQL generates for itself name none, so a server using them connects only with the check turned off.

## MCP server

`yadbc-mcp` lets an AI assistant read the connections saved in the app, over MCP (stdio). It uses the same saved passwords, password commands and SSH tunnels. Tools: `list_connections`, `list_tables`, `run_query` (JSON rows, 100 by default, `max_rows` up to 5000).

Queries can't change anything: on Postgres and MySQL each is one statement in a read-only transaction that is always rolled back; SQLite files are opened read-only. A function that opens its own connection (`dblink`) could still write, so for a hard guarantee connect as a read-only role.

```sh
cargo build --release -p yadbc-mcp
claude mcp add yadbc -- "$PWD/target/release/yadbc-mcp"
```

## Layout

- `crates/core`: drivers, chunked result storage, saved connections. No UI. `Session` is an open connection and routes each call to its driver, one folder each under `drivers/` (`pg`, `mysql`, `sqlite`) with the connection and the catalog queries, plan reading and statement checks the shared modules need; `query.rs` streams a running query's events, `result.rs` stores them, `explain.rs` reads query plans, `structure.rs` a table's structure.
- `crates/sql`: SQL text understanding: statements, `:name` parameters, formatting (the `sqlformat` crate), autocomplete (tree-sitter for the tables a statement uses). No UI.
- `crates/mcp`: the MCP server, on top of core.
- `crates/app`: the GPUI app (`gpui-kit`). `query_view/` holds a tab: grid, parameters, editing, rendering, and `Execution`, a run's state with no UI. `vim/` is vim mode: the key logic on plain text, and the editor glue. `connection_form.rs` checks the connection form's values.

The rule throughout: logic that can be plain data in, data out (query runs, vim keys, the connection form, SQL parsing) lives apart from the UI and has tests; views only move values between it and their widgets.

## Tests

`cargo test --workspace`. These environment variables turn on the database tests:

- `YADBC_TEST_PG=postgres://...`: streaming, errors, cancel.
- `YADBC_TEST_PG_SELF_SIGNED=postgres://...?sslmode=require`: a server with a self-signed certificate.
- `YADBC_TEST_PG_CA=path/to/that/cert.pem`: tests trusting that certificate.
- `YADBC_TEST_MYSQL=mysql://user:password@host:port`: the MySQL tests, in a database `yadbc_test` they create. For one in a container: `docker run -d -e MYSQL_ROOT_PASSWORD=test -p 127.0.0.1:53306:3306 mysql:8.4`, then `YADBC_TEST_MYSQL=mysql://root:test@127.0.0.1:53306`.

The app has a `driver` feature (debug builds) that lets a script click through the real window; see gpui-kit's driver docs.

## Benchmark

`cargo run --release -p yadbc-core --example bench [rows]` streams a result with mixed column types (1,000,000 rows by default) from SQLite and, with `YADBC_TEST_PG` / `YADBC_TEST_MYSQL` set, from Postgres and MySQL, through the same path the app reads results. It prints the time to the first rows, total time, rows a second, and memory. On a laptop in December 2026, 1M rows of 7 columns took 0.6 s from SQLite, 1.0 s from Postgres (of which Postgres itself spent 0.65 s making the rows) and 1.1 s from MySQL 8.4 (the `mysql` client takes 3.3 s to fetch the same), and used about 115 MB.
