# ADR 0004: Use `rusqlite` (bundled) for SQLite persistence

- **Status:** Accepted (resolves open decision `D-03`)
- **Date:** 2026-12-16

## Context

Rustorrent needs local SQLite persistence with versioned migrations, transactions, WAL mode, and crash recovery across Linux x86-64 and Windows x86-64. Two Rust candidates were evaluated: `sqlx` and `rusqlite`.

## Decision

Use `rusqlite` with `default-features = false` and the `bundled` feature.

## Reasons

1. **Matches synchronous `DownloadStore` port:** `AppService` and `InMemoryStore` use synchronous trait methods (`save`, `list`, `get_mut`, `remove`), keeping the application layer simple without async DB pool plumbing.
2. **Self-contained builds (`bundled`):** Compiling SQLite from source via `libsqlite3-sys` avoids requiring system `libsqlite3-dev` packages on Linux or external DLLs on Windows CI.
3. **Zero compile-time `DATABASE_URL` friction:** Unlike `sqlx::query!`, `rusqlite` does not require a live database or offline query cache at compile time.
4. **Permissive license:** MIT, compatible with `deny.toml`.

## Consequences

- Database writes run synchronously on the caller's thread (or a dedicated persistence thread if write volume grows later).
- We own explicit SQL migration tracking via `migrations/*.sql` and `schema_migrations`, which keeps schema changes transparent and easy to test.
