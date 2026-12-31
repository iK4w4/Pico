# Changelog

All notable changes to Pico are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## What's different since 0.45.3

### Changed

- **External links are stricter** — mail and phone links containing spaces or invisible characters are refused instead of being handed to Windows.

### Fixed

- **Update swap and rollback cannot strand you** — copy fallbacks go through a synced temporary file, a failed restore keeps the update record pending for the next launch, attempt counting rolls back even when its record cannot be written, and temporary names never overwrite your own files.
- **Download restart, retry and refresh respect pause** — a pause or shutdown during restart preparation is no longer overridden, queued state is saved, and a retired run always hands its slot to the next download.
- **Download records keep their progress** — finalizing journals the real final name with its saved progress, completed segments survive a reload, and failed records keep their place in the registry when a partial file cannot be removed.
- **Download claims and cookies stay exact** — stale claims can be reaped safely, heartbeats re-verify ownership, cookie paths ignore query slashes, and look-alike authorities are refused.
- **Local server denies more spellings** — backup and database sidecar forms of credential stores are denied, session backups are never served, backslash spellings cannot pose as local addresses, and idle keep-alive connections are capped.
- **Shield lists cannot be poisoned by a stub** — list files are created without following planted links, and a cached list of only cosmetic rules no longer counts as complete.
- **Secrets stay out of the log** — credential-shaped addresses in every separator spelling are screened from navigation, session and Shield reports, and Copy Clean Link strips credentials and trackers even from malformed addresses.
- **Local file paths are judged as opened** — namespace, alternate-stream, trailing dot and dot-segment spellings of local paths are refused, and a non-Unicode file name is refused instead of opening a look-alike file.
- **History and state survive peers and crashes** — entries another window added are kept, clearing history also clears peer additions, oversized state sheds optional lists instead of refusing to save, and a valid replacement state is loaded instead of quarantined.
- **Migration never deletes the only copy** — a recoverable state temporary beside a damaged or older main file keeps the source folder in place.
- **Bookmark import is forgiving and fast** — quoted attributes containing angle brackets import correctly, an apostrophe in an unquoted title no longer swallows following bookmarks, and entity decoding no longer slows down on large files.
- **Chrome commands are size-capped** — oversized page-forged command bodies are refused before parsing, in every command family.
- **Download notices land once** — a download waiting on cookies survives its tab closing, and finished-download notices pick the newest record exactly once.

## What's different since 0.45.2

### Changed

- **Address-bar suggestions are faster** — typing suggestions are gathered with less repeated work, so the list answers sooner on large histories.
- **Shield starts faster** — filter lists compile about a third faster, the last list no longer compiles twice, and checking long addresses against Shield is much quicker.
- **Page scripts are built once** — the document script Shield and Lite inject is generated once and reused instead of being rebuilt for every page.
- **History and bookmarks load lighter** — their pages receive their data directly, and each site's icon is carried once per host instead of once per bookmark.
- **Built-in pages assemble in one pass** — the start, downloads and history pages are put together in a single pass instead of several rewrites.
- **README rollback wording corrected** — the README and security notes now describe update rollback exactly as it behaves.

### Fixed

