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
