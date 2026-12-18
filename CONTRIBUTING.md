# Contributing to yadbc

For a bug report, include your OS, database engine and version, steps to reproduce,
and what you expected and observed. A small schema and query using synthetic data help.
Remove credentials, connection strings and private data from logs and screenshots.

## Making a change

Coding agents: start with [AGENTS.md](AGENTS.md) (workflow, checks and the code quality bar).

1. Fork the repo and create a branch from the latest `master`.
2. Keep the change focused. See the [workspace layout](README.md#layout) for where
   code belongs. Keep logic separate from GPUI views and add a regression test for bug fixes.
3. Run the checks below. For UI changes, run `cargo run --release` and try the affected flow.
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
[optional PostgreSQL tests](README.md#tests). Mention any checks you skipped.

## Licensing

Unless you explicitly state otherwise, you submit contributions under the
[Apache License 2.0](LICENSE). Only submit work you have permission to license.
See [NOTICE](NOTICE) for attribution and exceptions.
