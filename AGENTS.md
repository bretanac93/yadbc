# Working on yadbc

A native SQL client in Rust on GPUI. Query and grid speed come first. Crates are
described in the [CONTRIBUTING.md](CONTRIBUTING.md#layout), releases in
[CONTRIBUTING.md](CONTRIBUTING.md#releasing).

## Commands

- Before calling work done: `make check` (clippy, zero warnings, then tests). CI
  runs only the tests, so nothing else catches a clippy warning.
- Driver or `core` changes: also `make test-db` (needs Docker).
- One test: `cargo test -p yadbc-core <name>`.
- Performance changes: `make bench` before and after.
- On macOS, bare `cargo` needs `nix develop -c` in front; `make` adds it.
- Don't run `cargo fmt` over the tree: files aren't rustfmt-clean, and the
  reformatting buries the change.

Say which checks you couldn't run.

## Workflow

- **Someone else may be in this checkout**, often another agent. If a branch has
  changes you didn't make, leave it alone and work in a worktree:
  `git fetch && git worktree add ../yadbc-<topic> -b <type>/<topic> origin/master`.
  Otherwise branch from an up-to-date `master`.
- **Stage by path**, never `git add -A` or `commit -a`, for the same reason.
- **Commits and PR titles** are `type(scope): summary`, with the why in the body.
  PRs are squash merged and the titles become the release notes.
  - types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `build`, `chore`
  - scopes: `core`, `sql`, `app`, `mcp`, `pg`, `mysql`, `sqlite`, `ci`, `nix`, `docs`
- **Finish with a PR** against `master`, saying how it was tested. Don't merge it.
- **Few PRs.** Check `gh pr list` first: work that belongs with an open PR is
  another commit on its branch, with the description updated. Close a PR that
  another one replaces.
- **Merging a version bump publishes a release.** Don't change `version` in a
  `Cargo.toml` unless asked to release.
- **Filing an issue** instead of changing code? Follow
  [Filing issues](.github/FILING_ISSUES.md) and skip the rest of this section.

## Tests

- **Database tests pass silently when their `YADBC_TEST_*` URL isn't set.** A green
  `make check` says nothing about Postgres or MySQL. `make test-db` sets both, but
  not the variables for self-signed TLS, client certificates and SSH
  (`git grep YADBC_TEST_` shows what each needs): if you touch those, say they
  weren't tested.
- `make test-db` uses fixed container names and ports and removes them at the end,
  so two runs at once break each other.
- **Driving the UI**: build with `--features driver`, run with
  `GPUI_KIT_DRIVER=socket:<path>`, and check layout by the bounds the driver
  reports, not by eye. Never let it see real connections:
  - Linux: scratch `XDG_CONFIG_HOME` and `XDG_DATA_HOME`, and a headless compositor
    (`WLR_BACKENDS=headless sway`, then its `WAYLAND_DISPLAY`), so no window opens
    on the maintainer's screen.
  - macOS: a scratch `HOME`, since the app ignores `XDG_*` there. The keyring then
    reports no keychain, which is expected. A window does open on screen: fine for
    a PR's smoke test, otherwise ask first.
- **PRs with a visible change show screenshots** of a smoke test with synthetic
  data. Commit them to the `pr-assets` branch under `<feature>/NN-step.png`, from
  a temporary worktree, and link their raw URLs in the description. On the feature
  branch they would end up in `master`.

## Code quality bar

Follow the [Rust skill](.agents/skills/rust/SKILL.md) for any Rust, the
[UI skill](.agents/skills/ui/SKILL.md) for the interface, and
[Adding a database](.agents/skills/add-database/SKILL.md) for a new driver. The
decisions most often missed:

- **Functional core, imperative shell.** Anything that decides goes in a GPUI-free
  function or type with a unit test; views forward events and draw. `Execution`,
  `ConnectionForm` and `checking::underline_at` are the pattern.
- **Drivers are an enum, not a trait** ([why](docs/adr/0001-drivers-are-an-enum.md)).
  No trait with one implementation, and none just to mock.
- **Each driver owns what it knows**: error codes, catalog queries, quoting, cancel.
  Callers never parse English error messages.
- **Every bug fix gets a regression test.** Driver behaviour goes in the test bodies
  all drivers share, against real databases.
- **Secrets live only in the OS keyring**, never in config files, logs or tests.
- **Comments say why**, for the code's readers: no skill, plugin or other extension
  puts its own comments or markers in the code.
- Not wanted: SOLID as a checklist, trait hierarchies, dependency injection,
  immutable-everything rewrites that fight GPUI's entities.
