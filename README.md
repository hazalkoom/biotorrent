# Rustorrent — engineering plan

**Status:** Product discovery substantially complete; architecture is a proposed baseline, not an implementation lock.  
**Plan date:** 2026-12-15  
**Target:** Linux x86-64 and Windows x86-64 first; ARM64 later.

Rustorrent is a cross-platform desktop download manager combining ordinary HTTP/HTTPS downloads with BitTorrent. The product goal is a simple, low-resource application with advanced controls available when needed.

## Read in this order

1. [Product requirements](docs/PRODUCT_REQUIREMENTS.md) — what we are building and what is in each release.
2. [Engineering research](docs/ENGINEERING_RESEARCH.md) — Rust vs Go vs C/C++, GUI choices, libraries and tooling.
3. [Technical design](docs/TECHNICAL_DESIGN.md) — proposed architecture, responsibilities and data flow.
4. [Database design](docs/DATABASE_DESIGN.md) — entities, relationships and persistence rules.
5. [Security and privacy](docs/SECURITY_PRIVACY.md) — trust boundaries and threat controls.
6. [Testing strategy](docs/TESTING_STRATEGY.md) — unit, integration, regression, GUI, E2E, security and performance testing.
7. [Development workflow](docs/DEVELOPMENT_WORKFLOW.md) — branches, commits, PRs and reviews.
8. [CI/CD and releases](docs/CI_CD_RELEASE.md) — GitHub Actions, build matrix and release gates.
9. [Tooling and automation](docs/TOOLING_AUTOMATION.md) — Bash/Python scripts and developer tools.
10. [AI agent workflow](docs/AI_AGENT_WORKFLOW.md) — coach-first learning and implementation-agent modes.
11. [UI design guidelines](docs/UI_DESIGN_GUIDELINES.md), [logging and observability](docs/LOGGING_OBSERVABILITY.md), [documentation standards](docs/DOCUMENTATION_STANDARDS.md), [roadmap](docs/ROADMAP.md), [open decisions](docs/OPEN_DECISIONS.md), and [research sources](docs/RESEARCH_SOURCES.md).

AI coding agents must read the root [AGENTS.md](AGENTS.md) before touching code. The repository also includes a root [SECURITY.md](SECURITY.md) reporting policy. Toolchain, formatting and dependency-policy templates are under `templates/`. Human contributors should read [CONTRIBUTING.md](CONTRIBUTING.md).

## Proposed baseline decisions

- **Language:** Rust. It is the strongest fit for this application and for the learning goal; the same language can own the GUI, download coordination, HTTP engine and torrent integration.
- **GUI:** egui + eframe is the initial recommendation. Validate a polished minimal design and CPU/idle behavior with a small prototype before locking the dependency.
- **Torrent engine:** evaluate `librqbit` behind an internal adapter. Do not let its types leak into the rest of the application.
- **HTTP engine:** `reqwest` + Tokio, with our own small download state machine and safe resume implementation.
- **Database:** SQLite, with migrations. `sqlx` is a candidate; compare it with `rusqlite` in the first database spike.
- **Remote access:** local and LAN control first; secure internet access later through a user-controlled VPN/reverse proxy. No unauthenticated public listener and no cloud relay in the MVP.
- **Browser integration:** WebExtension + Native Messaging host for Firefox and Chromium-family browsers. Manual “Download with Rustorrent” action first.
- **Containers/orchestration:** Docker may help with isolated test fixtures; Kubernetes is not justified for a desktop application.

These are decisions to validate, not claims that every dependency is already selected. See the ADRs and open-decision register.

## User-specific constraints captured in the plan

The user's connection is estimated at around **3.5 MB/s**, with both a speed constraint and a monthly data quota. This is not yet confirmed by a speed test. 3.5 MB/s is about 28 Mbps; at a sustained 3.5 MB/s, 1 GB takes roughly 4 minutes 46 seconds (decimal GB). A transfer taking close to 10 minutes suggests a lower effective average, interruptions, or a different unit. The product therefore stores byte counters internally and lets the user configure their own measured speed and quota.

The application must count its own HTTP and torrent payload traffic, expose upload and download separately, support global/per-task limits, and allow schedules and quota warnings/auto-pause. Its counters are estimates of application payload traffic, not a promise to match an ISP's accounting meter exactly.

## Important scope boundary

This plan does not create a GitHub repository, commit code, push branches, open PRs, or choose final crate versions. It creates the planning and automation starter pack only. Scripts that push or open PRs require explicit command-line flags and GitHub CLI authentication.
