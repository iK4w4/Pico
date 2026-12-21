# Changelog

All notable changes to Pico are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).


## What's different since 0.43.0

### Added

- **Session restore** — your open tabs come back after a restart or a crash, pinned tabs included.
- **Find in page** — Ctrl+F with match counts, Enter / Shift+Enter to step.
- **Page zoom** — Ctrl+Plus / Ctrl+Minus / Ctrl+0, remembered per site, with an indicator in the address bar.
- **Fullscreen** — F11 toggles it, and fullscreen video fills the whole screen.
- **Tab search** — Ctrl+Shift+A filters open and recently closed tabs.
- **Pinned and muted tabs** — from the tab right-click menu, alongside duplicate, reload, bookmark, close others and close tabs to the right.
- **Address-bar answers** — type a calculation or a unit conversion (try `2+2` or `5 ft in m`) and Enter copies the answer.
- **Screenshot** — Ctrl+Shift+S saves the page as a PNG in Downloads.
- **Print** — Ctrl+P.
- **Reader mode** — Ctrl+Shift+R lifts the article into a clean column.
- **Site panel** — click the icon at the left of the address bar for the connection state, per-site Shield and Lite switches, zoom, and clearing that site's cookies and storage.
- **Permission prompts** — camera, microphone, location and notifications ask first and remember your answer per site.
- **Popup blocking** — popups without a click are blocked with a one-click way to open them; mail and phone links open in their apps.
- **Bookmark import and export** — standard HTML bookmark files, plus bookmark search on the start page.
- **More shortcuts** — Ctrl+1–9, Ctrl+PageUp/PageDown, Ctrl+N, Ctrl+Shift+W, Ctrl+O, Ctrl+Shift+O, Ctrl+U view source, Alt+Enter, Ctrl+Enter, paste-and-go.
- **Theme follows Windows** — the theme button now cycles light, dark, and follow-system.

### Changed

- The address bar's last suggestion row says what Enter will really do: Search for, Go to, or Open file.
- A refused address keeps your typed text and explains itself instead of vanishing.
- History is grouped by day, can be cleared by time range, and in-page (SPA) navigations are recorded.
- The right-click menu grew: search selection, open in background tab, bookmark link, media controls, view source, and more.
- Shield now also checks POST requests, so tracker beacons no longer slip past.
- Lite's video exemption applies only to the tab where you chose the video.
- Settings save in the background as one write instead of many small ones, and clean exit always writes everything.
- Tabs keep a fixed 200px width whenever the strip has room, shrinking only when tabs genuinely overflow; the new-tab button sits right after the last tab.
- The new surfaces (bookmarks search, history groups and clear range, find bar, tab search, site panel, permission prompt, reader mode, download states) were reworked into Pico's own neumorphic design language across all themes.
- Shield filter lists download per list with mirror fallbacks and honest progress: Pico protects with the lists it has while the rest retry, and the site panel shows exactly what failed and offers Retry.

### Fixed

