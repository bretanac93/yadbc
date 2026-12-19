---
name: rust-guidelines
description: Microsoft's Pragmatic Rust Guidelines, cut to what applies to yadbc (a desktop app and its workspace crates; no FFI, no published libraries). Panics vs errors, types, async, performance, tests, docs and lints, with rule IDs to look up, and the rules we don't follow. Use when writing, reviewing or refactoring Rust in yadbc.
---

# Rust guidelines for yadbc

Everything needed is on this page; nothing here needs a network. Source:
Microsoft's Pragmatic Rust Guidelines, version 2026.6 (site generated
2026-11-30), all 90 rules read and cut to those that apply to yadbc. The
`M-…` IDs are the source's, kept so a rule can be traced back, not to be
looked up. AGENTS.md wins where the two disagree. How small code should be
is the lean Rust skill's job (`.agents/skills/lean-rust/SKILL.md`); this
one is about getting it right.

## Panics and errors
- A panic is a bug, never an expected failure (M-PANIC-IS-STOP, M-PANIC-ON-BUG).
  Bad input, a dropped connection, a missing file: `Result`.
- Outside tests, `expect("why it can't fail")`, not `unwrap()`. Assertions
  name the values that broke them (M-PANIC-MESSAGE):
  `assert!(row < rows, "row {row} past {rows} rows")`. No `catch_unwind` to carry on.
- Errors are strings for people, with a hint when the fix isn't obvious
  (M-APP-ERROR allows that in an application). A type only when
  code branches on it, classified from the engine's error code, not its
  message, with `From` so `?` converts (M-FROM-ERROR) and `map_err` to add context.
- Secrets never reach `Debug`, logs or error text: redact by hand, with a
  test that it holds (M-PUBLIC-DEBUG).

## Types
- The strongest std type: `Path`, `Duration`, a range rather than
  `(start, end)` (M-STRONG-TYPES, M-IMPL-RANGEBOUNDS).
- A type with an invariant checks it at every way in: constructor,
  `TryFrom` (never `From`), and `Deserialize`, which a derive lets bypass
  the constructor (M-STRONG-TYPES-GUARD).
- Concrete, then generic, then `dyn`. Several implementations are an enum,
  as `Session` is (M-DI-HIERARCHY). No `Rc`/`Arc`/`RefCell` in a signature
  unless sharing is the point (M-AVOID-WRAPPERS).
- Computation is a free function, not an associated one (M-REGULAR-FN).
  Two short words, no `Manager`/`Service`/`Factory`, no module prefix
  (M-WEASEL-WORDS, M-SHORT-NAMES).
- A magic number is a named `const` with a comment on why that value (M-DOCUMENTED-MAGIC).

## Async
- `async fn` over `fn -> impl Future` (M-ASYNC-FN). Futures given to tokio
  are `Send`: nothing `!Send` held across `.await` (M-TYPES-SEND).
- CPU-bound work yields every 10 to 100 µs or moves to `spawn_blocking`; a
  future that is always ready never yields (M-YIELD-POINTS). Know what
  stays alive across each `.await`.

## Performance
- Measure the same input and profile before and after
  (`cargo run --release -p yadbc-core --example bench`). Time to first rows
  counts as much as the total: a faster loop that buffers is slower
  (M-HOTPATH, M-THROUGHPUT).
- Per row: no allocation, copy, lock, log or `format!` you can lift out
  (M-LOG-OVERHEAD); batch per chunk. `with_capacity` for known sizes, but
  never from an untrusted length; `collect()` over `push` loops
  (M-INITIAL-CAPACITY). Reuse buffers with `.clear()` (M-MEM-REUSE).
- Immutable, often-made strings as `Arc<str>`/`Box<str>` (M-BOX-DST); no
  nested `Arc<Box<…>>` on hot data (M-AVOID-INDIRECTION).

## Tests
- A test fails for a plausible bug, with the expected value worked out
  apart from the code, not a copy of a constant or of its branches
  (M-TAUTOLOGICAL-TESTS). Streaming: hold back the second batch and check
  the first already arrived; a final row count can't catch buffering.

## Unsafe
None today. Adding it needs a reason (FFI, a measured speed-up), a
`// SAFETY:` comment per block, Miri, and `unsafe fn` only where misuse is
undefined behaviour; safe code that can cause UB is never acceptable
(M-UNSAFE, M-UNSAFE-IMPLIES-UB, M-UNSOUND).

## Docs and lints
- Doc comments open with a one-line summary (M-FIRST-DOC-SENTENCE);
  modules have `//!`; public fallible or panicking items in `core` and `sql`
  have `# Errors` / `# Panics` (M-CANONICAL-DOCS). Describe what is, not
  how it came to be (M-NO-META-DESIGN-DOCUMENTATION).
- `#[expect(lint, reason = "…")]`, not `#[allow]`: it warns when it goes
  stale (M-LINT-OVERRIDE-EXPECT). Cargo features are additive (M-FEATURES-ADDITIVE).

## Reviews
Lead with the failing scenario, where it is and the smallest fix. Keep
defects apart from optional improvements, and measured results apart from predictions.

## Not here
- Builders, mockable syscalls, a `test-util` feature (M-INIT-BUILDER,
  M-MOCKABLE-SYSCALLS, M-TEST-UTIL): drivers are tested against real,
  disposable databases, and we add no trait or seam just to mock.
- Error structs with backtraces (M-ERRORS-CANONICAL-STRUCTS): no published libraries.
- `target-cpu` (M-TARGET-CPU): a desktop app runs on CPUs we don't pick.
  mimalloc (M-MIMALLOC-APPS), `foldhash` (M-FAST-HASHER): only with a benchmark.
- Clippy's pedantic group: the tree isn't clean against it; add lints one
  at a time, each with its fixes.
- Macros, FFI, `-sys` crates, splitting crates further: nothing here needs them.
