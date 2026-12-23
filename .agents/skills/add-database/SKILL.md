---
name: add-database
description: Add support for a new database engine (driver) to yadbc, e.g. MariaDB, SQL Server, ClickHouse, DuckDB, or a database without SQL such as MongoDB. Lists every place a driver plugs in, in order, with the contract each must meet, every place the app assumes SQL, and the pitfalls found adding MySQL. Use when asked to add, support or integrate a database, provider or driver.
---

# Adding a database to yadbc

MySQL was added this way (commit `887b271`); read its files beside this list,
since `crates/core/src/drivers/mysql/` is the most complete model. Work
through the steps in order: each one compiles, and the compiler then points at
the next (`Session` is an enum, so every `match` that misses the new variant
fails to build. That's the design, so don't add a trait to dodge it).

Read [AGENTS.md](../../../AGENTS.md) first: workflow, checks, quality bar.

## 0. Decide before coding

- **Does it speak SQL?** If not (MongoDB, Redis…), read "A database without
  SQL" below first: most of the work is outside the driver.

- **The Rust client crate.** It must stream rows (not buffer the whole
  result), support cancelling a running query, TLS through rustls (the
  workspace avoids OpenSSL), and run on tokio. Check it builds on Linux,
  macOS and Windows; CI tests all three.
- **The SQL dialect**: identifier quote, whether it has schemas (MySQL maps
  databases to schemas), string escapes, comment styles, dollar quotes.
- **Server or file?** A server reuses `ServerSettings` (host, port, user, TLS,
  SSH, password command, client cert). A file looks like SQLite.
- **A disposable test database** you can run locally (docker), and its URL
  form for `YADBC_TEST_<NAME>`.

## 1. Core: the driver (`crates/core/src/drivers/<name>/`)

`mod.rs`, with a `pub struct <Name>` that is `Clone` (cheap: `Arc`s inside):

| Method | Contract |
|---|---|
| `open(settings, password, ssh_secret, read_only)` | Password command, SSH tunnel (`crate::ssh`), TLS from `SslMode`/`Trust`, client cert. Read-only enforced by the server/session, not by us parsing SQL. |
| `reconnect()` | An independent connection with the same settings (`Session::fork`: the as-you-type checker and each tab get their own). |
| `query(sql) -> Query` | Spawns on `RT`, streams `Event`s through `Sink`: columns, row chunks, affected rows, one result per statement, errors with byte offsets. Several statements in one run. |
| `query_read_only(sql)` | One statement in a read-only transaction that's rolled back (the MCP server relies on it). |
| `with_masks(rules)` | Load a `mask::Known` (every column, and what views read) with `mask::Catalog`, before the session runs anything and never inside it later. Pass `mask::masked` each result's columns with the table column they show, so `Sink::columns` can mark the masked ones. Give no origin where the engine's can't be trusted: test unions, views and renamed columns of nested queries. Do none of this without rules. |
| `execute_atomically(sql)` | Grid edits and CSV import: all or nothing. |
| `check(sql) -> Result<(), CheckError>` | Prepare without running. Set `CheckError::missing` from the engine's **error codes** for undefined table/column/schema. Never match English text. |
| `is_closed()`, `is_read_only()` | Closed means the next query needs a reconnect. |
| cancel | Add a variant to `query::Interrupt` and the cancel call it makes (MySQL: `KILL QUERY` from a fresh connection). |

Errors: `String`s for people, the server's message plus code, with a hint
when the fix isn't obvious (certificate problems especially). Positions:
the offset the engine reports, else `check::find_name` on the quoted name.

`schema.rs`: two SQL consts the sidebar runs (contract in the comment above
`impl Session` in `core/src/schema.rs`):
- `COLUMNS`: (schema, table, kind, column, type, nullable, primary key), all
  text, booleans `1`/`0`, kind `table`/`view`/`matview`/`foreign`; the
  connected schema first, system schemas left out.
