# MS-WEB document scraper

Desktop app (Rust + egui) that signs in to `https://www.msweb.jp/msdroot/`, walks the
**Product Information** menu only, and saves the documents you tick into a tidy
folder tree — with the site's own document titles, dates and an SQLite index that
stops it re-downloading anything that has not changed.

<img src="assets/icon-256.png" width="96" align="right" alt="app icon">

![Library](docs/screenshot-library.png)

```
GMDSS/SART/JQX-10A/Manual/2023-06-14-0000000572_JQX-10A-E.PDF
GMDSS/Marine VHF Radiotelephone/JHS-800S/Software Download/2023-11-20-JHS-800S_0105109.zip
```

## Download

Grab the binary for your system from the [latest release](../../releases/latest):

| OS | File | Run |
|---|---|---|
| Linux x86-64 | `msweb-scraper-linux-x86_64.tar.gz` | `tar xzf ... && ./msweb-scraper` |
| Windows x64 | `msweb-scraper-windows-x86_64.zip` | unzip and double-click `msweb-scraper.exe` |

Linux needs X11 (any desktop) and `zenity` for the folder picker.
Windows uses the native folder dialog; nothing else to install.

## Desktop icon and menu entry (Linux)

```bash
./scripts/install-desktop.sh          # binary -> ~/.local/bin, icon -> hicolor, menu entry
```

Installs `msweb-scraper` with its icon (rounded navy tile, document + download badge)
into `~/.local/share/icons/hicolor/*/apps/` and a `.desktop` entry, so the app shows up
in the application menu and window list under its own icon.

The Windows `.exe` carries the same icon inside the binary (`build.rs` embeds
`assets/icon.ico`), so Explorer and the taskbar show it without extra files.

Regenerate the artwork at any size: `python3 scripts/make-icon.py` (needs Pillow).

## Verified against the live site

Tested with a real account (`--sync`, 60-page cap): **852 files, 3.1 GB** saved in
177 folders. Second run on the same folder: **846 unchanged (304, no bytes
written), 1 document genuinely changed -> saved as a new version, 0 overwritten**.

```
GMDSS/SART/JQX-10A/Manual/2026-12-05-0000000572_JQX-10A-E.PDF
GMDSS/Marine VHF Radiotelephone/JHS-800S/Software Download/2026-12-05-JHS-800S_0105109.zip
GMDSS/NAVTEX RECEIVER/NCR-333/Software Download/2026-12-05-NAVTEX FLASH 1.exe
GMDSS/EPIRB/INSPECTION/Technical Information/2026-12-05-FSN230005
```

Navigation found in the app: `product/` (JS-built menu) → `category.php?c=N`
(GMDSS, INMARSHAT, RADAR, ...) → `category_title` groups (EPIRB, SART, Marine VHF
Radiotelephone, ...) → `product.php?id=M` (models: JHS-800S, JQX-10A, ...) →
`<div class="product_section">` blocks (Technical Information / Manual /
Software Download / Authorization bond) → `xxx/download.php?sid=...`.

The URL carries no folders and no file names: folders come from link text and
section titles, and the real file name comes from the `Content-Disposition`
header (e.g. `0000000572_JQX-10A-E.PDF`), date-prefixed.

## Build and run

```bash
cd ~/Workspace/msweb-scraper
cargo build --release          # ~2 min first time
./target/release/msweb-scraper
```

Only a Linux desktop with X11 is needed (no GTK dev headers, no WebKit).
The folder picker uses `zenity`, which ships with Mint/Cinnamon.

Check server reachability without the GUI:

```bash
./target/release/msweb-scraper --probe
```

Headless run (same code path as the buttons, credentials from the environment
so they never touch the settings file):

```bash
MSWEB_USER=<user> MSWEB_PASS=<pass> ./target/release/msweb-scraper --sync --dry-run --pages 40
MSWEB_USER=<user> MSWEB_PASS=<pass> ./target/release/msweb-scraper --sync --out ~/Documents/MSWEB
```

