# 1. Database drivers are an enum, not a trait

Accepted, December 2026.

## Context

yadbc talks to Postgres, MySQL and SQLite, and will gain more databases.
Coming from object-oriented code, the natural design is the Strategy
pattern: a `Driver` interface (a Rust trait) that each database
implements, with the app holding a `Box<dyn Driver>`. That design suits an
open set, where people outside the codebase add implementations. Ours is
closed: we write and ship every driver.

## Decision

An open connection is an enum with one variant per database:

```rust
pub enum Session {
    Pg(Pg),
    Mysql(Mysql),
    Sqlite(Sqlite),
    /// Generated rows for benchmarks; ignores the SQL.
    Synthetic { rows: usize, cols: usize },
}
```

Each operation is a method on `Session` that `match`es on the variant and
calls the driver. Differences that are only data (quoting, placeholders,
keywords) live in `Dialect`, a plain struct, not in code.

## Why

- **We add operations more often than databases.** Explain, structure,
  checks, cancel, edits and the MCP server's read-only queries all came
  after the drivers. With an enum, a new operation is one function with a
  `match`. With a trait, it is a new method that every implementation must
  add, or a default that hides which drivers don't really support it.
- **The compiler lists every place a new database must be handled.** Add a
  variant and each `match` that misses it fails to build. Adding a
  database is following those errors (the add-database skill lists them in
  order). A trait would compile with a missing behaviour.
- **The databases don't behave alike.** SQLite has no server, no cancel
  and no schemas; MySQL calls its schemas databases; Postgres runs
  read-only work in a transaction it always rolls back. A trait pushes
  toward the lowest common denominator: methods that return `None` for
  "this driver can't", or downcasting to reach one driver's specifics. A
  `match` arm just does the driver-specific thing.
- **Async stays simple.** Nearly every driver call is `async`. Async
  methods on a trait object need boxed futures and `Send` bounds spelled
  out; enum methods are plain `async fn`s and the compiler works out
  whether they're `Send`.

Speed is not the reason: one virtual call per query costs nothing next to
a network round trip.

## Consequences

- Adding a database touches every `match` on `Session` (26 for Postgres
  today). The compiler finds them all, but it is more edits than
  implementing one trait.
- Nobody can add a driver from outside the codebase; there are no driver
  plugins.
- Revisit this if either changes: drivers should come from plugins, or we
  end up with many databases that behave almost the same. A trait inside
  one driver, for interchangeable backends behind it, needs no new
  decision. Engines beyond plain SQL are planned in
  [ADR 2](0002-engines-beyond-sql.md).
