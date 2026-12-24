# Engineering and ecosystem research

**Research snapshot:** 2026-12-15. Re-check upstream releases, MSRV, licenses and APIs when creating the Cargo workspace. Search results are not a substitute for testing the exact locked versions.

## 1. Language comparison

| Candidate | Strengths for Rustorrent | Costs / risks | Assessment |
|---|---|---|---|
| Rust | Memory safety without a tracing GC; strong async/networking and file-system ecosystem; one language across GUI, HTTP engine, torrent adapter, CLI/native host; Cargo; can call C libraries if needed. | Steeper learning curve; compile times and dependency graph need control; cross-platform GUI ecosystem is smaller than web/native mainstream stacks. | **Recommended.** Best match for performance, resource control, learning goal and one-language architecture. |
| Go | Simple concurrency model; the `anacrolix/torrent` package is mature and feature rich, with DHT, PEX, uTP, BitTorrent v2, WebSeeds, magnet links, trackers, IPv6, rate limits and storage backends. | GC/runtime and binary footprint may be higher than a carefully built Rust/C++ app; Go desktop GUI choices are less compelling for a polished, Rust-centric learning project; one would still choose a GUI stack and native integration. | Strong alternative if development speed and easy concurrency become more important than learning Rust and fine-grained resource control. |
| C++ | `libtorrent-rasterbar` is an established, efficient, feature-complete BitTorrent implementation with selective downloading, BitTorrent v2, rate limits and many extensions. Mature desktop ecosystem and Qt. | Manual memory/lifetime complexity; more risk-prone systems code; Rust GUI or app layer would require C ABI bindings/FFI, or the whole program must move to C++/Qt. Build/deployment dependency complexity can be higher. | Best alternative if maximum BitTorrent-engine maturity dominates and using C++/Qt is acceptable. Not the best fit for this Rust learning project. |

Do not choose a language using generic benchmark tables alone. Small synthetic language benchmarks are not representative of a desktop network-and-disk workload. Actual throughput will normally be dominated by peer/server speed, protocol, disk, connection count, TLS, piece selection and configured throttles. Prototype the real workload on target hardware.

### Why Rust wins here

- All first-party code can share one language and type system.
- No need to cross a language boundary to use a Rust torrent engine.
- Async I/O, bounded tasks/channels and ownership make resource lifetimes and concurrency explicit.
- Rust offers a path to a small native binary, but the final installer size depends heavily on GUI renderer, TLS, image codecs, debug symbols, static/dynamic linking and packaging. Measure stripped release artifacts; do not promise a specific binary size now.
- The user wants to learn Rust systems programming, so a Go/C++ switch would undermine the educational objective without a demonstrated performance need.

## 2. GUI toolkit comparison

| Toolkit | Findings | Decision |
|---|---|---|
| egui + eframe | Pure Rust, immediate-mode, portable to native and web; AccessKit integration and `egui_kittest` provide a test path. Upstream says it is not intended to look native by default; a custom, coherent theme is feasible. Eframe brings windowing/rendering/clipboard dependencies, so feature and backend choices matter for binary size. | **Prototype first.** Fits Rust learning and single-language source. Validate idle CPU, keyboard navigation, DPI, themes and visual quality before lock-in. |
| Slint | Declarative native UI, supports Rust/C++/JS/Python and Windows/Linux; vendor documents a compact runtime. Licensing needs deliberate selection: open-source GPLv3 or royalty-free/commercial licensing options, not a simple MIT/Apache default. | Strong alternative for polished declarative UI and low runtime, but inspect license obligations and generated build workflow. |
| iced | Elm-inspired, typed message/update model, Windows/Linux and multiple renderers. Current upstream repository describes the project as experimental. | Revisit if its architecture matures; not first pick for a reliability-focused downloader today. |
| Tauri | Existing rqbit desktop work uses Tauri, and it is good for web-style UI + Rust backend. | Not selected because user wants to learn/build a Rust GUI and minimize the browser/web frontend stack. Could be reconsidered if egui design validation fails. |

### GUI prototype gate

Before locking egui, build a throwaway shell with sidebar, table, details panel, add-download dialog, settings and dark/light theme. Measure idle CPU for 5 minutes, memory, startup, resize/DPI behavior and testability on Fedora/Linux and Windows CI. If appearance/accessibility or performance fails a written threshold, prototype Slint before committing.

## 3. Torrent engine candidates

### `librqbit` / rqbit

