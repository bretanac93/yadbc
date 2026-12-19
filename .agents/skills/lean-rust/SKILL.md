---
name: lean-rust
description: How small yadbc code should be. The checks to run before writing Rust here (does it need to exist, is it already in the repo, does std or a dependency we already have do it), the Rust shapes we prefer and avoid, when not to cut corners, and how to mark a known limit with a `ponytail:` comment. Use when writing, changing, fixing, reviewing or designing code in yadbc, or choosing a crate.
---

# Lean Rust in yadbc

The best code is the code nobody has to read at 3am. Understand the change
first: read the code it touches and follow the flow end to end. Then take the
smallest change that is correct. A small diff in the wrong place isn't lean,
it's a second bug.

## Before writing anything

Stop at the first step that holds:

1. **Does it need to exist?** Speculative needs ("for later", "in case") are
   skipped. Say what you skipped and when it would be worth adding.
2. **Is it already here?** Look first. `Load<T>`, `Execution`, `Browsing`,
   `Changes`, `Dialect`, `scripts`, `settings`, `history::now`,
   `history_panel::ago` and the driver helpers cover a lot.
   Reimplementing what lives a few files over is the most common waste.
3. **Does std do it?** `split_once`, `chunks`, `windows`, `retain`,
   `entry().or_insert_with`, `Option`/`Result` combinators, `std::sync::{LazyLock, OnceLock}`,
   `std::fs`, `std::iter::{once, repeat_n}`, `Duration`, `char` methods.
4. **Does a dependency we already have do it?** Before adding a crate, check
   `Cargo.toml`: tokio, futures-util, async-channel, serde, serde_json, toml,
   rusqlite, dirs, keyring, russh, rustls, tree-sitter, gpui-kit (its
   components: `setting`, `table`, `resizable`, `input`, `Editor`…).
   A new crate needs a reason a few lines can't meet, and goes in the PR description.
5. **Can it be one expression?** Then write that.
6. **Only then** the least code that works.

If two options are the same size, take the one that is right at the edges
(empty input, huge input, non-UTF-8, a cancelled task).

## Shapes we prefer

- **Enums over traits.** A trait with one implementation, or a trait added
  only to mock, is out. `Session` is an enum, so the compiler finds every
  place a new driver must be handled.
- **Plain functions over plain data** for anything that decides. Views
  forward events and draw.
- **One enum over flags that can disagree.** `Option<Browsing>` and
  `Load<T>`, not `bool` + `Option` + `Option`.
- **Concrete types over generics** until there is a second caller.
  `impl Trait` arguments only where several types really arrive.
- **Narrow visibility.** `pub(super)` or private by default; `pub` only
  what another crate uses.
- **Borrow, share with `Arc`, copy-on-write.** Don't `clone()` to quiet the
  borrow checker on a hot path; don't copy rows.
- **`derive` over hand-written impls** (`Default`, `Clone`, `PartialEq`, `Debug`).
- **Errors are `String`s for people**, with a hint when the fix isn't
  obvious. An error enum only when code branches on it.
- **No builders, factories or config** for a value that never changes. A
  `const` with a comment saying why it's that number.
- **Fewest files.** A new module when a file has a clear second job, not
  for each type.

## Bugs

Fix the cause, once, where every caller goes through. Grep the callers of the
function you're about to touch; patching only the path in the report leaves
the others broken. Every fix gets a regression test; driver behaviour is
tested against the real databases in the shared test bodies.

## Tests

Logic that branches leaves one small test behind: the smallest thing that
fails if the logic breaks, in the module's `mod tests`. Trivial one-liners
need none. No test frameworks or fixtures beyond what's here.

## Never cut these

Validation at a trust boundary (SQL from outside, file paths, URLs, anything
an MCP client sends), error handling that keeps data from being lost, secrets
(the OS keyring only), accessibility labels, and anything the user asked for
explicitly. Performance work is measured before and after
(`cargo run --release -p yadbc-core --example bench`), never guessed.

## Known limits

When you cut a corner on purpose and it has a real ceiling (a synchronous
write on the UI thread, an O(n²) scan, a guessed pixel width), mark it where
it lives:

```rust
// ponytail: assumes ~8.5px per char; measure with the text system if it looks off.
```

Name the ceiling and the way past it. `git grep -n 'ponytail:'` lists them all.

## Saying what you did

The code first, then at most a few lines: what you skipped and when it would
be worth adding. If the explanation is longer than the change, cut the
explanation. A write-up someone asked for (a PR description, a report) is
the exception: give it in full.
