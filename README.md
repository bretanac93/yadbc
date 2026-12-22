# yadbc

A fast, native SQL client for **PostgreSQL**, **MySQL** and **SQLite**, written in
Rust with [GPUI](https://www.gpui.rs/). No Electron, no JVM: results stream
into the grid as the server sends them.

![A query and its results in yadbc](docs/query.png)

- **Fast.** First rows on screen in milliseconds; a million rows load in about a second (see [Benchmark](#benchmark)).
- **An editor that knows your database.** Autocomplete from the live schema, errors underlined as you type (checked by the database itself), formatting, `:name` parameters, vim keys.
- **Explain, visualised.** The plan as a tree with each step's time and its rows against the estimate, measured and rolled back.
- **Browse and edit tables.** Server-side filter, sort and paging; follow foreign keys both ways, with Back and Forward; edits staged and saved in one transaction; CSV import and export.
- **Safe with production.** Read-only connections, a colour strip per connection, a confirmation before an `update` or `delete` without `where` or before every write, and query timeouts.
- **Every way in.** SSH tunnels, TLS with custom CAs and client certificates, passwords in the OS keyring, or a command for cloud IAM tokens.
- **For agents too.** An MCP server gives AI assistants your saved connections: reads run, and SQL that changes anything waits for you to approve, edit or decline.

Website: [cesarbretana.com/yadbc](http://cesarbretana.com/yadbc/)

## Contents

- [Install](#install)
- [The editor](#the-editor)
- [Browsing and editing tables](#browsing-and-editing-tables)
- [Tabs, scripts and history](#tabs-scripts-and-history)
- [Connections](#connections)
- [Themes](#themes)
- [MCP server](#mcp-server)
- [Development](#development)

## Install

**Linux and macOS**, the latest release for your user (no root):

```sh
curl -fsSL https://raw.githubusercontent.com/bretanac93/yadbc/master/install.sh | sh
```

**Windows**: `yadbc-windows-x86_64-setup.exe` from [releases](https://github.com/bretanac93/yadbc/releases/latest), a setup wizard that installs for your user (no admin), with a Start menu entry and an uninstaller.

On Linux the script puts `yadbc` and `yadbc-mcp` in `~/.local/bin`, with a desktop entry; on macOS, `yadbc.app` in `~/Applications`. On **NixOS** it installs the [flake](#with-nix) with `nix profile` instead, since prebuilt Linux binaries can't start there.

**Other ways:**

| | |
|---|---|
| Linux, any distro | `yadbc-<arch>.AppImage` from [releases](https://github.com/bretanac93/yadbc/releases): `chmod +x` and run (on NixOS: `appimage-run`, or Nix below) |
| macOS (Homebrew) | `brew install --cask bretanac93/tap/yadbc` |
| Windows (Scoop) | `scoop bucket add bretanac93 https://github.com/bretanac93/scoop-bucket` then `scoop install yadbc` |
| Nix, NixOS included | `nix profile install github:bretanac93/yadbc` ([more](#with-nix)) |
| Anything else | the archives on [releases](https://github.com/bretanac93/yadbc/releases), checked by `SHA256SUMS` |

The macOS app isn't notarized yet: the install script and the cask clear its quarantine flag so it opens. From a downloaded zip, run `xattr -dr com.apple.quarantine yadbc.app` once. The Windows installer isn't signed yet either: SmartScreen warns "Windows protected your PC"; choose **More info → Run anyway**.

**Updates**: yadbc asks GitHub for the latest release at start and once a day, and offers it in a bar at the top. Copies installed with the install script or the Windows installer update themselves (**Update and restart**); Homebrew, Scoop and Nix copies show the command that updates them. Turn the check off in Settings → General → Updates.

**From source**, with stable Rust. On Linux you also need the Wayland/X11, fontconfig and Vulkan development packages (the list is in [`.github/workflows/rust.yml`](.github/workflows/rust.yml)).

```sh
git clone https://github.com/bretanac93/yadbc && cd yadbc
cargo run --release
```

### With Nix

Linux x86_64/aarch64, NixOS included; the first run builds from source.

```sh
nix run github:bretanac93/yadbc               # the app
nix profile install github:bretanac93/yadbc   # installed, with yadbc-mcp
nix run github:bretanac93/yadbc#yadbc-mcp     # the MCP server
nix build github:bretanac93/yadbc             # binaries in ./result/bin
```

`nix develop` gives a shell with the toolchain and the native libraries the build links against.

Started with no arguments, yadbc opens the saved connections screen. It can also open straight onto a query:

```sh
yadbc pg 'postgres://user:pw@host/db' 'select ...'
yadbc sqlite ./file.db 'select ...'
yadbc synth 1000000 30          # generated rows, for benchmarking the grid
```

Set `YADBC_FPS=1` to show a frame-time overlay.

## The editor

| Keys | Does |
|---|---|
| Ctrl+P | Go to a connection, database, schema, table, view, function, script or past statement |
| Ctrl+Shift+P | Run a command by name |
| Ctrl+Enter | Run the selection, or the statement under the cursor |
| Ctrl+Shift+Enter | Run everything; each statement that returns rows gets its own "Result N" tab |
| Esc | Cancel the running query |
| Ctrl+Shift+E | Explain the selection or the statement under the cursor |
| Ctrl+Shift+F | Format the selection, or all the SQL |
| Ctrl+Space | Autocomplete (it also pops up as you type; Up/Down or Ctrl+P/Ctrl+N move) |
| Ctrl+C in the grid | Copy the selected cell, row or column |

On macOS, use Cmd for these, except Ctrl+Space.

**Going to things.** Ctrl+P searches every open connection at once, and the saved ones by name; each match shows its connection and database. Letters in order are enough (`oi` finds `order_items`), `audit.events` names a schema, and a second word narrows by place (`orders production`). Functions and the 200 newest statements of each connection's history open in a new tab to review; nothing runs. Ctrl+Shift+P lists the commands that work where you are, with their shortcuts. Esc goes back to where you were typing.

**Running.** A query loads its first 50,000 rows, then waits for Load more or Load all; the rest stays on the server until then. When the database reports where an error is, the spot is underlined and "Go to error" jumps to it.

**Checked as you type.** Once typing pauses, the statement under the cursor is prepared by the database itself (never run, on a connection of its own), and what it finds wrong is underlined: unknown tables and columns, type errors, syntax. DDL, statements with `:name` parameters, and objects the script creates before that statement are left for the run.

**Autocomplete** offers keywords and the loaded tables and columns, the statement's own tables first. It reads the statement with a tree-sitter SQL parser, so after `alias.` it lists that table's columns with their types (and primary key / not null), including for CTEs and `from (select …) s` subqueries. A table without a schema is looked up along the connection's search path. Resting the mouse on a table shows its columns and foreign keys; on a column, its type, nullability, table and what it references.

**Explain** shows the plan as a tree: each step with its own time, a bar for its share of the run, and its rows against the planner's estimate (flagged when 10× off).
- Postgres measures it with `EXPLAIN ANALYZE` and rolls back, so a write leaves nothing behind.
- MySQL measures queries the same way, in a transaction that's rolled back. For an update or delete, which its `EXPLAIN ANALYZE` can't measure, it shows the estimates.
- SQLite shows the plan's steps, without timings.

**Format** lays out the SQL one clause per line; Undo takes it back. Functions and other dollar-quoted bodies are left as written.

**Parameters.** Write `:name` in SQL (`where category = :category`) and an input for each appears above the results when it runs. Values are kept per connection and shared by its tabs; Enter in one reruns. A value goes in as quoted text unless it's a number, `true`/`false`/`null`, already quoted, or an expression in parentheses (`(now() - interval '1 day')`). `::casts`, strings and comments are left alone. History records the SQL with the values filled in.

**Transactions.** Each tab has its own. It starts in auto-commit; Begin, beside the editor's buttons and in the command palette, keeps changes uncommitted until Commit or Roll back, and so does `begin` typed by hand. The tab shows the database's own state (open, failed or lost) and the time since it began. Closing the tab, disconnecting, switching database or closing the window asks first while one is open. If the connection drops, the tab says what became of the transaction and offers Reconnect.

**Vim keys.** The Vim button above the editor turns them on (and is remembered). Normal, insert, visual and visual line modes; counts; `h j k l w b e 0 ^ $ gg G f t`; `d c y` with motions and the `iw aw i" i' i(` text objects; `dd cc yy x D C s S p P J r o O u Ctrl+R`; `.` to repeat; `/ ? n N` search (case-insensitive unless the pattern has a capital). Ctrl shortcuts work in every mode, and Ctrl+Enter in visual mode runs the selection. Not there: named registers, marks, macros, `:` commands.

## Browsing and editing tables

Double-click a table in the sidebar to browse it, 1,000 rows a page. The filter bar takes a `where` condition, clicking a header sorts on the server, and the SQL that runs shows in the editor so you can tweak it. The sort and the column widths you set are remembered per table for saved connections.

**Following foreign keys.** Related, beside the filter bar, lists the rows the selected row references and the rows that reference it; pick one to open them in the same tab, filtered to that key. A foreign key's values are links, underlined with dashes: click one, or press Alt+Enter on its cell, to open the row it references. Back and Forward (Cmd+[ and Cmd+] on macOS, Alt+Left and Alt+Right elsewhere) return to each table with its filter, sort, page, scroll and selection. Save or discard staged edits first.

**Structure** lists the table's columns (type, null, default, comment), constraints, indexes and triggers. **SQL** shows the statements that create them, to copy or open in a new tab.

**Editing** works on tables with a primary key: double-click a cell to change it (Enter keeps it, Esc drops it), or use Add row, Delete row and Set NULL. Changes stay highlighted until Save, which applies them all in one transaction (within the tab's own, if one is open, to be committed with it), or Discard; closing the tab or leaving the connection waits until then.

**Selecting.** Shift+click or Shift+arrows select a range, copied as tab-separated rows that paste into a spreadsheet (values with tabs, line breaks or quotes are quoted).

**CSV.** Export CSV writes the grid's rows to a file in the background: a header row, RFC 4180 quoting, NULL as an empty field and the empty string as `""`. It never reruns the query; for a paused result, Load all first. Import CSV, on a browsed table, reads such a file back: the header names the columns, and the rows go in as one transaction (all or none).

**The sidebar** also lists each table's indexes, foreign keys and triggers, and each schema's functions and procedures (not those of extensions). Double-click one to open its definition in a new tab.

## Tabs, scripts and history

Each query or table opens in its own tab, **with its own connection**, so a slow query in one tab doesn't hold up the others. Ctrl+T opens a tab, Ctrl+W or a middle click closes it, Ctrl+Tab / Ctrl+Shift+Tab switch. Opening a table that's already open switches to its tab.

Each query tab is a scratch file, `~/.local/share/yadbc/scripts/<connection>/Script-N.sql`, saved half a second after you stop typing; there's nothing to save by hand. Reconnecting reopens the scripts that had tabs, and the sidebar's Scripts view lists them to open, rename or delete. Closing a tab keeps its script unless it's empty.

Every statement run from the editor goes into a per-connection **history** (`~/.local/share/yadbc/history.db`, the newest 10,000 per connection). The sidebar's History view lists it with timing and outcome, searches it, and opens an entry in a new tab. Browsing tables isn't recorded.

## Connections

Saved connections live in `~/.config/yadbc/connections.toml`. Passwords live only in the OS keyring (Secret Service on Linux), never in that file.

**Paste URL** beside **Add connection** fills a new, editable connection from the clipboard. Review the fields, then choose **Test**, **Save** or **Connect**. Examples:

- `postgresql://alice@localhost:5432/shop?sslmode=require` (`postgres://` also works)
- `mysql://alice@localhost/shop?ssl-mode=REQUIRED`
- `sqlite:///tmp/shop.db?mode=ro` or `sqlite://shop.db` for a relative path

Percent-encode special characters in credentials, such as `%40` for `@`. Unsupported URL options stop the import.

### Signing in

- **Password**, kept in the OS keyring. On PostgreSQL, if it's left empty it's looked up in `~/.pgpass` (or `$PGPASSFILE`) as libpq does; the file is ignored if others can read it.
- **A command's output**, run at every connect (new tabs too, since tokens expire), with nothing stored. Use it for cloud IAM or a password manager:
  - AWS RDS: `aws rds generate-db-auth-token --hostname … --port 5432 --username …`
  - Cloud SQL: `gcloud sql generate-login-token`
  - Azure: `az account get-access-token --resource-type oss-rdbms --query accessToken -o tsv`
  - `op read …`, `pass show …`

  Cloud tokens need TLS set to Require.
- **Client certificate** (`sslcert`/`sslkey`): PEM files with an unencrypted key, for servers that require one (`cert` or `clientcert=verify-full` in Postgres' `pg_hba.conf`). It can be combined with either of the above.
- Kerberos/GSSAPI isn't supported: the Postgres driver (tokio-postgres) doesn't implement it.

MySQL defaults to port 3306 and user `root`.

### TLS

Server certificates are always checked against the system's trusted CAs. A connection can instead trust a certificate file (a private CA, or the server's own self-signed certificate), or skip the check (insecure).

On MySQL the certificate must also name the host. The certificates MySQL generates for itself name none, so a server using them connects only with the check turned off.

### SSH tunnels

PostgreSQL and MySQL connections can go through SSH (Connection: Through SSH). Host and port are then as the SSH server sees the database, often `localhost`.

- Login tries the key file if one is set, otherwise the SSH agent and `~/.ssh/id_*`, then the password. A passphrase or password is kept in the keyring.
- The server's key is checked against `~/.ssh/known_hosts`. An unknown server is refused with its key's fingerprint and a "Trust this host key" button that adds it (like answering yes to `ssh`). A changed key is always refused.
- Every connection the session opens, cancel requests included, goes through the tunnel.

### Several databases on one server

On PostgreSQL, a **Database** picker next to the connection's name lists the server's other databases you may connect to. Picking one reopens the workspace on it with the same credentials, TLS and tunnel (and read-only, if set). Tabs, scripts and history stay with the saved connection, and table layouts are kept per database.

MySQL has no picker: the server's databases are the sidebar's schemas, the connected one first.

### Production safety

- **Color**: draws a strip across the top of the connection's tabs (and a dot in the list), so production stands out.
- **Read-only**: the database itself refuses writes. Postgres starts every transaction read-only (`default_transaction_read_only`), MySQL sessions are set `transaction read only`, SQLite files open read-only, and tables can't be edited. New tabs inherit it.
- On every connection, an `update` or `delete` without `where` waits for "Run anyway".
- **Ask before running: all writes and schema changes** shows the connection, the database and the exact SQL before a run, a grid save or an Explain that writes, and waits for you to confirm it. A CSV import shows the file, how many rows and statements it has, and where its SQL starts. Anything that isn't certain to only read counts as a write, such as calling a function that isn't the database's own. The SQL can't show everything: a view, an operator or your own overload of a built-in function may still write. Read-only connections don't ask.
- **Timeout in seconds** stops a run, save, import or Explain that has waited that long for the database; there's no limit by default. Reading a paused result doesn't count, and commits are never stopped. yadbc then says what became of the transaction and how to go on. If the database doesn't stop within 30 more seconds, also after you cancel a run on such a connection, its connection is closed and the tab offers to reconnect. Postgres may keep a statement's locks until that statement ends, because it doesn't notice the closed connection sooner. On a very slow network, a cancel that arrives more than 5 seconds late can stop the next query on that connection instead.
- The last two are for what runs in the app, including the agent SQL you approve there. AI agents with **Read and write** access aren't asked and have no timeout: give them less under **AI agents**, next to those settings.
- **Masking**: hides the values of sensitive columns, see below.

### Masked columns

List a connection's sensitive columns under **Masking**, separated by commas: `public.users.email`, `users.phone` (any schema) or `ssn` (any table). On MySQL the schema is the database; on SQLite, `main`. Quote names holding a dot, comma or space. Changes apply the next time you connect, and from an agent's next call.

Their values show as `••••••` in the grid, cell preview, copies, CSV exports and `run_query` over MCP, which also lists them as `masked`. NULL still shows as NULL. Masked cells can't be edited, foreign keys on them can't be followed, and SQL holding `••••••` is refused, whether typed, bound as a parameter, imported, saved or sent by an agent. Rows are still saved by their real primary key, masked or not. **Preview SQL** hides masked values too, and can't be copied when it does; Save runs the real statements. So do the questions before a save or an import.

In a query's results the database says which table column each one shows, so an alias doesn't unmask it. Where it can't say, too much is masked rather than too little:

- A computed column (`lower(email)`, `row_to_json(users)`, a `union`) is masked if the SQL names a masked column, or a table or view that has one, even `count(*)` from that table. So is every computed column of an `execute`, `fetch` or `call`.
- This also goes for every column of several PostgreSQL statements run at once, and of MySQL queries with a nested `select`. Run one statement at a time to see the rest.
- A view's column is masked if it shows or is computed from a masked one, or has a rule of its own. On SQLite, a rule on a view's column masks the table's column under it too.
- The tables are read when you connect, and again after SQL that changes them. Until that's possible, such as inside a PostgreSQL transaction that changed them, every column is masked. So is every column if they can't be read at all, or after `set role` or `set session authorization` on PostgreSQL: reconnect to lift it.
- System columns where PostgreSQL and MySQL copy values are masked for every table: the planner's samples (`pg_stats`, `information_schema.column_statistics`) and the SQL that ran (`pg_stat_activity`, `processlist`, `performance_schema`).
- While a SQLite session has another file attached, computed columns are masked, and so are the attached file's own.
- Once a MySQL session may have a temporary table (`create temporary table`, `call`, `execute`), its computed columns stay masked, and so do the temporary table's own, until you reconnect.

Masking keeps values off the screen and out of shared output. It isn't access control:

- Anyone who writes SQL can still filter, sort or join by a masked column, and so learn about its values.
- A rule covers a whole column, not a key inside it: an address kept in another column's JSON shows unless that column is masked too.
- A function that returns a masked column under another name gives it away. So does a table, temporary or not, it was copied to under another name, or a partition queried by its own name.
- A column renamed by another client, or by a function you call, keeps its old rule until you reconnect.
- Database error messages, and SQL you type or an agent proposes (kept in the editor, history and `proposals.db`), are shown as they are. The activity log leaves out both the messages and text values in SQL.
- To keep data from someone, or from an agent, connect as a role that can't read it.

## Themes

In **Settings → Fonts**, choose a family and size for the interface, SQL editor and results table separately. Preview changes before saving. Choose **Default** to reset an individual setting.

**Text rendering** applies to the whole app. Choose **System default**, **Grayscale** or **Subpixel**. If subpixel rendering is unavailable, GPUI uses grayscale.

The palette button (on the connections screen and in the sidebar) lists System, which follows the desktop's light or dark setting, and the bundled themes: Nord, Nord Light, Catppuccin, Tokyo Night, Gruvbox, Solarized and more. Change theme, in the commands (Ctrl+Shift+P), shows each theme as you move through the list: Enter keeps it, Esc goes back to the one before. The choice is kept in `~/.config/yadbc/settings.toml`.

Theme files in GPUI Kit's JSON format, put in `~/.config/yadbc/themes/`, are added to the list and reload when they change.

## MCP server

`yadbc mcp` (or `yadbc-mcp`) lets an AI assistant use the connections saved in the app, over MCP (stdio), with the same saved passwords, password commands and SSH tunnels. Tools: `list_connections`, `list_tables`, `run_query` (JSON rows, 100 by default, `max_rows` up to 5,000) and `add_to_scratchpad`, which proposes SQL for you to review. It starts the app if it's closed.

**Settings → AI agents** sets up Claude Code, Claude Desktop, Cursor, Codex and opencode with one click (or copies the setup to add by hand), shows when each last used yadbc and what it did, and chooses what agents may run:

- **Scratchpad only** sends all SQL to you for review. Nothing runs or is approved by itself.
- **Read only** (default) lets agents run reads and propose writes. On Postgres and MySQL a read is one statement in a read-only transaction that is always rolled back; SQLite files are opened read-only. A function that opens its own connection (`dblink`) could still write, so for a hard guarantee, connect as a read-only role.
- **Read and write** allows immediate writes and schema changes. Use only with disposable databases.

Save applies SQL access to all clients. Client setup and removal take effect immediately.

A connection can have its own access, under **Safety** in its settings: one of the three above, or **Disabled**, which hides it from agents entirely. That way agents can write to a local database, read staging and never reach production, with all three open. A connection's own access replaces the global setting, whether it allows more or less; **Same as Settings** follows it. Either way, agents can't write on a read-only connection. Changes apply from the agent's next call.

### Reviewing proposals

SQL an agent proposes waits under **Review proposals**, at the top right, or **Review agent proposals** in the commands (Ctrl+Shift+P). Each shows who sent it, the connection and database it's for, and the exact SQL.

- **Approve and run** runs that SQL, as shown, in a new tab of its connection, once. A second approval does nothing, in another window or after a restart too. It asks first whenever your own SQL would: before an `update` or `delete` with no `where`, or before every write if the connection is set to. Confirming runs the SQL you approved, even if you edited the tab meanwhile; canceling, or running something else there, uses the approval up without running it. The connection's timeout applies too.
- **Open in editor** puts it in a new tab without running it, or in the connection's latest script when it isn't open. From then on it's your own SQL, so it can't be approved any more.
- **Decline** keeps it in the list, marked declined.

An approval is you running the SQL, so it works at any access except **Disabled**. Right before sending the SQL, also after such a question, yadbc reads the connection and its access again. It refuses if agents were disabled there, or if the connection was deleted, edited since (apart from its name, color, group and agent access), isn't open, or is on another database. If the tab can't connect, nothing is used up: approve it again. If yadbc closes or the connection drops before the result comes, the proposal says its result is unknown and can't run again. If the SQL leaves its transaction open, the proposal says it only counts once you commit it. If you cancel once it's running, some of it may have taken effect, and the proposal says so. SQL with `:name` parameters or invisible characters can't be approved, only opened in the editor. If a proposal's SQL changes while you look at it, it's shown again and an approval of the old text runs nothing.

A proposal can hold up to 100,000 bytes of SQL, and 50 can wait at once. Past that, the agent is told to split the SQL or to ask you to review the ones waiting.

### Activity log

**Settings → AI agents → Activity** lists every call and decision with its time, client, connection, database and outcome, and filters by client, connection, tool and outcome. Clients name themselves, and yadbc doesn't verify the name.

The log leaves out text values and comments in SQL. Of a database error it keeps only the code, such as `Database error 42P01.` A statement that sets a password is logged as its first two words, such as `alter role …`. Numbers, and table and column names, stay. Proposals keep their full SQL, and the full error if one failed, in `proposals.db`, in yadbc's data folder, and what you run also goes in your query history. On macOS and Linux, only your user can read `proposals.db`, the proposals on their way to the app, and the log.

By hand, with Claude Code:

```sh
claude mcp add --scope user yadbc -- "$(command -v yadbc)" mcp
```

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md). Coding agents start with [AGENTS.md](AGENTS.md), which also holds the code quality bar.

### Layout

- `crates/core`: no UI. `Session` is an open connection and routes each call to its driver, one folder each under `drivers/` (`pg`, `mysql`, `sqlite`) holding the connection, catalog queries, plan reading and statement checks. `query.rs` streams a running query's events, `result.rs` stores them in chunks, `explain.rs` reads plans, `structure.rs` a table's structure, `connections.rs` the saved connections.
- `crates/sql`: SQL text, no I/O. Statements, `:name` parameters, formatting (`sqlformat`), autocomplete (tree-sitter for the tables a statement uses), each following the connection's dialect.
- `crates/app`: the GPUI app (`gpui-kit`). `query_view/` is a tab: grid, parameters, editing, browsing, rendering, and `Execution`, a run's state with no UI. `vim/` is vim mode: key logic on plain text, plus the editor glue. `connection_form.rs` checks the connection form.
- `crates/mcp`: the MCP server, on top of core and sql; the app serves it as `yadbc mcp`.

The rule throughout: logic that can be plain data in, data out lives apart from the UI and has tests; views only move values between it and their widgets. Adding a database? See the [add-database skill](.agents/skills/add-database/SKILL.md).

### Tests

`cargo test --workspace`. These environment variables turn on the database tests, against disposable databases:

| Variable | Tests |
|---|---|
| `YADBC_TEST_PG=postgres://...` | Postgres: streaming, errors, cancel, catalog, edits |
| `YADBC_TEST_PG_SELF_SIGNED=postgres://...?sslmode=require` | A server with a self-signed certificate |
| `YADBC_TEST_PG_CA=path/to/that/cert.pem` | Trusting that certificate |
| `YADBC_TEST_MYSQL=mysql://user:password@host:port` | MySQL, in a database `yadbc_test` they create |

For MySQL in a container: `docker run -d -e MYSQL_ROOT_PASSWORD=test -p 127.0.0.1:53306:3306 mysql:8.4`, then `YADBC_TEST_MYSQL=mysql://root:test@127.0.0.1:53306`.

The app has a `driver` feature (debug builds) that lets a script click through the real window; see gpui-kit's driver docs.

### Benchmark

`cargo run --release -p yadbc-core --example bench [rows]` streams a result with mixed column types (1,000,000 rows by default) through the same path the app reads results, from SQLite and, when `YADBC_TEST_PG` / `YADBC_TEST_MYSQL` are set, from Postgres and MySQL. It prints the time to the first rows, the total, rows a second, and memory.

On a laptop in December 2026, 1M rows of 7 columns, using about 115 MB:

| Database | Total | Notes |
|---|---|---|
| SQLite | 0.6 s | |
| PostgreSQL | 1.0 s | Postgres itself spent 0.65 s making the rows |
| MySQL 8.4 | 1.1 s | the `mysql` command-line client takes 3.3 s to fetch the same |

## License

[Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for attribution and exceptions.