- **Download progress only counts saved bytes** — progress and resume points now follow what has actually reached disk, and a truncated partial file is never finalized as complete.
- **Download names and claims are exact** — name claims are deduplicated, claim records are read within bounds, and the update staging sweep never removes Pico's own staged update file.
- **Rejected and resumed downloads behave** — a download the server rejects can resume correctly, open-ended range requests are handled, and a partial answer to a size check no longer truncates the file.
- **Download records cannot quarantine themselves** — record size caps no longer reject Pico's own records, addresses pass a stricter gate before a download starts, and connection state is read as one consistent snapshot.
- **Download retries and counters are honest** — redirect refusals are retried in the right class, the unseen-failed counter counts only failures you have not seen, a server's wait time is echoed plainly, and a stale download snapshot can no longer overwrite newer state.
- **Cookies and referers stay in bounds** — cookies for an IP address no longer leak to look-alike suffix hosts, and an https page no longer sends its full address as referer to an http download.
- **Shield scriptlets respect exclusions** — scriptlet rules honor excluded hosts and exception rules, and a cached stub list is never treated as a complete list.
- **Shield options and rules parse as written** — rule options are applied to the right rules, regex rules stay literal where they should, and one bad cosmetic selector no longer kills the whole set.
- **Lite exemptions stay current** — a stale Lite exemption no longer lingers across single-page-app navigation.
- **Local server denies more, safely** — backups and other browsers' profile stores are denied, hardlink aliases to credential files are recognized with their context and limits, and the file checked is the file opened even if it is swapped in between.
- **Logs and diagnostics keep secrets out** — log redaction leaks are closed, secret screening catches its bypasses, and log and diagnostics text cannot be injected with fake lines.
- **Session and state merge cleanly** — page titles cannot smuggle direction-changing characters into the session, merged state keeps its newest stamp, and migration markers and the migration log carry over correctly.
- **Modals hold focus and input** — keyboard chords and mouse clicks no longer leak through an open modal, the permission prompt traps and restores focus, Esc closes one layer at a time, and closing a modal never orphans focus.
- **Panels and lists keep your place** — panels take initial focus and give it back on close, download and list rows no longer lose focus when they refresh, and tab search answers the arrow keys.
- **Page focus keeps its keys** — shortcuts no longer leak while a page has focus, and F5 reload is forwarded correctly.
- **Small controls read and act right** — the send-to-phone Copy button no longer folds away, the site panel Clear button is not clipped, brand and close glyphs meet contrast, and focus rings are neither clipped nor doubled.
- **Screen-reader names are complete** — controls carry proper names, live regions do not repeat themselves, the maximize button announces Maximize or Restore correctly, and the SHA-256 copy control works from the keyboard.
- **Graphics choice survives path changes** — an explicit power-saving choice carries over when Pico's path changes, without registry churn, and the preference list stays capped.
- **Dead chrome and fallback recover** — a dead chrome surface escalates without stacking dialogs, software rendering fallback retries instead of giving up, and the spare tab pool no longer churns.

## What's different since 0.45.1

### Added

- **WinGet-ready managed mode** — when Pico is installed through WinGet, it still checks for updates but shows `winget upgrade --id iK4w4.Pico --exact` instead of replacing itself.
- **Install kind in diagnostics** — Copy diagnostics now names the install kind (`portable` or `managed`), never a path.

### Changed

- **Managed copies write nothing beside the exe** — data, log, profile and downloads live in the data home and Downloads, and anything legacy beside the exe is copied only, never removed.
- **README screenshots refreshed** — the README screenshots now show the current UI.

### Fixed

- **File-dialog dependency updated** — the file-dialog library is updated to its current release, which drops a flagged Linux-only D-Bus dependency from the lockfile.
- **Portable-era update records settle safely under WinGet** — no swap, rollback or previous-exe deletion beside a managed exe, and another copy's update record is left untouched.

## What's different since 0.45.0

### Changed

- **Rolled-back versions stay refused** — a version that failed to start and rolled back is now refused on every install path, manual check included, and the wording says so plainly instead of implying a manual reinstall choice.
- **Shortcut help completed** — F1 now lists the real chords it was missing (Ctrl+PageUp/Down, Alt/Ctrl+Enter, `/`, Esc), and site Shield/Lite toggles and badge counts carry proper screen-reader names.

### Fixed

