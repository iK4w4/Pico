<p align="center">
  <img src="pico-icon.png" width="120" alt="Pico icon">
</p>

<h1 align="center">Pico</h1>

<p align="center">
  A tiny browser for Windows that fits in a single file — nothing to install.<br>
  It finds your running local projects on its own, blocks ads, and manages your downloads.<br>
  No accounts, no tracking. Just open it and browse.
</p>

<p align="center">
  <a href="https://github.com/iK4w4/Pico/releases"><img src="https://img.shields.io/github/v/release/iK4w4/Pico" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-Windows_10_%2F_11-333" alt="Platform">
  <img src="https://img.shields.io/badge/built_with-Rust-007ec6" alt="Built with">
  <img src="https://img.shields.io/badge/download_size-~2.3_MB-brightgreen" alt="Download size">
  <img src="https://img.shields.io/badge/license-MIT-333" alt="License">
  <a href="https://github.com/iK4w4/Pico/actions/workflows/ci.yml"><img src="https://github.com/iK4w4/Pico/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
</p>

<p align="center">
  <a href="https://www.youtube.com/@iK4w4"><img src="https://img.shields.io/badge/YouTube-@iK4w4-FF0000?logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://t.me/iK4w4"><img src="https://img.shields.io/badge/Telegram-@iK4w4-26A5E4?logo=telegram&logoColor=white" alt="Telegram"></a>
  <a href="https://t.me/AskKawaBot"><img src="https://img.shields.io/badge/Telegram_Bot-@AskKawaBot-26A5E4?logo=telegram&logoColor=white" alt="Telegram Bot"></a>
</p>

## Download

