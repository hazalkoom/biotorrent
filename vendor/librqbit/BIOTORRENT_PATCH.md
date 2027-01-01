# BioTorrent librqbit patch

This directory contains the `librqbit` 9.1.0 registry package, distributed under
Apache-2.0 by Igor Katson and contributors. The package manifest, dependency
versions and feature definitions retain their original bytes. The root
`Cargo.toml` selects this source with a Cargo patch and continues to enable only
`rust-tls` and `disable-upload`.

The registry archive SHA-256 is
`4e35a06e481e854f69141928d067406397b3ad7a47bfdc095bc31325f44f5d13`.
Its recorded upstream commit is
`4309d38769ef93f6ee4f01a1ab147009a197fa8f`.
`UPSTREAM_PROVENANCE.json` records the registry archive location, commit and
individual SHA-256 values for all 179 package files. It also records the
attribution and license sources. The registry extraction marker `.cargo-ok`
is local Cargo cache state and is omitted.

The registry package omitted the repository's license file. `LICENSE` preserves
the upstream copyright and Apache-2.0 notice fetched from that exact commit.
`LICENSE-APACHE` contains the complete Apache-2.0 license from the Apache Software
Foundation. The original package contains no NOTICE file.

The local changes for BioTorrent issue #63 are limited to three upstream files.

- `src/session.rs` accepts optional `AddTorrentOptions.initial_verified_pieces`
  and forwards the owned bytes into initialization. Serde skips this field in
  both directions, keeping it available only through the in-process Rust API.
- `src/torrent_state/initializing.rs` subjects supplied bytes to the existing
  fastresume checks. The byte count must match the torrent piece count, unused
  trailing bits must be zero, and every sampled checksum must return `Ok(true)`.
  A malformed bitmap, checksum mismatch or storage read error uses the existing
  full checker. Supplied bytes are consumed once so an interrupted fallback
  cannot retry a rejected bitmap. Prior-error retries ignore supplied bytes.
  Sampled reads and file normalization honor pause requests. Local synthetic
  tests exercise these paths, including deterministic barriers for pausing
  sampled validation and interrupting a full-check fallback.
- `src/torrent_state/mod.rs` supplies no initial bitmap when retrying an errored
  torrent and checks the current pause intent before transitioning to live state
  after initialization. Releasing initialization ownership and publishing its
  result share the state lock, and stale results cannot replace another
  initialization or live state.

The caller remains responsible for validating checkpoint identity, file layout
and file identity before supplying any bits. Validation samples pieces using the
upstream algorithm. Pieces outside that sample rely on the caller's checkpoint
validation. No automatic session persistence or restoration is enabled by this
patch, and no network discovery or listener settings change.

Run the source and attribution checks from the repository root.

```bash
python3 scripts/test_librqbit_patch.py
cargo test --manifest-path vendor/librqbit/Cargo.toml --no-default-features --features rust-tls,disable-upload --lib verified_piece_resume_tests -- --test-threads=1
```

Application integration coverage remains in BioTorrent's torrent adapter and
process lifecycle suites.
