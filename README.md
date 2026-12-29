# yadbc

A fast, native SQL client for **PostgreSQL**, **MySQL** and **SQLite**, written in
Rust with [GPUI](https://www.gpui.rs/). No Electron, no JVM.

![A query and its results in yadbc](docs/query.png)

- **Fast.** First rows in milliseconds, a million in [about a second](CONTRIBUTING.md#benchmark).
- **An editor that knows your database.** Autocomplete from the live schema, errors underlined as you type, `:name` parameters, vim keys, and Explain as a tree.
- **Browse and edit tables.** Filter, sort, follow foreign keys, import CSV, export results as CSV, JSON, SQL, Markdown or Excel. Edits are staged, then saved in one transaction.
- **Compare and explore.** See what differs between two results or two schemas, get the migration script, and follow foreign keys in a diagram.
- **Safe with production.** Read-only connections, masked columns, transactions per tab, query timeouts, and a question before risky writes.
- **Every way in.** SSH tunnels, TLS, client certificates, cloud tokens. Passwords stay in the OS keyring.
- **For AI agents too.** An MCP server lets them read, and you approve what they want to change.

## Install

| | |
|---|---|
| Linux, macOS | `curl -fsSL https://raw.githubusercontent.com/bretanac93/yadbc/master/install.sh \| sh` |
| Windows | the setup wizard from [releases](https://github.com/bretanac93/yadbc/releases/latest) |
| Homebrew | `brew install --cask bretanac93/tap/yadbc` |
| Scoop | `scoop bucket add bretanac93 https://github.com/bretanac93/scoop-bucket`, then `scoop install yadbc` |
| Nix | `nix profile install github:bretanac93/yadbc` |

AppImages, building from source, unsigned-app warnings and updates: [more on installing](docs/install.md).

## Start

Open yadbc and add a connection, paste a database URL, or [import from DBeaver or TablePlus](docs/connections.md#importing-from-dbeaver-or-tableplus). Then:

| Keys (Cmd on macOS) | |
|---|---|
| Ctrl+Enter | Run the statement under the cursor |
| Ctrl+P | Go to any table, script or connection |
| Ctrl+Shift+P | Every command, with its shortcut |

Change any of them in Settings → Shortcuts.

## Documentation

- [Using yadbc](docs/guide.md): the editor, tables, scripts, history, themes
- [Connections and safety](docs/connections.md): signing in, TLS, SSH, read-only, confirmations, masking
- [AI agents](docs/agents.md): MCP setup, what agents may do, reviewing their SQL
- [Contributing](CONTRIBUTING.md): code layout, tests, benchmark, releases

## License

[Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for attribution and exceptions.