- Rust-native, async-oriented BitTorrent implementation.
- Public docs expose a `Session`, `Api`, torrent handles, metadata and file details.
- rqbit's own repository has a desktop application and demonstrates a serializable API facade.
- Recent release notes list features such as rate limits, watched `.torrent` directories, selective-download-related protocol support and PEX changes.
- It is the first library to prototype because it avoids FFI and supports the desired language-learning goal.

**Validation required:** add/remove lifecycle, duplicate info-hash behavior, pause/resume semantics, seeding policy, selected-file behavior, DHT/PEX/trackers, IPv6, UPnP, proxy support, session persistence, API stability, license, MSRV, platform support, peer visibility, resource use and engine shutdown behavior. Verify every feature against the exact version. Do not assume all requested peer/protocol fields are exposed.

Reference: https://docs.rs/librqbit/latest/librqbit/ and https://github.com/ikatson/rqbit

### Go `anacrolix/torrent`

The package describes itself as a full BitTorrent client library. Its documentation lists protocol encryption, DHT, uTP, PEX, WebTorrent, WebSeeds, BitTorrent v2, holepunching, magnet v1/v2, blocklists, IPv6, HTTP/UDP trackers, rate limiting and storage backends. It is a credible mature alternative if Rust torrent-engine capability proves insufficient.

Reference: https://github.com/anacrolix/torrent and https://pkg.go.dev/github.com/anacrolix/torrent

### C++ `libtorrent-rasterbar`

An efficient, feature-complete BitTorrent implementation, with support for BitTorrent v2, selective download, rate limits, IP filters, NAT-PMP/UPnP and many protocol extensions. It is the maturity/feature-depth benchmark. Integrating it into a Rust app would add an FFI boundary and C++ build/deployment concerns; using C++ for the entire application would change the learning objective.

References: https://www.libtorrent.org/ and https://github.com/arvidn/libtorrent

## 4. Direct-download candidates

### aria2 (important alternative/reference)

`aria2` is a mature, lightweight, C++ multi-protocol command-line download utility. Its official documentation lists HTTP(S), FTP, SFTP, BitTorrent and Metalink, segmented downloading, speed throttling, selective torrent downloading, IPv6 and JSON-RPC/XML-RPC. It can run as a daemon controlled by a GUI or browser extension. This is an excellent real-world reference and a possible fastest path to a working multi-protocol client.

Why not select it as Rustorrent's backend now: it is an external C++ process rather than a Rust library, its GPL-2.0-or-later licensing needs careful distribution review, and wrapping it would teach less about implementing download coordination in Rust. It remains a credible fallback if our Rust engines cannot meet a must-have feature. We should compare feature parity and actual memory/disk/network behavior before deciding.

Reference: https://aria2.github.io/manual/en/html/README.html and https://github.com/aria2/aria2

## 5. HTTP implementation choice

### `reqwest` + Tokio (recommended starting point)

Reqwest offers async HTTP clients, redirects, proxy configuration, TLS and optional features. Use a reused client, a bounded transfer worker pool and streaming bodies; do not buffer whole downloads into RAM. Rustorrent owns safe range/resume logic and the user-facing queue.

Reference: https://docs.rs/reqwest/latest/reqwest/

### Existing download manager library

Do not add a generic downloader crate until a prototype demonstrates a gap. A small HTTP state machine is a useful Rust learning target and avoids adopting an unverified dependency. Parallel segmented downloads are deferred until profiling shows a real need.

## 6. Browser integration

Use a WebExtension (one shared codebase with browser-specific manifests/packaging) and Native Messaging. Firefox uses `allowed_extensions`; Chromium-family browsers use `allowed_origins`. The host is registered with a browser-specific manifest. It receives length-prefixed JSON over stdin/stdout and forwards a narrowly defined request to the running app over local IPC. stdout must contain protocol frames only; logs go to stderr or tracing files.

Native Messaging is supported by MDN and Chromium documentation. A browser host must be installed/registered separately from the extension. Browser packaging and app install locations need Linux/Windows tests. Firefox Snap/Flatpak confinement can complicate access to native messaging manifests; document support limitations and test actual distribution channels.

References:
- https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Native_messaging
- https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging
- https://docs.rs/native_messaging/latest/native_messaging/

## 7. Proposed Rust ecosystem shortlist

