---
name: rust
description: How Rust is written in yadbc: the smallest change that is correct. What to check before writing code, the shapes we prefer, panics vs errors, types that keep their invariants, async that doesn't stall, measured performance, bug fixes and tests, unsafe, docs and lints, and how to review and report. Use when writing, changing, fixing, reviewing or designing Rust in yadbc, or choosing a crate.
---

# Rust in yadbc

Understand the change first: read the code it touches and follow the flow
end to end. Then make the smallest change that is correct. A small diff in
the wrong place isn't lean, it's a second bug. AGENTS.md wins if this ever
disagrees with it.

## Before writing anything
Stop at the first step that holds:
1. **Does it need to exist?** Skip speculative needs ("for later", "in
   case"); say what you skipped and when it would be worth adding.
2. **Is it already here?** `Load<T>`, `Execution`, `Browsing`, `Changes`,
   `Dialect`, `scripts`, `settings`, `history::now`, `history_panel::ago`
   and the driver helpers cover a lot. Reimplementing what lives a few
   files over is the most common waste.
3. **Does std do it?** `split_once`, `chunks`, `windows`, `retain`,
   `entry().or_insert_with`, the `Option`/`Result` combinators,
   `LazyLock`/`OnceLock`, `std::iter::{once, repeat_n}`, `Duration`.
4. **Does a dependency we have do it?** Check `Cargo.toml` first: tokio,
   futures-util, async-channel, serde, serde_json, toml, rusqlite, dirs,
   keyring, russh, rustls, tree-sitter, and gpui-kit's components (`setting`,
   `table`, `resizable`, `input`, `Editor`…). A new crate needs a reason a
   few lines can't meet, written in the PR description.
5. **Can it be one expression?** Write that.
6. **Only then** the least code that works.

Of two options the same size, take the one that is right at the edges:
empty input, huge input, non-UTF-8, a cancelled task.

## Shapes
- **Enums, not traits.** Several implementations are an enum, as `Session`
  is, so the compiler finds every place a new one must be handled. No trait
  with one implementation, and no trait or seam added only to mock.
  ```rust
  // Not this: a trait and a box for a set of drivers we know.
  trait Driver { fn label(&self) -> &'static str; }
  struct Conn(Box<dyn Driver>);

  // This: an enum; a new variant won't compile until every match handles it.
  enum Session { Pg(Pg), Mysql(Mysql), Sqlite(Sqlite) }

  impl Session {
      fn label(&self) -> &'static str {
          match self {
              Session::Pg(_) => "PostgreSQL",
              Session::Mysql(_) => "MySQL",
              Session::Sqlite(_) => "SQLite",
          }
      }
  }
  ```
- **Concrete first**, a generic when callers really choose, `dyn` last.
- **Decisions are plain functions on plain data**, with a test; views
  forward events and draw. Computation is a free function; associated
  functions are constructors and methods.
- **One enum, not flags that can disagree**: `Option<Browsing>` and
  `Load<T>`, not a `bool` beside two `Option`s.