- **Local server credential stores** — serving a broad folder no longer exposes other browsers' credential stores (`Login Data`, `Local State`, `logins.json`, `key4.db`, profile folders) or cloud credential files, download records are denied by their real parent folder, and opening a sensitive root shows a notice instead of serving its neighbours.
- **Auto-update journal safety** — the update journal is bound to the running version so a power cut before the swap settles safely, a corrupt journal preserves the rollback copy and refuses install, quarantine names never overwrite, install re-checks downgrade and blocked versions, and another copy's blocked-version memory is no longer stolen or lost.
- **Auto-update rollback timing** — quick open/close no longer counts as failed starts (attempts are spaced and a clean exit resets them), confirming a healthy start takes the update lock, and the rollback copy is deleted only after the journal is safely cleared.
- **Shield list sanity** — a stub list on first fetch is no longer cached as ready for 30 days; the mirror is tried instead and a good cache is preserved.
- **Shield rule law** — iframe URL-case masquerade closed, cosmetic parent-domain selectors and generichide/elemhide excludes honored including subdomain exceptions, `!#if` recursion capped, includes inside inactive branches no longer fetched, untyped exceptions except documents, `$all` blocks documents, and uppercase options parse.
- **Secret screening widened** — bare and path-embedded JWTs (including unsigned and comma-joined) and squashed names like `accesskey`, `sessionkey` and `passcode` are now screened from history, recents and logs.
- **Downloads resurrection and records** — deleted tasks stay deleted (record filenames must match their id exactly), mismatched records are quarantined, completed tasks keep no cookies, rejected addresses are stored redacted, and foreign tasks free scheduler slots.
- **Downloads bookkeeping** — the history writer can no longer exceed its own loader cap, promotion clears cookies, progress is gated on the write reaching disk, future tombstones are clamped, and planner stealing and per-task name claims are exact.
- **Dead chrome and tabs** — a dead chrome surface escalates instead of staying dead, closed tabs recreate on reload, closed-tab media is muted and stopped, the graveyard cap is enforced, and the spare pool no longer leaks a 31st tab.
- **GPU choice respected** — an explicit power-saving choice in Windows graphics settings is never overwritten (duplicate or unknown registry values included), software mode drops the force-GPU flags, and the WebView2 preflight truly fails open.
- **Session and state safety** — background open/close/reorder/title changes mark the session dirty with idle flush, a failed update install leaves downloads running, peer settings and lifetime stats survive merges between two windows, and the local-server root token stays out of logs.
- **Error bar and notices visible** — the error bar was clipped entirely below the chrome surface and shell notices showed only their top edge; both now claim their real height, simultaneous overlays claim the tallest height instead of clipping each other, and the update pill is priced at its real wrapped height.
- **Permission prompt buttons reachable** — long origins no longer push Allow/Block out of the card; the text clamps to four lines with the full origin on hover.
- **Navbar and focus** — the toolbar no longer overflows at narrow widths, the focus ring now actually paints on the address bar, menus and buttons instead of losing to resting shadows, and the scrollbar thumb is visible in every theme.
- **Keyboard word selection** — Alt+Shift+Arrow/Home/End no longer hijack word selection in chrome, page fields or the tab strip, and modifier keys no longer trigger tab-strip actions.
- **Address-bar answers** — cron `*/2` day semantics, negative Unix components rejected, large-number fractions kept, near-opaque and near-transparent alpha spelled exactly, and trailing-dot hosts navigate.

## What's different since 0.44.0

### Added