- `OBJECTS`: (schema, table or `""`, kind, name, detail, definition) for
  indexes, foreign keys, triggers, functions; `definition` is runnable SQL.

`structure.rs`: columns, constraints, indexes, triggers and the DDL for the
Structure view (reuse the helpers `lit`, `rows`, `text`, `flag` from
`core/src/structure.rs`). DDL names must be qualified so they run from any tab.

`explain.rs`: a real measured plan (`EXPLAIN ANALYZE` or the like) inside a
transaction that is always rolled back; fall back to an estimated plan where
the engine can't measure, and say so. Parse into `explain::Plan` with a unit
test on a captured plan text.

Then `drivers/mod.rs` (`pub(crate) mod <name>`) and `lib.rs` (`pub use`).

## 2. Core: wire it in

- `dialect.rs`: a `Dialect` const, with a test of `table()` and `literal()`.
- `connections.rs`: a `Kind` variant (serde tag = lowercase name, it's saved
  in users' config: never rename later), and its arms in `server()` and `label()`.
- `session.rs`: a `Session` variant and an arm in every method (`fork`,
  `open`, `query`, `query_read_only`, `dialect`, `is_closed`, `is_read_only`,
  `apply`; `database`/`with_database`/`databases` if it has several).
- `check.rs`, `schema.rs`, `structure.rs`, `explain.rs`: dispatch arms.
- `edit.rs`, `csv.rs` and `export.rs` go through the dialect: check literals and quoting.
  Binary values the result only sizes go in with `Chunk::push_size`, so SQL exports refuse them.

## 3. SQL crate (`crates/sql`)

Every function takes a `Dialect`. If the new one adds a lexical rule (a
comment style, a string form, a quote char), teach `scan` and
`complete.rs`'s name handling, and add a test like
`mysql_strings_comments_and_names`.

## 4. App

- `connection_form.rs`: the driver name const, `defaults(driver)` (port,
  user), building the `Kind` in `to_connection`, and its round-trip test.
- `connections_view.rs`: the driver choice list, placeholders, and swapping
  port/user defaults when the driver changes.
- Anything else the compiler flags. Keep new decisions out of the views
  (plain functions with tests).

## 5. MCP, docs, bench

- `crates/mcp`: tool descriptions and docs that list databases.
- `README.md`: the title line. `docs/`: features that mention databases (Explain,
  SSH, sign-in, read-only, certificates, MCP). `CONTRIBUTING.md`: Layout, Tests
  (the env var with a docker example). `flake.nix` descriptions.
- `crates/core/examples/bench.rs`: a run for the new engine, numbers in CONTRIBUTING.md.

## 6. Tests (against the real database)

- `core/src/tests.rs`: a `pub(crate) fn <name>()` that connects from
  `YADBC_TEST_<NAME>` (skip when unset) to a scratch database it creates.
- Add the engine to the **shared test bodies** rather than writing new ones:
  streaming and connection reuse, types (binary, bit, decimal, dates, NULL),
  cancel stops the server-side query, read-only refuses writes (also on a
  forked session), reconnect is independent, errors point into the SQL (also
  in a later statement), checks (with `missing`), edits in one transaction,
  CSV round trip, schema lists the connected schema first, structure
  round-trips its DDL, explain rolls back.
- Run everything with every `YADBC_TEST_*` set, plus clippy, then drive the
  app headless: connect, browse, Structure/SQL, a join, Explain, an error.

## A database without SQL

The driver still becomes a `Session` variant, but the app assumes the query
text is SQL in many places. Decide what the user types first (for MongoDB: a
subset of the shell's `db.coll.find({...})`, or JSON command documents), then
go through each place:

- **The language seam.** `session.dialect()` feeds every `yadbc_sql`
  function: `statements`/`statement_at` (what Ctrl+Enter runs), `parameters`
  and `bind` (`:name`), `format`, `complete`/`describe`, `unfiltered_writes`
  (the "Run anyway" prompt), and the app's `changes_schema`. `Session` has to
  say which language it speaks (for example `Sql(Dialect)` or `Mongo`) and
  each caller decides what applies. This is the largest change.
- **Editor**: `.language("sql")` in `query_view` and the Structure view;
  gpui-kit ships JSON and JavaScript grammars.
- **Results**: `Event::Columns` fixes the grid's columns before any row.
  Documents differ: take the first batch's top-level keys and decide what
  happens to keys that appear later. Nested values become JSON text (Shift+Enter
  previews them); types with no text form (ObjectId, dates, Decimal128,
  binary) use extended JSON.
- **Browsing** (`schema::Browse::sql`): the filter box's text, the sort and
  the page become the engine's own (MongoDB: a filter document, a sort
  document, skip/limit), and the filter's placeholder (`where …`) changes.
- **Sidebar** (`COLUMNS`/`OBJECTS`): list databases and collections; fields
  from a sample or a validator schema are guesses, so say so. The key
  (MongoDB: `_id`) is the primary key.
- **Structure**: no DDL; show what recreates the collection (indexes,
  validator) as commands that run.
- **Edits** (`edit.rs`): update, insert and delete by key, in the engine's
  commands; parse a cell's input so a value keeps its type (a number stays a
  number, an ObjectId an ObjectId).
