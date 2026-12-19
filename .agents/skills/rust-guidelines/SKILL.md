---
name: rust-guidelines
description: How Rust is written in yadbc so it stays correct: panics vs errors, types that keep their invariants, async that doesn't stall, fast paths that are measured, tests that catch real bugs, unsafe, docs and lints, and how to review. Use when writing, reviewing or refactoring Rust in yadbc.
---

# Rust in yadbc

How small code should be is in the lean Rust skill
(`.agents/skills/lean-rust/SKILL.md`). This one is about making it right.
AGENTS.md wins if they ever disagree.

## Panics and errors
- A panic means a bug. Bad input, a dropped connection, a missing file or a
  failed query are `Result`s, never panics.
- Outside tests, write `expect("why this can't fail")`, not `unwrap()`. An
  assertion names the values that broke it:
  `assert!(row < rows, "row {row} past {rows} rows")`.
- Never `catch_unwind` to carry on as if nothing happened.
- Errors are strings for people, with a hint when the fix isn't obvious. A
  dedicated error type only when code branches on it, classified from the
  database's error code, never its message. Give it `From` impls so `?`
  converts; use `map_err` to add context.
- Secrets (passwords, keys, tokens) never reach `Debug`, logs or error
  text. A type holding one implements `Debug` by hand, redacted, with a
  test that the secret doesn't leak.

## Types
- Use the type that says what the value is: `Path`/`PathBuf` for paths,
  `Duration` for time, a `Range` rather than a `(start, end)` pair.
- A type with an invariant checks it at every way in: its constructor,
  `TryFrom` (never `From`, which can't fail), and `Deserialize`, which a
  derive lets skip the constructor entirely.
- A concrete type first, a generic when callers really choose, `dyn` last.
  Several implementations are an enum, as `Session` is.
- Keep `Rc`, `Arc` and `RefCell` out of function signatures unless sharing
  is the point; take `&T` or `T`.
- Computation is a free function; associated functions are constructors and
  methods.
- Names are one or two short words that say what the thing is: no
  `Manager`, `Service`, `Factory`, and no module name repeated
  (`history::Entry`, not `history::HistoryEntry`).
- A magic number is a named `const` with a comment saying why that value.

## Async
- Prefer `async fn` to `fn -> impl Future`.
- Futures handed to tokio must be `Send`: don't hold an `Rc` or a `RefCell`
  borrow across an `.await`. Know what else stays alive across each one.
- CPU-heavy work in a task yields every 10 to 100 µs or moves to
  `spawn_blocking`. A future that is always ready never yields, and starves
  everything else on its thread.

## Performance
- Measure the same input and build before and after:
  `cargo run --release -p yadbc-core --example bench`. Time to the first
  rows matters as much as the total; a faster loop that buffers is slower.
- Per row, lift out every allocation, copy, lock, log line and `format!`
  you can; work per chunk, not per row.
- Reserve with `with_capacity` when the size is known, but never trust a
  length from outside to size an allocation. `collect()` beats a `push`
  loop. Reuse a buffer with `.clear()` instead of allocating a new one.
- Strings that are made often and never change: `Arc<str>` or `Box<str>`.
  Keep hot data one pointer away, not behind `Arc<Box<…>>`.
- Call `shrink_to_fit` on a large collection that will live long after it
  stops growing.

## Tests
- A test must be able to fail for a plausible bug. Work the expected value
  out separately; don't restate a constant or mirror the code's branches.
- To test streaming, hold back the second batch and check the first has
  already arrived. A final row count can't tell streaming from buffering.
- Driver behaviour is tested against real, disposable databases; we add no
  trait or seam just to mock.

## Unsafe
There is none, and adding some needs a reason a safe version can't meet
(FFI, or a speed-up you measured). Each block gets a `// SAFETY:` comment
saying why it holds, and runs under Miri. Mark a function `unsafe` only if
misuse causes undefined behaviour. Safe code that can cause undefined
behaviour is never acceptable, whatever the inputs.

## Docs and lints
- A doc comment opens with one line, about 15 words, saying what the item
  is. Modules have `//!` docs. Public items in `core` and `sql` that can
  fail or panic say when, under `# Errors` and `# Panics`.
- Docs describe the code as it is, not how it got that way.
- Silence a lint with `#[expect(lint, reason = "…")]`, not `#[allow]`: it
  warns once the lint stops firing, so stale exceptions don't pile up.
- Cargo features only add; turning one on never removes or changes anything.

## Deliberately not done here
- Builders, injected mocks, a `test-util` feature: we test against real
  databases.
- Error structs carrying backtraces: our errors are for people, and none of
  the crates are published.
- A custom allocator or a faster hasher: only with a benchmark that shows
  the gain.
- Compiling for a newer CPU (`target-cpu`): a desktop app runs on machines
  we don't choose.
- Clippy's pedantic lints wholesale: add one lint at a time, with its fixes.
- Macros where a function would do, FFI layers, or more crates: nothing
  here needs them.

## Reviewing
Lead with the failing scenario, where it is, and the smallest fix. Keep
bugs apart from optional improvements, and say what you measured apart
from what you expect.
