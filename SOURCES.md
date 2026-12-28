# Filter list sources

Pico's Shield does not bundle any filter lists. On first run
it downloads the four lists below from their canonical
sources — the same distribution points uBlock Origin and
other ad-blockers fetch from — and caches them as plain text
in `%LOCALAPPDATA%\Pico\lists\`. Each list is independent:
it is cached the moment it validates, protection installs
from whatever valid lists are present (partial coverage
included), and missing lists keep retrying in the
background. If a list's canonical host is unreachable, the
mirror of the same list is tried next. The URL set is a
closed table in `src/core/lists.rs`, extended by one
directory rule: a list's own `!#include` sublists are
fetched as sibling files from the directory of the URL
that actually served the parent (the way uBlock Origin
resolves them) — nothing outside the table's directories
is ever requested. Every downloaded byte is validated
before the Shield compiles it; a failed download leaves
the standing cache untouched and is retried on a backoff
(60 s, 2 m, 5 m, then every 10 m), with the per-list
reason shown in the Shield status and in `pico.log`.

Cached lists refresh on their own declared cadence: each
list's `! Expires:` header (4/5/7 days across the set) is
honored per list, floored at one day (the Adblock Plus
mirror declares one hour; honoring that would re-download
megabytes hourly on a slow link). A stale list is
re-downloaded in the background at launch; each refreshed
list replaces its cache file atomically after validation,
and a failed refresh changes nothing for that list — the
standing copy keeps serving.

One list feature is only partly honored: uBlock Privacy's
`$removeparam` tracking-parameter stripping works for
plain parameter names (the request URL is rewritten before
it is sent); the `/regex/` form is not implemented, like
regex filter rules generally.

| File cached | Canonical source | Mirror (fallback) |
|---|---|---|
| `easylist.txt` | https://easylist.to/easylist/easylist.txt | https://easylist-downloads.adblockplus.org/easylist.txt |
| `easyprivacy.txt` | https://easylist.to/easylist/easyprivacy.txt | https://easylist-downloads.adblockplus.org/easyprivacy.txt |
| `ublock-filters.txt` | https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt | https://cdn.jsdelivr.net/gh/uBlockOrigin/uAssets@master/filters/filters.txt |
| `ublock-privacy.txt` | https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/privacy.txt | https://cdn.jsdelivr.net/gh/uBlockOrigin/uAssets@master/filters/privacy.txt |

The mirrors serve the same lists: EasyList/EasyPrivacy via
Adblock Plus's official distribution host
(`easylist-downloads.adblockplus.org`), and the uBlock
Origin lists via the jsDelivr CDN serving the same
`uBlockOrigin/uAssets` repository content
(`cdn.jsdelivr.net`). Both were verified live on
2026-12-21.

The lists remain the property of their authors and are
governed by their own licenses (EasyList and EasyPrivacy:
GPLv3 / CC BY-SA 3.0; the uBlock Origin lists: GPLv3). Pico
itself — the code in this repository — is MIT-licensed and
contains no list content; the Shield engine is an independent
implementation of the Adblock-Plus filter syntax.

Credits: the [EasyList](https://easylist.to/) project and
[uBlock Origin](https://github.com/gorhill/uBlock) by
Raymond Hill and contributors, whose lists make the Shield
possible.

## Downloader

The download rides on **WinHTTP**, the Windows OS HTTP stack
(via the already-used `windows-sys` crate) — no third-party
HTTP code and no new dependencies were added. HTTPS only,
at most 5 manually-followed redirects (https→https only),
per-file size caps enforced while streaming, no cookies
(its only headers are `User-Agent: Pico/<version>` and
WinHTTP's own `Accept-Encoding` for gzip/deflate). The session uses WinHTTP's automatic
proxy mode, which honors the user's Windows Settings
proxy and WPAD (falling back to the WinHTTP registry
proxy config if that will not open); TLS is SChannel's
defaults and gzip/deflate decompression is on, so the
lists arrive compressed. Timeouts are stall-based and
generous (resolve/connect/send 30 s, receive 60 s) so a
slow but alive connection still delivers multi-megabyte
lists.
