# Test coverage audit

The original audit compared open GitHub issues with main commit `caab36ff` on December 30, 2026. The December 31 follow-up adds desktop handoff and coexistence regressions for #61 alongside its implementation.

## Added automated coverage

| Boundary | Successful and boundary behavior | Failure and recovery behavior |
| --- | --- | --- |
| Compiled CLI | Summary and exact browser manifests without profile writes, clean native EOF, one framed response | Invalid arguments and torrent bytes, oversized and truncated frames, separate invocations retaining queued tasks and increasing IDs |
| Desktop handoff | Compiled secondary processes update the same controller and profile, one native host spans desktop startup and shutdown, confirmed torrent task and selected indices survive source deletion | Live HTTP transfer survives browser submission, auxiliary opens preserve active rows, expired requests cannot accumulate, lost replies cannot replay, malformed frames and mismatched credentials are rejected |
| Native messaging I/O | Short reads and writes, interrupted reads, adjacent frame boundaries, one flush | Truncated header/body, invalid JSON and request schema, injected read/header-write/body-write/flush failures, oversized response rejected before output |
| Remote API | Valid control transitions between queued, downloading, paused and stopped states | Read-only tokens cannot start/pause/stop existing tasks, absent IDs return 404, repeated transitions return 409 without changing state |
| HTTP adapter | Last-Modified resume, ETag precedence, exact output bytes, empty and unknown-length downloads | Missing/malformed/wrong-start Content-Range preserves existing partial bytes, 408/429/503 retries stop after the configured attempt count |
| SQLite | Every persisted status and byte count survives the appropriate recovery rule | Only interrupted states recover to paused, a second reopen adds no recovery events, invalid kind/status/priority values fail explicitly |
| Browser extension | Both API names, installation/startup menu registration, exact versioned native payloads | Unsupported input and unrelated clicks send nothing, callback and promise failures and synchronous throws are contained |
| Frontend DOM | Download names, torrent paths and artwork strings remain exact literal text/attribute values | Markup cannot inject tested elements/attributes, unknown compact updates request a fresh snapshot and later valid updates preserve controls |
| Performance gate | Every registered benchmark ceiling accepts its exact boundary | Missing/over-budget metrics, malformed schema, non-finite/negative values and escaping paths fail |
| Coverage gate | Multiple LCOV records and platform path separators, inclusive percentage floor | Empty/missing/incomplete reports, invalid counters, counters preceding a source and absent/unexecuted required sources fail |

HTTP fixtures listen only on loopback, bound requests and header sizes, and stop their tasks on cleanup. Payloads are synthetic. Binary fixtures set HOME, USERPROFILE, XDG_DATA_HOME, XDG_CONFIG_HOME, APPDATA and LOCALAPPDATA on the child command only. They leave the real user profile unchanged.

## Performance correction

The native messaging benchmark previously encoded a response and passed it to the request decoder. That decode failed, and its Result was ignored. The corrected workload validates a request frame and decoded response before timing, checks successful dispatch during timing, and uses a fresh one-task in-memory store per sample. The existing ceiling remains subject to the same benchmark gate. Measurements from the two implementations describe different workloads.

The original snapshot benchmark measures serialization of four prebuilt torrent DTOs containing 512 file entries. The [#64 follow-up](TESTING_STRATEGY.md#runtime-benchmark-budgets) adds controller snapshot construction, UI IPC, SQLite WAL writes, selective storage I/O and artwork processing. A fixed workload can expose timing regressions but cannot establish asymptotic scaling behavior.

The [#65 review rules](../AGENTS.md#required-regression-coverage) require lifecycle and secret-preservation evidence on relevant PRs. CI checks that the DOM tests are present and pass and that snapshots stay within budget. Reviewers assess whether the tests exercise each changed behavior.

## Remaining issue-linked gaps

| Open issue | Remaining work |
| --- | --- |
| #66 | Native-window activation, installed browser and file-association behavior, and full desktop lifecycle gates beyond the headless controller |
| #63 and #66 | Managed metadata for other torrent entry points, resolved magnet file lists and verified-piece restart behavior |

These gaps remain tracked by #63 and #66. The #61 tests establish the controller and process behavior described above. They do not establish native-window activation or payload resume after deleting external torrent metadata.

The #62 drop tests add managed metadata for HTML5 file drops and local file-URI drops. Both routes retain the selected file across separate desktop processes after removal of the original external file, while a compiled native host uses the active profile. DOM tests cover failures, cancellation, duplicate representations and preserved controls across full and compact updates. Import cleanup tests distinguish referenced files from orphans and leave unrelated entries and symlinks untouched. These checks do not establish verified-piece payload resume or native compositor delivery.

## Measurement limits

Rust, Python and JavaScript report production-source line coverage. Python additionally collects branches and subprocess execution. Shell and PowerShell execution, native WebView layout/focus, real browser installation and a native window alongside auxiliary processes need their own platform-specific evidence. jsdom assertions establish DOM text and attribute behavior for the tested payloads. They do not establish arbitrary-script, URL-scheme or native browser security.

The Python PDF-guide generator remains untested. Coverage reports include its unexecuted lines. Existing dependency/advisory and CodeQL jobs continue unchanged. Coverage instrumentation and the Codecov client run only during development/CI.

Local builds run one compiler job under a 4 GiB memory cap. These investigation settings protect the development host and do not change application limits.

## Test harness execution review

Sonar rule S1523 reports the VM compilation used by the DOM harness. The sources are the five fixed repository-relative `assets/ui/*.js` files (`format.js`, `drop.js`, `views.js`, `modals.js`, and `app.js`), evaluated in order inside jsdom's isolated context with resource loading disabled. User input, downloaded metadata and test payloads never become script source. The existing tests require executing those bundled frontend scripts to observe their behavior. A single-line NOSONAR annotation records this reviewed test-only case. It does not apply to production code or the other tests. It does not establish that Node VM is a sandbox for untrusted code.
