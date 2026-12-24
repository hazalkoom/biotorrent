# Open decisions and validation register

Do not silently turn these into assumptions. Resolve them through small spikes, explicit user choices or ADRs.

| ID | Question | Proposed approach | How to validate |
|---|---|---|---|
| D-01 | Which desktop UI shell is best for polish and idle efficiency? | Adopted `tao` + `wry` native WebView (`assets/ui/`) after outgrowing `egui`/`eframe`. | Release size <= 18.50 MiB, zero idle CPU, and `UiBridge`/`DesktopApp` IPC tests pass on Linux, macOS, and Windows. |
| D-02 | Does librqbit cover required torrent behavior and expose requested advanced stats? | First torrent engine candidate. | Feature matrix and synthetic local swarm; review current API, license, MSRV and release cadence. |
| D-03 | SQLx or rusqlite? | One library only. | Compare async/threading ergonomics, migration tooling, binary/dependency impact and tests. |
| D-04 | How does “stop” differ from pause and remove? | Stop = stop transferring but retain task; remove = remove task metadata, with separate keep/delete-data choice. | Confirm UI wording with user before state machine. |
| D-05 | What counts against user's ISP quota? | Track app payload upload and download separately and combined. | Expose configuration; explain counters may not match ISP meter. |
| D-06 | How should schedule timezone/DST behavior work? | User-configured local timezone, explicit handling of midnight/DST. | Acceptance tests and user-facing examples. |
| D-07 | How to reach app from the public internet? | VPN/reverse proxy first; no relay in MVP. | Evaluate router/NAT reality and threat model before offering direct exposure. |
| D-08 | Which installer formats? | Windows installer/portable; Linux AppImage and/or distro packages. | Prototype cargo-dist and package maintenance burden. |
| D-09 | Which exact BitTorrent features in MVP? | DHT, PEX and standard trackers where engine supports; defer UPnP/proxies if needed. | Engine capability matrix and tests on actual networks. |
| D-10 | Does user’s “3.5” mean MB/s or Mbps? | UI stores bytes/sec and allows unit configuration; never infer limits from the estimate. | User can run a speed test and set the value. |
| D-11 | Is browser auto-capture wanted? | Explicit context-menu/toolbar action first. | Test extension UX; auto-interception requires separate privacy permission design. |
| D-12 | Project license? | Prefer permissive MIT OR Apache-2.0 if dependency licenses allow. | Check all dependencies and user choice before adding license file. |
| D-13 | Should download history preserve source URLs? | Minimize sensitive persistence; make history detail configurable. | Privacy review before final schema. |

## Product decisions already captured

- Direct-download protocols: HTTP/HTTPS first; FTP/SFTP deferred.
- Torrent seeding: enabled after completion by default until manual stop; provide an option to stop automatically at completion.
- Remote management: LAN and internet are desired, delivered in stages with secure configuration.
- Languages: English initially, localization-ready.
- Platforms: Linux/Windows x86-64 first; ARM64 later.
- Browser: Firefox and Chromium-family support desired.
- Media preview and torrent creation are not MVP features.
