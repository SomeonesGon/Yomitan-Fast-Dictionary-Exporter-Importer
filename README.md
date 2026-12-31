# yomitan-extract

Export your Yomitan dictionaries from your browser without high memory use.

Yomitan's **Export Dictionary Collection** builds the whole export in memory.
With many or large dictionaries this can run out of RAM. This tool reads
Yomitan's dictionary database directly from the browser profile files and
writes the data one row at a time. It can write:

- one importable Yomitan dictionary ZIP per dictionary, or
- one collection JSON file, in the same format as Yomitan's own export.

It is a small native program, written in Rust. It has a window interface, so
you can just double-click it.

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
browser open.

## Use the window

A window opens and finds Yomitan by itself. In the window:

- It shows the Yomitan database it found. Use **Search again** or **Choose
  browser profile folder...** to search again or pick another profile.
- Choose **One ZIP per dictionary** (default) or **One collection JSON file**.
- Choose where to save the output. The default is `~/yomitan-zips` for ZIPs or
  `~/yomitan-dictionaries-extracted.json` for the collection file.
- Click **Start export**. The window shows the progress and the result.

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

Give `--profile`, `--output`, or `--zips` to skip the window:

```sh
yomitan-extract --zips yomitan-zips
yomitan-extract --output yomitan-dictionaries-extracted.json
yomitan-extract --profile ~/.mozilla/firefox/xxxxx.default-release --zips yomitan-zips
```

- `--zips DIR` writes one `<dictionary title>.zip` per dictionary into `DIR`.
- `--output FILE` writes one collection JSON file (default:
  `yomitan-dictionaries-extracted.json`).
- `--profile PATH` uses a browser profile folder, a `storage` folder, or the
  IndexedDB `.sqlite` file directly.
- `--gui` opens the window explicitly.
- `--version` and `--help` show the version and help.

With no arguments, the window opens when a display is available.

## Restore or move the dictionaries

Import the written JSON file in Yomitan with **Settings > Backup > Import
Dictionary Collection** (or drag it into the dictionary list). It uses the same
format as Yomitan's own export.

With `--zips`, import each ZIP in Yomitan with **Settings > Dictionaries >
Import** (or drag it into the dictionary list), for example dictionary by
dictionary. Each ZIP contains `index.json`, the term/kanji/tag banks,
`styles.css`, and images. The tool uses a temporary folder next to the output
folder while it builds the ZIPs, and removes it when finished.

## Notes

- The tool writes a `.partial` file first and renames it when finished. If it
  stops, the old output file is not touched. The same applies to each ZIP file.
- Memory use stays low because each row is decoded, written, and released
  before the next row.
- The browser can stay open. The tool reads one fixed copy of the database as
  it was when the export started. If the browser changes the data during the
  export, the output has the data from the start. If the database is busy, try
  again.
- The tool reads 32-bit numbers as signed values, as Firefox stores them. So a
  negative value such as a score of `-1` stays `-1`.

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