- **Auto-update** — Pico checks for a newer release at startup (at most once every 6 hours, toggle in F1 help, manual Check anytime) and shows the changelog before anything downloads; installing is always your click, the downloaded exe must match the SHA-256 published with the release or the update stops, restart swaps the exe with your session restored, a version that fails to start rolls back to the exe you had and is not auto-offered again, and your data folder is never touched.
- **High-performance GPU** — on laptops with two graphics chips Pico now asks Windows and the rendering engine for the discrete high-performance GPU instead of the integrated one, while keeping an explicit power-saving choice you made in Windows graphics settings; Copy diagnostics names the graphics preference state.
- **Address-bar answers, encoders and hashes** — Base64, Base32, Base58, hex, URL and HTML encoding both ways, SHA-256 of typed text, JSON format/minify, identifier case styles and URL slugs, all read locally so nothing is pasted into a converter website; Enter copies the answer.
- **Address-bar answers, numbers and time** — number bases, colors, Unix timestamps both ways, data rates, microseconds/nanoseconds, durations, dates, aspect ratios, contrast ratios, CSS lengths, coordinates, Roman numerals, text counts and password entropy by planned length only.
- **Address-bar answers, identifiers** — UUID, ULID, KSUID, XID, CUID, CUID2, Nano ID, TypeID, push ids, ObjectId and snowflake ids read with their embedded times, plus JWT claims with the signature plainly named unverified; secrets are never echoed back.
- **Address-bar answers, check digits** — ISBN, ISSN, IBAN, Luhn, VIN, ORCID and barcodes verified locally with the expected check digit named when one is wrong, and a pass never claimed as proof the number was assigned.
- **Address-bar answers, network and system** — IP blocks, CIDR, MAC addresses, ports, DNS record types, HTTP status codes and methods, media types, chmod modes, cron schedules, exit codes, Windows error codes, glob patterns, keyboard keys, semantic versions and version ranges, and DOIs.
- **Address-bar answers, HTTP headers in plain words** — CSP, Cache-Control, cookies, CORS, HSTS, Referrer-Policy, Permissions-Policy, cross-origin policies, X-Frame-Options, fetch metadata, Clear-Site-Data, Vary, ETags, integrity values, authentication challenges, authorization schemes, content encoding/disposition, client hints and the rest of the header family, read locally with pasted secrets never echoed.
- **Multi-word search** — address-bar suggestions, history, bookmarks, tab search and downloads now match every word you type across the title and address, in any order.
- **Keyboard shortcuts help** — F1 opens a grouped list of every shortcut plus a few address-bar tips, from the toolbar or from inside a page; Esc closes it.
- **Searchable shortcuts help** — the F1 list now filters as you type, by name or by keys (try `reader` or `Ctrl+Shift`), so one shortcut is easy to find in the full list.
- **Windows contrast themes** — with a contrast theme on, controls, tabs, panels, keyboard focus and pressed or selected states stay clearly outlined instead of blending into the background.
- **Copy diagnostics** — the F1 help footer's button copies a short support report (version, WebView2 runtime version and architecture, theme, Shield and Lite state including whether Shield's filter lists are actually protecting and how much each engine blocked this session, counts, window size and display scaling, and the recent log) to paste to @AskKawaBot; no page contents, no paths, and Pico sends nothing itself.
- **Copy clean link** — right-click a link or page carrying tracking parameters (or embedded credentials) and a clean-copy row appears beside the plain copy; it strips the trackers and credentials, including the newer ad and email click ids and the current campaign-tag spelling, and keeps everything the page needs, in order.
- **Search with the keyboard** — on the start, history and downloads pages, `/` jumps to the search box and Esc clears it; the start page footer now names F1 for the full shortcut list.
- **Bookmark sort** — the start page bookmarks can switch between newest first and A–Z, so a large collection is easy to scan by name.
- **Higher-contrast preference** — when the system asks for more contrast, Pico's faintest labels, placeholders and scrollbar lift to the stronger muted tone in every theme, instead of sitting at the lowest contrast the theme allows.
- **Touch-visible close buttons** — on a screen with no hover, tab close and the start page's remove buttons stay quietly visible instead of waiting for a hover that cannot happen.
- **Touch keyboards match the field** — on a touch screen, address and download-link fields ask for a Go key with no auto-capitalizing (link fields also get the URL keyboard), and every search box asks for a Search key, instead of one generic keyboard everywhere.
- **Touch taps answer at once** — tapping a button or field no longer waits to see whether a second tap means double-tap-to-zoom; panning and pinch zoom still work, and web pages keep their own gestures.
- **Right-to-left typing reads right** — the address bar, find bar and every search box now follow the direction of what you type, so a Persian or Arabic search starts at the right with its punctuation in place, while addresses and English stay left-to-right.
- **Download speed limit for slow lines** — the limit presets now start at 32 KB/s (then 64, 128 and 256), so a download can leave room for browsing even on a slow connection; before, the lowest choice was 512 KB/s.
- **Shortcuts a screen reader can announce** — the toolbar, address bar and find bar now expose their keyboard shortcuts to assistive technology, the same chords their tooltips already showed.
- **Duplicate tab from the keyboard** — Alt+Shift+D duplicates the active tab from the page or the toolbar, and the tab menu's Duplicate row now names the chord; before, duplicating meant right-clicking the tab.
- **International names are called out** — when a site's address uses characters from another alphabet (shown as `xn--…`), the site panel now says so and reminds you to check the spelling before signing in, since a look-alike name can be a different site.
- **Panels a screen reader can follow** — the site-information, downloads, send-to-phone and theme buttons now each announce that they open a panel and whether that panel is open.
- **Notice pill works from the keyboard** — the download and popup notice is now a real button you can Tab to and press with Enter or Space (so a blocked popup can be opened without the mouse), and screen readers hear the notice itself instead of a fixed label.
- **Tab key lands on the active tab** — tabbing into the tab strip now lands on the active tab and the next Tab moves on, instead of stepping through every open tab; arrow keys still move between tabs.
- **Suggestions a screen reader can follow** — the address bar now announces its suggestion list opening and which row the arrow keys landed on, instead of the list changing only on screen.
- **Download progress a screen reader can hear** — each download bar now reports its percent (named for its file) to assistive technology, and a download with no known total reads as indeterminate instead of a made-up number.
- **Search counts a screen reader can hear** — filtering bookmarks, history or downloads now announces how many items match once you pause typing, instead of changing only on screen.
- **How to report a problem** — the README's Troubleshooting section now walks through reproducing the fault, copying diagnostics from F1, and what to write beside the report, with a reminder to leave private details out of anything pasted or attached.
- **Mouse gestures in the help** — the F1 list now names the mouse moves Pico already had: middle-click a tab to close it, Ctrl+click or middle-click a link for a new tab, wheel over the tab strip to move through tabs, and double-click empty top-bar space to maximize or restore.
- **Missing runtime, explained** — the README's Troubleshooting section now covers the one failure that stops Pico before any page opens: where to get the WebView2 Runtime free from Microsoft, and which installer fits a PC with internet and which fits one without.
- **No-match states offer a way back** — when a bookmark, history or downloads search finds nothing, the empty panel now carries a Clear search button (downloads resets its status filter too), instead of leaving you to find and empty the box yourself.
- **Search that reads spelling variants** — bookmark, history, download, tab and shortcut-help search now match Persian and Arabic spellings of one word (either yeh or kaf, with or without vowel marks or a zero-width non-joiner, in any of the three digit sets), and Latin accents fold too, so `cafe` finds `Café`.
- **Update standing in diagnostics** — Copy diagnostics now also names whether background update checks are on, the update state, and how many install attempts are pending, with no version, address or hash in the report.

