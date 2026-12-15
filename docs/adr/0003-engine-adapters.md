# ADR 0003: Keep HTTP and torrent engines behind application-owned ports

- **Status:** Proposed / accepted architectural constraint
- **Date:** 2026-12-15

## Context

HTTP downloads and BitTorrent have different semantics, but the UI should present a unified queue and common lifecycle. Third-party libraries can change APIs or be replaced.

## Decision

Use separate `HttpDownloadEngine` and `TorrentEngine` ports/adapters. The application coordinates common lifecycle, queue, priorities, schedules, quotas and user-visible states. Protocol-specific details remain behind adapters and capability-aware view models.

## Consequences

- The domain and UI do not depend on reqwest/librqbit concrete types.
- Tests can use fake engines and deterministic adapters.
- There is some mapping code and interface design overhead.
- Do not force HTTP and torrent into a fake identical API: peer lists and trackers exist only for torrents; HTTP range validators exist only for direct downloads.
