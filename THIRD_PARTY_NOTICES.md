# Third-party dependency notices

## librqbit 9.1.0

BioTorrent uses the local `librqbit` 9.1.0 registry source in [vendor/librqbit](vendor/librqbit), attributed to Igor Katson and contributors under Apache-2.0. The root Cargo patch adds an in-process verified-piece bitmap input, validates its shape and sampled checksums, consumes it once and preserves pause intent during initialization. Error retries use regular verification. The package dependency versions and feature definitions retain their upstream bytes. Automatic engine session restoration remains disabled.

The [patch notes](vendor/librqbit/BIOTORRENT_PATCH.md) describe the three changed upstream source files. [UPSTREAM_PROVENANCE.json](vendor/librqbit/UPSTREAM_PROVENANCE.json) records the registry archive, exact upstream commit and original file hashes. The vendor directory includes the [upstream copyright and license notice](vendor/librqbit/LICENSE) and the [complete Apache-2.0 license](vendor/librqbit/LICENSE-APACHE). The registry package contained no NOTICE file.

## [getrandom 0.4.4](https://docs.rs/getrandom/0.4.4/getrandom/)

Desktop handoff uses `getrandom::fill` to request random bytes from the operating system on Linux, Windows and macOS. The [manifest](Cargo.toml) requests no optional features. The [lockfile](Cargo.lock) already includes this version through `rand` and `uuid`.

The crate offers a choice of MIT or Apache-2.0. Its MIT notice follows.

```text
Copyright (c) 2018-2026 The rust-random Project Developers
Copyright (c) 2014 The Rust Project Developers

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```
