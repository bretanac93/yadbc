# 2. Making room for engines beyond plain SQL

Proposed, December 2026. Only the first step is built: the rest is the
plan for when an engine that needs it is actually planned.

## Context

Every engine so far speaks SQL, and parts of the app assume it: the app
builds the SQL to browse a table, edit rows and import CSV, every editor
helper takes a SQL `Dialect`, and the grid's columns are fixed before the
first row arrives. Engines we might add break those assumptions in
different ways:

- **Document stores** (MongoDB, Elasticsearch) don't use SQL text, and
  their documents don't share columns.
- **Wide-column stores** (Cassandra) look like SQL but page by token rather
  than `OFFSET`, refuse most filters off the partition key, and have no
  joins, rollback or `EXPLAIN`.
- **Warehouses** (ClickHouse, BigQuery, Snowflake) are SQL with extensions
  for large data: partitions, sort keys, cost estimates before running, and
  queries that run for minutes.

## Decision

Keep drivers an enum (see [ADR 1](0001-drivers-are-an-enum.md)) and put
each kind of difference in one place, as data wherever possible:

| What differs | Where it goes |
|---|---|
| How the text is read: quotes, comments, splitting, parameters | `Language`, carrying a `Dialect` for SQL |
| What the engine can do: explain, edits, rollback, cancel, cost estimates | `Capabilities`, a plain struct |
| How it does things: browse, page, edit, import, read-only | The driver's operations on `Session` |
| What there is to see: partitions, clustering keys, TTLs | Schema and Structure metadata |

### The changes, in the order they'd be needed

1. **Core offers operations, not SQL.** Done: grid edits go through
   `Session::save` and CSV import through `Session::import`, and
   `Session::schema` already picked each driver's catalog queries. An engine
   without SQL adds its own arm to these. The one piece of text left is
   `Browse::query`, the query that reads a page of a table: the app shows it
   in the editor to change and run again, so it stays text, written in the
   session's language.
2. **A query language beside the dialect.** `Session::dialect()` becomes
   `Session::language()`, an enum such as `Sql(Dialect)`, `Mongo`,
   `Elastic`, each variant carrying its own data. Its methods are what the
   app does with the editor's text: the statement at the cursor, splitting,
   parameters, formatting, completion, the unfiltered-write warning, the
   editor's grammar. `Sql` forwards to `yadbc_sql`; the app stops calling
   `yadbc_sql` directly.
3. **Results beyond fixed tables.** Columns can be added after the first
   rows, columns have a kind (text or JSON), and a result can be one
   document instead of rows, shown in the JSON viewer.
4. **Capabilities as data**, so the UI hides what an engine lacks instead of
   failing.
5. **The engine's words** (collection, keyspace, index) in a small `Terms`
   struct for labels.
6. **Connection settings per engine**: the form follows the `Kind`, with a
   URI field for clusters (`mongodb+srv://`, cloud IDs).
7. **Shared tests driven by fixtures**: each engine supplies the text for
   "create the test data", "a slow request" and "a write", and the same
   behaviour tests run on all of them.
8. **Paging by cursor**: `Browse.page` becomes an opaque cursor from the
   driver, a page number for SQL engines and a paging token for Cassandra.

### Placing an engine

Whether an engine is `Sql(Dialect)` or a language of its own is decided by
the text, not the marketing: if `yadbc_sql` can split, read and highlight
it, it's SQL with its own `Dialect`, and a `Dialect` field is added only
where code branches on it. Cassandra's CQL is SQL by this test; its
differences are behaviour (paging, filters, no rollback) and metadata
(partition and clustering keys), not text. MongoDB is a language of its
own. Elasticsearch is both: its SQL endpoint can be a first, read-only
driver with its own `Dialect` before its query DSL is supported.

## Consequences

- No traits and no per-engine views: views draw whatever the data holds,
  and an engine without a feature shows less.
- Each step after the first lands with the first engine that needs it,
  shaped by that engine.
- Until then, the add-database skill's "A database without SQL" section
  lists every place a new engine must be handled today.
