# ADR 0006 — Coordinate desktop ownership per profile

- **Status** Accepted
- **Date** 2026-12-31

## Context

Associated files and browser links can start several processes against one data directory. Recovering interrupted downloads from each process changes rows owned by live workers. A separate process also cannot update the desktop's cached application service directly.

## Decision

Acquire an exclusive lock on a permanent profile file before desktop recovery. Hold it until workers stop and their final state is saved. Secondary launches forward one bounded request at a time over local IPC to the owning desktop controller. Unix uses a private socket directory with matching peer UIDs. Windows uses a local named pipe with continuous instance ownership and remote clients rejected.

Each listener publishes fresh random discovery data in the profile. The server greeting and client capability are independent. Keep the profile private. One listener thread, bounded frames, four-second communication deadlines and a single outstanding GUI request bound resources. A timed-out event retains its queue slot until the GUI consumes or drops it.

The native host checks ownership for every frame. With no desktop, it holds the profile lock only while opening a fresh auxiliary store and saving that request. Auxiliary stores skip crash recovery. The Remote API also skips recovery and retains its existing separate state model.

## Alternatives

Polling SQLite would require refresh and conflict rules for desktop state and workers. A loopback TCP listener would add port allocation and exposure concerns. Replaying requests after a missing response could add a download twice. Callers therefore report an uncertain delivery and ask the user to inspect the queue before retrying.

## Consequences

Only the profile owner performs desktop recovery. Local files require preview confirmation, while accepted links follow queue and network policy. Shutdown cancels the local listener before releasing ownership. An abrupt Unix exit can leave a small private socket directory in the temporary directory. The next listener uses a fresh endpoint. Durable torrent metadata and verified payload resume remain tracked in #63.