### Changed

- The start page stays light with a large bookmark collection: cards below the fold no longer cost layout and paint until you scroll to them, the same way history and downloads rows already behaved.
- The start, history and downloads pages no longer jump sideways when a search shrinks a long list and the scrollbar disappears; the centered column stays exactly where it was.
- Printing the start, history or downloads page now gives a clean sheet: dark text on paper white in every theme, no search boxes or buttons, and every row present instead of only the ones on screen.
- Shield's per-request party check no longer builds throwaway strings: the registrable domain is read straight out of the host name, so every request check does less allocation work with the same answers.
- Scrollbars on Pico's own pages now match in both directions: the horizontal bar is the same slim size as the vertical one, the thumb strengthens under the pointer and takes the accent while dragged, and the corner where the bars meet no longer shows a light square in dark themes.
- Pico's own pages now tell the engine which mode is chosen, so the parts it draws itself — native controls, scrollbar fallback, spellcheck underlines — match the light or dark theme instead of rendering light inside a dark one.
- Headings and empty-state lines on Pico's own pages now balance their line lengths instead of leaving one word stranded on the last line, and longer text wraps the same gentler way.
- Scrolling the tab strip, a panel or a list to its end now stops there instead of turning into a back, forward or refresh gesture.
- Panels and lists in the toolbar no longer jump sideways when filtering shrinks them past the point where the scrollbar disappears; the rows keep their width and the spacing stays even on both sides.