- A damaged settings file no longer stops Pico from starting.
- Per-site zoom, Shield/Lite exemptions and permission answers now key on one canonical origin, so `https://example.com:443/` and `https://example.com/` share the setting instead of splitting it.
- Downloaded file names strip more invisible Unicode characters that could disguise a file's real name.
- Ctrl+Shift+W and Ctrl+Shift+R work from every focus again, and AltGr keystrokes can no longer fire a shortcut while typing.
- History cleared by time range stays cleared even with a second Pico window open, and bookmarks are never touched.
- Session restore never leaves the window tabless: a session whose tabs are all refused opens a start tab instead.
- Downloads are marked as coming from the internet, so Windows treats downloaded programs with the usual caution.
- The startup cleanup can no longer delete other programs' partial downloads.
- A missing WebView2 Runtime or an unwritable data folder now says exactly that, before anything else happens.
- A broken GPU driver no longer means a dead browser: Pico retries with software rendering.
- A window restored off-screen is brought back into view.
- Two first launches at once can no longer race the data migration.
- Secret-bearing URLs are screened out of history and bookmarks more thoroughly, including encoded and camelCase token names.
- Local-server files reached through a symlink get the same sensitive-file protection as direct paths.
- Download resume and finalize integrity: case-colliding names, same-size file swaps, and pause races are handled honestly.
- Shield filter lists install again: one list had outgrown its size cap, so the whole set failed to download every time.
- Pinned tabs now actually collapse to an icon, and muted tabs show a mute glyph.
- A video on a watch page plays first try with Lite and Shield both on, instead of needing refreshes until it started.
- A blocked popup no longer opens itself a few seconds later; only clicking its notice opens it, and the notice names the site it came from.
- Closing the window always saves the session, so a tab you closed stays closed next launch.
- Fullscreen no longer overwrites your remembered window size and position.
- Per-site zoom, Shield/Lite switches and permission answers survive two Pico windows at once; a removed grant or exemption no longer comes back.
- Secret-bearing links are screened from history and bookmarks in more shapes, including slash-fragment and matrix-parameter forms.
- A broken or stub filter-list download can no longer replace a good cached list.
- Tab search reopens the closed tab you clicked, not the most recent one.
- The site panel no longer shows the previous site on internal pages, and clearing site data also forgets that site's permission answers.
- Find-in-page counts are never stale, and reopening find re-runs your search.
- Ctrl+Plus zooms through Pico while a page has focus, so the per-site zoom and its indicator stay true; zoom follows navigation.
- Destructive clears ask twice: history time range, downloads clear and delete, and site data clear.
- Bookmark import keeps the file's order and says how many were skipped.
- A permission answer can only ever grant the exact prompt it was given to.
- Downloads honor the same Windows proxy settings as browsing.
- Two first launches can no longer hang or race the data migration, even after a crash left its lock behind.

## [0.43.0] - 2026-12-08

**Smarter address bar**

- LAN addresses typed without a scheme (192.168.x.x, 10.x.x.x,
  172.16–31.x.x, link-local and carrier-grade NAT ranges) open over
  http, matching their with-port form. Public addresses keep https.
- Local-only host names (`.local`, `.test`, `.internal`,
  `.home.arpa`, `.lan`, `.localdomain`, `*.localhost`) open over
  http, with or without a port.
- A bare port whose tail carries a backslash or control character
  (`:8080#a\b`) is refused instead of minting a URL the navigation
  allowlist then rejects.

**Accuracy and safety**

- File names: the superscript-digit and `0` device names (`COM¹`,
  `LPT³`, `COM0`, …) are reserved like `CON` and `NUL`. Downloads
  and the local server now share one device-name check, which also
  ignores trailing spaces and dots the way Windows does.
- HTTP dates: impossible calendar days (`30 Feb`, `31 Apr`,
  `29 Feb` in a non-leap year) and trailing junk are rejected
  instead of rolling over to the next month.
- `Retry-After` dates use the same strict parser as the server:
  a far-future year can no longer overflow the delay, and signed
  or short date fields are refused. An overlong delay in seconds
  saturates (and is capped) instead of being ignored.
- A history file with an out-of-range schema version is read as
  the newest version rather than wrapping to an old one.
- Theme colors parse only a full `#RRGGBB` value.
- The generated theme stylesheet no longer carries internal notes.
- The injected cosmetic-filter runtime is smaller: its development
  comments are no longer shipped into every page.

**Code and tooling**

- New deterministic robustness suite (`tests/fuzz_parsers.rs`):
  every parser that reads page, header, list or typed input is fed
  thousands of generated inputs and must not panic.
- The release gate is now Rust (`cargo run --example pe_gate`),
  replacing the Python script; the JavaScript DOM harness and the
  Python research scripts are gone, so the repository is Rust plus
  the shipped page assets.
- Release-history and ticket narration removed from code comments
  (about 8,000 lines); the comments now describe the code as it is.