Get `Pico.exe` from the [Releases](https://github.com/iK4w4/Pico/releases)
page and run it. It needs the Microsoft Edge WebView2 Runtime, which
ships with Windows 11 and recent Windows 10.

Each release lists the exe's size and SHA-256 in its notes.

## Screenshots

![Pico's start page — savings, bookmarks, local servers, downloads, and recent pages](screenshots/pico-start-royal-light.png)

*The start page: what the Shield and Lite have saved, searchable bookmarks with import and export, running dev servers as cards, live downloads, and recent files and pages at a glance.*

![The downloads page and popover — progress, live speed, and time left](screenshots/pico-downloads-royal-light.png)

*The download manager: every file with its progress, live speed, and controls; finished files carry a SHA-256.*

## Features

| | |
|---|---|
| **Finds your servers** | Dev servers already running on your machine appear as cards on the start page |
| **Live reload** | Local `.html` files are served from a loopback-only server and reload when the file changes |
| **Download manager** | Pico's own engine — multi-connection ranged segments that split and rebalance, pause and resume (across restarts too), 1–5 at a time, optional speed limit |
| **Downloads page & popover** | Toolbar popover with live speed and time left; full page (Ctrl+J) with search, filters, per-file actions and a SHA-256 for finished files |
| **Refresh link** | A download whose signed link expired re-reads a fresh link from the page it came from, keeping its progress |
| **Bookmarks & history** | Star or Ctrl+D to bookmark; the address bar suggests bookmarks first, then history ranked by visits and recency; Ctrl+H opens the history page; bookmarks import and export as a standard HTML file |
| **Site icons** | Bookmark cards, recent tiles and history rows show each site's own favicon, cached locally |
| **Movable tabs** | Drag tabs to reorder (or Ctrl+Shift+PageUp / PageDown); pin, mute, duplicate, or hand a tab to a new Pico window from its right-click menu |
| **Session restore** | Open tabs come back after a restart or a crash; Ctrl+Shift+T reopens closed tabs (the last 10); Ctrl+Shift+A searches tabs |
| **Find, zoom, fullscreen** | Ctrl+F find in page; per-site zoom remembered across visits; F11 and fullscreen video fill the screen |
| **Address-bar answers** | Calculations and unit conversions answered locally in the dropdown — Enter copies the result |
| **Screenshot, print, reader** | Ctrl+Shift+S saves the page as a PNG; Ctrl+P prints; Ctrl+Shift+R lifts the article into a clean column |
| **Site panel & permissions** | Per-site Shield and Lite switches, zoom, and clearing a site's cookies, storage and permission answers from the address bar; camera, microphone, location and notifications ask first |
| **The Shield** | Three-layer ad and tracker blocking on the real EasyList, EasyPrivacy and uBlock lists — downloaded in the background and kept fresh, never bundled; protects with the lists it has while the rest retry; fails open, loopback never blocked |
| **Lite mode** | A page diet for heavy sites: exactly one video per page may play — the one you chose, and opening a watch page counts as choosing |
| **16 themes** | Palette themes in light and dark that recolor everything live, internal pages included; or follow the Windows theme |
| **Own right-click menu** | A menu in Pico's style for links, images, media and selections; the browser's built-in menu is off |
| **No extras** | No accounts, no sync, no telemetry, no extensions, no settings page |

## Where your data lives

Nothing is written beside the exe — `Pico.exe` can live anywhere and
be replaced on its own when you update. Everything Pico keeps lives
in `%LOCALAPPDATA%\Pico`: settings, bookmarks and history, the log,
download state, the cached filter lists and the WebView2 profile.
Downloaded files land in your Windows Downloads folder.

On first run, an old `data\` folder from beside the exe is moved
into the new home by itself: the copy is verified before the old
folder is removed, and if anything cannot be verified the old
folder is left exactly where it was and Pico runs from the copies.

## Troubleshooting

- **A download failed with 403 / an expired link** — open the
  downloads page and use **Refresh link** on that row.
- **The Shield seems off on first run** — the filter lists download
  in the background, list by list; the site panel shows each list's
  state and offers Retry, and `pico.log` (in `%LOCALAPPDATA%\Pico\`)
  says `shield: lists compiled` when they land.
- **A site looks broken** — turn the Shield or Lite off for a moment
  (toolbar toggles); both fail open by design.

## Security

Pico stores no passwords and sends nothing anywhere except the
requests your browsing makes, a Google search when you type
non-URL text into the address bar, and the filter-list
downloads.
Cookies are scoped per download task and never logged, file names
are made safe, the local server sits behind a host wall, and Pico's
internal pages cannot be opened or driven by web content.
[SECURITY.md](SECURITY.md) describes the design in full.

## Build from source

You need Rust and the Windows target tooling (`cargo-xwin` with
LLVM). Then:

```
cargo xwin build --release --locked --target x86_64-pc-windows-msvc
cargo run --no-default-features --example pe_gate -- --expect-icon target/x86_64-pc-windows-msvc/release/Pico.exe
```

On Windows with Visual Studio Build Tools, a plain
`cargo build --release --target x86_64-pc-windows-msvc` works too.
From Linux or macOS without `cargo-xwin`, fetch the SDK with
[`xwin`](https://github.com/Jake-Shadle/xwin) and link with the
`rust-lld` that ships with Rust:

```
xwin --accept-license --arch x86_64 splat --output ~/xwin-sdk
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link   # rust-lld, symlinked as lld-link
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-Lnative=$HOME/xwin-sdk/crt/lib/x86_64 -Lnative=$HOME/xwin-sdk/sdk/lib/um/x86_64 -Lnative=$HOME/xwin-sdk/sdk/lib/ucrt/x86_64"
cargo build --release --locked --target x86_64-pc-windows-msvc
```

The `pe_gate` check proves the shipped binary carries **no embedded
manifest** (zero RT_MANIFEST entries), a static CRT and the GUI
subsystem, and that the icon resource is present.

Everything that does not need a window lives in the `pico_core`
library and is tested on any host:

```
cargo test --no-default-features
cargo clippy --no-default-features --all-targets
```

Filter lists are downloaded, never bundled; their licenses stay
with them ([SOURCES.md](SOURCES.md)).

## Credits

Created by **iK4w4** —
[GitHub](https://github.com/iK4w4) ·
[YouTube](https://www.youtube.com/@iK4w4) ·
Telegram [@AskKawaBot](https://t.me/AskKawaBot)

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 iK4w4.
