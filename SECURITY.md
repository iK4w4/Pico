# Pico — Security Model

This document describes the **public build** of Pico — the one
built from this source tree. The `Pico.exe` attached to this
repository's releases is built from this tree.

Pico is a young, one-person project for **local
development**. For banking, email and anything else
sensitive, use a mainstream browser.

## Verifying the release download

Each release carries `Pico.exe`, a `.7z` of the same exe, and
the size and SHA-256 of its `Pico.exe` in its release notes. If
your copy's hash differs, it is not the file published from this
tree. On Windows:

```
certutil -hashfile Pico.exe SHA256
```

## Network behavior

- **No telemetry, no accounts, no sync.** Pico sends
  nothing about you or your browsing anywhere.
- The traffic Pico itself originates is: the **filter-list
  downloads** (below — fetched in the background and kept
  fresh on each list's own schedule); **downloads you start**
  (below — fetched by Pico's own HTTP client, with the
  cookies the page's site set, scoped as described); the
  **update check** (below — one request for the latest
  release, and the release asset itself only when you
  click to install); a **Google search** when you type
  non-URL text into the address bar; and **localhost
  probes** that look for your running dev servers
  (a minimal HTTP request, and a TLS greeting where
  that fails, to loopback ports only — they identify
  as `Pico` and carry nothing about you). Everything
  else is the page traffic you asked for, carried by
  WebView2.
- The WebView2 rendering engine is Microsoft's: its
  security patches arrive through Edge / Windows Update,
  not from this project. Pico's own updates are described
  under Auto-update below.

## Auto-update

Pico checks for a newer release at startup when a check
is due — at most once every six hours — and installs one
only when you click to install it. You can check manually
any time from the F1 help panel, and the automatic check
can be turned off. Dismissing a version silences its
notice pill only: a manual check, or the F1 panel, can
still show that version and offer to install it.
Precisely:

- **The only requests are two.** The check is a single
  `GET https://api.github.com/repos/iK4w4/Pico/releases/latest`.
  When — and only when — you click to install, Pico
  downloads the approved release asset named in that
  response. Nothing else is requested: no telemetry, no
  account, no token, no identifier for you or your PC.
  The requests carry no cookies and no credentials;
  their only headers beyond the transport's own are
  `User-Agent: Pico/<version>`, `Accept:
  application/vnd.github+json` and
  `X-GitHub-Api-Version: 2022-11-28` (the same three on
  the asset download, redirects included), and
  every hop of both fetches, redirects included, must
  stay on HTTPS port 443 on an allowlisted host or the
  fetch is refused before that hop is requested.
- **The SHA-256 is mandatory.** The downloaded exe is
  installed only if its SHA-256 matches the hash
  published with the release. A missing hash, a
  mismatched hash, or an asset that is not the approved
  one stops the update; there is no override.
- **What the hash proves, and what it does not.** It
  proves integrity: the bytes Pico installs are the
  bytes the release published, so a corrupted download
  or a tampered mirror cannot slip a different exe in.
  It does not prove authenticity against a compromised
  release account — whoever controls the account
  controls both the asset and its published hash, and
  Pico has no separate signature to check against.
  Treat the release account as part of the trust
  boundary, the same as for a manual download.
- **Check-only by default.** The automatic check runs
  at startup when the last check (automatic or manual)
  was six or more hours ago, so at most once every six
  hours; a manual check from F1 runs any time. The check
  downloads no exe and changes nothing on disk beyond
  recording when it last ran and which version, if any,
  you dismissed. Installing is always your click.
- **Staging and backup beside the exe.** This is the one
  exception to "nothing is written beside the exe":
  while a portable copy's update installs, the staged
  new exe and the backup of the previous exe sit in the
  same folder as `Pico.exe`, so the swap and any
  rollback never cross folders or volumes. Your data
  folder (`%LOCALAPPDATA%\Pico`) is not touched by an
  update.
- **Managed copies never self-update.** A copy installed
  by WinGet (its Packages folder, user or machine
  scope) or placed in Program Files is managed: the
  check above still runs, but Pico downloads no exe,
  stages nothing, swaps nothing, rolls nothing back,
  and deletes nothing beside the exe. When a newer
  version is out, the dialog shows the command instead:
  `winget upgrade --id iK4w4.Pico --exact`. A pending
  update record left from a portable era is settled in
  the data folder without touching the previous-exe
  copy, and a record bound to another Pico copy is
  left exactly as it is.
- **Rollback blocks the version.** If the new version
  fails and Pico rolls back to the previous exe, that
  version is blocked from installing again: the startup
  check does not offer it, and a manual check may still
  show it, but installing it is refused on every path.
  A later release is unaffected.
- **No Mark-of-the-Web on the swapped exe.** A browser
  download is stamped as coming from the internet; the
  exe Pico swaps in during an update carries no such
  stamp, because Pico — not a browser download —
  placed it. Windows therefore shows no
  downloaded-file warning for it. The SHA-256 check
  above is the gate that replaces that warning, which
  is why it has no override.

## Graphics preference

At startup, before any window opens, Pico registers a
high-performance graphics preference for its own exe path:
one string value, named by the full path to `Pico.exe`,
under `HKCU\Software\Microsoft\DirectX\UserGpuPreferences`
(`GpuPreference=2;`). This is the same per-app setting
Windows Settings (System → Display → Graphics) writes. On
a laptop with an integrated and a discrete GPU it puts
rendering on the discrete GPU, which can use more battery
than the integrated one. Pico also passes WebView2 a
force-high-performance switch — unless you have explicitly
chosen power saving for Pico in Windows graphics settings:
that choice is kept, never overwritten, and the force
switch is dropped for that launch so the choice holds.
Moving `Pico.exe` registers the preference for its new
path on the next start; the value for the old path stays
until you remove it. One exception to registering high
performance at a new path: if an older `Pico.exe` path
in the same key carries your explicit power-saving
choice, that choice is carried to the new path
(`GpuPreference=1;` written there, force switch
withheld) instead of being undone by the move or by an
upgrade landing in a new folder. This registry value, and an update's
staging files beside the exe, are the only things Pico
writes outside its data folder (below).

## Downloads

Pico runs its own download engine instead of
the browser's. This is the largest attack surface in the
program, so the routing is deliberately narrow:

- **Capture.** WebView2's own download path is disabled.
  A download starts only when the finished response is
  recognizably a file (its disposition or content type),
  for a click you made or a form you submitted — the same
  evidence a browser uses. Responses to background
  requests never become downloads.
- **Two surfaces, one command table.** Downloads are
  driven from the toolbar popover and the downloads page
  through a single command table that says which surface
  may issue which command — and the table is enforced,
  not just documented: the page cannot reach
  toolbar-only commands, the toolbar cannot reach
  page-only ones (like deleting a downloaded file or
  clearing the history), and both are checked against
  the task's current state before anything acts. The
  toolbar channel additionally drops any command body
  that arrives without its delivery envelope, so a
  replayed or misdirected body is inert.
- **Internal pages can't be opened by web content.**
  The start page, the downloads page and the history
  page are the only internal pages. A website cannot
  navigate or pop up a tab onto any of them, and their
  commands are accepted only from the tab that is
  actually showing them.
- **Transport.** Downloads run over WinHTTP with system
  TLS validation — no certificate checks are disabled
  anywhere in Pico, and there is no flag in the code
  that could disable them. Redirects are followed
  manually, hop by hop, with every header recomputed
  for the new URL: an https download is never silently
  downgraded to http (only the explicit
  refresh-link flow may cross schemes, and it says so),
  cookies are recomputed per hop so a site's cookies
  are never sent to a different site, and the Referer
  is sent in full only to its own origin — a token in
  a page's address does not leak to third-party CDNs.
  A server that streams more bytes than its promised
  range is cut off. Downloads honor the same Windows
  proxy settings as browsing and the filter-list
  fetch, so a proxy or VPN you configured in Windows
  Settings covers Pico's downloads too. Finished
  files are marked as coming from the internet
  (Mark-of-the-Web) with any query string stripped
  from the recorded addresses.
- **Cookies.** A download carries the cookies the
  *page's site* set, matched by host relatedness
  (registrable domain), recomputed for each redirect
  hop. Cookie values are never logged, never shown,
  and never sent to an unrelated host. A finished
  download's cookies are wiped from its on-disk
  record; unfinished downloads keep theirs because
  resume needs them — the same trust boundary as the
  browser profile itself.
- **File names.** The name a server suggests is
  treated as hostile: path separators, control
  characters and invisible Unicode format characters
  (including the right-to-left override that can
  disguise a file's extension) are stripped, Windows
  device names and reserved names are defused,
  trailing dots and spaces are removed, and the file
  always lands directly inside the downloads folder —
  never in a subdirectory the server picked. If the
  name is taken, Pico numbers its own copy (`name
  (2).ext`) and never overwrites a stranger's file.
- **Integrity.** Ranged downloads reassemble from a
  segment map that is only trusted after the server's
  validators (ETag / Last-Modified) and the partial
  file's true length check out; any doubt restarts
  the download rather than splicing suspect bytes.
  Finished files get a SHA-256 shown on the downloads
  page. A server lying about a file's size cannot
  fill your disk: free space is proven before the
  download starts and again at segment boundaries.
- **Refresh link.** When a signed link expires, Refresh
  link revisits the page the download came from at
  Pico's own request (cookies scoped as above), takes
  the single unambiguous fresh link, and probes it
  before swapping it in; the probe result is
  revalidated against the task's state before it
  lands, and an ambiguous or missing fresh link
  changes nothing.

## The built-in local server

Local HTML files and folders are served by Pico's own
static server so they can be previewed with live
reload. It is built to be reachable by nothing but this
machine:

- Binds to **127.0.0.1 only**, on a random port. Pico
  never opens a listener on the LAN.
- A **Host-header wall** rejects requests whose Host is
  not the loopback address, which blocks DNS-rebinding
  attacks from websites open in other browsers.
- Every served folder gets a **random per-root token**
  in its URLs; paths are decoded once and normalized,
  with traversal, NUL bytes, alternate data streams
  and Windows device names rejected, then checked for
  canonical containment. UNC paths are refused before
  any filesystem access.
- Connection counts and timeouts are capped, and a
  traversal test corpus in the test suite covers the
  rejection rules.
- Live reload runs over server-sent events scoped to
  each served root, which is cleaned up when its last
  tab closes.

## Navigation and the shell

- The address bar accepts **http, https, Pico's
  internal pages, local file paths** (served through
  the loopback server above) **and `view-source:`**
  for the page you are on — nothing else.
- Privileged start-page actions (opening files,
  revealing paths) are accepted only from the start
  tab while it is actually showing the internal start
  page. A web page cannot trigger them.
- WebView2's built-in context menu and download UI
  are disabled. Pico's own right-click menu replaces
  the context menu; a menu selection is honored only
  if it names an item that menu actually offered, in
  the state it offered it.
- Tabs are capped at 30.
- **Popups.** A popup that follows your click opens as
  a tab with `window.opener` severed; a popup with no
  click behind it is blocked and shown as a notice you
  can click to open it anyway — it never opens itself.
  The known cost: popup-based sign-in flows on some
  sites break. `mailto:` and `tel:` links hand off to
  the apps Windows has registered for them only when
  you click them; a page opening one on its own is
  blocked like any other popup. No other scheme
  leaves Pico.
- Right-click **Inspect** (DevTools) is available,
  aimed at the local-development use case.

## The Shield (ad/tracker blocking)

- Three layers — network, cosmetic and scriptlet
  filtering — with Adblock-Plus rule semantics.
- The filter lists (EasyList, EasyPrivacy, uBlock
  Origin) are **downloaded at runtime, never
  bundled** — see [SOURCES.md](SOURCES.md) for the
  exact sources, mirror fallbacks and licensing. The
  downloader fetches only those lists (and the
  sublists a list itself includes), from the sources
  SOURCES.md names, and nothing else.
- The download is HTTPS-only, follows at most five
  https-to-https redirects, sends no cookies (its only
  headers are `User-Agent: Pico/<version>` and the
  transport's `Accept-Encoding` for gzip/deflate), and
  enforces per-file size caps
  while streaming. Downloaded bytes are untrusted
  input: each list is validated on its own (size,
  encoding, list shape, and a sanity floor — a stub
  or drastically shrunken copy never replaces a good
  cached list) and cached atomically in
  `%LOCALAPPDATA%\Pico\lists\` as it lands. Lists are
  independent: Pico protects with the lists it has
  while missing ones retry with backoff, each list
  refreshes on its own declared schedule, and the
  site panel shows every list's state with a Retry
  button.
- Until the first list lands, the Shield is **idle**
  and Pico browses normally. If the filter engine
  ever hits an error, it **fails open**: filtering
  stops, browsing continues.
- The Shield and Lite can each be switched off **per
  site** from the site panel; the exemption is stored
  per origin and applies to that origin only.
- Loopback and internal pages are never blocked or
  injected. Main-frame documents are never blocked
  except by explicit `$document` rules. Turning the
  Shield off is a single atomic flag checked by every
  layer.

## Permissions

- Camera, microphone, location, notifications,
  clipboard reading and multiple automatic downloads
  **ask first**. Your answer is
  remembered per origin (in the state file) and
  applied without asking again; clearing a site's
  data from the site panel forgets its answers too.
  Clipboard reading means a page reading what you
  copied without you pasting — pasting into a page
  yourself never asks. A local file page has no
  origin to remember a clipboard answer under, so it
  asks once per launch; other origin-less requests
  are denied. Every other permission kind is denied
  by default.
- A second request while a prompt is open denies the
  first rather than stranding it, and an answer only
  ever completes the exact prompt it was given to.

## Lite mode

Lite mode blocks heavy resources on public pages.
Exactly one video per page — the one you chose by
clicking it, or the one a video page presents as its
main video — plays normally; hover previews and all
other unsolicited playback are refused. Opening a
watch-shaped page counts as choosing its main video,
so its stream bytes are allowed before the in-page
designation lands; images and fonts are never
exempted. The Shield is senior: Lite never re-allows
anything the Shield blocked.

## Your data

- Everything Pico keeps lives in **`%LOCALAPPDATA%\Pico`**,
  with two exceptions named below: settings/state
  (`state.json`), `pico.log`, the filter lists
  (`lists/`), the bookmarks/history store (`nav.json`),
  the open-tab session (`session.json`), the pending
  update record (`update.json`, when an update is
  staged or a version is blocked), download task
  records (`downloads/`), the site-icon cache
  (`icons/`) and the WebView2 browser profile (in the
  `WebView2` subfolder). A transient `migration.lock`
  may appear there while a first-run migration runs. The exceptions: an update's
  staging files and previous-exe backup sit beside the
  exe while an install or rollback runs (see
  Auto-update), and the graphics preference is one
  registry value under
  `HKCU\Software\Microsoft\DirectX\UserGpuPreferences`,
  named by the exe's path (see Graphics preference).
  For a managed copy (WinGet / Program Files) there is
  no beside-exe exception at all: data, log, state and
  the WebView2 profile live in the data folder, and
  downloads land in your Windows Downloads folder.
- **An older layout is migrated on first run.** A
  legacy `data\` folder beside the exe (and the older
  `%APPDATA%\Pico` fallback home, if one exists) is
  copied into the new home, the legacy log included;
  the filter-list cache rides along with the rest of
  the folder. The copy is verified before the
  beside-exe folder is removed; on any failure the
  old folder is left exactly where it was and Pico
  runs from the copies. The roaming copy is kept as
  a standing backup. A beside-exe WebView2 profile
  left by an older experiment is carried the same
  way and its source is never removed. For a managed
  copy the beside-exe folder is copied only — never
  removed or moved — data already in the new home
  always wins and is never overwritten, and a failed
  copy never blocks startup.
- **Bookmarks and history stay on this machine.**
  They live only in `nav.json` in the Pico home,
  are capped (2,000 history entries, 1,000
  bookmarks, oldest pruned first), and Pico's own
  internal pages are never recorded. Nothing about
  them is sent anywhere.
- Downloaded files land in your **Windows Downloads
  folder** by default. Files an older Pico put in a
  `Downloads` folder beside the exe are never moved;
  a portable Pico remembers that folder so records
  for those files keep resolving. A managed copy
  never adopts a folder beside its exe.
- **Pico itself stores no passwords.** Password
  autosave and general autofill are switched off via
  the WebView2 profile API. Page logins live in the
  WebView2 profile, which **is not encrypted by
  Pico**: whoever can copy the `%LOCALAPPDATA%\Pico`
  folder can copy
  the logins inside it — treat the folder as private.
  Deleting the folder is a factory reset, except that
  the graphics-preference registry value (above) stays.
- Download task records store the file's name, URL,
  size and state — and, for unfinished tasks only,
  the site's cookies (see Downloads). The URL of a
  finished download is kept as the history record;
  its cookies are not.
- `pico.log` strips query strings, fragments and
  credentials from URLs before writing them, never
  contains cookie values, and rotates. Downloads
  engine log lines name hosts only. State files are
  sanitized when loaded, and a corrupt state or
  download record degrades to a clean start instead
  of breaking startup.
- **Known limitation:** Pico has no single-instance
  lock; two copies can run at once. State saves are
  atomic and named per process, so the worst case is
  the last copy to exit wins the settings file.
  Downloads in progress are owned by the copy that
  started them.

## User agent

Web pages see the Chromium user-agent string of the
**real** WebView2 runtime version, with the Edge
product token removed. Several sign-in flows — notably
Google's — reject or degrade the Edge token; this is
a compatibility choice, disclosed here rather than
hidden. Pico's own requests (the filter-list download,
the download engine and the update check) identify as
`Pico/<version>`; the localhost dev-server probe
identifies as plain `Pico`.

## Phone Teleport

Teleport shows a QR code holding the current page's
URL, with loopback addresses rewritten to this
machine's LAN address so a phone on the same network
can open the page. Pico opens no LAN listener for
this: your dev server becomes reachable from the
phone only if that server itself already listens on
the LAN (for example Vite with `--host`). Use
Teleport on networks you trust.

## Dependency audit

CI runs `cargo audit` against the RustSec advisory database on
every push, alongside `cargo fmt --check`, `cargo clippy` and the
full test suite. The browser engine (WebView2) is Microsoft's and
updates through Edge / Windows Update.

## Reporting a problem

Ordinary bugs: open a GitHub issue. For anything
sensitive — a way out of the local server's loopback
wall, a Shield bypass that exposes users, a download
that escapes its folder, a log leak — please contact
the author privately first: Telegram
[@AskKawaBot](https://t.me/AskKawaBot).