- Zero warnings from `cargo clippy` (library, tests, examples and
  the Windows GUI) and from `cargo doc`.

## [0.42.0] - 2026-11-28

**Tabs and windows**

- Tab switching, opening and closing rebuilt so no black frame
  appears: the old tab stays on screen until the new tab has
  proven it is drawn; hidden tabs keep their picture, and only
  a tab hidden for about 45 seconds is fully switched off to
  save memory; any brief gap paints in the theme colour
  instead of black; a closed tab's picture is kept until its
  replacement is on screen.
- New tabs open faster: Pico keeps one spare tab pre-built and
  already drawn, and opening a tab, a link, or a reopened tab
  mostly just uses the spare.
- Reopen a closed tab with Ctrl+Shift+T or the tab menu — up
  to the last 10 closed tabs. Pages whose address carries
  secrets (tokens, signed links) and Pico's own pages are
  never remembered for reopening.
- A tab whose renderer crashes now recovers on its own (reload
  or rebuild) instead of sitting dead; a crash of the whole
  browser process is noticed and logged.
- All tabs share one browser environment (tabs open lighter,
  the profile is set up once); Pico registers its own app
  identity with Windows so its windows group under Pico's name
  on the taskbar; moving the Pico window now moves every tab's
  page with it.
- Keyboard shortcuts (Ctrl+T, Ctrl+W, Ctrl+Tab, Ctrl+L) now
  work even when a web page has focus.
- The New Tab button stays in reach when many tabs are open.

**History and bookmarks**

- Address-bar suggestions are ranked by visits and recency —
  recent visits count more, and pages you reached by typing
  the address count extra; one old, much-visited page can no
  longer outrank the page you use daily.
- Pages that failed to load no longer appear as suggestions
  (they stay in the history list).
- Bookmarks are never silently deleted at the cap: at 1,000
  bookmarks a new one is refused instead.
- History trimming removes the least valuable pages first and
  protects anything visited in the last day.
- History and bookmarks now save at most once a second,
  batched and compact — a full history no longer stalls on
  every page load. Deletions stay protected across windows.
- History search no longer stutters on large histories.

**Downloads**

- Fixed a freeze: with a speed limit under about 64 kbps,
  downloads could wait forever without moving a byte.
- Resume is stricter: a weak file tag is no longer trusted as
  proof a file is unchanged, so a changed file can't be
  resumed into a corrupt mix.
- A server's "slow down" (Retry-After) is now honored.
- Minimum segment size (~1.3 MB): small files download in one
  clean stream; fewer, bigger requests.
- A crawling connection can no longer hold a download
  hostage: it is restarted, and borrowed work goes to the
  connection that would finish last.
- An expected checksum is now actually verified before a
  download is finished; a mismatch restarts it once from zero.
- Downloaded data is forced to disk before a download is
  recorded as finished or paused — a power cut can't leave a
  "finished" record pointing at missing bytes.
- A damaged download record is set aside under a clear name
  instead of silently dropped; orphan partial files are
  cleaned up after a day.
- The failed-downloads badge is now readable in dark themes.

**Shield**

- List "include" lines are followed, so rules inside included
  lists actually apply.
- Filter lists refresh themselves when they expire (each list
  carries its own 4–7 day lifetime); a failed refresh changes
  nothing.
- Tracking-parameter stripping rules (`$removeparam`) now
  apply to requests as pages load.
- List conditionals are judged against Pico's real profile —
  rules written for other engines no longer leak in, and the
  fallback rules for Pico's kind of engine now apply.
- More of the lists' small page-fixing scripts run, so more
  defended pages render correctly.
- An "important" block rule now always beats an "important"
  exception.
- Two more shared-hosting suffixes are classified correctly
  for same-site/third-party checks.

**Local server and live reload**

- Sensitive files are never served, even inside a folder you
  opened: `.env` files, private keys and certificates,
  password-manager files, and the inside of any `.git` folder
  answer "not found".
