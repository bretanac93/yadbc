---
name: rust-guidelines
description: Apply Microsoft's Pragmatic Rust Guidelines when designing, implementing, refactoring, or reviewing Rust APIs, error handling, unsafe code, async workloads, and performance-sensitive paths. Use for idiomatic Rust reviews and trade-offs, including in yadbc.
---

# Pragmatic Rust decisions

Start with the changed behavior and its callers. Identify who owns the data,
what callers can do on failure, and whether the interface is public. Read
only the sections that apply. For reviews, lead with the failing scenario,
its location, and the smallest fix. Separate correctness defects from
optional improvements. Keep review-only requests read-only.

This is a selective interpretation of [Microsoft's Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines/)
(version 2026.6). Use the [checklist](https://microsoft.github.io/rust-guidelines/guidelines/checklist/index.html)
to look up a rule by ID. Respect the source's distinction between required
invariants and recommendations. Follow project conventions where choices
are open.

## Protect the contract

- Distinguish invalid input and operational failures from broken internal
  invariants. Return a recoverable error for the former. If a bug makes
  continuing invalid, fail with the violated assumption in the message.
  Check what can unwind through callbacks or FFI. See [correctness](https://microsoft.github.io/rust-guidelines/guidelines/correctness/index.html)
  (M-PANIC-ON-BUG, M-PANIC-IS-STOP).
- For a reusable API, let callers classify failures without parsing prose.
  Preserve the underlying cause. Use `From` for one unambiguous conversion
  and explicit mapping when the call site supplies context. At an application
  boundary, explain what failed and how to recover. Redact secrets in
  diagnostics, including derived `Debug` output.
- Prefer safe Rust. Reject shortcuts that erase lifetimes or bypass thread
  safety. For unavoidable `unsafe`, isolate the operation, state caller
  obligations under `# Safety`, and justify each operation at the call site.
  Check that every safe input preserves those invariants, including on early
  return or panic. Require measurements for a speed-based justification
  (M-UNSAFE, M-UNSOUND). Keep [FFI](https://microsoft.github.io/rust-guidelines/guidelines/ffi/index.html)
  limited to translation, ownership and boundary checks.

## Make the easy call correct

- Choose a domain type when confusing units or identifiers could silently
  succeed. Validate at construction and check every other entry point,
  including deserialization. A private field alone cannot protect an
  invariant if a derived implementation bypasses validation.
- Start with a concrete type. Introduce a generic for genuine caller choice
  and dynamic dispatch for runtime variation. Let the implementation own
  sharing and locking where possible. Avoid making a public signature
  depend on an incidental driver, runtime, or synchronization crate.
- For many interacting options, validate the combination when building.
  Keep common operations inherent and expose one obvious import path.
  Preserve existing public paths unless a breaking change is intentional.
  See [library UX](https://microsoft.github.io/rust-guidelines/guidelines/libs/ux/index.html)
  and [resilience](https://microsoft.github.io/rust-guidelines/guidelines/libs/resilience/index.html).
- Try functions and traits before macros. When syntax really matters,
  prefer `macro_rules!` where sufficient and keep the generated signature
  predictable. Keep Cargo features additive so enabling two consumers'
  requirements together preserves both behaviors.

## Check the cost where it occurs

- Reproduce the workload first. Measure latency, throughput and peak memory
  as relevant. Compare the same input and build profile before and after.
  A faster loop can still delay the first useful result.
- In a hot loop, look for per-item allocation, copying, locking and log
  formatting. Reserve a bounded estimate, reuse scratch space, and release
  excess capacity when a collection becomes long-lived. Treat untrusted
  lengths as input to validate before allocating.
- Check whether a busy async task actually yields. An immediately ready
  future can keep a worker busy indefinitely. Bound batches, yield between
  them when needed, and keep blocking work off the executor. Check what
  remains live across each await. See [performance](https://microsoft.github.io/rust-guidelines/guidelines/performance/index.html)
  (M-YIELD-POINTS, M-ASYNC-STACK-SIZE).

## Verify what callers observe

Write an example or regression test that would fail for a plausible bug.
Derive the expected result independently of the implementation. For a
streaming query, hold back the second batch and verify the first is already
available. A final row count alone cannot detect accidental buffering.

Document public behavior, errors, panic conditions and safety obligations
where relevant. Keep lint exceptions narrow and use `#[expect(...)]` with
a reason when supported. Run the project's checks. Report untested paths
and distinguish measured results from predictions.

## Applying this in yadbc

Follow [AGENTS.md](../../../AGENTS.md) for the workspace checks and benchmark.
Keep driver dispatch in `Session` and SQL decisions independent of GPUI.
Use strings for human-facing failures and typed errors when code branches
on them. For example, classify a missing column from the engine's error
code before formatting the message. Exercise driver behavior against a
disposable database. Keep thread-bound UI state local and send plain data
to workers. Changes to allocators, CPU targets or workspace dependencies
need a concrete reason and a check against supported release platforms.
