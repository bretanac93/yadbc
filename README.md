# yadbc

A native SQL client (PostgreSQL, SQLite) in Rust with GPUI. The current code is the Phase 0 spike: a virtual grid fed by streamed query results.

```sh
cargo run --release -- synth 1000000 30                    # generated data
cargo run --release -- pg 'postgres://user:pw@host/db' 'select ...'
cargo run --release -- sqlite ./file.db 'select ...'
```

- `crates/core`: drivers and chunked result storage (no UI). Test with `cargo test -p yadbc-core`. The Postgres tests run only when `YADBC_TEST_PG=postgres://...` is set, and the TLS test when `YADBC_TEST_PG_SELF_SIGNED=postgres://...?sslmode=require` points at a server with a self-signed certificate.
- `crates/app`: the GPUI app (`gpui-kit`), with an FPS overlay for measuring.
