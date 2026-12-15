# ADR 0001: Use Rust for the desktop application

- **Status:** Proposed / accepted for prototype
- **Date:** 2026-12-15

## Context

Rustorrent needs a low-resource cross-platform desktop app, HTTP networking, BitTorrent integration, filesystem/database handling, OS integration and a browser native host. The project is also a Rust learning exercise.

## Decision

Use Rust for the main application and first-party native helper processes.

## Alternatives considered

- **Go:** excellent concurrency and the anacrolix/torrent library has substantial protocol coverage. It is a credible alternative if shipping speed and straightforward concurrency outweigh a Rust learning objective.
- **C++:** libtorrent-rasterbar is a highly capable engine and C++/Qt is a mature desktop stack. It adds manual lifetime complexity if the application is written in Rust, or changes the project language if written entirely in C++.

## Consequences

- One language across UI, application services, HTTP, native messaging and most adapters.
- Strong ownership and type checking around concurrency and resource lifetimes.
- Steeper learning curve and potentially longer compile times.
- Final binary/installer size must be measured; language name alone does not guarantee a small package.
- If librqbit cannot meet important torrent requirements, evaluate a different Rust engine or an explicit C ABI boundary before changing the whole application language.
