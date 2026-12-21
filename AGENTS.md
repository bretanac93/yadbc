# Working on yadbc

yadbc is a native SQL client (Postgres, MySQL, SQLite) in Rust on GPUI via
[gpui-kit](https://crates.io/crates/gpui-kit). Query and grid speed come first.
[README.md](README.md) covers features and the [layout](README.md#layout);
[CONTRIBUTING.md](CONTRIBUTING.md) covers what humans need. This file is the
short version for agents, plus the house rules.

## Layout

- `crates/core`: no UI. Connections, `Session` (one open connection), the
  drivers in `src/drivers/{pg,mysql,sqlite}/`, `Dialect`, results, catalog,
  structure, explain, checks, edits, CSV, history, SSH, TLS.
- `crates/sql`: SQL text work, no I/O. Splitting statements, parameters,
  completion, formatting; every function takes the connection's `Dialect`.
- `crates/app`: the GPUI app. `query_view/` is a query tab.
- `crates/mcp`: the MCP server over stdio, a library that `yadbc mcp` and
  `yadbc-mcp` serve. What agents may run follows the `agents` setting.

Dependencies point one way: `app` → `mcp` → `sql` → `core`.

## Filing issues

When asked to draft or file a bug report or feature request, first read
[Filing issues](.github/FILING_ISSUES.md) and the matching GitHub form.
For issue-only requests, skip the code-change workflow below.

## Workflow

1. **Start clean.** If the checkout is on a branch with staged, unstaged or
   untracked changes, someone else (often another agent) is working there:
   don't touch it. Make a worktree from master instead:
   `git fetch && git worktree add ../yadbc-<topic> -b <type>/<topic> origin/master`.
   Otherwise `git switch master && git pull && git switch -c <type>/<topic>`.
2. **Commit only your files.** `git add <paths>`, never `git add -A` or
   `commit -a`: a shared checkout may hold other work.
3. **Semantic commits, naming the component**: `type(scope): summary`.
   - types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `build`, `chore`
   - scopes: `core`, `sql`, `app`, `mcp`, `pg`, `mysql`, `sqlite`, `ci`, `nix`, `docs`
   - e.g. `fix(mysql): flag missing tables by error code`, `feat(app): data/structure tabs`.
     Several components: the main one, or `core,app`. Say *why* in the body.
4. **Check before calling it done** (all must pass, and say what you couldn't run):
   ```sh
   cargo clippy --workspace --all-targets   # zero warnings
   cargo test --workspace                    # see "Tests" for the database ones
   ```
   Don't run `cargo fmt` over the tree; files aren't rustfmt-clean and
   unrelated reformatting buries the change.
5. **Finish with a PR**: push the branch, `gh pr create --base master`, title
   in the same semantic form (PRs are squash merged, the title becomes the
   commit). Describe the change and how it was tested. Don't merge it yourself.
6. **Few PRs.** Before opening one, check the open ones (`gh pr list`). Work
   that belongs with an open PR (the same feature, a follow-up fix, docs
   beside docs) is another commit on its branch, with its description
   updated; a new PR is for unrelated work. When one PR replaces another,
   close the old one.

## Tests

- Database tests run only when their URL is set, against disposable databases:
  `YADBC_TEST_PG=postgres://postgres:pw@127.0.0.1:5432/postgres`,
  `YADBC_TEST_MYSQL=mysql://root:pw@127.0.0.1:3306` (creates `yadbc_test`).
  A driver change isn't tested until they've run.
- Speed: `cargo run --release -p yadbc-core --example bench [rows]` (first
  rows and total, per database). Measure before and after a performance change.
- UI: build with `--features driver` (debug builds) and drive the app through
  `GPUI_KIT_DRIVER=socket:<path>`; give it scratch `XDG_CONFIG_HOME` and
  `XDG_DATA_HOME` so it never sees real connections. Check layout by the
  bounds the driver reports, not by eye. Don't open windows on the
  maintainer's screen: use a headless compositor
  (`WLR_BACKENDS=headless sway`) and its `WAYLAND_DISPLAY`.
- macOS: build inside `nix develop`. There's no headless compositor, so a
  window opens on screen: ask first. The app ignores `XDG_*` there and reads
  `~/Library/Application Support`, so give it a scratch `HOME` instead (the
  keyring then reports no keychain; SQLite connections still work).
- Secrets live only in the OS keyring, never in config files or tests.

## Code quality bar

Functional core, imperative shell. Rust already pushes that way; keep to it.

- **Decisions are plain functions on plain data, with tests.** Anything that
  decides (what to run, what to show, whether a result is stale, what to
  save) goes in a GPUI-free function or type with a unit test. Views are thin:
  they forward events, call the logic, and draw. `vim/`, `Execution`,
  `ConnectionForm`, `Browsing`, `checking::underline_at` are the pattern.
- **Make impossible states unrepresentable.** One enum, not an `Option` plus
  flags that can disagree: `Load<T>` (Idle / Loading(task) / Ready(result)),
  `Option<Browsing>` for state that only exists while a table is open.
- **Drivers are an enum, not a trait.** `Session` matches on its variants and
  the compiler finds every place a new driver must be handled. `Dialect` is
  plain data. No trait with one implementation, no traits just to mock.
  Why: [docs/adr/0001](docs/adr/0001-drivers-are-an-enum.md).
- **Each driver owns what it knows.** Error codes, catalog queries, quoting,
  cancel: in the driver. Callers never parse English error messages.
- **Errors are strings for people**, with a hint when the fix isn't obvious.
  Add an error type only when code branches on it (like `CheckError::missing`).
- **Performance is a feature.** Stream results, show first rows early, share
  with `Arc` and copy-on-write, don't copy rows, send results over channels
  instead of sharing state. Measure; don't guess.
- **Small and boring wins.** Follow the [Rust skill](.agents/skills/rust/SKILL.md)
  whenever you write or review code here.
- **Every bug fix gets a regression test.** Driver behaviour is tested
  against the real databases, in the shared test bodies that cover all of them.
- **Comments say why**, briefly. Doc comments on public items. Comments are
  written for the code's readers: no skill, plugin or other extension puts
  its own comments or markers in the code.
- Not wanted: SOLID as a checklist, inheritance-style trait hierarchies,
  dependency injection, immutable-everything rewrites that fight GPUI's
  entities.

## Skills

- [Adding a database](.agents/skills/add-database/SKILL.md): every place a new
  driver plugs in, in order, and what MySQL taught us.
- [Rust](.agents/skills/rust/SKILL.md): the smallest change that is correct:
  what to check before writing, the shapes we prefer, errors, types, async,
  speed, tests, reviews.
- Follow the [UI skill](.agents/skills/ui/SKILL.md) when designing, changing
  or reviewing the desktop interface, including labels and interactions.
