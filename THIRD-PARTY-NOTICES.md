# Third-party notices

`yomitan-extract` includes code that was ported from other projects.

## google/dfindexeddb

The Firefox IndexedDB structured clone decoder in `src/gecko.rs` is a Rust port
of the Firefox IndexedDB decoder from
[google/dfindexeddb](https://github.com/google/dfindexeddb).

- Copyright 2024 Google LLC
- License: Apache License 2.0 (see `licenses/dfindexeddb-LICENSE.txt`)

Changes from the original:

- Ported from Python to Rust.
- 32-bit integers are read as signed values, as Firefox stores them.

## Rust crates

The program uses open source Rust crates (for example `eframe`, `rusqlite`,
`zip`, `snap`, `serde_json`, `rfd`, `base64`). Their licenses are listed in
`Cargo.lock` and in each crate's own files.