## How to use it

1. **Login tab** — server URL is pre-filled. Type the username and password,
   press *Sign in*. Wrong credentials are reported as "login rejected".
2. **Library tab** — pick the save folder, tick the four document categories,
   press **Scan and download**. Type in the **search box** to filter the tree by
   folder or file name (a matching folder keeps its whole subtree).
3. The scan starts at `index.php`, finds the *Product Information* menu entry,
   and crawls only inside it. Other menus (notice board, logout, help) are skipped.
4. Progress shows pages read, files found, files saved and bytes. **Cancel** stops
   between files; already-saved files are never re-downloaded.
5. The right-hand pane is the library on disk; click a file name to open it.
   Folders are sorted; every level starts expanded so paths are readable at a glance.

## Categories

| Checkbox | Matches |
|---|---|
| Technical Information | technical information, specification, datasheet, outline, dimension |
| Manual | manual, instruction, operation, maintenance, service, repair, installation, guide |
| Software Download | software, firmware, upgrade, driver, utility, installer, setup, `.zip`, `.exe` |
| Authorization Bond | authorization, bond, certificate, license |

Classification uses the folder names inside the document link, the heading above
the link, and the file name — never the page URL alone (so `download.php` does not
turn everything into "software"). Unmatched files are skipped unless
*Also save unmatched files as 'Other'* is ticked.

## Folder rules

* Slashes inside a query string are decoded, so
  `download.php?file=pdf/GMDSS/JHS-800S/x.pdf` yields `GMDSS/JHS-800S/...`.
* A leading storage folder (`pdf/`, `files/`, `docs/`) is dropped.
* The category folder is appended last, then the date-prefixed file name.
* Pages are fetched 12 at a time and files 16 at a time over keep-alive
  connections; writes go to `.part` files and are renamed when complete. Both
  numbers are fixed — there is nothing to tune in the UI.
* The crawl is limited internally to 2000 pages, enough for the whole catalogue.

## Never overwrites, never re-downloads

An SQLite index at `~/.config/msweb-scraper/index.db` remembers every document:
URL, saved path, size, SHA-256, server `ETag` and `Last-Modified`, version number.

For each file, before any bytes are written:

1. URL already in the index **and** the local file still exists → send a
   conditional request (`If-None-Match` / `If-Modified-Since`).
2. `304 Not Modified`, or the same content hash when the server sends no ETag →
   counted as **unchanged**, nothing written, only `last_checked` is updated.
3. Content really changed → saved as a **new file** (`-v2`, `-v3`, or the newer
   scrape date), version bumped in the index. The old file is left exactly as it was.
4. Unknown URL, or the local copy was deleted → normal download.

So a second run on the same day costs one small request per file instead of the
whole document, and history is preserved: `2026-10-21-manual.pdf` stays while
`2026-11-02-manual.pdf` is added beside it.

## Settings

Stored in `~/.config/msweb-scraper/settings.json` (server, user id, save folder,
ticked categories, threads, page limit). The password is never written to disk.

## If parsing looks wrong

Run `--sync --dry-run` (below) and read the planned paths; add `--pages N` to
limit how much is scanned while checking.

## Layout

| File | Role |
|---|---|
| `src/main.rs` | entry point, `--probe` |
| `src/app.rs` | egui UI: Login tab, Library tab, worker thread |
| `src/crawl.rs` | page scan, category match, path building, parallel download |
| `src/net.rs` | cookie-keeping HTTP client, login POST |
| `src/model.rs` | folder tree (one type for plan and disk), size formatting |
| `src/db.rs` | SQLite index: URL, path, size, hash, ETag, version, site date |
| `src/store.rs` | settings file, zenity folder picker, `xdg-open` |

Tests: `cargo test` (7 tests covering path building, category isolation,
section-heading state, date prefixing, blocked menu labels).