- **Explain**: the engine's own plan with execution stats, parsed into
  `explain::Plan`; check it can't write.
- **Read-only** (`query_read_only`, read-only connections, the MCP server):
  with no transaction to roll back, allow only reading commands (MongoDB:
  find, count, distinct, aggregate without `$out` or `$merge`). Matching a
  command name in a structured request is fine, unlike parsing SQL text; a
  read-only database user is still the real guarantee.
- **Checks as you type**: no prepare; parse locally, and set `missing` from
  the engine's not-found error code.
- **Cancel**: dropping the future doesn't stop the server; tag the operation
  and kill it (MongoDB: `killOp`).
- **Connection settings**: `ServerSettings` is one host and port. Cluster URIs
  (`mongodb+srv://`, replica-set host lists, an auth database) need their own
  settings in the `Kind` variant; an SSH tunnel to one member of a cluster
  needs a direct connection.
- **CSV**: export works as is; import inserts documents.
- **MCP**: `run_query` and `list_tables` describe SQL and tables; their
  descriptions and inputs change.
- **Tests**: the shared test bodies create SQL tables. Give the engine its
  own bodies for the same behaviours: streaming, cancel, read-only refuses
  writes, edits, errors, the sidebar.

Ship it in stages: read-only first (connect, browse, query, preview), then
edits, explain and import.

The refactors that would make room for such engines, and where each kind of
difference belongs, are planned in `docs/adr/0002-engines-beyond-sql.md`.

## Pitfalls MySQL taught us

- **Drain every result.** `mysql_async` returned a later statement's error on
  the *next* query unless `drop_result()` was called: scripts "succeeded" and
  the error surfaced later. Test an error in statement 2 of a script.
- **Affected rows** can be reported before the first row set; initialise
  from it, or `create … as select` shows 0.
- **Binary vs text** by column type and charset, not by "is it valid UTF-8"
  (short binary values often are).
- **TLS options in client crates can be broken**: `skip_domain_validation` was
  with current rustls. Probe every `SslMode`/`Trust` combination against a real
  server (self-signed, CA file, no TLS) before claiming support.
- **Engine limits**: MySQL can't `EXPLAIN ANALYZE` single-table update/delete,
  and DDL commits implicitly. Document such limits; don't paper over them.
- **Default port/user** in the form must follow the driver choice.
- `Session::database()` scopes saved table layouts. Return the current
  database when one saved connection reaches several databases whose schema
  names repeat (Postgres); MySQL returns `None` because its schemas *are* the
  databases, so `schema.table` is already unique.