- Pages carry freshness tags, so a reload can confirm
  "unchanged" instead of re-downloading everything; edited
  files are never served stale.
- The live-reload script is served as a real file, so pages
  with strict security headers no longer break it.
- More file types served with their correct type: subtitles
  (.vtt), streaming playlists (.m3u8, .mpd), more audio
  formats, .csv, .yaml, .toml, web manifests.
- Broken range requests (the kind media players send) are
  politely ignored, as the web standard prescribes.
- The localhost detector now finds more local web servers,
  including sites that only answer to the name "localhost".
- Non-server programs are probed with growing patience
  (15 s, then a minute, then five) instead of every 15 s
  forever; live reload waits for a quiet moment after a save
  and ignores editor temp files; a service's card points at
  the loopback address that actually answered.

**Speed**

- The history list is built on first open, not at startup;
  the start page loads icons only for bookmarks and recent
  pages.
- The downloads list no longer rebuilds from scratch four
  times a second; unchanged rows keep their elements, focus
  and half-typed text; a closed downloads popover does no
  drawing work.
- Long lists skip drawing far-off-screen rows; tab dragging
  measures positions once instead of on every mouse move.
- Startup writes one timing line per phase to the log, so a
  slow start can be measured (times only).

**Safety and durability**

- Every file Pico saves (settings, history, bookmarks,
  download records, icons, filter lists) goes through one
  shared durable writer: forced to disk, swapped in with
  Windows' write-through flag, retried when a scanner holds
  the file for a moment.
- A damaged settings file is set aside as a clearly named
  copy before Pico starts fresh (history already had this);
  if a history save fails at the swap step, the complete
  spare copy is kept for recovery.
- Pico's internal message parsers are now uniformly strict —
  unknown fields and repeated keys are refused everywhere.
- Two library security updates: the address-parsing library
  (crash on specially nested `blob:` addresses) and the
  cookie library.

**Polish pass (a second full review of the whole app)**

- Two Pico windows open at once can no longer corrupt each
  other's downloads: every download now belongs to the window
  that started it. The other window shows it read-only,
  marked as another window's, with no buttons that could
  disturb it.
- Cancelling at the exact moment a download finishes can no
  longer bring it back as finished; a download paused at
  100% whose file is complete on disk is recognised as
  finished on the next start.
- Automatic-retry countdowns survive a restart — a download
  that said "retrying" no longer turns into a plain failure
  after Pico is closed and reopened.
- Addresses carrying secrets (tokens, signed links) are no
  longer saved into history or bookmarks, and ones already
  saved are removed on the next start. (They were already
  kept out of the reopen-closed-tab list.)
- If the Shield's lists can't be fetched on a first run
  (offline), Pico keeps retrying with growing patience for
  the whole session instead of giving up after a minute;
  the Shield button no longer claims it is on while no
  lists are in place.
- Menus are fully usable from the keyboard: arrow keys move,
  Enter/Space choose, Shift+F10 or the menu key opens a
  tab's menu, and Inspect is reachable by keyboard too.
- Ctrl+click or middle-click on a web link, a start-page
  card, a recent page or a bookmark opens it in a background
  tab. Esc stops a loading page, and Reload becomes Stop
  while the page loads. Alt+Left, Alt+Right and Alt+Home
  work when a page has focus.
- A recovered tab's Back/Forward state is honest again; a
  leftover right-click menu no longer follows you across
  tabs; clearing history also clears the reopen-closed-tab
  list; refusals (tab limit, bookmark limit) now show a
  short notice instead of failing silently.
- Focus outlines are strong enough to see in every palette;
  the Downloads tooltip names its shortcut (Ctrl+J); a
  tab's close control no longer swallows the tab's own
  keyboard actions.
- Panels line up on one shared layout — suggestions, menus,
  downloads and toasts anchor at the same height — and open
  with a gentle motion. Downloads and history counts use
  thousands separators, and history rows open on click like
  the start page's recent rows.
