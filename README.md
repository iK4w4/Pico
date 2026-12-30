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
  <img src="https://img.shields.io/badge/download_size-~2.8_MB-brightgreen" alt="Download size">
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

Each release carries `Pico.exe`, a `.7z` of the same exe for slow
connections, and the exe's SHA-256 in its notes.

## Screenshots

![Pico's start page — savings, bookmarks, local servers, downloads, and recent pages](screenshots/pico-start-royal-light.jpg?v=20261230c)

*The start page: what the Shield and Lite have saved, searchable bookmarks with import and export, running dev servers as cards, live downloads, and recent files and pages at a glance.*

![The downloads page and popover — progress, live speed, and time left](screenshots/pico-downloads-royal-light.jpg?v=20261230c)

*The download manager: every file with its progress, live speed, and controls; finished files carry a SHA-256.*

## Features

| | |
|---|---|
| **Finds your servers** | Dev servers already running on your machine appear as cards on the start page |
| **Live reload** | Local `.html` files are served from a loopback-only server and reload when the file changes |
| **Download manager** | Pico's own engine — multi-connection ranged segments that split and rebalance, pause and resume (across restarts too), 1–5 at a time, optional speed limit down to 32 KB/s for slow lines |
| **Downloads page & popover** | Toolbar popover with live speed and time left; full page (Ctrl+J) with search, filters, per-file actions and a SHA-256 for finished files |
| **Refresh link** | A download whose signed link expired re-reads a fresh link from the page it came from, keeping its progress |
| **Bookmarks & history** | Star or Ctrl+D to bookmark; the address bar suggests bookmarks first, then history ranked by visits and recency; Ctrl+H opens the history page; bookmarks sort newest-first or A–Z on the start page and import and export as a standard HTML file |
| **Site icons** | Bookmark cards, recent tiles and history rows show each site's own favicon, cached locally |
| **Movable tabs** | Drag tabs to reorder (or Ctrl+Shift+PageUp / PageDown), scroll the wheel over the strip to move through tabs, middle-click a tab to close it; pin, mute, duplicate (or Alt+Shift+D), or hand a tab to a new Pico window from its right-click menu |
| **Session restore** | Open tabs come back after a restart or a crash; Ctrl+Shift+T reopens closed tabs (the last 10); Ctrl+Shift+A searches tabs |
| **Find, zoom, fullscreen** | Ctrl+F find in page with a match-case toggle; per-site zoom remembered across visits; F11 and fullscreen video fill the screen |
| **Address-bar answers** | Calculations and unit conversions, encoders both ways (Base64, Base32, Base58, hex, URL, HTML), hashes and check digits (SHA-256, ISBN, IBAN, Luhn, VIN), identifiers read locally (UUID, ULID, KSUID, Nano ID, TypeID and more, with their embedded times), HTTP and security headers in plain words (`csp`, `cookie`, `hsts`, `cors` and more), dates, durations, colors, cron schedules and Unix timestamps both ways — answered in the dropdown, Enter copies the result, and F1 lists the tips |
| **Phone Teleport** | A QR code sends the current page to your phone over your local network |
| **Screenshot, print, reader** | Ctrl+Shift+S saves the page as a PNG; Ctrl+P prints; Ctrl+Shift+R lifts the article into a clean column |
| **Site panel & permissions** | Per-site Shield and Lite switches, zoom, and clearing a site's cookies, storage and permission answers from the address bar, with international (`xn--…`) names called out so a look-alike spelling is easy to spot; camera, microphone, location, notifications, clipboard reading and multiple automatic downloads ask first |
| **The Shield** | Three-layer ad and tracker blocking on the real EasyList, EasyPrivacy and uBlock lists — downloaded in the background and kept fresh, never bundled; protects with the lists it has while the rest retry; fails open, loopback never blocked |
| **Lite mode** | A page diet for heavy sites: images, fonts and previews are blocked on public pages (local pages are never touched), and exactly one video per page may play — the one you chose, and opening a watch page counts as choosing |
| **16 themes** | Palette themes in light and dark that recolor everything live, internal pages included; or follow the Windows theme |
| **Own right-click menu** | A menu in Pico's style for links, images, media and selections; the browser's built-in menu is off, and links carrying tracking parameters offer a clean copy with the trackers stripped |
| **Shortcuts help** | F1 lists every keyboard shortcut, grouped and searchable by name or keys, with address-bar tips; its footer copies a short diagnostics report for support |
| **Updates** | Pico checks for a newer release at startup when one is due (at most once every six hours; check manually any time from F1) and tells you when one is ready — installing is always your click, the download must match the release's SHA-256, and a failed update rolls back to the version you had |
| **No extras** | No accounts, no sync, no telemetry, no extensions, no settings page |

## Updates

Pico checks for a newer release at startup when a check is due —
at most once every six hours — and you can check manually any
time from the F1 help panel. Checking is all it does on its own:
when a new version is out, Pico tells you and waits — nothing is
downloaded or installed until you click to install it. You can
turn the automatic check off. Dismissing a version silences its
notice pill only: a manual check, or the F1 panel, can still show
that version and offer to install it.

An install only goes ahead when the downloaded exe matches the
SHA-256 published with the release. A missing or mismatched hash
stops the update — there is no way past that check. If the new
version fails, Pico rolls back to the exe you had, and that
version is not installed again: it is not offered automatically,
and a manual check may still show it, but installing it is
refused on every path.

Your data is untouched by an update: settings, bookmarks, history,
tabs and downloads live in Pico's data folder (below), and the
update replaces only the exe itself. [SECURITY.md](SECURITY.md)
describes exactly what the update check requests and what the
hash does and does not prove.

A copy installed with WinGet (or placed in Program Files) is
managed: Pico still checks and tells you when a new version is
out, but it never downloads or replaces itself — the update
dialog shows the command to run instead:
`winget upgrade --id iK4w4.Pico --exact`. Close Pico first.
A Program Files copy can also just be replaced with the newer
exe from the Releases page. Your data folder is the same
either way.

## Where your data lives

Nothing is written beside the exe, with one exception: while a
portable copy's update installs, its staging files and the backup
of the previous exe sit beside `Pico.exe` so the swap and any
rollback stay in one folder. A managed copy (WinGet / Program
Files) has no exception: nothing is written beside its exe, ever.
`Pico.exe` can live anywhere. Everything else Pico keeps
lives in `%LOCALAPPDATA%\Pico`: settings, bookmarks and history,
the open-tab session, the log, download state, the cached filter
lists, the site-icon cache and the WebView2 profile.
Downloaded files land in your Windows Downloads folder.

One setting lives outside that folder: at startup Pico registers
a high-performance graphics preference for its own exe path in
the registry (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`),
so on a laptop with two GPUs rendering uses the discrete one
instead of the integrated one. That can use more battery. If you
set Pico to power saving in Windows Settings (System → Display →
Graphics), Pico keeps your choice — it does not overwrite it, and
it drops its force-high-performance switch for that launch too.
Deleting the data folder does not remove the registry value;
moving `Pico.exe` registers the preference for its new path on
the next start.

On first run, an old `data\` folder from beside the exe is moved
into the new home by itself: the copy is verified before the old
folder is removed, and if anything cannot be verified the old
folder is left exactly where it was and Pico runs from the copies.
For a managed copy the old folder is copied only, never removed
or moved, and data already in the new home always wins.

## Troubleshooting

- **Pico says the WebView2 Runtime is not installed** — it ships
  with Windows 11 and most Windows 10 PCs, but a few do not have
  it. Get it free from Microsoft's
  [WebView2 download page](https://developer.microsoft.com/microsoft-edge/webview2#download-the-webview2-runtime):
  the **Evergreen Bootstrapper** (a small installer that fetches
  the matching runtime) on a PC with internet, or the
  **Evergreen Standalone Installer** for your PC type on one
  without. Run it, then start Pico again. Pico itself never
  downloads or installs it for you.
- **A download failed with 403 / an expired link** — open the
  downloads page and use **Refresh link** on that row.
- **The Shield seems off on first run** — the filter lists download
  in the background, list by list; the site panel shows each list's
  state and offers Retry when a list is missing, and `pico.log`
  (in `%LOCALAPPDATA%\Pico\`) says `shield: lists compiled` when
  they land.
- **A site looks broken** — turn the Shield or Lite off for a moment
  (toolbar toggles); both fail open by design.
- **Reporting a problem** — make it happen once more, then press
  **F1** and use **Copy diagnostics** in the footer. Send that report
  to [@AskKawaBot](https://t.me/AskKawaBot) with what you clicked,
  what you expected, what happened instead, and the exact error text
  if there was one; a screenshot of the problem helps too. The report
  carries no page contents or paths and Pico sends nothing itself —
  still, look over anything you paste or attach and leave out
  passwords or other private details.

## Security

Pico stores no passwords and sends nothing anywhere except the
requests your browsing makes, the downloads you start, a Google
search when you type non-URL text into the address bar, the
filter-list downloads, the update check (a single request
asking for the latest release; the new exe itself is downloaded
only when you click to install), and loopback probes that look
for your running dev servers on this machine.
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
