# Contributing to yadbc

For a bug report, include your OS, database engine and version, steps to reproduce,
and what you expected and observed. A small schema and query using synthetic data help.
Remove credentials, connection strings and private data from logs and screenshots.

Using Codex or Claude Code to file an issue? Point it to the
[issue filing guide](.github/FILING_ISSUES.md).

## Making a change

Coding agents: start with [AGENTS.md](AGENTS.md) (workflow, checks and the code quality bar).

1. Fork the repo and create a branch from the latest `master`.
2. Keep the change focused. See the [workspace layout](#layout) for where
   code belongs. Keep logic separate from GPUI views and add a regression test for bug fixes.
3. Run the checks below. For UI changes, run `cargo run --release --bin yadbc` and try the affected flow.
4. Open a PR against `master`. Describe the change and how you tested it.
   PRs are squash merged, so give the PR a descriptive title.

## Checks

Use stable Rust with rustfmt installed.

```sh
cargo test --locked --workspace
cargo fmt --all --check
```

Formatting is advisory while existing files differ from rustfmt. Avoid unrelated
formatting changes. For database changes, use a disposable database and see the
[optional database tests](#tests). Mention any checks you skipped.

## Layout

- `crates/core`: no UI. `Session` is an open connection and routes each call to its driver, one folder each under `drivers/` (`pg`, `mysql`, `sqlite`) holding the connection, catalog queries, plan reading and statement checks. `query.rs` streams a running query's events, `result.rs` stores them in chunks, `explain.rs` reads plans, `structure.rs` a table's structure, `connections.rs` the saved connections.
- `crates/sql`: SQL text, no I/O. Statements, `:name` parameters, formatting (`sqlformat`), autocomplete (tree-sitter for the tables a statement uses), each following the connection's dialect.
- `crates/app`: the GPUI app (`gpui-kit`). `query_view/` is a tab: grid, parameters, editing, browsing, rendering, and `Execution`, a run's state with no UI. `vim/` is vim mode: key logic on plain text, plus the editor glue. `connection_form.rs` checks the connection form.
- `crates/mcp`: the MCP server, on top of core and sql; the app serves it as `yadbc mcp`.

The rule throughout: logic that can be plain data in, data out lives apart from the UI and has tests; views only move values between it and their widgets. Adding a database? See the [add-database skill](.agents/skills/add-database/SKILL.md).

## Tests

`cargo test --workspace`. These environment variables turn on the database tests, against disposable databases:

| Variable | Tests |
|---|---|
| `YADBC_TEST_PG=postgres://...` | Postgres: streaming, errors, cancel, catalog, edits |
| `YADBC_TEST_PG_SELF_SIGNED=postgres://...?sslmode=require` | A server with a self-signed certificate |
| `YADBC_TEST_PG_CA=path/to/that/cert.pem` | Trusting that certificate |
| `YADBC_TEST_MYSQL=mysql://user:password@host:port` | MySQL, in a database `yadbc_test` they create |

For MySQL in a container: `docker run -d -e MYSQL_ROOT_PASSWORD=test -p 127.0.0.1:53306:3306 mysql:8.4`, then `YADBC_TEST_MYSQL=mysql://root:test@127.0.0.1:53306`.

The app has a `driver` feature (debug builds) that lets a script click through the real window; see gpui-kit's driver docs.

## Benchmark

`cargo run --release -p yadbc-core --example bench [rows]` streams a result with mixed column types (1,000,000 rows by default) through the same path the app reads results, from SQLite and, when `YADBC_TEST_PG` / `YADBC_TEST_MYSQL` are set, from Postgres and MySQL. It prints the time to the first rows, the total, rows a second, and memory.

On a laptop in December 2026, 1M rows of 7 columns, using about 115 MB:

| Database | Total | Notes |
|---|---|---|
| SQLite | 0.6 s | |
| PostgreSQL | 1.0 s | Postgres itself spent 0.65 s making the rows |
| MySQL 8.4 | 1.1 s | the `mysql` command-line client takes 3.3 s to fetch the same |

## Licensing

Unless you explicitly state otherwise, you submit contributions under the
[Apache License 2.0](LICENSE). Only submit work you have permission to license.
See [NOTICE](NOTICE) for attribution and exceptions.

## Releasing

Bump `version` in the crates' `Cargo.toml` (and `Cargo.lock`) in a PR, and
merge it. That's all: once CI passes on master,
[`tag-release.yml`](.github/workflows/tag-release.yml) tags the commit
`v<version>` and starts the release. Pushing the tag by hand still works, for
example to retry.

[`release.yml`](.github/workflows/release.yml) builds the Linux tarballs and
AppImages, the universal macOS app, the Windows zip and installer (Inno Setup,
`packaging/windows/yadbc.iss`), then publishes the GitHub release. It updates
the Homebrew tap (`bretanac93/homebrew-tap`) when the `HOMEBREW_TAP_TOKEN`
secret is set, and the Scoop bucket (`bretanac93/scoop-bucket`) when
`SCOOP_BUCKET_TOKEN` is set. Packaging files live in `packaging/`.