| Concern | Candidate | Use / caution |
|---|---|---|
| Async runtime | Tokio | Bounded workers and async I/O; avoid `full` features without need. |
| HTTP | reqwest + rustls | Stream body and implement validators/range correctly. |
| System tray | `tray-icon` candidate | Windows and Linux/BSD support; Linux backend/event-loop details must be tested. |
| Torrent | librqbit | Behind `TorrentEngine` adapter; validate actual feature parity. |
| GUI | egui + eframe | Prototype first; `egui_kittest` for semantic interaction tests. |
| SQLite | SQLx or rusqlite | Pick one after migration + async/threading spike; do not use both. |
| Serialization | serde | For API/IPC/settings schemas, not arbitrary untrusted data without validation. |
| Errors | thiserror in libraries; anyhow at app boundaries if useful | Keep user-facing errors actionable. |
| Logging | tracing + tracing-subscriber | Structured events, redaction and bounded retention. |
| CLI | clap | Optional maintenance/debug CLI, not required in first UI milestone. |
| Testing | cargo-nextest, tempfile, proptest, tokio test utilities | Nextest is a runner, not a replacement for test design. |
| GUI testing | egui_kittest | Based on AccessKit; confirm compatibility with chosen egui version. |
| Coverage | cargo-llvm-cov | Track trends; coverage percentage is not proof of correctness. |
| Dependency security | cargo-audit, cargo-deny | Advisory and policy checks; review false positives. |
| Dependency hygiene | cargo-machete | Detect unused dependencies. |
| Mutation testing | cargo-mutants | Use on core logic, not necessarily every PR. |
| Fuzzing | cargo-fuzz | Nightly/LLVM and Unix-like host limitations; schedule on Linux. |
| API compatibility | cargo-semver-checks | Useful if the project exposes a stable Rust library API. |
| Release | cargo-dist (candidate) | Prototype package formats and platform signing before selection. |

### Local time for desktop schedules

The desktop uses `Instant` to set the next check. Matching a schedule also needs the local weekday and minute, including any daylight saving adjustment. `SystemTime` alone does not provide that calendar conversion. The desktop converts the current time and passes the two values to the domain, so tests can exercise midnight and offset changes without changing the system clock.

[Cargo.toml](../Cargo.toml) selects Jiff 1.1.1 (MIT or Unlicense, minimum Rust 1.85) with default features disabled. `tz-system` detects the computer's time zone, `tzdb-zoneinfo` reads system data on Linux and macOS, and `tzdb-bundle-platform` provides bundled data on Windows. [Cargo.lock](../Cargo.lock) already contained Jiff and its dependencies. Using it directly adds no new packages to the lockfile, though the desktop build now compiles Jiff and its core library.

The project avoids a direct dependency on Chrono because [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) lists it as unmaintained. Chrono 0.4.46 remains a transitive dependency through `librqbit-dht`.

## 8. Tooling / CI research links

- egui: https://github.com/emilk/egui
- egui_kittest: https://github.com/emilk/egui/tree/main/crates/egui_kittest
- Slint FAQ/licensing/platforms: https://slint.dev/faqs
- Iced: https://github.com/iced-rs/iced
- aria2: https://github.com/aria2/aria2
- tray-icon: https://docs.rs/tray-icon/latest/tray_icon/
- GitHub Actions: https://docs.github.com/en/actions
- CodeQL supports Rust: https://docs.github.com/en/code-security/code-scanning/introduction-to-code-scanning/about-code-scanning-with-codeql
- Nextest: https://nexte.st/
- LLVM coverage: https://github.com/taiki-e/cargo-llvm-cov
- cargo-audit: https://github.com/rustsec/rustsec/tree/main/cargo-audit
- cargo-deny: https://github.com/EmbarkStudios/cargo-deny
- cargo-mutants: https://mutants.rs/
- cargo-fuzz: https://rust-fuzz.github.io/book/cargo-fuzz.html
- cargo-dist: https://opensource.axo.dev/cargo-dist/

## 9. Internet use and Egypt constraints

The application cannot guarantee that a particular peer, tracker or protocol works through every ISP/router in Egypt. Connectivity depends on the network, NAT, DNS, peer availability, tracker reachability and ISP policies. Build standards-compliant protocol support and robust diagnostics; do not hard-code country-specific trackers or promise bypass of network restrictions.

The app should default to conservative concurrency and expose controls for upload/download rates, active task count, schedule windows and quota thresholds. DHT/PEX/tracker traffic and protocol overhead should be minimized where feasible, but must not be misrepresented as zero. A configurable “pause all transfers at quota threshold” policy is more trustworthy than an automatic “unlimited” assumption.