### Fixed

- Pico rendered on the integrated GPU on laptops with two graphics chips; it now asks for the discrete high-performance GPU (see Added).
- A served local page could read Pico's own download records (with their cookies), quarantined data copies and browser profile files through the local server; the sensitive-file deny list now covers them.
- A download redirect from a public address to a local or private address is refused, so a public link cannot bounce a download onto your own network.
- Two Pico windows saving at once could interleave when a save lock changed hands mid-wait; the waiter now restarts its clock for the new holder instead of proceeding unlocked.
- An old interrupted-save copy could resurrect history you had cleared; recovery now only promotes a copy at least as new as the last good save.
- Address-bar suggestions and per-site settings saves are several times faster with large history, bookmark and site lists.
- A crash or power cut at the wrong moment no longer loses your open tabs: session restore recovers the newest complete saved copy when the main session file is damaged or missing, and tabs you closed stay closed.
- The same protection now covers downloads: a damaged or missing download record recovers from the newest complete saved copy instead of vanishing, and a download you deleted stays deleted.
- A site can no longer read your clipboard silently: clipboard reading asks first and remembers your answer per site, and pasting into a page yourself never asks.
- Typing certain multibyte text after `uuid` or `typeid` in the address bar no longer crashes Pico; it stays a search.
- Download bytes are now truly flushed to disk on Windows before Pico records them as saved, so a power cut cannot leave a finished file with silent holes.
- Duplicating the Downloads or History tab focuses that page instead of opening a blank dead tab, and Reload on a failed tab retries it from the tab menu too.
- Close Other Tabs from a stale menu can no longer close every tab when the tab it named already closed.
- Opening a local file can no longer expose Pico's own data files or common credential files sitting in the same folder.
- The log and diagnostics report hide Pico's local-server token, session ids in paths, and bearer or cookie values.
- More secret-bearing link shapes stay out of history and bookmarks, including auth-code and session-key parameters and a bare token in the fragment.
- A failed session save is retried instead of silently dropping tab restore, and a migration that could not copy everything keeps the old folder instead of deleting the only copy.
- Permission prompts take keyboard focus on Block and Escape answers Block; pinned and muted tabs now have proper names for screen readers.
- Copy diagnostics now says whether Pico is rendering on the GPU or fell back to software rendering.
- An explicit power-saving graphics choice in Windows settings is now honored in the rendering process too, not just kept in the registry.
- Updating from two Pico windows at once can no longer destroy the rollback copy, and the staged update exe is hash-verified again at install time before any swap.
- Opening a local file inside a sensitive folder (keys, cloud or browser profile folders) no longer serves its neighbours through the local server.
- A download taken over by another Pico window now reloads the newest saved record first, so a finished or deleted download is never resurrected with stale details.
- Local-file tabs no longer restore as dead local-server addresses after a restart, and secret-bearing link paths stay out of history and session restore.
- A download redirect to a bare local hostname or an internal-only name is refused like other local-network redirects.
- A torn download claim file repairs itself instead of letting two windows own one download, and a save lock is never broken while its holder is still within the stale horizon.
- The F1 help and notice pill return keyboard focus where it was instead of dropping it, and the update dialog starts focus on Dismiss, not Install.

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