- **Types say what values are**: `Path`/`PathBuf`, `Duration`, a `Range`
  rather than a `(start, end)` pair. A type with an invariant checks it at
  every way in: its constructor, `TryFrom` (never `From`, which can't fail),
  and `Deserialize`, which a derive lets skip the constructor.
  ```rust
  /// A TCP port; 0 isn't one.
  #[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
  #[serde(try_from = "u16")] // without this, a config file can still build Port(0)
  pub struct Port(u16);

  impl TryFrom<u16> for Port {
      type Error = String;

      fn try_from(n: u16) -> Result<Self, String> {
          if n == 0 { Err("0 isn't a port; Postgres uses 5432".into()) } else { Ok(Port(n)) }
      }
  }
  ```
- **Narrow visibility**: private or `pub(super)` by default, `pub` only for
  what another crate uses. No `Rc`/`Arc`/`RefCell` in a signature unless
  sharing is the point.
- **Borrow, or share with `Arc`**; don't `clone()` to quiet the borrow
  checker on a hot path, and never copy rows.
- **`derive`** `Debug`, `Clone`, `Default`, `PartialEq` rather than writing them.
- **Constants, not configuration**: no builder, factory or setting for a
  value that never changes. A magic number is a named `const` with a comment
  saying why that value.
- **Names** are one or two short words saying what the thing is: no
  `Manager`, `Service` or `Factory`, no repeated module name
  (`history::Entry`, not `history::HistoryEntry`).
- **Fewest files**: a new module when a file has a clear second job, not one
  per type. No macro where a function would do.

## Panics and errors
- A panic means a bug. Bad input, a dropped connection, a missing file, a
  failed query: `Result`. Never `catch_unwind` to carry on.
- Outside tests, write `expect("why this can't fail")`, not `unwrap()`.
  An assertion names the values that broke it:
  `assert!(row < rows, "row {row} past {rows} rows")`.
  ```rust
  let first = rows.first().unwrap(); // not this: a crash with no clue
  let first = rows.first().expect("a chunk is never empty");
  assert!(row < rows.len(), "row {row} past {} rows", rows.len());
  ```
- Errors are strings for people, with a hint when the fix isn't obvious.
  An error type only when code branches on it, classified from the
  database's error code, never its message; `From` impls let `?` convert,
  `map_err` adds context.
  ```rust
  // Not this: breaks with another server version or language.
  let missing = e.to_string().contains("doesn't exist");
  // This: the driver matches the server's error codes.
  let missing = matches!(&e, mysql_async::Error::Server(s) if [1146, 1054, 1049].contains(&s.code));
  ```
- Secrets live only in the OS keyring, and never reach `Debug`, logs or
  error text: a type holding one implements `Debug` by hand, redacted,
  with a test that nothing leaks.
  ```rust
  pub struct Password(String);

  impl std::fmt::Debug for Password {
      fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
          f.write_str("Password(***)")
      }
  }

  #[test]
  fn password_debug_hides_it() {
      assert!(!format!("{:?}", Password("hunter2".into())).contains("hunter2"));
  }
  ```

## Async
- `async fn` rather than `fn -> impl Future`.
- Futures handed to tokio are `Send`: no `Rc` or `RefCell` borrow held
  across an `.await`. Know what else stays alive across each one.
- CPU-heavy work in a task yields every 10 to 100 µs or moves to
  `spawn_blocking`. A future that is always ready never yields and starves
  its thread.

## Performance
- Measure the same input and build before and after:
  `cargo run --release -p yadbc-core --example bench`. Never guess. Time to
  the first rows counts as much as the total; a faster loop that buffers is
  slower.
- Per row, lift out every allocation, copy, lock, log line and `format!`
  you can; work per chunk.
- `with_capacity` when the size is known, but never size an allocation from
  a length that came from outside. `collect()` beats a `push` loop; reuse a
  buffer with `.clear()`.
- Strings made often and never changed: `Arc<str>` or `Box<str>`. Hot data
  sits one pointer away, not behind `Arc<Box<…>>`. `shrink_to_fit` a large
  collection that lives on after it stops growing.

## Bugs and tests
- Fix the cause, once, where every caller passes through. Find the callers
  of what you're touching first; patching only the reported path leaves the
  rest broken. Every fix gets a regression test.
- Logic that branches leaves one small test in its module's `mod tests`:
  the smallest thing that fails if the logic breaks. One-liners need none.
- A test must be able to fail for a plausible bug: work the expected value
  out separately, never restate a constant or mirror the code's branches.
- Streaming: hold back the second batch and check the first already
  arrived; a final row count can't tell streaming from buffering.
  ```rust
  #[test]
  fn first_batch_arrives_before_the_rest() {
      let (tx, source) = std::sync::mpsc::channel();
      tx.send(vec![1, 2, 3]).unwrap(); // `tx` stays open: the second batch is held back
      let rows = stream_rows(source); // what's being tested
      let first = rows.recv_timeout(Duration::from_secs(1)).expect("the first batch waited for the rest");
      assert_eq!(first, [1, 2, 3]);
  }
  ```
- Drivers are tested against real, disposable databases, in the test
  bodies all drivers share.

## Unsafe
There is none. Adding some needs a reason safe code can't meet (FFI, or a
speed-up you measured), a `// SAFETY:` comment per block saying why it
holds, and a run under Miri. A function is `unsafe` only if misuse causes
undefined behaviour; safe code that can cause it is never acceptable.

## Docs, comments and lints
- A doc comment opens with one line saying what the item is. Modules have
  `//!` docs. Public items in `core` and `sql` that can fail or panic say
  when, under `# Errors` and `# Panics`.
- Comments say why, briefly. Docs describe the code as it is, not how it
  got there.
- Silence a lint with `#[expect(lint, reason = "…")]`, not `#[allow]`: it
  warns once the lint stops firing. Add stricter lints one at a time, each
  with its fixes.
  ```rust
  #[allow(clippy::too_many_arguments)] // not this: stays after the reason is gone
  #[expect(clippy::too_many_arguments, reason = "one parameter per connection field, as the form has")]
  ```
- Cargo features only add; enabling one never removes or changes anything.

## Never cut
Validation where input comes from outside (SQL, file paths, URLs, anything
an MCP client sends), error handling that keeps data from being lost,
secrets handling, accessibility labels, measuring performance work, and
anything the user asked for explicitly.

## Reviewing and reporting
- A review leads with the failing scenario, where it is, and the smallest
  fix. Keep bugs apart from optional improvements, and what you measured
  apart from what you expect.
- After a change: the code first, then a few lines on what you skipped and
  when it would be worth adding. A write-up someone asked for (a PR
  description, a report) is given in full.
