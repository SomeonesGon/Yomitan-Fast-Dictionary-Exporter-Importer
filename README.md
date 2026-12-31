# yomitan-extract

Export and import your Yomitan dictionaries directly from Firefox-based browser profiles — **orders of magnitude faster** than Yomitan's built-in export/import and without high memory use.

Yomitan's native **Export Dictionary Collection**, **Import Dictionary Collection**,
and ZIP **Import** run inside the browser's JavaScript/IndexedDB layer,
serializing or parsing huge collections in memory and issuing millions of
individual IndexedDB requests. With many or large dictionaries, this can take
hours, stall, or run out of RAM.

This tool reads and writes Yomitan's IndexedDB SQLite database directly from
the browser profile files in native multi-threaded Rust, streaming rows in
bounded batches. It can:

- **Export** one importable Yomitan dictionary ZIP per dictionary (chunked into 10,000-entry bank files),
- **Export** one Dexie collection JSON file (in the same format as Yomitan's own export), or
- **Import** a collection JSON file directly into a Firefox-based browser's Yomitan database.

## Why it is way faster than Yomitan's built-in tools

- **Bypasses browser JS and IndexedDB IPC:** Reads and writes the underlying SQLite database directly instead of going through WebExtension IndexedDB transactions and JS `JSON.parse`/`JSON.stringify` over gigabyte-scale payloads.
- **Multi-threaded encoding/decoding:** Decodes Snappy-compressed structured clones and encodes Gecko IndexedDB keys/indexes in parallel across CPU cores.
- **Bulk SQLite loading:** Direct import writes into a single SQLite transaction with secondary indexes and triggers deferred until after all rows are inserted, avoiding per-row index overhead on millions of entries.
- **Low, flat memory use:** Streams rows in small batches instead of holding the entire collection in RAM.

It is a small native program with a window interface, so you can just double-click it.

## Download

Get the file for your system from the **Releases** page:

| System | File |
| --- | --- |
| Linux (x86-64) | `yomitan-extract-<version>-linux-x86_64.tar.gz` |
| Windows (x86-64) | `yomitan-extract-<version>-windows-x86_64.zip` |
| macOS (Apple Silicon) | `yomitan-extract-<version>-macos-arm64.tar.gz` |
| macOS (Intel) | `yomitan-extract-<version>-macos-x86_64.tar.gz` |

Unpack the file. On Linux and macOS, run the program:

```sh
./yomitan-extract
```

On Windows, double-click `yomitan-extract.exe`.

The program needs no Python install and no arguments. You can keep your
browser open while exporting; close the target browser before importing.

## Use the window

A window opens and finds Yomitan by itself. In the window:

- It shows the Yomitan database it found. Use **Search again** or **Choose
  browser profile folder...** to search again or pick another profile.
- Choose a mode:
  - **Export: one ZIP per dictionary (restore one by one)** (default)
  - **Export: one collection JSON file**
  - **Import: collection JSON into database (close browser first)**
- Choose the output or input file/folder. The default is `~/yomitan-zips` for
  ZIPs or `~/yomitan-dictionaries-extracted.json` for the collection JSON file.
- Click **Start export** or **Start import**. The window shows the progress and
  the result.

The program finds Yomitan by itself. It looks in the profile folders of
Firefox-based browsers on Linux, macOS, and Windows: Firefox, Zen Browser,
LibreWolf, Waterfox, Floorp, Mullvad Browser, Tor Browser, Pulse, Basilisk,
SeaMonkey, IceCat, Ghostery, and other forks. It checks normal installs,
flatpak, snap, and the profile paths in `profiles.ini`. It also looks in other
browser folders it finds in `~/.var/app`, `~/snap`, and your home folder. If it
still finds nothing, it searches your home folder for the Yomitan database. If
more than one profile has Yomitan, it uses the most recently changed one and
shows which one it chose.

Note: Yomitan only stores its data in Firefox-based browsers. Chromium-based
browsers (Chrome, Chromium, Brave, Edge, Vivaldi, Opera) use a different
storage format, so they are not searched.

Run the app as your normal user. If you start it as root (for example with
`sudo`), it also searches the normal user's home folder, but the normal user is
better.

## Command line

Give `--profile`, `--output`, `--zips`, or `--import` to skip the window:

```sh
yomitan-extract --zips yomitan-zips
yomitan-extract --output yomitan-dictionaries-extracted.json
yomitan-extract --profile ~/.mozilla/firefox/xxxxx.default-release --zips yomitan-zips
yomitan-extract --profile ~/.mozilla/firefox/xxxxx.default-release --import yomitan-dictionaries-extracted.json
```

- `--zips DIR` writes one `<dictionary title>.zip` per dictionary into `DIR`.
- `--output FILE` writes one collection JSON file (default:
  `yomitan-dictionaries-extracted.json`).
- `--import FILE` imports a Dexie collection JSON file directly into the
  browser's Yomitan database (close the target browser first).
- `--profile PATH` uses a browser profile folder, a `storage` folder, or the
  IndexedDB `.sqlite` file directly.
- `--gui` opens the window explicitly.
- `--version` and `--help` show the version and help.

With no arguments, the window opens when a display is available.

## Restore or move the dictionaries

### Fast direct import (recommended)

**Use `yomitan-extract` to import the collection JSON instead of Yomitan's
built-in Import Dictionary Collection.** Yomitan's native collection importer
parses the entire JSON file in browser memory, so large collections hit the
same out-of-memory / freezing issues as its native exporter.

1. Install Yomitan in the target Firefox-based browser and open it at least
   once so it creates its empty IndexedDB database, then **close the browser**.
2. Run `yomitan-extract --import <file>.json` (using `--profile` if you have
   multiple profiles), or use the **Import: collection JSON into database**
   mode in the window.
3. Reopen the browser. This replaces the target Yomitan dictionary database
   with the contents of the collection JSON file.

### Importing through Yomitan's UI (use individual ZIPs)

If you need to import into the new browser using Yomitan's native UI (for
example, on a Chromium-based browser, or when moving only a few dictionaries),
**export individual dictionary ZIPs (`--zips`) instead of a collection JSON**
so Yomitan doesn't have to load the entire collection into memory at once:

- **Individual ZIPs (`--zips`, recommended for native UI import):** Import each
  ZIP in Yomitan with **Settings > Dictionaries > Import** (or drag it into the
  dictionary list), dictionary by dictionary or in small batches. Each ZIP
  contains `index.json`, chunked 10,000-entry term/kanji/tag banks,
  `styles.css`, and images. The tool uses a temporary folder next to the output
  folder while it builds the ZIPs, and removes it when finished.
- **Collection JSON (only for small collections):** Can be imported in Yomitan
  with **Settings > Backup > Import Dictionary Collection**, though for anything
  large, importing with `yomitan-extract --import` or using individual ZIPs is
  much more reliable.

## Notes

- **Safe atomic writes:**
  - Exports write a `.partial` file first and rename it when finished. If
    stopped, the old output file is not touched. The same applies to each ZIP.
  - Imports write into a temporary `.importing` SQLite database, rebuild
    indexes and triggers, and replace the target `.sqlite` file only on success
    (leaving the original untouched on error).
- **Low memory use:** Rows are streamed and decoded/encoded in bounded batches
  instead of loading the entire collection into RAM.
- **Browser lock rules:**
  - **Exporting** can run while the browser is open; it reads a consistent
    snapshot of the database. If the database is busy, try again.
  - **Importing** requires the target browser to be **closed** so it can safely
    replace the IndexedDB SQLite file.
- **Data fidelity:** The tool reads and writes 32-bit signed integers and
  Gecko IndexedDB keys (including trimming trailing `0x00` bytes) to match
  Firefox's native encoding.

## Build from source

You need a stable Rust toolchain (1.85 or newer).

```sh
cargo build --release
```

The program is `target/release/yomitan-extract` (or `yomitan-extract.exe` on
Windows). Run the tests with:

```sh
cargo test
```

On Linux, the window needs OpenGL (Mesa works). The build needs a C compiler
for the bundled SQLite library.

## Releases

The GitHub Actions workflow `.github/workflows/release.yml` runs on every push
to `main` (or `master`), and on manual runs from the Actions tab.

It builds the program for Linux, Windows, and macOS, makes the packages, and
publishes a GitHub Release with them. The version is the UTC date of the
release, like Yomitan's date versions:

- Version `2026.12.30.0`, tag `v2026.12.30.0`.
- A second release on the same day gets version `2026.12.30.1`, then
  `2026.12.30.2`, and so on.

`version` and `tag` are also available as job outputs. To build one version
locally, set `YOMITAN_EXTRACT_VERSION`:

```sh
YOMITAN_EXTRACT_VERSION=2026.12.30.0 cargo build --release
```

The version is compiled into the program and shown by `--version` and by the
package names.

## License

MIT. See `LICENSE`.

The Firefox IndexedDB decoder is ported from
[google/dfindexeddb](https://github.com/google/dfindexeddb) (Apache-2.0). See
`THIRD-PARTY-NOTICES.md` and `licenses/`.