- The local file server answers "busy, try again" for a
  file momentarily locked by another program, instead of
  claiming it doesn't exist.
- A video chosen under Lite that leaves the page is
  released properly, so its exemption ends with it.
- More speed work: history/bookmark saves skip their
  re-read when nothing else touched the file; the History
  page rebuilds only when history actually changes, and
  only for the tab showing it; suggestion matching and
  download updates do less work per keystroke and per tick.

**Tab strip remake and third review**

- The New Tab (+) button now sits right after the last tab,
  where every browser puts it, instead of at the far end of
  the window. The tab strip takes only the width its tabs
  need; the window buttons keep the right corner.
- An overflowed tab strip scrolls with the mouse wheel.
- Download ownership is enforced on the data itself, not
  just the records: if a download's ownership passes to
  another Pico window mid-download, this window's copy of
  the download stops writing at once and can never rename
  the shared partial file. A finished download's final name
  is reserved before it is moved into place, so a finished
  file can no longer be overwritten by another window's
  download finishing at the same moment.
- Closing Pico and reopening it right away no longer leaves
  every download read-only for the session: closing releases
  Pico's claim on its downloads, and a window that finds its
  downloads claimed by a gone window takes them over as
  soon as the claim goes stale.
- Clearing recent files — or removing one — now sticks: the
  cleared list no longer comes back on the next save or the
  next start, in one window or two. Resetting the statistics
  sticks too, and two windows' statistics now add up instead
  of keeping only the larger count.
- Settings saves from two windows can no longer overwrite
  each other: the settings file gets the same lock the
  history file already had.
- The secret-address screen is more precise: ordinary
  parameters (a country or promo code, a plain `key=`) no
  longer make an address unsaveable, while real tokens,
  sign-in codes and session ids are still kept out of
  history and bookmarks. Trying to bookmark an address that
  carries a secret now shows a short notice instead of
  failing silently.
- The Shield button now shows it plainly when its lists
  are missing: no pressed glow, a muted face and a small
  warning dot — not just a tooltip. The list retry also
  respects the Shield switch now: off means no list
  downloads at all, and turning Shield on retries at once
  instead of waiting out the pause. A launch with lists
  already on disk protects from those lists immediately
  while fresher ones are fetched.
- Two more ways a closed tab's picture could be kept alive
  forever are closed; every kept picture now has a
  scheduled end.
- Menu keyboard control no longer stacks up handlers while
  a menu is open (one Enter used to be able to run a pick
  several times); arrow-key tab cycling moves focus along
  with the selection; closing a menu or panel returns focus
  to what opened it.
- Short notices (tab limit, bookmark limit) dismiss
  themselves after a few seconds, never cover an open
  panel, and clicking one just dismisses it — it no longer
  opens the Downloads page.
- History rows honour Ctrl+click and middle-click like the
  start page's rows; middle-click no longer sets off the
  remove/clear/reset controls on the start page; the Home
  tooltip names its shortcut (Alt+Home).
- Small alignments: the downloads settings controls share
  one height, and the start page's statistic tiles no
  longer light up like buttons they are not.

## [0.41.3] - 2026-11-16

- Black-frame fix: tab switch/open/close no longer presents an
  empty frame
- 30+ proven fixes across migration,
  history, downloads capture, tab-move, Shield and redaction
- New app icon (user artwork)

## [0.41.0] - 2026-11-16

- All data moved out of the exe folder into `%LOCALAPPDATA%\Pico`,
  with automatic migration of the old layout; downloads land in
  the normal Downloads folder
- Bookmarks (star in the address bar) and a history page
- Tabs can be dragged to reorder and moved to a new window
- The exe works from anywhere, alone

## [0.40.2] - 2026-11-11

- External-review fixes, including a mixed-separator UNC /
  device-path bypass and duplicate history entries
