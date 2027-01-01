# ADR 0005: Use `librqbit` 9.1.0 behind `TorrentAdapter`

- **Status:** Accepted for Milestone 0.0.5 (resolves open decision `D-02`)
- **Date:** 2026-12-16

## Context

Rustorrent needs BitTorrent v1 support (`.torrent` files, magnet URIs, file listing/selection, pause/resume, seeding, and live transfer stats) in pure Rust without an external daemon or C++ FFI boundary.

## Decision

Use `librqbit` (`9.1.0`, `default-features = false`, `features = ["rust-tls"]`), strictly isolated behind `src/adapters/torrent/mod.rs`.

## Consequences

- `domain`, `application`, and `ui` never import `librqbit` types (`Session`, `ManagedTorrent`, `TorrentStats`, etc.).
- Local bencode inspection (`inspect_torrent_bytes`) and DHT-disabled local sessions allow deterministic integration tests without public trackers or internet access.
- `librqbit` with `rust-tls` uses pure-Rust TLS and SHA-1 (`ring`), avoiding system `openssl-sys` / `libssl-dev` dependencies on Linux and Windows CI.

## Issue #63 extension

The January 1, 2027 extension retains the locked 9.1.0 API and adds a local Cargo patch for application-owned verified-piece checkpoints. The extension is implemented with final verification pending. The application enables `rust-tls` and `disable-upload` with default features disabled.

Upstream exposes verified bits for export but has no per-add input for them. Its automatic session restoration would start transfers outside application queue and policy decisions and does not support the selective storage factory. Keep that restoration disabled. Add one serialization-excluded Rust option for initial verified bits and preserve upstream package manifests, features, lockfile and attribution.

The application validates bounded checkpoint identity, file layout and selected payload identities. The engine consumes supplied bits once, validates their shape and sampled checksums, preserves concurrent Pause requests and uses full verification after rejected or errored initialization. Payload write failures require a fresh engine handle and storage with full verification. Unselected boundary pieces remain excluded from checkpoint evidence.

This creates a small local maintenance obligation across three upstream source files. `bash scripts/dev.sh engine` checks provenance, formatting and focused behavior using the preserved upstream lockfile and application features. That development test graph can differ from the application's dependency graph, so both suites remain necessary. See the [patch notes](../../vendor/librqbit/BIOTORRENT_PATCH.md) and [checkpoint design](../TECHNICAL_DESIGN.md#verified-piece-checkpoints) for implementation details.
