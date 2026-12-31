//! Pure core: no GUI deps, no clock of its own (timestamps are
//! injected by the caller as milliseconds since the Unix
//! epoch), no I/O beyond the one file this module owns.
//!
//! STORAGE CHOICE. A dedicated file, `nav.json`, in the
//! Pico home (`%LOCALAPPDATA%\Pico\`, resolved by
//! `core::state` exactly like `state.json`). NOT a field
//! inside `state.json`: that file is documented as < 4 KiB
//! and capped at 1 MiB, and 2,000 history entries do not
//! belong in it — a hand-grown or corrupt nav file must
//! never take the settings/theme/profile bookkeeping down
//! with it, and vice versa. The WRITE discipline is the
//! state machinery's, replicated exactly: serialize, write
//! to a per-process temp sibling, fsync, clear a read-only
//! destination, rename over it; a failed save removes its
//! temp so the loader can never promote it. Loads mirror
//! `core::state::load_from_checked`: a size cap checked
//! from metadata BEFORE reading, a missing file is
//! `Missing` (defaults), an unusable one is `Corrupt`
//! (defaults) — and,, a corrupt file is
//! quarantined to `nav.json.corrupt` at load (so the
//! session's first save cannot silently overwrite the
//! only copy), a complete save temp is promoted over a
//! missing/corrupt main file, parsing is per-entry
//! tolerant, and every save merges the on-disk store
//! under a lock (two running Picos must not erase each
//! other's records). Every loaded value passes through
//! [`NavStore::sanitized`] before use.
//!
//! RECORDING RULES (the privacy scope, pinned by tests):
//! a visit is recorded only for a real http/https URL
//! (localhost pages are http, so they ride the same
//! rule) or a `file://`
//! URL naming a local path. (Pico's own file-server
//! pages pass this module's predicate too — they are
//! http — but the shell never offers them for recording:
//! their port + root token are per-session,
//! so a stored entry would be a dead link.) `pico://` internal pages are
//! NEVER recorded — the check is explicit and runs first,
//! before the scheme rules — and neither is anything else
//! (`about:`, `data:`, credentialed URLs are refused too:
//! a userinfo URL's password must never land in a
//! persisted, searchable record). Re-visiting a URL
//! updates its entry in place: title (when the new one is
//! non-empty), `last_visited`, and `visits += 1` — never a
//! duplicate row.
//!
//! CAPS. History is capped at [`MAX_HISTORY`] entries; past the
//! cap the LOWEST-frecency entries are pruned, with entries
//! visited in the last 24 h protected while any older candidate
//! exists. Titles are capped at 512 chars and stripped of
//! control characters; URLs longer than [`MAX_NAV_URL_CHARS`]
//! are not recorded.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Schema version of the nav file (independent of the
/// state file's schema — the two files evolve separately).
/// History entries gained the per-visit
/// timestamp ring, the typed-visit count and the
/// unproven flag — all serde-defaulted, so a file
/// loads losslessly and a downgrade to a binary drops
/// only the new fields on its next save.
pub const NAV_SCHEMA_VERSION: u32 = 2;
/// Hard cap on remembered history entries.
pub const MAX_HISTORY: usize = 2000;
/// Hard cap on bookmarks.
pub const MAX_BOOKMARKS: usize = 1000;
/// Hard cap on a recorded URL's length, in chars.
pub const MAX_NAV_URL_CHARS: usize = 2048;
/// Hard cap on a recorded title's length, in chars.
pub const MAX_NAV_TITLE_CHARS: usize = 512;
/// Largest nav file we will even read. 2,000 entries at
/// the field caps above fit comfortably under this; a
/// bigger file is a hand-grown anomaly, not data.
pub const MAX_NAV_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub added_at: u64,
}

/// At the history cap the rings cost ~160 KB worst case.
pub const MAX_RECENT_VISITS: usize = 10;

/// One history entry: a visited URL, its latest known
/// title, when it was last visited (ms since the Unix
/// epoch), and how many times it has been visited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub last_visited: u64,
    pub visits: u32,
    /// The last ≤[`MAX_RECENT_VISITS`] visit timestamps (ms
    /// since the Unix epoch, oldest first) — the frecency
    /// sample.
    #[serde(default)]
    pub recent_visits: Vec<u64>,
    /// How many of this entry's visits were typed /
    /// picked from the address bar — the
    /// strongest ranking signal both reference browsers
    /// keep. Serde-defaulted (0 = never typed).
    #[serde(default)]
    pub typed_visits: u32,
    /// The hidden rule: every visit so far carried an
    /// HTTP error status, so the entry shows in history
    /// but is skipped by suggestions until a successful
    /// visit proves it. Serde-defaulted (false =
    /// proven).
    #[serde(default)]
    pub unproven: bool,
}

/// Which kind of record a suggestion came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SuggestionKind {
    Bookmark,
    History,
}

/// One address-bar suggestion row's data (the "go" row for
/// the raw typed input is the chrome's own — it is not
/// data and never appears here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub kind: SuggestionKind,
}

/// One deletion tombstone: the SHA-256 hex digest of
/// the canonical key of an entry the user deleted, and
/// when (ms since the Unix epoch). The digest, never
/// the key itself — a tombstone outlives the entry it
/// deletes, and storing the canonical key would keep a
/// deleted URL (path and query included) readable in
/// `nav.json` until the cap pruned it. The merge only
/// ever compares keys for equality, which the digest
/// preserves. Tombstones are what make a deletion
/// survive [`merge_nav_stores`]: the merge is a union,
/// so without them a second process holding the
/// pre-deletion snapshot resurrects every
/// cleared/removed entry on its next save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub key: String,
    pub at_ms: u64,
}

/// Hard cap on persisted tombstones; past it the
/// oldest (by `at_ms`) are pruned.
pub const MAX_TOMBSTONES: usize = 512;

/// One time-range history clear ("last hour", "last
/// day", …): history entries whose `last_visited`
/// falls in `[from_ms, to_ms]` were deleted at
/// `to_ms`. The record is what makes the deletion
/// survive a merge with a stale second window — the
/// union would otherwise resurrect every cleared
/// entry. It is deliberately NOT a set of per-entry
/// tombstones: tombstones are shared with bookmarks
/// (a tombstoned key drops the bookmark too) and
/// capped, so stamping one per cleared entry would
/// silently delete bookmarks for recently-visited
/// pages and, past the cap, advance the tombstone
/// floor over entries that were never cleared. A
/// range record touches history only, and an entry
/// re-visited after `to_ms` survives, as it should.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryClearRange {
    pub from_ms: u64,
    pub to_ms: u64,
}

/// Hard cap on persisted clear ranges; normalization
/// merges overlaps, so this only binds on crafted
/// files or years of range clears.
pub const MAX_HISTORY_CLEAR_RANGES: usize = 32;

/// Normalize clear ranges in place: drop empty
/// (`from_ms > to_ms`) and watermark-covered ranges,
/// sort, merge overlapping/adjacent, cap at
/// [`MAX_HISTORY_CLEAR_RANGES`] keeping the newest.
fn normalize_history_clear_ranges(ranges: &mut Vec<HistoryClearRange>, cleared_at: u64) {
    ranges.retain(|r| r.from_ms <= r.to_ms && r.to_ms > cleared_at);
    ranges.sort_by(|a, b| {
        a.from_ms
            .cmp(&b.from_ms)
            .then_with(|| a.to_ms.cmp(&b.to_ms))
    });
    let mut merged: Vec<HistoryClearRange> = Vec::with_capacity(ranges.len());
    for r in ranges.drain(..) {
        match merged.last_mut() {
            Some(last) if r.from_ms <= last.to_ms.saturating_add(1) => {
                last.to_ms = last.to_ms.max(r.to_ms);
            }
            _ => merged.push(r),
        }
    }
    if merged.len() > MAX_HISTORY_CLEAR_RANGES {
        merged.drain(..merged.len() - MAX_HISTORY_CLEAR_RANGES);
    }
    *ranges = merged;
}

/// Was a visit at `last_visited` deleted by one of
/// these range clears?
fn in_cleared_range(ranges: &[HistoryClearRange], last_visited: u64) -> bool {
    ranges
        .iter()
        .any(|r| r.from_ms <= last_visited && last_visited <= r.to_ms)
}

/// The whole store. `bookmarks` is kept most-recently-
/// added first; `history` most-recently-visited first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavStore {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    /// The clear-history watermark: a history entry survives a
    /// merge / sanitize only when it was visited AFTER this
    /// instant.
    #[serde(default)]
    pub history_cleared_at: u64,
    /// Per-entry deletion tombstones.
    /// Serde-defaulted, same as above.
    #[serde(default)]
    pub tombstones: Vec<Tombstone>,
    /// The largest `at_ms` of any tombstone ever pruned by the
    /// [`MAX_TOMBSTONES`] cap. The floor survives the prune:
    /// in [`merge_nav_stores`], an entry present in only ONE
    /// side whose newest activity is at or below the OTHER
    /// side's floor is treated as deleted and dropped.
    #[serde(default)]
    pub tombstone_floor_ms: u64,
    /// Time-range history clears (see
    /// [`HistoryClearRange`]). Serde-defaulted, so a
    /// store written before ranges existed loads with
    /// none, and an older Pico reading this file
    /// ignores the unknown field.
    #[serde(default)]
    pub history_cleared_ranges: Vec<HistoryClearRange>,
}

impl Default for NavStore {
    fn default() -> Self {
        Self {
            version: NAV_SCHEMA_VERSION,
            bookmarks: Vec::new(),
            history: Vec::new(),
            history_cleared_at: 0,
            tombstones: Vec::new(),
            tombstone_floor_ms: 0,
            history_cleared_ranges: Vec::new(),
        }
    }
}

/// The stored form of a tombstone key: the SHA-256 hex
/// digest of the canonical key.
fn tombstone_key_hash(canonical_key: &str) -> String {
    crate::core::sha256::sha256_hex(canonical_key.as_bytes())
}

/// Is this stored tombstone key already a digest (64
/// lowercase hex chars)? A canonical key never has
/// that shape — it carries a scheme or a path — so the
/// shape alone tells a current tombstone from a legacy
/// plaintext one.
fn is_tombstone_hash(stored: &str) -> bool {
    stored.len() == 64
        && stored
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Normalize one stored tombstone key to its digest: a
/// current digest passes through, a legacy plaintext
/// canonical key (written before tombstones hashed)
/// hashes in place, so an old file migrates on load
/// and its deletions keep suppressing their entries.
fn normalized_tombstone_key(stored: &str) -> String {
    if is_tombstone_hash(stored) {
        stored.to_string()
    } else {
        tombstone_key_hash(stored)
    }
}

/// Normalize a tombstone list in place: legacy
/// plaintext keys hash (see [`normalized_tombstone_key`]),
/// dedupe by key keeping the max `at_ms`, sort by
/// (`at_ms`, key) so two runs agree, and cap at
/// [`MAX_TOMBSTONES`] pruning the oldest by `at_ms`.
/// Returns the largest `at_ms` the cap pruned (0 when
/// nothing was pruned), so the caller can advance its
/// persisted `tombstone_floor_ms`: the pruned records
/// are gone, but the floor keeps their deletion horizon
/// enforceable in a later merge.
///
/// The work is bounded before it starts: a list longer
/// than a sane multiple of the cap truncates to its
/// last entries first (a well-formed list sorts
/// ascending, so the tail is the newest deletions —
/// the ones the cap keeps anyway), and dedupe runs
/// through a hash map, so a crafted file holding
/// hundreds of thousands of tombstones cannot hang
/// startup in a quadratic scan. For any list within
/// the bound the output is exact: same dedupe, same
/// order, same cap, same pruned floor.
fn prune_tombstones(tombstones: &mut Vec<Tombstone>) -> u64 {
    const PRUNE_INPUT_CAP: usize = MAX_TOMBSTONES * 8;
    if tombstones.len() > PRUNE_INPUT_CAP {
        let excess = tombstones.len() - PRUNE_INPUT_CAP;
        tombstones.drain(..excess);
    }
    let mut by_key: std::collections::HashMap<String, u64> =
        std::collections::HashMap::with_capacity(tombstones.len());
    for t in tombstones.drain(..) {
        let key = normalized_tombstone_key(&t.key);
        let slot = by_key.entry(key).or_insert(t.at_ms);
        *slot = (*slot).max(t.at_ms);
    }
    let mut deduped: Vec<Tombstone> = by_key
        .into_iter()
        .map(|(key, at_ms)| Tombstone { key, at_ms })
        .collect();
    deduped.sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then_with(|| a.key.cmp(&b.key)));
    let mut pruned_max = 0u64;
    if deduped.len() > MAX_TOMBSTONES {
        let excess = deduped.len() - MAX_TOMBSTONES;
        // Sorted ascending: the drained prefix's last
        // entry carries the largest pruned `at_ms`.
        pruned_max = deduped[excess - 1].at_ms;
        deduped.drain(..excess);
    }
    *tombstones = deduped;
    pruned_max
}

/// Clamp every deletion stamp to `now_ms`: tombstone
/// `at_ms`, the tombstone floor, the clear-history
/// watermark, and range clears. Entry stamps already
/// clamp in [`NavStore::sanitized`]; a deletion stamp
/// left in the future would outrank every real entry
/// stamp forever (a re-visit at `now` is still `<=` a
/// future tombstone), so deletions from a rolled-back
/// clock or a crafted file must not reach past now. A
/// range that starts in the future deletes nothing yet
/// and is dropped whole; a range spanning now clamps
/// its end to now.
fn clamp_deletion_stamps(store: &mut NavStore, now_ms: u64) {
    store.history_cleared_at = store.history_cleared_at.min(now_ms);
    store.tombstone_floor_ms = store.tombstone_floor_ms.min(now_ms);
    for t in &mut store.tombstones {
        t.at_ms = t.at_ms.min(now_ms);
    }
    store.history_cleared_ranges.retain(|r| r.from_ms <= now_ms);
    for r in &mut store.history_cleared_ranges {
        r.to_ms = r.to_ms.min(now_ms);
    }
}

/// Bound the SERIALIZED size to [`MAX_NAV_BYTES`], the
/// loader's own cap: at the entry caps with max-length
/// URLs/titles (JSON escaping inflates them further) the
/// writer could otherwise produce a file its own loader
/// refuses as oversized and quarantines. Trimming order
/// is the priority order: oldest history first (the list
/// is newest-first, so the tail goes), and bookmarks —
/// the records the user chose to keep — only when history
/// is exhausted and bookmarks alone still overflow, also
/// oldest first. Runs at the end of `sanitized`, the one
/// choke point every save passes through (merge output
/// included), so the invariant holds for every writer
/// path that sanitizes.
fn enforce_serialized_cap(store: &mut NavStore) {
    let serialized_len = |s: &NavStore| serde_json::to_string(s).map_or(0, |t| t.len());
    let total = serialized_len(store);
    if total as u64 <= MAX_NAV_BYTES {
        return;
    }
    let mut excess = total - MAX_NAV_BYTES as usize;
    // Estimate each tail entry's serialized size (+1 for
    // its separator comma) and drop enough of them in one
    // pass; the verify loop below closes any estimate gap.
    let mut drop_history = 0usize;
    while excess > 0 && drop_history < store.history.len() {
        let entry = &store.history[store.history.len() - 1 - drop_history];
        excess = excess.saturating_sub(serde_json::to_string(entry).map_or(0, |t| t.len() + 1));
        drop_history += 1;
    }
    let keep = store.history.len() - drop_history;
    store.history.truncate(keep);
    let mut drop_bookmarks = 0usize;
    while excess > 0 && drop_bookmarks < store.bookmarks.len() {
        let entry = &store.bookmarks[store.bookmarks.len() - 1 - drop_bookmarks];
        excess = excess.saturating_sub(serde_json::to_string(entry).map_or(0, |t| t.len() + 1));
        drop_bookmarks += 1;
    }
    let keep = store.bookmarks.len() - drop_bookmarks;
    store.bookmarks.truncate(keep);
    // Exact guarantee, whatever the estimate missed
    // (separator accounting at list boundaries).
    while serialized_len(store) as u64 > MAX_NAV_BYTES {
        if store.history.pop().is_none() && store.bookmarks.pop().is_none() {
            break;
        }
    }
}

/// Writer-side bookmark count cap: a store that loaded
/// over-cap (sanitized keeps it whole) or merged over-cap
/// is truncated to [`MAX_BOOKMARKS`] newest before it is
/// written, so the persisted store never exceeds the cap
/// the toggle/import paths enforce. `sanitized` has
/// already sorted newest-first.
fn cap_written_bookmarks(store: &mut NavStore) {
    store.bookmarks.truncate(MAX_BOOKMARKS);
}

/// The host a URL belongs to, for fallback titles and
/// display: the web origin's host, `localhost`-style
/// hosts included; for a `file://` URL the file name.
pub fn host_of(url: &str) -> String {
    if let Some((_, host, _)) = crate::core::addr::web_origin(url) {
        return host;
    }
    if url.starts_with("file://") {
        if let Some(path) = crate::core::addr::file_url_to_path(url) {
            if let Some(name) = path.file_name() {
                return name.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

/// The title to store when a page reported none (or an
/// empty one): its host, or the URL itself when even that
/// fails (a bounded, control-free string by the time the
/// recordability gate has passed).
pub fn fallback_title(url: &str) -> String {
    let host = host_of(url);
    if host.is_empty() {
        url.chars().take(MAX_NAV_TITLE_CHARS).collect()
    } else {
        host
    }
}

fn clean_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAV_TITLE_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The canonical identity of a recorded URL. The key lowercases
/// scheme+host (via `web_origin`, which also fills the default
/// port — dropped here), drops the default port and one
/// trailing host dot, and drops the fragment; path and query
/// stay byte-exact (they are case-sensitive data). The STORED
/// string is untouched — the first-seen spelling is what the UI
/// shows and opens; the key only decides sameness. Non-web URLs
/// (file://) key on the string minus its fragment.
pub fn canonical_nav_key(url: &str) -> String {
    if let Some((scheme, host, port)) = crate::core::addr::web_origin(url) {
        let host = host.strip_suffix('.').unwrap_or(&host).to_string();
        let default = if scheme == "http" { 80 } else { 443 };
        let mut key = if host.contains(':') {
            format!("{scheme}://[{host}]")
        } else {
            format!("{scheme}://{host}")
        };
        if port != default {
            key.push(':');
            key.push_str(&port.to_string());
        }
        // Path + query from the original spelling,
        // fragment dropped.
        if let Some((_, rest)) = url.split_once("://") {
            let end = rest
                .find(|c| ['/', '?', '#'].contains(&c))
                .unwrap_or(rest.len());
            let tail = &rest[end..];
            let tail = tail.split('#').next().unwrap_or(tail);
            // An empty path tail normalizes to "/" —
            // `https://example.com` and
            // `https://example.com/` are one page and now
            // share one key (a query-only tail gets the "/"
            // in front of its `?` for the same reason).
            if tail.is_empty() {
                key.push('/');
            } else if let Some(query) = tail.strip_prefix('?') {
                key.push_str("/?");
                key.push_str(query);
            } else {
                key.push_str(tail);
            }
        }
        return key;
    }
    url.split('#').next().unwrap_or(url).to_string()
}

/// Is this URL one of Pico's internal pages in wry's folded spelling,
/// tolerant of the case/port/ trailing-dot variation WebView2 can hand us?
/// This check is deliberately LOCAL to the nav store — the shared fold
/// feeds navigation gates whose exact-spelling discipline is a security
/// property and must not change.
fn is_folded_internal(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://pico.")
        .or_else(|| lower.strip_prefix("http://pico."));
    let Some(rest) = rest else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    matches!(host, "start" | "downloads" | "history")
}

/// May this URL be recorded (history) or bookmarked at
/// all? The recording rules from the module header, as one
/// pure predicate — the single gate every write path and
/// the sanitizer run.
pub fn is_recordable_url(url: &str) -> bool {
    // NEVER internal pages — first, explicitly, so no
    // future scheme rule can accidentally admit them.
    // Both spellings: the canonical pico:// form and
    // wry's folded https://pico.* form.
    let folded = crate::core::addr::normalize_pico_url(url);
    if folded.starts_with("pico://") || is_folded_internal(url) {
        return false;
    }
    if url.is_empty() || url.chars().count() > MAX_NAV_URL_CHARS {
        return false;
    }
    if url
        .chars()
        .any(|c: char| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    // Credentialed URLs are never recorded: the userinfo
    // (a password, classically) must not persist.
    if crate::core::ipc::url_has_userinfo(url) {
        return false;
    }
    // Secret-bearing URLs are never recorded either: a query
    // or fragment carrying a true secret value
    // (core::tabcmd::has_persisted_secret, query AND fragment)
    // must not persist in history or bookmarks. Because this
    // gate is the single predicate every write path and the
    // sanitizer run, entries persisted before this rule that
    // carry a TRUE secret are dropped on load by `sanitized`
    // (history and bookmarks alike), benign entries survive,
    // and suggestions / history search can never surface a
    // true-secret entry.
    if crate::core::tabcmd::has_persisted_secret(url) {
        return false;
    }
    if crate::core::addr::web_origin(url).is_some() {
        return true;
    }
    // A file:// URL naming a local path (file_url_to_path
    // refuses remote authorities and UNC shapes).
    if url.to_ascii_lowercase().starts_with("file://") {
        return crate::core::addr::file_url_to_path(url).is_some();
    }
    false
}

/// Does a completed navigation's verdict mean a real
/// page was DISPLAYED at its URL? The verdict
/// is the navigation's own `NavigationCompleted` args:
/// `success` (IsSuccess) and `http_status` (the HTTP
/// status the navigation received, 0 when no response
/// arrived — both read from the SAME navigation's args
/// by the shell's raw registration).
///
/// A navigation counts as a visit when it succeeded,
/// OR when it received any HTTP response at all: an
/// HTTP error page (404/500) is a real page the user
/// saw — WebView2 reports it with IsSuccess=FALSE
/// (Microsoft Learn, CoreWebView2NavigationCompleted-
/// EventArgs), and browsers record it. A failure with
/// NO response (status 0 — DNS failure, refused,
/// reset, timeout, cert error) displayed the browser's
/// own error page, not a page at the URL: not a visit.
///
/// This replaces the gate, which compared the
/// committed URL against the tab's "last failed source" — a
/// mark written by a SEPARATE event stream, keyed by the core's
/// LIVE Source property read at dispatch time (the completed
/// args carry no URL). When a new navigation started before the
/// previous page finished loading — the normal pattern on a
/// slow connection, where a page is clickable seconds before
/// NavigationCompleted fires — the aborted navigation's failure
/// verdict was stamped with the NEW page's URL (Source advances
/// before ContentLoading), and the new page's own record was
/// then refused. First navigations in a fresh tab survived
/// (empty mark); later ones were refused whenever a matching
/// mark existed. Per-tab session history never consults this:
/// Back must keep working to and from error pages.
pub fn verdict_records_visit(success: bool, http_status: i32) -> bool {
    success || http_status != 0
}

/// A navigation has committed (its page is displayed), but its
/// completion verdict has not been processed yet. The commit STASHES
/// the URL here instead of recording at once; the verdict decides it
/// via [`PendingVisit::note_verdict`].
///
/// Candidates and verdicts are now paired by the navigation's
/// own id (`nav_id`, supplied by the shell): a verdict finds
/// ITS candidate by id, wherever it sits in the queue, so
/// interleaved commits can never stamp one navigation's verdict
/// onto another's URL. A verdict for an id that is not queued
/// (already flushed or evicted) decides NOTHING
/// ([`VerdictOutcome::NoMatch`]). A candidate still pending
/// when the tab goes away is flushed as a record by
/// [`PendingVisit::flush_all`] — it committed and displayed.
#[derive(Debug, Default, Clone)]
pub struct PendingVisit {
    queue: Vec<(u64, String, bool)>,
    /// Nav ids whose verdict is KNOWN to have failed (a
    /// transport failure proved no page was displayed). A
    /// candidate is normally removed by its own verdict, but a
    /// verdict can also arrive for an id whose candidate was
    /// already flushed/evicted in a race; the flush paths
    /// consult this set so a known-failed candidate is never
    /// recorded after the fact. Bounded like the queue.
    failed_verdicts: Vec<u64>,
}

/// One flushed candidate, ready to record:
/// the URL and whether its navigation was typed /
/// picked from the address bar (the typed signal, stashed
/// at candidate time because the verdict and the flush
/// paths run long after the address bar was submitted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRecord {
    pub url: String,
    pub typed: bool,
}

/// How many candidates one tab may hold undecided.
/// Verdicts normally land within one navigation of
/// their commit, so 8 is generous headroom; past it the
/// oldest candidate is evicted for recording (see
/// [`PendingVisit::note_candidate`]).
pub const MAX_PENDING_VISITS: usize = 8;

/// What one verdict did to its candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictOutcome {
    /// The verdict proves a page was displayed: record
    /// this URL. The verdict's own `success` /
    /// `http_status` ride along so the
    /// record path can apply the hidden rule — an
    /// all-error entry stays out of suggestions until a
    /// successful visit proves it.
    Record {
        url: String,
        typed: bool,
        success: bool,
        http_status: i32,
    },
    /// The verdict proves NO page was displayed (a
    /// transport failure): drop this URL.
    Drop(String),
    /// No candidate carries the verdict's nav id — it
    /// was already flushed or evicted, and this verdict
    /// must decide nothing.
    NoMatch,
}

impl PendingVisit {
    pub fn new() -> Self {
        Self {
            queue: Vec::new(),
            failed_verdicts: Vec::new(),
        }
    }

    /// A repeat `nav_id` replaces its URL in place (same queue
    /// position). When the queue exceeds
    /// [`MAX_PENDING_VISITS`], the OLDEST candidate is evicted
    /// and returned for immediate recording (the lost-verdict
    /// doctrine); otherwise `None`.
    pub fn note_candidate(&mut self, nav_id: u64, url: &str, typed: bool) -> Option<PendingRecord> {
        if let Some(slot) = self.queue.iter_mut().find(|(id, _, _)| *id == nav_id) {
            slot.1 = url.to_string();
            slot.2 = typed;
            return None;
        }
        self.queue.push((nav_id, url.to_string(), typed));
        // Evict oldest-first until a RECORDABLE candidate
        // is found: a candidate whose failed verdict is
        // already remembered must not be recorded by the
        // overflow path (`flush_all` already checks this).
        while self.queue.len() > MAX_PENDING_VISITS {
            let (id, url, typed) = self.queue.remove(0);
            if self.failed_verdicts.contains(&id) {
                continue;
            }
            return Some(PendingRecord { url, typed });
        }
        None
    }

    /// The completion verdict for navigation `nav_id`
    /// arrived: find that candidate BY ID (never by
    /// position), remove it, and apply
    /// [`verdict_records_visit`] to it. An absent id is
    /// [`VerdictOutcome::NoMatch`].
    pub fn note_verdict(&mut self, nav_id: u64, success: bool, http_status: i32) -> VerdictOutcome {
        let Some(pos) = self.queue.iter().position(|(id, _, _)| *id == nav_id) else {
            // Even with no candidate queued, a failed verdict
            // is remembered — a flush that re-queues or still
            // holds this navigation must not record a visit
            // the verdict system rejected.
            if !verdict_records_visit(success, http_status)
                && !self.failed_verdicts.contains(&nav_id)
            {
                self.failed_verdicts.push(nav_id);
                if self.failed_verdicts.len() > MAX_PENDING_VISITS * 4 {
                    self.failed_verdicts.remove(0);
                }
            }
            return VerdictOutcome::NoMatch;
        };
        let (_, url, typed) = self.queue.remove(pos);
        if !verdict_records_visit(success, http_status) {
            // Remember the failure so a later flush of a
            // re-queued candidate for this id (or a flush
            // racing this verdict) cannot record it.
            if !self.failed_verdicts.contains(&nav_id) {
                self.failed_verdicts.push(nav_id);
                if self.failed_verdicts.len() > MAX_PENDING_VISITS * 4 {
                    self.failed_verdicts.remove(0);
                }
            }
        }
        if verdict_records_visit(success, http_status) {
            VerdictOutcome::Record {
                url,
                typed,
                success,
                http_status,
            }
        } else {
            VerdictOutcome::Drop(url)
        }
    }

    /// Flush without verdicts (the tab is closing, the
    /// app is closing): every pending candidate
    /// committed and displayed, so all of them record,
    /// in FIFO (commit) order.
    pub fn flush_all(&mut self) -> Vec<PendingRecord> {
        // A candidate whose verdict is already known-failed is
        // dropped, never flushed into history. Candidates with
        // NO verdict still flush (the lost-verdict doctrine
        // above, incl. shutdown).
        let failed = std::mem::take(&mut self.failed_verdicts);
        self.queue
            .drain(..)
            .filter(|(id, _, _)| !failed.contains(id))
            .map(|(_, url, typed)| PendingRecord { url, typed })
            .collect()
    }
}

/// Case-insensitive match of an ALREADY-LOWERCASED query
/// (`q`, produced once per search by the caller) against a
/// record's title, URL, and host. Every whitespace-separated
/// term must appear somewhere across the three fields, so
/// "pico github" finds a page whose title says one word and
/// whose host says the other, in either order; a single term
/// is the plain substring match it always was. An empty (or
/// all-whitespace) query matches everything (the dropdown's
/// "just focused" shape and the history page's unfiltered
/// list both rely on it).
///
/// The query lowercase is now hoisted to the two call sites
/// (computed once per search, not once per entry); the three
/// disjuncts below are the original expressions verbatim
/// (`str::to_lowercase` is kept rather than a hand-rolled
/// lowering: it alone applies the Greek final-sigma context
/// rule). An allocation-free ASCII byte scan was tried and
/// REVERTED on measurement: it replaced memchr-backed
/// `str::contains` with a naive window scan and made miss-heavy
/// searches slower. Equivalence is pinned by the differential
/// tests in `tests/perf_equiv.rs`.
// The query paths below run through the
// scratch matcher (`matches_scratch`); this original
// per-entry form is retained as the reference the
// scratch's differential test pins against.
#[allow(dead_code)]
fn matches_query(q: &str, title: &str, url: &str) -> bool {
    let title_l = title.to_lowercase();
    let url_l = url.to_lowercase();
    let host = host_of(url);
    q.split_whitespace()
        .all(|term| title_l.contains(term) || url_l.contains(term) || host.contains(term))
}

/// The scratch lives only for the duration of one
/// `search_history` / `suggestions` call, so there is no cached
/// copy to invalidate when an entry mutates.
struct QueryScratch {
    title_l: String,
    url_l: String,
    host: String,
}

fn query_scratch(title: &str, url: &str) -> QueryScratch {
    let mut scratch = QueryScratch {
        title_l: String::new(),
        url_l: String::new(),
        host: String::new(),
    };
    scratch.fill(title, url);
    scratch
}

impl QueryScratch {
    /// Refill for the next entry, reusing the buffers:
    /// at the store caps a keystroke scans 3000 entries,
    /// and fresh lowercase allocations per entry were
    /// most of the scan's cost.
    fn fill(&mut self, title: &str, url: &str) {
        fill_lower(&mut self.title_l, title);
        self.fill_url(url);
    }

    /// The URL half of [`QueryScratch::fill`], split out so
    /// the matcher below can skip it: at the caps the
    /// keystroke scan lowercases 3,000 URLs, and a query
    /// whose terms all land in the title never reads them.
    fn fill_url(&mut self, url: &str) {
        fill_lower(&mut self.url_l, url);
        // For an ASCII http(s) URL with a plain host,
        // the host is an ASCII-lowercased substring of
        // the URL, so `host.contains(term)` can never
        // match anything `url_l.contains(term)` missed
        // — computing it (the scan's biggest cost) is
        // redundant. IPv6 hosts are canonicalized, file
        // URLs name the file, and non-ASCII hosts fold
        // differently, so those keep the real host.
        if host_is_url_substring(url) {
            self.host.clear();
        } else {
            self.host = host_of(url);
        }
    }
}

fn fill_lower(buf: &mut String, text: &str) {
    buf.clear();
    if text.is_ascii() {
        // `to_lowercase` on ASCII is ASCII lowercase.
        buf.push_str(text);
        buf.make_ascii_lowercase();
    } else {
        // Full Unicode folding exactly as `to_lowercase`
        // does it — context-sensitive (Greek final
        // sigma), so per-char folding would diverge.
        buf.push_str(&text.to_lowercase());
    }
}

fn host_is_url_substring(url: &str) -> bool {
    if !url.is_ascii() {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    !host_port.starts_with('[')
}

/// Test-only form: the differential test pins the
/// scratch against `matches_query` through this.
#[cfg(test)]
fn matches_scratch(q: &str, s: &QueryScratch) -> bool {
    q.split_whitespace()
        .all(|term| s.title_l.contains(term) || s.url_l.contains(term) || s.host.contains(term))
}

fn matches_terms(terms: &[&str], s: &QueryScratch) -> bool {
    terms
        .iter()
        .all(|term| s.title_l.contains(term) || s.url_l.contains(term) || s.host.contains(term))
}

/// `matches_terms` over one entry, filling the scratch
/// lazily: the title is lowercased first, and the URL/host
/// half is filled only when some term missed the title
/// (the only case the URL fields can change the verdict).
/// An empty term list matches without touching either
/// field. The verdict is exactly `matches_terms` after a
/// full `fill` — pinned by the differential test below.
fn matches_entry(terms: &[&str], scratch: &mut QueryScratch, title: &str, url: &str) -> bool {
    if terms.is_empty() {
        return true;
    }
    fill_lower(&mut scratch.title_l, title);
    // Terms the title missed are the only ones the URL
    // fields can still satisfy; checking just those
    // avoids re-scanning the title in `matches_terms`.
    // (More than eight terms — a pasted sentence, not a
    // keystroke — takes the plain path.)
    if terms.len() > 8 {
        if terms.iter().all(|term| scratch.title_l.contains(term)) {
            return true;
        }
        scratch.fill_url(url);
        return matches_terms(terms, scratch);
    }
    let mut missed: [&str; 8] = [""; 8];
    let mut missed_len = 0usize;
    for term in terms {
        if !scratch.title_l.contains(term) {
            missed[missed_len] = term;
            missed_len += 1;
        }
    }
    if missed_len == 0 {
        return true;
    }
    scratch.fill_url(url);
    missed[..missed_len]
        .iter()
        .all(|term| scratch.url_l.contains(term) || scratch.host.contains(term))
}

/// ```text
/// age <= 4 days  -> 100
/// age <= 14 days ->  70
/// age <= 31 days ->  50
/// age <= 90 days ->  30
/// older          ->  10
/// ```
fn bucket_weight(age_ms: u64) -> u64 {
    const DAY: u64 = 24 * 3_600_000;
    if age_ms <= 4 * DAY {
        100
    } else if age_ms <= 14 * DAY {
        70
    } else if age_ms <= 31 * DAY {
        50
    } else if age_ms <= 90 * DAY {
        30
    } else {
        10
    }
}

/// Push one visit timestamp onto an entry's ring,
/// keeping the newest [`MAX_RECENT_VISITS`] (oldest
/// first order is maintained by construction: callers
/// record in time order, and the sanitizer re-sorts).
fn ring_push(ring: &mut Vec<u64>, at_ms: u64) {
    ring.push(at_ms);
    if ring.len() > MAX_RECENT_VISITS {
        ring.drain(..ring.len() - MAX_RECENT_VISITS);
    }
}

/// Merge two rings (sanitize dedupe / two-process
/// merge): the union of both samples, sorted, deduped,
/// newest [`MAX_RECENT_VISITS`] kept.
fn ring_merged(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = a.iter().chain(b.iter()).copied().collect();
    out.sort_unstable();
    out.dedup();
    if out.len() > MAX_RECENT_VISITS {
        out.drain(..out.len() - MAX_RECENT_VISITS);
    }
    out
}

/// Did a verdict's visit carry an HTTP error status
///? A successful navigation is never an
/// Error visit; an unsuccessful one with a 4xx/5xx
/// status is — it displayed the server's error page,
/// not a page the user can rely on being suggestible.
fn verdict_is_error_visit(success: bool, http_status: i32) -> bool {
    !success && (400..=599).contains(&http_status)
}

/// ```text
/// points   = Σ bucket_weight(age of sampled visit)
/// score    = ceil(visits * points / sampled) + typed_visits * 100
/// ```
///
/// The typed term is a flat bonus (the reference model
/// weights a typed visit ×20 a link visit; the count of typed
/// visits is what Pico stores, so the bonus is per typed visit
/// at the base weight). Ordering ties break on `last_visited`
/// (newer first), then URL ascending — the full ordering is
/// total, so two runs over the same store always agree (pinned
/// by test).
pub fn frecency_score(entry: &HistoryEntry, now_ms: u64) -> u64 {
    let (points, sampled) = if entry.recent_visits.is_empty() {
        (
            bucket_weight(now_ms.saturating_sub(entry.last_visited)),
            1u64,
        )
    } else {
        let pts: u64 = entry
            .recent_visits
            .iter()
            .map(|&ts| bucket_weight(now_ms.saturating_sub(ts)))
            .sum();
        (pts, entry.recent_visits.len() as u64)
    };
    let base = u64::from(entry.visits)
        .saturating_mul(points)
        .div_ceil(sampled.max(1));
    base.saturating_add(u64::from(entry.typed_visits).saturating_mul(100))
}

/// What a bookmark toggle actually did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkOutcome {
    Added,
    Removed,
    /// Refused: the bookmark library is at its cap.
    RefusedCap,
    /// Refused: the URL may not be recorded at all.
    Unrecordable,
}

impl NavStore {
    /// Sanitize a store that came from disk (or anywhere
    /// untrusted): drop unrecordable URLs, clean titles, fill
    /// empty titles with the fallback, dedupe by canonical key
    /// (bookmarks keep the first/newest; history merges
    /// duplicates by summing visits and taking the latest
    /// visit/title), re-sort both lists newest-first, and
    /// enforce both caps.
    pub fn sanitized(mut self, now_ms: u64) -> Self {
        self.version = NAV_SCHEMA_VERSION;
        // Deletion stamps clamp to now, exactly like entry
        // stamps below: a future tombstone / watermark /
        // floor (clock rollback, crafted file) would
        // otherwise suppress every re-visit and re-bookmark
        // until that future instant arrives.
        clamp_deletion_stamps(&mut self, now_ms);
        // A loaded store self-cleans against its own
        // deletion record — the same survival filters
        // `merge_nav_stores` applies (see there for the
        // rules and the same-millisecond caveat).
        // Tombstones are normalized first so the
        // lookups below see one entry per key at its
        // max `at_ms`.
        let pruned_floor = prune_tombstones(&mut self.tombstones);
        self.tombstone_floor_ms = self.tombstone_floor_ms.max(pruned_floor);
        normalize_history_clear_ranges(&mut self.history_cleared_ranges, self.history_cleared_at);
        let tombstone_at: std::collections::HashMap<&str, u64> = self
            .tombstones
            .iter()
            .map(|t| (t.key.as_str(), t.at_ms))
            .collect();
        // Pinned by the differential tests in
        // `tests/perf_equiv.rs`.
        let mut bookmarks: Vec<Bookmark> = Vec::new();
        let mut bookmark_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for mut b in self.bookmarks {
            if !is_recordable_url(&b.url) {
                continue;
            }
            let key = canonical_nav_key(&b.url);
            // Hashing every key when no tombstone exists
            // was pure waste at the caps; skip it.
            if let Some(&at) = (!tombstone_at.is_empty())
                .then(|| tombstone_at.get(tombstone_key_hash(&key).as_str()))
                .flatten()
            {
                if b.added_at.min(now_ms) <= at {
                    continue;
                }
            }
            if !bookmark_keys.insert(key) {
                continue;
            }
            b.title = clean_title(&b.title);
            if b.title.is_empty() {
                b.title = fallback_title(&b.url);
            }
            b.added_at = b.added_at.min(now_ms);
            bookmarks.push(b);
        }
        bookmarks.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.url.cmp(&b.url)));
        // No bookmark-count truncate here: an over-cap file
        // loads whole (the cap refuses NEW bookmarks, it
        // never prunes existing ones). The count cap binds
        // on the WRITE side instead — merge output and the
        // save path truncate to MAX_BOOKMARKS — and the
        // serialized byte cap below binds everywhere.
        self.bookmarks = bookmarks;

        let mut history: Vec<HistoryEntry> = Vec::new();
        let mut history_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for mut e in self.history {
            if !is_recordable_url(&e.url) {
                continue;
            }
            e.title = clean_title(&e.title);
            if e.title.is_empty() {
                e.title = fallback_title(&e.url);
            }
            if e.visits == 0 {
                e.visits = 1;
            }
            e.last_visited = e.last_visited.min(now_ms);
            for ts in &mut e.recent_visits {
                *ts = (*ts).min(now_ms);
            }
            e.recent_visits.sort_unstable();
            if e.recent_visits.len() > MAX_RECENT_VISITS {
                e.recent_visits
                    .drain(..e.recent_visits.len() - MAX_RECENT_VISITS);
            }
            // A history entry survives
            // only when visited after the clear watermark,
            // outside every range clear, AND after its
            // tombstone (when one exists).
            if e.last_visited <= self.history_cleared_at {
                continue;
            }
            if in_cleared_range(&self.history_cleared_ranges, e.last_visited) {
                continue;
            }
            let key = canonical_nav_key(&e.url);
            if let Some(&at) = (!tombstone_at.is_empty())
                .then(|| tombstone_at.get(tombstone_key_hash(&key).as_str()))
                .flatten()
            {
                if e.last_visited <= at {
                    continue;
                }
            }
            if let Some(&idx) = history_index.get(&key) {
                let existing = &mut history[idx];
                existing.visits = existing.visits.saturating_add(e.visits);
                existing.typed_visits = existing.typed_visits.saturating_add(e.typed_visits);
                existing.unproven = existing.unproven && e.unproven;
                existing.recent_visits = ring_merged(&existing.recent_visits, &e.recent_visits);
                if e.last_visited >= existing.last_visited {
                    existing.last_visited = e.last_visited;
                    existing.title = e.title;
                }
                continue;
            }
            history_index.insert(key, history.len());
            history.push(e);
        }
        history.sort_by(|a, b| {
            b.last_visited
                .cmp(&a.last_visited)
                .then_with(|| a.url.cmp(&b.url))
        });
        self.history = history;
        self.prune_history(now_ms);
        enforce_serialized_cap(&mut self);
        self
    }

    /// Ties break oldest-visited first, then URL descending, so
    /// the victim set is a total, deterministic function of the
    /// store and `now_ms`. A bookmarked page's HISTORY entry
    /// may prune — the bookmark itself is a separate record and
    /// always survives.
    fn prune_history(&mut self, now_ms: u64) {
        if self.history.len() <= MAX_HISTORY {
            return;
        }
        const PROTECT_MS: u64 = 24 * 3_600_000;
        let excess = self.history.len() - MAX_HISTORY;
        // Victim priority: unprotected before protected,
        // then lowest frecency, then oldest visit, then
        // URL descending (a total order over distinct
        // entries).
        let mut order: Vec<usize> = (0..self.history.len()).collect();
        order.sort_by(|&a, &b| {
            let (ea, eb) = (&self.history[a], &self.history[b]);
            let pa = now_ms.saturating_sub(ea.last_visited) <= PROTECT_MS;
            let pb = now_ms.saturating_sub(eb.last_visited) <= PROTECT_MS;
            pa.cmp(&pb)
                .then_with(|| frecency_score(ea, now_ms).cmp(&frecency_score(eb, now_ms)))
                .then_with(|| ea.last_visited.cmp(&eb.last_visited))
                .then_with(|| eb.url.cmp(&ea.url))
        });
        let mut victims: Vec<usize> = order[..excess].to_vec();
        victims.sort_unstable_by(|a, b| b.cmp(a));
        for idx in victims {
            self.history.remove(idx);
        }
    }

    // -- bookmarks -------------------------------------------------

    pub fn is_bookmarked(&self, url: &str) -> bool {
        let key = canonical_nav_key(url);
        let keys: Vec<String> = self
            .bookmarks
            .iter()
            .map(|b| canonical_nav_key(&b.url))
            .collect();
        keys.contains(&key)
    }

    /// The stored entries' canonical keys, computed
    /// once: used by the one
    /// scan that is exhaustive by nature
    /// (`remove_history`'s retain), which would
    /// otherwise re-parse every stored URL inside its
    /// closure. The find-shaped scans use early-exit
    /// walks instead (see `record_visit_full`).
    fn history_keys(&self) -> Vec<String> {
        self.history
            .iter()
            .map(|e| canonical_nav_key(&e.url))
            .collect()
    }

    /// Record a deletion tombstone for the canonical
    /// `key` at `now_ms`: stored as the key's digest,
    /// deduped by digest keeping the max `at_ms`,
    /// capped by [`prune_tombstones`]. A legacy
    /// plaintext tombstone for the same key counts as
    /// the same record (the prune below hashes it, and
    /// the dedupe there keeps the max stamp).
    fn push_tombstone(&mut self, key: &str, now_ms: u64) {
        let hash = tombstone_key_hash(key);
        match self
            .tombstones
            .iter_mut()
            .find(|t| t.key == hash || t.key == key)
        {
            Some(existing) => {
                existing.key = hash;
                existing.at_ms = existing.at_ms.max(now_ms);
            }
            None => self.tombstones.push(Tombstone {
                key: hash,
                at_ms: now_ms,
            }),
        }
        let pruned_floor = prune_tombstones(&mut self.tombstones);
        self.tombstone_floor_ms = self.tombstone_floor_ms.max(pruned_floor);
    }

    /// A fresh action on `key` supersedes its deletion
    /// drop the tombstone
    /// when it is not newer than the action. A tombstone
    /// from the FUTURE relative to the caller's clock
    /// (another process ahead) is kept — it still
    /// describes a deletion this action cannot know it
    /// postdates.
    fn drop_tombstone(&mut self, key: &str, now_ms: u64) {
        let hash = tombstone_key_hash(key);
        self.tombstones
            .retain(|t| !((t.key == hash || t.key == key) && t.at_ms <= now_ms));
    }

    /// Toggle one URL's bookmark. Returns the NEW state (`true`
    /// = now bookmarked). An unrecordable URL changes nothing
    /// and returns `false`.
    pub fn toggle_bookmark_outcome(
        &mut self,
        url: &str,
        title: &str,
        now_ms: u64,
    ) -> BookmarkOutcome {
        if self.is_bookmarked(url) {
            self.remove_bookmark(url, now_ms);
            return BookmarkOutcome::Removed;
        }
        if !is_recordable_url(url) {
            return BookmarkOutcome::Unrecordable;
        }
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            return BookmarkOutcome::RefusedCap;
        }
        if self.toggle_bookmark(url, title, now_ms) {
            BookmarkOutcome::Added
        } else {
            BookmarkOutcome::Unrecordable
        }
    }

    pub fn toggle_bookmark(&mut self, url: &str, title: &str, now_ms: u64) -> bool {
        if self.remove_bookmark(url, now_ms) {
            return false;
        }
        if !is_recordable_url(url) {
            return false;
        }
        // Bookmarks are never auto-pruned, anywhere.
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            return false;
        }
        // Bookmarking is a fresh
        // action — it supersedes any deletion of the key.
        self.drop_tombstone(&canonical_nav_key(url), now_ms);
        let mut title = clean_title(title);
        if title.is_empty() {
            title = fallback_title(url);
        }
        self.bookmarks.insert(
            0,
            Bookmark {
                url: url.to_string(),
                title,
                added_at: now_ms,
            },
        );
        true
    }

    /// Import a batch of bookmarks (file order, as parsed
    /// by `core::bookmarkio`) as one block at the front of
    /// the list, PRESERVING file order inside the block.
    /// Importing item by item through `toggle_bookmark`
    /// inserted each at index 0, reversing the file, and
    /// stamped the whole batch with one millisecond — and
    /// since `sanitized` re-sorts by `added_at`, a shared
    /// stamp re-ordered the block alphabetically on the
    /// next load. Here each accepted entry gets its own
    /// stamp, descending along file order from `now_ms`,
    /// so the block's order survives that sort exactly.
    /// The same gates as a single add apply per item:
    /// recordable URLs only (secret-bearing ones are
    /// refused), duplicates against the store and within
    /// the batch are skipped, and the cap stops the batch
    /// — entries past it are not added. Returns how many
    /// were added.
    pub fn import_bookmarks(&mut self, incoming: &[(String, String)], now_ms: u64) -> usize {
        let mut keys: std::collections::HashSet<String> = self
            .bookmarks
            .iter()
            .map(|b| canonical_nav_key(&b.url))
            .collect();
        let mut block: Vec<Bookmark> = Vec::new();
        for (url, title) in incoming {
            if self.bookmarks.len() + block.len() >= MAX_BOOKMARKS {
                break;
            }
            if !is_recordable_url(url) {
                continue;
            }
            let key = canonical_nav_key(url);
            if !keys.insert(key.clone()) {
                continue;
            }
            // Importing is a fresh action — it supersedes
            // any deletion of the key.
            self.drop_tombstone(&key, now_ms);
            let mut title = clean_title(title);
            if title.is_empty() {
                title = fallback_title(url);
            }
            block.push(Bookmark {
                url: url.clone(),
                title,
                // Distinct stamps, descending along file
                // order: the first file entry is the
                // block's newest, so the newest-first sort
                // reproduces file order.
                added_at: now_ms.saturating_sub(block.len() as u64),
            });
        }
        let added = block.len();
        block.extend(std::mem::take(&mut self.bookmarks));
        self.bookmarks = block;
        added
    }

    /// A tombstone is pushed only when an entry was actually
    /// removed: a remove that matched nothing (a toggle's
    /// probe, a stale UI row) must not suppress another
    /// process's live entry.
    pub fn remove_bookmark(&mut self, url: &str, now_ms: u64) -> bool {
        let key = canonical_nav_key(url);
        let keys: Vec<String> = self
            .bookmarks
            .iter()
            .map(|b| canonical_nav_key(&b.url))
            .collect();
        let before = self.bookmarks.len();
        let mut i = 0;
        self.bookmarks.retain(|_| {
            let keep = keys[i] != key;
            i += 1;
            keep
        });
        let removed = self.bookmarks.len() != before;
        if removed {
            self.push_tombstone(&key, now_ms);
        }
        removed
    }

    // -- history ---------------------------------------------------

    /// Record one visit. Returns `true` when the store changed
    /// (a new entry, or an in-place update). Unrecordable URLs
    /// change nothing.
    pub fn record_visit(&mut self, url: &str, title: &str, now_ms: u64) -> bool {
        self.record_visit_full(url, title, now_ms, false, None)
    }

    /// The hidden rule: an entry whose visits ALL carried
    /// an HTTP error status is `unproven` — shown in history,
    /// skipped by suggestions; the first non-error visit proves
    /// it. A `None` verdict counts as proven (the
    /// degrade-to-record doctrine: flush records must never
    /// hide a dev-server page that merely closed before its
    /// verdict landed).
    pub fn record_visit_full(
        &mut self,
        url: &str,
        title: &str,
        now_ms: u64,
        typed: bool,
        verdict: Option<(bool, i32)>,
    ) -> bool {
        self.record_visit_inner(url, title, now_ms, typed, verdict, false)
    }

    /// May a flush-originated record for a visit that
    /// STARTED at `began_at_ms` be recorded, given the clear
    /// watermark? A visit that began at or before the last
    /// clear belongs to the cleared history.
    pub fn flush_record_allowed(&self, began_at_ms: u64) -> bool {
        self.history_cleared_at == 0 || began_at_ms > self.history_cleared_at
    }

    fn record_visit_inner(
        &mut self,
        url: &str,
        title: &str,
        now_ms: u64,
        typed: bool,
        verdict: Option<(bool, i32)>,
        flush_originated: bool,
    ) -> bool {
        if !is_recordable_url(url) {
            return false;
        }
        // A flush-originated record whose visit stamp is at or
        // before the clear watermark belongs to the history the
        // user cleared — refuse it here, at the record layer,
        // not only in `sanitized`/merge.
        if flush_originated
            && self.history_cleared_at > 0
            && now_ms <= self.history_cleared_at
            && !self.flush_record_allowed(now_ms)
        {
            return false;
        }
        let error_visit =
            verdict.is_some_and(|(success, status)| verdict_is_error_visit(success, status));
        let title = clean_title(title);
        let key = canonical_nav_key(url);
        // A fresh visit supersedes a
        // deletion of the same key (see drop_tombstone).
        self.drop_tombstone(&key, now_ms);
        if let Some(pos) = self
            .history
            .iter()
            .position(|e| canonical_nav_key(&e.url) == key)
        {
            let mut entry = self.history.remove(pos);
            if !title.is_empty() {
                entry.title = title;
            }
            entry.last_visited = now_ms;
            entry.visits = entry.visits.saturating_add(1);
            if typed {
                entry.typed_visits = entry.typed_visits.saturating_add(1);
            }
            ring_push(&mut entry.recent_visits, now_ms);
            if !error_visit {
                entry.unproven = false;
            }
            self.history.insert(0, entry);
            return true;
        }
        let title = if title.is_empty() {
            fallback_title(url)
        } else {
            title
        };
        self.history.insert(
            0,
            HistoryEntry {
                url: url.to_string(),
                title,
                last_visited: now_ms,
                visits: 1,
                recent_visits: vec![now_ms],
                typed_visits: if typed { 1 } else { 0 },
                unproven: error_visit,
            },
        );
        // Cap: prune by value, never a blind tail
        // truncate.
        self.prune_history(now_ms);
        true
    }

    /// Follow a page's title as it arrives (the tab title
    /// channel reports after the commit that recorded the
    /// visit): update the matching entry's title in place.
    /// Returns `true` when an entry was updated.
    pub fn note_title(&mut self, url: &str, title: &str) -> bool {
        let title = clean_title(title);
        if title.is_empty() {
            return false;
        }
        let key = canonical_nav_key(url);
        // Early-exit scan (see record_visit_full): a
        // title note belongs to the visit just recorded,
        // whose entry sits at the front of the store.
        match self
            .history
            .iter_mut()
            .find(|e| canonical_nav_key(&e.url) == key)
        {
            Some(e) if e.title != title => {
                e.title = title;
                true
            }
            _ => false,
        }
    }

    /// Remove one history entry AND tombstone its
    /// canonical key's digest at `now_ms` (see `remove_bookmark` for the timestamp
    /// pattern and the only-on-actual-removal rule).
    pub fn remove_history(&mut self, url: &str, now_ms: u64) -> bool {
        let key = canonical_nav_key(url);
        let keys = self.history_keys();
        let before = self.history.len();
        let mut i = 0;
        self.history.retain(|_| {
            let keep = keys[i] != key;
            i += 1;
            keep
        });
        let removed = self.history.len() != before;
        if removed {
            self.push_tombstone(&key, now_ms);
        }
        removed
    }

    /// Clear the whole history AND stamp the watermark
    /// entries visited at or
    /// before `now_ms` can never be resurrected by a
    /// merge with a pre-clear snapshot.
    pub fn clear_history(&mut self, now_ms: u64) {
        self.history.clear();
        self.history_cleared_at = now_ms;
        // The watermark now covers every range that
        // ended at or before it.
        normalize_history_clear_ranges(&mut self.history_cleared_ranges, now_ms);
    }

    /// Clear every history entry visited at or after
    /// `cutoff_ms` (the "last hour/day/week/month"
    /// ranges) and record the cleared interval, so a
    /// merge with another window's pre-clear snapshot
    /// cannot resurrect them. Returns how many entries
    /// were removed. The interval is recorded even
    /// when nothing was removed locally — a stale
    /// window may still hold entries inside it.
    ///
    /// The shell's range-clear used to `retain` on
    /// `nav.history` directly, which recorded nothing
    /// — a second Pico window still holding the old
    /// store would merge the cleared entries straight
    /// back in. Per-entry tombstones are the wrong
    /// record here (see [`HistoryClearRange`]): they
    /// are shared with bookmarks and capped.
    pub fn clear_history_range(&mut self, cutoff_ms: u64, now_ms: u64) -> usize {
        let before = self.history.len();
        self.history.retain(|e| e.last_visited < cutoff_ms);
        let removed = before - self.history.len();
        if cutoff_ms <= now_ms {
            self.history_cleared_ranges.push(HistoryClearRange {
                from_ms: cutoff_ms,
                to_ms: now_ms,
            });
            normalize_history_clear_ranges(
                &mut self.history_cleared_ranges,
                self.history_cleared_at,
            );
        }
        removed
    }

    /// The most recent `n` history entries (the store is
    /// already most-recent-first).
    pub fn recent(&self, n: usize) -> &[HistoryEntry] {
        &self.history[..n.min(self.history.len())]
    }

    /// History entries matching `query` (empty = all),
    /// most-recent-first.
    pub fn search_history(&self, query: &str) -> Vec<HistoryEntry> {
        let q = query.trim().to_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();
        // One scratch, refilled per entry.
        let mut scratch = query_scratch("", "");
        let mut out = Vec::new();
        for e in &self.history {
            if matches_entry(&terms, &mut scratch, &e.title, &e.url) {
                out.push(e.clone());
            }
        }
        out
    }

    // -- suggestions -------------------------------------------------

    /// Address-bar suggestions for `query` at `now_ms`:
    /// bookmark matches first (most-recently-added
    /// first), then history matches by frecency (see
    /// [`frecency_score`] for the formula and the total
    /// tie-breaking order), with a URL that appears in
    /// both shown ONCE — as the bookmark. At most `limit`
    /// rows. The raw typed input's "go" row is NOT here:
    /// it is not data, the chrome appends it itself.
    pub fn suggestions(&self, query: &str, now_ms: u64, limit: usize) -> Vec<Suggestion> {
        let q = query.trim().to_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();
        let mut scratch = query_scratch("", "");
        let mut out: Vec<Suggestion> = Vec::new();
        for b in &self.bookmarks {
            if out.len() >= limit {
                return out;
            }
            if matches_entry(&terms, &mut scratch, &b.title, &b.url) {
                out.push(Suggestion {
                    url: b.url.clone(),
                    title: b.title.clone(),
                    kind: SuggestionKind::Bookmark,
                });
            }
        }
        // Canonical keys are computed only for entries that
        // pass the text filters, and only when a bookmark
        // actually matched (the dedupe is their only
        // consumer): canonicalizing the whole store on every
        // keystroke cost ~2.7 ms at the cap for a filter that
        // usually keeps a handful of rows.
        let bookmark_keys: std::collections::HashSet<String> =
            out.iter().map(|s| canonical_nav_key(&s.url)).collect();
        // The scratch pass runs once over the store; frecency
        // scores are then precomputed ONCE per surviving entry
        // and carried into the sort, instead of being
        // recomputed on both sides of every comparison.
        let mut hist: Vec<(&HistoryEntry, u64, usize)> = Vec::new();
        for (idx, e) in self.history.iter().enumerate() {
            if e.unproven {
                continue;
            }
            if !matches_entry(&terms, &mut scratch, &e.title, &e.url) {
                continue;
            }
            if !bookmark_keys.is_empty() && bookmark_keys.contains(&canonical_nav_key(&e.url)) {
                continue;
            }
            hist.push((e, frecency_score(e, now_ms), idx));
        }
        // The comparator principle — has-been-typed beats
        // never-typed, ahead of the frecency order itself.
        // The store index is the final tiebreak: it makes
        // the order total and reproduces the old stable
        // sort exactly, which is what lets the top-`need`
        // selection below return the identical rows a full
        // sort did (a broad query matches most of the
        // 2,000-entry store; the dropdown shows `limit`).
        let rank = |(a, a_score, a_idx): &(&HistoryEntry, u64, usize),
                    (b, b_score, b_idx): &(&HistoryEntry, u64, usize)| {
            (b.typed_visits > 0)
                .cmp(&(a.typed_visits > 0))
                .then_with(|| b_score.cmp(a_score))
                .then_with(|| b.last_visited.cmp(&a.last_visited))
                .then_with(|| a.url.cmp(&b.url))
                .then_with(|| a_idx.cmp(b_idx))
        };
        let need = limit.saturating_sub(out.len());
        if need == 0 {
            hist.clear();
        } else if hist.len() > need.saturating_mul(4) {
            hist.select_nth_unstable_by(need, rank);
            hist.truncate(need);
            hist.sort_by(rank);
        } else {
            hist.sort_by(rank);
        }
        for (e, _score, _idx) in hist {
            if out.len() >= limit {
                break;
            }
            out.push(Suggestion {
                url: e.url.clone(),
                title: e.title.clone(),
                kind: SuggestionKind::History,
            });
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Page payloads (the JSON the start/history surfaces render)
// ---------------------------------------------------------------------------
//
// Built by direct serialization of borrowed rows, never a
// `serde_json::Value` tree: at the caps the tree cloned
// every URL, title and icon URI into heap values before
// serializing them back out — measured as most of the
// push cost. Field order in each row struct is the old
// `json!` output order (serde_json's map sorted keys), so
// the history/recent bytes are unchanged; the equivalence
// test pins them against the old shapes.

/// One history row in a page payload.
#[derive(Serialize)]
struct HistoryPayloadRow<'a> {
    #[serde(rename = "iconHost")]
    icon_host: Option<String>,
    #[serde(rename = "lastVisited")]
    last_visited: u64,
    title: &'a str,
    url: &'a str,
    visits: u32,
}

/// One bookmark row in a page payload.
#[derive(Serialize)]
struct BookmarkPayloadRow<'a> {
    #[serde(rename = "addedAt")]
    added_at: u64,
    #[serde(rename = "iconHost")]
    icon_host: Option<String>,
    title: &'a str,
    url: &'a str,
}

/// The version-2 payload envelope shared by the history
/// and bookmarks surfaces: `{v:2, entries:[…],
/// icons:{hostKey: dataUri, …}}`. The side map carries
/// each host's URI exactly once; the page resolves
/// `icons[entry.iconHost]` at render. Only hosts that
/// actually have a cached icon appear in the map.
#[derive(Serialize)]
struct NavPayload<'a, Row> {
    entries: Vec<Row>,
    icons: std::collections::BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<&'a str>,
    v: u32,
}

fn nav_payload<Row: Serialize>(
    entries: Vec<Row>,
    icons: std::collections::BTreeMap<&str, &str>,
    query: Option<&str>,
) -> String {
    serde_json::to_string(&NavPayload {
        entries,
        icons,
        query,
        v: 2,
    })
    .unwrap_or_else(|_| "{\"entries\":[],\"icons\":{},\"v\":2}".to_string())
}

/// The History page's payload (see `NavPayload`).
/// `query` tags a search answer so the page can drop a
/// stale one; the full-list push passes `None`.
pub fn history_payload_json(
    entries: &[HistoryEntry],
    icons: &std::collections::HashMap<String, String>,
    query: Option<&str>,
) -> String {
    let mut side: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    let mut rows: Vec<HistoryPayloadRow<'_>> = Vec::with_capacity(entries.len());
    for e in entries {
        let key = super::icons::icon_host_key(&e.url);
        if let Some(k) = &key {
            if let Some((stored, uri)) = icons.get_key_value(k) {
                side.entry(stored.as_str()).or_insert(uri.as_str());
            }
        }
        rows.push(HistoryPayloadRow {
            icon_host: key,
            last_visited: e.last_visited,
            title: &e.title,
            url: &e.url,
            visits: e.visits,
        });
    }
    nav_payload(rows, side, query)
}

/// The bookmarks payload, same version-2 envelope as
/// history. Bookmarks used to carry the icon URI inline
/// per row: at the 1,000-bookmark cap over ~100 hosts
/// that repeated each multi-KB data URI ~10 times —
/// measured 8.1 MB of JSON per push with 8 KB URIs,
/// against ~0.9 MB with the side map.
pub fn bookmarks_payload_json(
    bookmarks: &[Bookmark],
    icons: &std::collections::HashMap<String, String>,
) -> String {
    let mut side: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    let mut rows: Vec<BookmarkPayloadRow<'_>> = Vec::with_capacity(bookmarks.len());
    for b in bookmarks {
        let key = super::icons::icon_host_key(&b.url);
        if let Some(k) = &key {
            if let Some((stored, uri)) = icons.get_key_value(k) {
                side.entry(stored.as_str()).or_insert(uri.as_str());
            }
        }
        rows.push(BookmarkPayloadRow {
            added_at: b.added_at,
            icon_host: key,
            title: &b.title,
            url: &b.url,
        });
    }
    nav_payload(rows, side, None)
}

/// One recent-history row (the start page's tiles): the
/// icon rides inline — the list is a handful of rows, so
/// a side map would save nothing.
#[derive(Serialize)]
struct RecentPayloadRow<'a> {
    icon: Option<&'a str>,
    #[serde(rename = "lastVisited")]
    last_visited: u64,
    title: &'a str,
    url: &'a str,
    visits: u32,
}

/// The start page's recent-history payload: a bare array
/// of rows, icon inline or JSON null.
pub fn recent_payload_json(
    entries: &[HistoryEntry],
    icons: &std::collections::HashMap<String, String>,
) -> String {
    let rows: Vec<RecentPayloadRow<'_>> = entries
        .iter()
        .map(|e| RecentPayloadRow {
            icon: super::icons::icon_host_key(&e.url)
                .and_then(|key| icons.get(&key))
                .map(String::as_str),
            last_visited: e.last_visited,
            title: &e.title,
            url: &e.url,
            visits: e.visits,
        })
        .collect();
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
}

// ---------------------------------------------------------------------------
// Persistence (the state machinery's discipline, for this file)
// ---------------------------------------------------------------------------

/// The nav file's path inside the Pico home.
pub fn nav_path() -> PathBuf {
    crate::core::state::pico_dir().join("nav.json")
}

/// Outcome of loading the nav store — the state loader's
/// three shapes, for the same startup log discipline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavLoadOutcome {
    Loaded(Box<NavStore>),
    Missing,
    Corrupt(String),
}

/// Parse a nav file's text. The parse is per-entry
/// tolerant — one malformed entry drops, the rest of
/// the store survives — but a JSON object carrying NONE
/// of the known nav fields is not a nav store at all:
/// it reads as corrupt (and quarantines) instead of as
/// an empty store a first save would silently write
/// over. Every file a Pico writes carries the fields,
/// so the gate only ever refuses foreign JSON.
fn parse_nav(text: &str) -> Option<NavStore> {
    const KNOWN_FIELDS: [&str; 7] = [
        "version",
        "bookmarks",
        "history",
        "history_cleared_at",
        "tombstones",
        "tombstone_floor_ms",
        "history_cleared_ranges",
    ];
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut obj = match value {
        serde_json::Value::Object(obj) => obj,
        _ => return None,
    };
    if !KNOWN_FIELDS.iter().any(|field| obj.contains_key(*field)) {
        return None;
    }
    // A field PRESENT with the wrong JSON type is damage,
    // not absence: treating an object-valued `bookmarks`
    // as "no bookmarks" loaded an empty section and the
    // next save overwrote the original with no quarantine.
    for field in [
        "bookmarks",
        "history",
        "tombstones",
        "history_cleared_ranges",
    ] {
        if matches!(obj.get(field), Some(v) if !v.is_array()) {
            return None;
        }
    }
    for field in ["version", "history_cleared_at", "tombstone_floor_ms"] {
        if matches!(obj.get(field), Some(v) if v.as_u64().is_none()) {
            return None;
        }
    }
    let mut store = NavStore::default();
    if let Some(v) = obj.get("version").and_then(serde_json::Value::as_u64) {
        // A version past u32 is from no Pico; read it as the
        // newest possible so it is never mistaken for an old one.
        store.version = u32::try_from(v).unwrap_or(u32::MAX);
    }
    if let Some(serde_json::Value::Array(arr)) = obj.remove("bookmarks") {
        store.bookmarks = arr
            .into_iter()
            .filter_map(|e| serde_json::from_value::<Bookmark>(e).ok())
            .collect();
    }
    if let Some(serde_json::Value::Array(arr)) = obj.remove("history") {
        store.history = arr
            .into_iter()
            .filter_map(|e| serde_json::from_value::<HistoryEntry>(e).ok())
            .collect();
    }
    // The deletion record rides the
    // tolerant parse too — a file whose strict parse
    // failed on one entry must not lose its tombstones
    // with it.
    if let Some(v) = obj
        .get("history_cleared_at")
        .and_then(serde_json::Value::as_u64)
    {
        store.history_cleared_at = v;
    }
    if let Some(serde_json::Value::Array(arr)) = obj.remove("tombstones") {
        store.tombstones = arr
            .into_iter()
            .filter_map(|e| serde_json::from_value::<Tombstone>(e).ok())
            .collect();
    }
    // The prune floor rides the tolerant parse too, for
    // the same reason as the tombstones.
    if let Some(v) = obj
        .get("tombstone_floor_ms")
        .and_then(serde_json::Value::as_u64)
    {
        store.tombstone_floor_ms = v;
    }
    // Range clears ride the tolerant parse too — losing
    // them on load would resurrect the cleared interval
    // on the next merge.
    if let Some(serde_json::Value::Array(arr)) = obj.remove("history_cleared_ranges") {
        store.history_cleared_ranges = arr
            .into_iter()
            .filter_map(|e| serde_json::from_value::<HistoryClearRange>(e).ok())
            .collect();
    }
    Some(store)
}

/// The corrupt bytes now move to `nav.json.corrupt` at load
/// time, before any save can happen; a previous quarantine is
/// replaced (the newest corruption is the interesting one).
/// Best-effort: a failed rename leaves the file where it was
/// and changes nothing else.
fn quarantine_corrupt(path: &Path) {
    let name = path.file_name().map_or_else(
        || "nav.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

/// The save temps sitting next to the nav file
/// (`nav.json.<pid>.tmp` — see `save_to`), newest first.
/// the state loader has
/// recovered interrupted saves from temps;
/// the nav loader never looked, so a crash between the
/// temp's fsync and its rename lost the newest store
/// even though a complete copy sat beside the file.
fn temp_siblings(path: &Path) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let name = path.file_name().map_or_else(
        || "nav.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let prefix = format!("{name}.");
    let mut temps: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            // Digits-only pid segment: `nav.json.<pid>.tmp`
            // is the only shape a save writes, so a planted
            // `nav.json.evil.tmp` is never a recovery source.
            let pid_segment = fname
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".tmp"));
            if pid_segment
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
            {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                temps.push((mtime, p));
            }
        }
    }
    temps.sort_by_key(|t| std::cmp::Reverse(t.0));
    temps.into_iter().map(|(_, p)| p).collect()
}

fn temp_age_ms(mtime: std::time::SystemTime, now_ms: u64) -> u64 {
    let mtime_ms = mtime
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    now_ms.saturating_sub(mtime_ms)
}

/// Delete save temps older than an hour (a live save's
/// temp is seconds old; anything older is a crashed
/// save's leftover). Mirrors the state loader's rule.
fn clean_stale_temps(path: &Path, now_ms: u64) {
    const STALE_TEMP_MS: u64 = 3_600_000;
    for temp in temp_siblings(path) {
        let stale = std::fs::metadata(&temp)
            .and_then(|m| m.modified())
            .is_ok_and(|t| temp_age_ms(t, now_ms) > STALE_TEMP_MS);
        if stale {
            let _ = std::fs::remove_file(&temp);
        }
    }
}

/// Returns the recovered store; the temp is promoted
/// onto the real path through the durable replace
/// (best-effort — the store is returned either way, and
/// the next save rewrites the file properly). A temp
/// past the size cap is skipped from its metadata,
/// before any read: the recovery path holds the same
/// bound the main load does, so a huge planted or
/// crashed temp is never read whole into memory.
fn recover_from_temp(path: &Path, now_ms: u64) -> Option<NavStore> {
    // A temp older than the main file predates the last
    // good save: promoting it would resurrect whatever
    // the user cleared since. Only a temp at least as
    // new as the main file can be an interrupted save
    // of newer state. (Main missing: the temp is the
    // only copy, whatever its age.)
    // The corrupt main may already sit quarantined as
    // `<name>.corrupt` (rename keeps its mtime), so both
    // names witness the last good save's age.
    let corrupt = path.with_file_name(format!(
        "{}.corrupt",
        path.file_name().map_or_else(
            || "nav.json".to_string(),
            |n| n.to_string_lossy().into_owned()
        )
    ));
    let main_mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .or_else(|| std::fs::metadata(&corrupt).and_then(|m| m.modified()).ok());
    for temp in temp_siblings(path) {
        match std::fs::metadata(&temp) {
            Ok(meta) if meta.len() > MAX_NAV_BYTES => continue,
            Ok(meta) => {
                if let (Some(main), Ok(temp_mtime)) = (main_mtime, meta.modified()) {
                    if temp_mtime < main {
                        continue;
                    }
                }
            }
            Err(_) => continue,
        }
        let Ok(text) = std::fs::read_to_string(&temp) else {
            continue;
        };
        if let Some(store) = parse_nav(&text) {
            clear_readonly(path);
            let _ = crate::core::persist::durable_replace(&temp, path);
            return Some(store.sanitized(now_ms));
        }
    }
    None
}

pub fn load_from_checked(path: &Path, now_ms: u64) -> NavLoadOutcome {
    let main = load_main(path, now_ms);
    match main {
        NavLoadOutcome::Loaded(_) => {
            clean_stale_temps(path, now_ms);
            main
        }
        missing_or_corrupt => match recover_from_temp(path, now_ms) {
            Some(recovered) => NavLoadOutcome::Loaded(Box::new(recovered)),
            None => missing_or_corrupt,
        },
    }
}

fn load_main(path: &Path, now_ms: u64) -> NavLoadOutcome {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_NAV_BYTES => {
            quarantine_corrupt(path);
            return NavLoadOutcome::Corrupt(format!(
                "nav file implausibly large ({} bytes)",
                meta.len()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return NavLoadOutcome::Missing;
        }
        Err(e) => {
            return NavLoadOutcome::Corrupt(format!("unreadable: {e}"));
        }
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match parse_nav(&text) {
            Some(store) => NavLoadOutcome::Loaded(Box::new(store.sanitized(now_ms))),
            None => {
                quarantine_corrupt(path);
                NavLoadOutcome::Corrupt("invalid JSON".to_string())
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => NavLoadOutcome::Missing,
        Err(e) => NavLoadOutcome::Corrupt(format!("unreadable: {e}")),
    }
}

/// Merge two stores that diverged from a shared base
/// bookmarks union by
/// canonical key (ours wins a conflict — it is the live
/// session's view); history union by canonical key with
/// `last_visited` = max and `visits` = MAX, never a sum
/// — both stores descend from the same base, so summing
/// would double-count the shared history on every save.
/// The title follows the newer `last_visited`.
pub fn merge_nav_stores(ours: &NavStore, disk: &NavStore) -> NavStore {
    // Capture each side's key sets BEFORE the union — the
    // floor filter below needs to know which entries
    // exist in only one side.
    let ours_bookmark_keys: std::collections::HashSet<String> = ours
        .bookmarks
        .iter()
        .map(|x| canonical_nav_key(&x.url))
        .collect();
    let disk_bookmark_keys: std::collections::HashSet<String> = disk
        .bookmarks
        .iter()
        .map(|x| canonical_nav_key(&x.url))
        .collect();
    let ours_history_keys: std::collections::HashSet<String> = ours
        .history
        .iter()
        .map(|x| canonical_nav_key(&x.url))
        .collect();
    let disk_history_keys: std::collections::HashSet<String> = disk
        .history
        .iter()
        .map(|x| canonical_nav_key(&x.url))
        .collect();
    // PERF: same O(N²)-key trap as `sanitized` — the
    // membership/find scans recomputed the canonical key of
    // every entry already in `out` for every disk entry.
    // Pinned by the differential tests in
    // `tests/perf_equiv.rs`.
    let mut out = ours.clone();
    let mut bookmark_keys: std::collections::HashSet<String> = out
        .bookmarks
        .iter()
        .map(|x| canonical_nav_key(&x.url))
        .collect();
    for b in &disk.bookmarks {
        if bookmark_keys.insert(canonical_nav_key(&b.url)) {
            out.bookmarks.push(b.clone());
        }
    }
    let mut history_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, x) in out.history.iter().enumerate() {
        history_index.entry(canonical_nav_key(&x.url)).or_insert(i);
    }
    for e in &disk.history {
        let key = canonical_nav_key(&e.url);
        match history_index.get(&key) {
            Some(&idx) => {
                let existing = &mut out.history[idx];
                if e.last_visited > existing.last_visited {
                    existing.last_visited = e.last_visited;
                    existing.title = e.title.clone();
                }
                existing.visits = existing.visits.max(e.visits);
                existing.typed_visits = existing.typed_visits.max(e.typed_visits);
                existing.unproven = existing.unproven && e.unproven;
                existing.recent_visits = ring_merged(&existing.recent_visits, &e.recent_visits);
            }
            None => {
                history_index.insert(key, out.history.len());
                out.history.push(e.clone());
            }
        }
    }
    // The union above is deletion-blind — a store that still
    // holds an entry another process cleared or removed would
    // resurrect it here. Causality within the SAME millisecond
    // is not representable in these stamps — a delete and a
    // re-visit stamped with the same `now_ms` resolve to the
    // deletion (the strict `>` survival rule), which is the
    // safe direction for a privacy record. the floor filter.
    // An entry present in only ONE side, whose newest activity
    // is at or below the OTHER side's tombstone floor, falls
    // in the horizon of tombstones that side pruned away — it
    // is treated as deleted and dropped, instead of
    // resurrecting through the union. An entry present in BOTH
    // sides is untouched by this rule (both processes hold it
    // live), and an entry newer than the other side's floor
    // postdates every pruned deletion, so it survives as a
    // genuine record.
    out.bookmarks.retain(|b| {
        let key = canonical_nav_key(&b.url);
        let only_ours = ours_bookmark_keys.contains(&key) && !disk_bookmark_keys.contains(&key);
        let only_disk = disk_bookmark_keys.contains(&key) && !ours_bookmark_keys.contains(&key);
        if only_ours && b.added_at <= disk.tombstone_floor_ms {
            return false;
        }
        if only_disk && b.added_at <= ours.tombstone_floor_ms {
            return false;
        }
        true
    });
    out.history.retain(|e| {
        let key = canonical_nav_key(&e.url);
        let only_ours = ours_history_keys.contains(&key) && !disk_history_keys.contains(&key);
        let only_disk = disk_history_keys.contains(&key) && !ours_history_keys.contains(&key);
        if !only_ours && !only_disk {
            return true;
        }
        let newest = e
            .recent_visits
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(e.last_visited);
        if only_ours && newest <= disk.tombstone_floor_ms {
            return false;
        }
        if only_disk && newest <= ours.tombstone_floor_ms {
            return false;
        }
        true
    });
    out.history_cleared_at = ours.history_cleared_at.max(disk.history_cleared_at);
    // Range clears union like tombstones do: a range
    // recorded by either window deletes its interval
    // from the merged history (history only — bookmarks
    // are never touched by a range).
    let mut ranges = out.history_cleared_ranges.clone();
    ranges.extend(disk.history_cleared_ranges.iter().copied());
    normalize_history_clear_ranges(&mut ranges, out.history_cleared_at);
    out.history_cleared_ranges = ranges;
    out.tombstone_floor_ms = ours.tombstone_floor_ms.max(disk.tombstone_floor_ms);
    let mut tombstones = out.tombstones.clone();
    tombstones.extend(disk.tombstones.iter().cloned());
    let pruned_floor = prune_tombstones(&mut tombstones);
    out.tombstone_floor_ms = out.tombstone_floor_ms.max(pruned_floor);
    out.tombstones = tombstones;
    let tombstone_at: std::collections::HashMap<&str, u64> = out
        .tombstones
        .iter()
        .map(|t| (t.key.as_str(), t.at_ms))
        .collect();
    let cleared_at = out.history_cleared_at;
    // Tombstone keys compare as digests (the prune
    // above hashes any legacy plaintext record from
    // either side), so each entry hashes its canonical
    // key for the lookup.
    out.history.retain(|e| {
        e.last_visited > cleared_at
            && !in_cleared_range(&out.history_cleared_ranges, e.last_visited)
            && (tombstone_at.is_empty()
                || tombstone_at
                    .get(tombstone_key_hash(&canonical_nav_key(&e.url)).as_str())
                    .is_none_or(|&at| e.last_visited > at))
    });
    out.bookmarks.retain(|b| {
        tombstone_at.is_empty()
            || tombstone_at
                .get(tombstone_key_hash(&canonical_nav_key(&b.url)).as_str())
                .is_none_or(|&at| b.added_at > at)
    });
    // The union of two at-cap stores can exceed the
    // bookmark cap; the merged (written) store must not.
    // Newest survive. Under the cap the order is untouched.
    if out.bookmarks.len() > MAX_BOOKMARKS {
        out.bookmarks
            .sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.url.cmp(&b.url)));
        out.bookmarks.truncate(MAX_BOOKMARKS);
    }
    out
}

/// The save now re-reads the on-disk store under a lock file
/// (`nav.lock`, the downloads SaveLock discipline) and merges
/// before writing, so neither process's records are lost. (The
/// in-memory store is not updated with the merged result; the
/// other process's entries appear at next launch, and every
/// later save merges again, so nothing is ever overwritten
/// away.) the stat-guard fast path for `save_merged`. This
/// process remembers, per nav file, the fingerprint of the
/// bytes it last wrote there — length, mtime, and an FNV-1a
/// hash of the serialized bytes — plus the sanitized store
/// those bytes hold. On a later save, if the file on disk still
/// matches that fingerprint exactly (stat first, then a hash of
/// the bytes), the load + parse of the on-disk store is
/// skipped: the disk store IS the remembered store. ANY
/// mismatch or doubt — different length, different mtime,
/// different hash, an unreadable file, no memory of writing it
/// — takes the full load + merge path below, so a second
/// process's records are never overwritten away (the
/// two-process safety the merge exists for is the invariant;
/// the fast path only ever fires on a file provably untouched
/// since this process wrote it).
///
/// `pure` marks a remembered store written through
/// [`save_merged_adopt`], whose caller REPLACED its
/// in-memory store with the written (merged, sanitized)
/// store: that caller's later stores descend from the
/// written one, so its removals all ride its own
/// tombstones / clear watermark and a direct write of its
/// store is exactly what a merge against the remembered
/// store would sanitize to. The plain `save_merged`
/// caller does not adopt, so its fast path still merges —
/// against the remembered store, in memory, with no disk
/// load or parse.
struct LastWritten {
    len: u64,
    mtime: std::time::SystemTime,
    hash: u64,
    store: NavStore,
    pure: bool,
}

static LAST_WRITTEN: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, LastWritten>>> =
    std::sync::Mutex::new(None);
static FAST_PATH_SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many saves have taken the fast path in this
/// process (diagnostics / tests).
pub fn nav_fast_path_saves() -> u64 {
    FAST_PATH_SAVES.load(std::sync::atomic::Ordering::Relaxed)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn last_written_get(path: &Path) -> Option<(u64, std::time::SystemTime, u64, NavStore, bool)> {
    let guard = LAST_WRITTEN.lock().ok()?;
    let map = guard.as_ref()?;
    map.get(path)
        .map(|w| (w.len, w.mtime, w.hash, w.store.clone(), w.pure))
}

fn last_written_set(path: &Path, w: LastWritten) {
    if let Ok(mut guard) = LAST_WRITTEN.lock() {
        guard
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(path.to_path_buf(), w);
    }
}

fn last_written_clear(path: &Path) {
    if let Ok(mut guard) = LAST_WRITTEN.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(path);
        }
    }
}

/// Serialize `store` and write it through the temp + fsync
/// + durable-replace discipline (the body of `save_to`),
///   returning the written bytes' fingerprint on success.
fn write_serialized(
    path: &Path,
    store: &NavStore,
) -> std::io::Result<(u64, std::time::SystemTime, u64)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map_or_else(
        || "nav.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let text = serde_json::to_string(store)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let write_phase = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_phase {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The state writer's retry-poisoning rule: a
    // read-only destination would fail the replace on
    // Windows forever; clear it first, best-effort.
    clear_readonly(path);
    crate::core::persist::durable_replace(&tmp, path)?;
    let meta = std::fs::metadata(path)?;
    let mtime = meta.modified()?;
    Ok((meta.len(), mtime, fnv1a(text.as_bytes())))
}

fn save_merged_impl(
    path: &Path,
    ours: &NavStore,
    now_ms: u64,
    adopt: bool,
) -> std::io::Result<NavStore> {
    let dir = path.parent().map_or_default(std::path::Path::to_path_buf);
    let _lock = crate::core::download::SaveLock::acquire_named(&dir, "nav.lock");
    // Fast path: the file is provably the one this
    // process last wrote (length + mtime + content hash
    // all match the memory), so the disk store is the
    // remembered store — no load, no parse.
    if let Some((len, mtime, hash, remembered, pure)) = last_written_get(path) {
        let stat_matches = std::fs::metadata(path)
            .is_ok_and(|m| m.len() == len && m.modified().ok() == Some(mtime));
        if stat_matches {
            let hash_matches = std::fs::read(path).is_ok_and(|bytes| fnv1a(&bytes) == hash);
            if hash_matches {
                let merged = if pure && adopt {
                    // The adopting caller's store descends
                    // from the remembered one (see
                    // `LastWritten`): write it directly.
                    ours.clone()
                } else {
                    // Clamp deletion stamps BEFORE the merge
                    // filters on them: sanitizing the merged
                    // result afterwards cannot resurrect an
                    // entry a future tombstone already
                    // dropped inside the merge.
                    let mut ours = ours.clone();
                    clamp_deletion_stamps(&mut ours, now_ms);
                    merge_nav_stores(&ours, &remembered)
                };
                let mut written = merged.sanitized(now_ms);
                cap_written_bookmarks(&mut written);
                let (len, mtime, hash) = write_serialized(path, &written)?;
                last_written_set(
                    path,
                    LastWritten {
                        len,
                        mtime,
                        hash,
                        store: written.clone(),
                        pure: adopt,
                    },
                );
                FAST_PATH_SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(written);
            }
        }
    }
    // Full path: any doubt merges.
    let merged = match load_from_checked(path, now_ms) {
        NavLoadOutcome::Loaded(disk) => {
            let mut ours = ours.clone();
            clamp_deletion_stamps(&mut ours, now_ms);
            merge_nav_stores(&ours, &disk)
        }
        _ => ours.clone(),
    };
    let mut written = merged.sanitized(now_ms);
    cap_written_bookmarks(&mut written);
    let (len, mtime, hash) = write_serialized(path, &written)?;
    last_written_set(
        path,
        LastWritten {
            len,
            mtime,
            hash,
            store: written.clone(),
            pure: adopt,
        },
    );
    Ok(written)
}

pub fn save_merged(path: &Path, ours: &NavStore, now_ms: u64) -> std::io::Result<()> {
    save_merged_impl(path, ours, now_ms, false).map(|_| ())
}

/// `save_merged` for a caller that ADOPTS the result: on
/// success `ours` is replaced with the merged, sanitized
/// store that was actually written, so this process's
/// in-memory store and the file it last wrote are the
/// same lineage — the precondition for the fast path's
/// direct write on later saves. On error `ours` is
/// untouched.
pub fn save_merged_adopt(path: &Path, ours: &mut NavStore, now_ms: u64) -> std::io::Result<()> {
    let written = save_merged_impl(path, ours, now_ms, true)?;
    *ours = written;
    Ok(())
}

/// Write the store as JSON via a per-process temp sibling, an
/// fsync, and a durable replace — the house discipline
/// (`core::persist::durable_replace`): a crash mid-write can
/// never leave a torn file at the real path.
pub fn save_to(path: &Path, store: &NavStore) -> std::io::Result<()> {
    // A direct `save_to` write is not a
    // `save_merged` write the stat guard may trust — it is
    // exactly how another writer's save would look — so it
    // invalidates the guard for this path and the next
    // `save_merged` takes the full merge path. It still
    // takes the same `nav.lock`: unlocked, it could land
    // after a merged save's read/merge and discard that
    // writer's additions. (`save_merged_impl` writes via
    // `write_serialized` directly, so no re-entry.)
    let dir = path.parent().map_or_default(std::path::Path::to_path_buf);
    let _lock = crate::core::download::SaveLock::acquire_named(&dir, "nav.lock");
    let result = write_serialized(path, store).map(|_| ());
    if result.is_ok() {
        last_written_clear(path);
    }
    result
}

pub fn save(store: &NavStore) -> std::io::Result<()> {
    save_to(&nav_path(), store)
}

/// Best-effort read-only clearing, mirroring the state
/// module's helper (kept private there; the discipline is
/// the point, so it is replicated rather than shared
/// across the persistence boundary).
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().readonly() {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_730_000_000_000;

    fn store_with_visits() -> NavStore {
        let mut s = NavStore::default();
        s.record_visit("https://example.com/a", "Alpha", NOW - 1000);
        s.record_visit("https://example.org/b", "Beta", NOW - 2000);
        s
    }

    #[test]
    fn recordable_rules() {
        assert!(is_recordable_url("https://example.com/page"));
        assert!(is_recordable_url("http://localhost:5173/app"));
        assert!(is_recordable_url("http://127.0.0.1:49152/index.html"));
        assert!(is_recordable_url("file:///C:/dev/page.html"));
        // NEVER internal pages, either spelling.
        assert!(!is_recordable_url("pico://start"));
        assert!(!is_recordable_url("pico://downloads"));
        assert!(!is_recordable_url("pico://history"));
        assert!(!is_recordable_url("https://pico.start/"));
        assert!(!is_recordable_url("https://pico.downloads/"));
        // Nothing else either.
        assert!(!is_recordable_url("about:blank"));
        assert!(!is_recordable_url("data:text/html,hi"));
        assert!(!is_recordable_url("javascript:alert(1)"));
        assert!(!is_recordable_url(""));
        // Credentialed URLs never persist.
        assert!(!is_recordable_url("https://user:pass@example.com/"));
        // Controls / whitespace / over-long.
        assert!(!is_recordable_url("https://example.com/a b"));
        assert!(!is_recordable_url(&format!(
            "https://example.com/{}",
            "a".repeat(MAX_NAV_URL_CHARS)
        )));
    }

    #[test]
    fn persisted_secret_gate_keeps_benign_and_refuses_true_secrets() {
        for u in [
            "https://example.com/?country_code=US",
            "https://example.com/?promo_code=SAVE10",
            "https://example.com/?key=abc",
            "https://example.com/?auth=abc",
            "https://example.com/app#/route",
        ] {
            assert!(is_recordable_url(u), "{u} must be recordable");
        }
        for u in [
            "https://example.com/cb?access_token=abc",
            "https://example.com/cb?api_key=abc",
            "https://example.com/cb?code=abc",
            "https://example.com/cb?session_id=abc",
            "https://example.com/app#access_token=abc&id_token=def",
        ] {
            assert!(!is_recordable_url(u), "{u} must NOT be recordable");
        }
    }

    #[test]
    fn sanitized_keeps_benign_params_and_drops_true_secrets() {
        let entry = |url: &str, last_visited: u64| HistoryEntry {
            url: url.into(),
            title: "T".into(),
            last_visited,
            visits: 1,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        };
        let raw = NavStore {
            version: 99,
            history_cleared_at: 0,
            tombstones: Vec::new(),
            tombstone_floor_ms: 0,
            history_cleared_ranges: Vec::new(),
            bookmarks: vec![
                Bookmark {
                    url: "https://shop.example/list?country_code=US".into(),
                    title: "Benign".into(),
                    added_at: 10,
                },
                Bookmark {
                    url: "https://example.com/cb?access_token=abc".into(),
                    title: "Secret".into(),
                    added_at: 20,
                },
            ],
            history: vec![
                entry("https://shop.example/list?promo_code=SAVE10", 10),
                entry("https://example.com/cb?access_token=abc", 20),
            ],
        };
        let s = raw.sanitized(NOW);
        assert_eq!(s.bookmarks.len(), 1);
        assert_eq!(
            s.bookmarks[0].url,
            "https://shop.example/list?country_code=US"
        );
        assert_eq!(s.history.len(), 1);
        assert_eq!(
            s.history[0].url,
            "https://shop.example/list?promo_code=SAVE10"
        );
    }

    #[test]
    fn internal_pages_are_never_recorded() {
        let mut s = NavStore::default();
        for u in ["pico://start", "pico://downloads", "pico://history"] {
            assert!(!s.record_visit(u, "Internal", NOW), "{u}");
            assert!(!s.toggle_bookmark(u, "Internal", NOW), "{u}");
        }
        assert!(s.history.is_empty() && s.bookmarks.is_empty());
    }

    #[test]
    fn revisit_updates_in_place_no_duplicates() {
        let mut s = store_with_visits();
        assert!(s.record_visit("https://example.com/a", "Alpha 2", NOW));
        assert_eq!(s.history.len(), 2, "no duplicate row");
        let e = &s.history[0];
        assert_eq!(e.url, "https://example.com/a");
        assert_eq!(e.title, "Alpha 2");
        assert_eq!(e.visits, 2);
        assert_eq!(e.last_visited, NOW);
        // An empty re-title does not erase a known title.
        assert!(s.record_visit("https://example.com/a", "", NOW + 1));
        assert_eq!(s.history[0].title, "Alpha 2");
        assert_eq!(s.history[0].visits, 3);
    }

    #[test]
    fn title_falls_back_to_host() {
        let mut s = NavStore::default();
        s.record_visit("https://example.com/deep/page", "", NOW);
        assert_eq!(s.history[0].title, "example.com");
        s.record_visit("http://localhost:5173/", "", NOW);
        assert_eq!(s.history[0].title, "localhost");
    }

    #[test]
    fn cap_prunes_least_recently_visited() {
        let mut s = NavStore::default();
        for i in 0..(MAX_HISTORY + 5) {
            s.record_visit(&format!("https://example.com/{i}"), "T", NOW + i as u64);
        }
        assert_eq!(s.history.len(), MAX_HISTORY);
        // The five oldest are gone; the newest is first.
        assert_eq!(
            s.history[0].url,
            format!("https://example.com/{}", MAX_HISTORY + 4)
        );
        assert!(!s.history.iter().any(|e| e.url == "https://example.com/0"));
        assert!(!s.history.iter().any(|e| e.url == "https://example.com/4"));
        assert!(s.history.iter().any(|e| e.url == "https://example.com/5"));
    }

    #[test]
    fn bookmark_toggle_roundtrip() {
        let mut s = NavStore::default();
        assert!(s.toggle_bookmark("https://example.com/", "Ex", NOW));
        assert!(s.is_bookmarked("https://example.com/"));
        assert!(!s.toggle_bookmark("https://example.com/", "Ex", NOW));
        assert!(!s.is_bookmarked("https://example.com/"));
        assert!(s.bookmarks.is_empty());
        // Remove of an absent bookmark is a clean false.
        assert!(!s.remove_bookmark("https://example.com/", NOW));
    }

    #[test]
    fn remove_and_clear_history() {
        let mut s = store_with_visits();
        assert!(s.remove_history("https://example.com/a", NOW));
        assert!(!s.remove_history("https://example.com/a", NOW));
        assert_eq!(s.history.len(), 1);
        s.clear_history(NOW);
        assert!(s.history.is_empty());
        assert_eq!(s.history_cleared_at, NOW, "the clear stamps its watermark");
    }

    #[test]
    fn frecency_formula_and_determinism() {
        let mut s = NavStore::default();
        // 50 visits a year ago: 50 * 10 = 500.
        for _ in 0..50 {
            s.record_visit("https://old.example/", "Old", NOW - 400 * 86_400_000);
        }
        // Fix the last_visited the loop stamped: record_visit
        // uses the injected now each time, all identical here.
        // 10 visits within the hour: 10 * 100 = 1000 — wins.
        for _ in 0..10 {
            s.record_visit("https://hot.example/", "Hot", NOW - 60_000);
        }
        // 2 visits within the hour (200) vs 4 visits
        // 20 days ago (bucket 50: 4 * 200 / 4 = 200): a
        // tie the last_visited break gives to the recent
        // pair.
        for _ in 0..2 {
            s.record_visit("https://fresh.example/", "Fresh", NOW - 60_000);
        }
        for _ in 0..4 {
            s.record_visit("https://month.example/", "Month", NOW - 20 * 86_400_000);
        }
        let sug = s.suggestions("", NOW, 10);
        let urls: Vec<&str> = sug.iter().map(|x| x.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://hot.example/",
                "https://old.example/",
                "https://fresh.example/",
                "https://month.example/"
            ]
        );
        // Deterministic: the same call twice agrees exactly.
        assert_eq!(s.suggestions("", NOW, 10), sug);
        let e = |visits, age| HistoryEntry {
            url: "https://x.example/".into(),
            title: "X".into(),
            last_visited: NOW - age,
            visits,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        };
        const DAY: u64 = 86_400_000;
        assert_eq!(frecency_score(&e(3, 0), NOW), 300);
        assert_eq!(frecency_score(&e(3, 4 * DAY), NOW), 300);
        assert_eq!(frecency_score(&e(3, 4 * DAY + 1), NOW), 210);
        assert_eq!(frecency_score(&e(3, 14 * DAY), NOW), 210);
        assert_eq!(frecency_score(&e(3, 14 * DAY + 1), NOW), 150);
        assert_eq!(frecency_score(&e(3, 31 * DAY), NOW), 150);
        assert_eq!(frecency_score(&e(3, 31 * DAY + 1), NOW), 90);
        assert_eq!(frecency_score(&e(3, 90 * DAY), NOW), 90);
        assert_eq!(frecency_score(&e(3, 90 * DAY + 1), NOW), 30);
        let mut sampled = e(101, 0);
        sampled.recent_visits = std::iter::once(NOW - 400 * DAY)
            .cycle()
            .take(9)
            .chain(std::iter::once(NOW))
            .collect();
        assert_eq!(frecency_score(&sampled, NOW), 1919);
        // The typed bonus: +100 per typed visit.
        let mut typed = e(3, 0);
        typed.typed_visits = 2;
        assert_eq!(frecency_score(&typed, NOW), 500);
    }

    #[test]
    fn suggestions_bookmarks_first_and_deduped() {
        let mut s = NavStore::default();
        for _ in 0..20 {
            s.record_visit("https://both.example/", "Both", NOW - 1000);
        }
        s.record_visit("https://hist.example/", "Hist Only", NOW - 1000);
        s.toggle_bookmark("https://both.example/", "Both (saved)", NOW);
        s.toggle_bookmark("https://mark.example/", "Mark Only", NOW);
        let sug = s.suggestions("example", NOW, 10);
        assert_eq!(sug.len(), 3);
        assert_eq!(sug[0].kind, SuggestionKind::Bookmark);
        assert_eq!(sug[1].kind, SuggestionKind::Bookmark);
        assert_eq!(sug[2].kind, SuggestionKind::History);
        assert_eq!(
            sug.iter()
                .filter(|x| x.url == "https://both.example/")
                .count(),
            1,
            "a bookmarked history URL appears once, as the bookmark"
        );
        // Limit applies across the whole list.
        assert_eq!(s.suggestions("example", NOW, 2).len(), 2);
        // No match, no rows.
        assert!(s.suggestions("zzz-no-match", NOW, 10).is_empty());
    }

    #[test]
    fn search_history_filters_case_insensitively() {
        let s = store_with_visits();
        assert_eq!(s.search_history("ALPHA").len(), 1);
        assert_eq!(s.search_history("example.org").len(), 1);
        assert_eq!(s.search_history("").len(), 2);
        assert!(s.search_history("nope").is_empty());
    }

    #[test]
    fn multi_word_search_matches_terms_across_title_and_url() {
        // Every term must land somewhere across title, URL, and
        // host, in any order — "beta example.org" finds the page
        // whose title carries one word and whose host the other,
        // where the exact phrase appears in neither field.
        let s = store_with_visits();
        assert_eq!(s.search_history("beta example.org").len(), 1);
        assert_eq!(s.search_history("example.org beta").len(), 1);
        assert_eq!(s.suggestions("alpha example.com", NOW, 8).len(), 1);
        // One unmatched term sinks the whole query.
        assert!(s.search_history("beta nope").is_empty());
        assert!(s.suggestions("alpha nope", NOW, 8).is_empty());
    }

    #[test]
    fn scratch_matcher_matches_reference_verdicts() {
        // The scratch matcher must agree with the original
        // per-entry matcher on every shape, including the
        // Greek final-sigma lowering `to_lowercase` applies.
        let cases: &[(&str, &str, &str)] = &[
            ("alpha", "Alpha Page", "https://example.com/a"),
            ("example", "x", "https://example.com/a"),
            ("exam", "x", "https://sub.example.com/a"),
            ("beta", "Alpha", "https://example.com/a"),
            ("", "anything", "https://example.com/"),
            ("ος", "ΛΟΓΟΣ", "https://example.com/"),
            ("log", "ΛΟΓΟΣ", "https://example.com/"),
            ("file", "x", "file:///C:/dev/page.html"),
            ("page.html", "x", "file:///C:/dev/page.html"),
            ("alpha example", "Alpha Page", "https://example.com/a"),
            ("example alpha", "Alpha Page", "https://example.com/a"),
            ("alpha beta", "Alpha Page", "https://example.com/a"),
            ("  alpha   page  ", "Alpha Page", "https://example.com/a"),
            ("   ", "anything", "https://example.com/"),
        ];
        // One scratch reused across every case, exactly as
        // the keystroke scan reuses it: the lazy matcher
        // must never let a previous entry's URL fields leak
        // into the next entry's verdict.
        let mut lazy = query_scratch("", "");
        for (q, title, url) in cases {
            let scratch = query_scratch(title, url);
            assert_eq!(
                matches_query(q, title, url),
                matches_scratch(q, &scratch),
                "q={q} title={title} url={url}"
            );
            let ql = q.trim().to_lowercase();
            let terms: Vec<&str> = ql.split_whitespace().collect();
            assert_eq!(
                matches_query(q, title, url),
                matches_entry(&terms, &mut lazy, title, url),
                "lazy q={q} title={title} url={url}"
            );
        }
    }

    #[test]
    fn suggestions_top_k_matches_full_sort_order() {
        // 200 matches for one query, heavy ties (same typed
        // flag, score and last-visited inside each group):
        // the top-8 selection must return the identical rows
        // in the identical order a full stable sort did —
        // typed first, then URL, then store order.
        let mut s = NavStore::default();
        for i in 0..200u64 {
            s.history.push(HistoryEntry {
                url: format!("https://h{:03}.example.com/", (i * 37) % 200),
                title: "match page".to_string(),
                last_visited: NOW - 1000,
                visits: 3,
                recent_visits: vec![NOW - 1000],
                typed_visits: if i % 10 == 0 { 1 } else { 0 },
                unproven: false,
            });
        }
        let got: Vec<String> = s
            .suggestions("match", NOW, 8)
            .iter()
            .map(|r| r.url.clone())
            .collect();
        // Brute-force reference: the pre-optimization order.
        let mut all: Vec<&HistoryEntry> = s.history.iter().collect();
        all.sort_by(|a, b| {
            (b.typed_visits > 0)
                .cmp(&(a.typed_visits > 0))
                .then_with(|| frecency_score(b, NOW).cmp(&frecency_score(a, NOW)))
                .then_with(|| b.last_visited.cmp(&a.last_visited))
                .then_with(|| a.url.cmp(&b.url))
        });
        let want: Vec<String> = all.iter().take(8).map(|e| e.url.clone()).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn page_payloads_match_old_shapes_and_resolve_icons() {
        let entries = vec![
            HistoryEntry {
                url: "https://a.example/x".to_string(),
                title: "A \"quoted\"".to_string(),
                last_visited: 42,
                visits: 3,
                recent_visits: Vec::new(),
                typed_visits: 0,
                unproven: false,
            },
            HistoryEntry {
                url: "https://b.example/y".to_string(),
                title: "B".to_string(),
                last_visited: 7,
                visits: 1,
                recent_visits: Vec::new(),
                typed_visits: 0,
                unproven: false,
            },
        ];
        let marks = vec![
            Bookmark {
                url: "https://a.example/x".to_string(),
                title: "A".to_string(),
                added_at: 9,
            },
            Bookmark {
                url: "https://a.example/z".to_string(),
                title: "A2".to_string(),
                added_at: 8,
            },
            Bookmark {
                url: "https://b.example/y".to_string(),
                title: "B".to_string(),
                added_at: 7,
            },
        ];
        let mut icons = std::collections::HashMap::new();
        icons.insert(
            "https://a.example".to_string(),
            "data:image/png;base64,AAA".to_string(),
        );
        // History + recent: byte-identical to the old
        // Value-tree builders (keys sorted by serde_json's
        // map, which the row structs mirror).
        let old_history = serde_json::json!({
            "v": 2,
            "entries": [
                {"url": entries[0].url, "title": entries[0].title,
                 "lastVisited": 42, "visits": 3,
                 "iconHost": "https://a.example"},
                {"url": entries[1].url, "title": entries[1].title,
                 "lastVisited": 7, "visits": 1,
                 "iconHost": "https://b.example"},
            ],
            "icons": {"https://a.example": "data:image/png;base64,AAA"},
        })
        .to_string();
        assert_eq!(history_payload_json(&entries, &icons, None), old_history);
        let mut old_query: serde_json::Value =
            serde_json::from_str(&old_history).expect("old payload parses");
        old_query
            .as_object_mut()
            .expect("object")
            .insert("query".to_string(), serde_json::json!("a"));
        assert_eq!(
            history_payload_json(&entries, &icons, Some("a")),
            old_query.to_string()
        );
        let old_recent = serde_json::json!([
            {"url": entries[0].url, "title": entries[0].title,
             "lastVisited": 42, "visits": 3,
             "icon": "data:image/png;base64,AAA"},
            {"url": entries[1].url, "title": entries[1].title,
             "lastVisited": 7, "visits": 1, "icon": null},
        ])
        .to_string();
        assert_eq!(recent_payload_json(&entries, &icons), old_recent);
        // Bookmarks: the v2 envelope resolves to the same
        // per-row icon the inline shape carried, with the
        // shared host's URI present exactly once.
        let payload: serde_json::Value =
            serde_json::from_str(&bookmarks_payload_json(&marks, &icons))
                .expect("bookmarks payload parses");
        assert_eq!(payload["v"], 2);
        let rows = payload["entries"].as_array().expect("entries array");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["addedAt"], 9);
        let resolved: Vec<Option<&str>> = rows
            .iter()
            .map(|r| {
                r["iconHost"]
                    .as_str()
                    .and_then(|host| payload["icons"].get(host))
                    .and_then(serde_json::Value::as_str)
            })
            .collect();
        assert_eq!(
            resolved,
            vec![
                Some("data:image/png;base64,AAA"),
                Some("data:image/png;base64,AAA"),
                None
            ]
        );
        assert_eq!(
            payload["icons"].as_object().expect("icons object").len(),
            1,
            "one URI for the shared host, not one per row"
        );
    }

    #[test]
    fn sanitized_drops_internal_and_merges_dupes() {
        let raw = NavStore {
            version: 99,
            // The extra fields ride along at
            // their defaults (never cleared, no deletions).
            history_cleared_at: 0,
            tombstones: Vec::new(),
            tombstone_floor_ms: 0,
            history_cleared_ranges: Vec::new(),
            bookmarks: vec![
                Bookmark {
                    url: "pico://start".into(),
                    title: "X".into(),
                    added_at: 1,
                },
                Bookmark {
                    url: "https://a.example/".into(),
                    title: "".into(),
                    added_at: 2,
                },
                Bookmark {
                    url: "https://a.example/".into(),
                    title: "Dupe".into(),
                    added_at: 3,
                },
            ],
            history: vec![
                HistoryEntry {
                    url: "https://a.example/".into(),
                    title: "A".into(),
                    last_visited: 10,
                    visits: 2,
                    recent_visits: Vec::new(),
                    typed_visits: 0,
                    unproven: false,
                },
                HistoryEntry {
                    url: "https://a.example/".into(),
                    title: "A2".into(),
                    last_visited: 20,
                    visits: 3,
                    recent_visits: Vec::new(),
                    typed_visits: 0,
                    unproven: false,
                },
                HistoryEntry {
                    url: "pico://history".into(),
                    title: "H".into(),
                    last_visited: 30,
                    visits: 1,
                    recent_visits: Vec::new(),
                    typed_visits: 0,
                    unproven: false,
                },
            ],
        };
        let s = raw.sanitized(NOW);
        assert_eq!(s.version, NAV_SCHEMA_VERSION);
        assert_eq!(s.bookmarks.len(), 1);
        assert_eq!(s.bookmarks[0].title, "a.example", "host fallback title");
        assert_eq!(s.history.len(), 1);
        assert_eq!(s.history[0].visits, 5, "duplicate visits merge");
        assert_eq!(s.history[0].last_visited, 20);
        assert_eq!(s.history[0].title, "A2", "latest title wins");
    }

    #[test]
    fn save_load_roundtrip_and_corrupt_is_safe() {
        let dir = std::env::temp_dir().join(format!("pico-navstore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        assert_eq!(load_from_checked(&path, NOW), NavLoadOutcome::Missing);
        let mut s = store_with_visits();
        s.toggle_bookmark("https://example.com/a", "Alpha", NOW);
        save_to(&path, &s).unwrap();
        match load_from_checked(&path, NOW) {
            // Loads pass through sanitized() (history
            // re-sorts by last_visited; the fixture records
            // out of timestamp order on purpose).
            NavLoadOutcome::Loaded(loaded) => assert_eq!(*loaded, s.sanitized(NOW)),
            other => panic!("expected Loaded, got {other:?}"),
        }
        std::fs::write(&path, "{not json").unwrap();
        assert!(matches!(
            load_from_checked(&path, NOW),
            NavLoadOutcome::Corrupt(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -------------------------------------------------
    // PendingVisit id-keyed queue
    // -------------------------------------------------

    #[test]
    fn pending_verdict_pairs_by_id_not_position() {
        // Supersede interleave: B commits, C commits,
        // then B's verdict arrives — it must decide B
        // even though C's candidate queued after it.
        let mut p = PendingVisit::new();
        assert_eq!(p.note_candidate(1, "https://a.example/", false), None);
        assert_eq!(p.note_candidate(2, "https://b.example/", true), None);
        assert_eq!(p.note_candidate(3, "https://c.example/", false), None);
        assert_eq!(
            p.note_verdict(2, true, 200),
            VerdictOutcome::Record {
                url: "https://b.example/".to_string(),
                typed: true,
                success: true,
                http_status: 200,
            }
        );
        // C is still pending, decided by its own verdict.
        assert_eq!(
            p.note_verdict(3, false, 0),
            VerdictOutcome::Drop("https://c.example/".to_string())
        );
        assert_eq!(
            p.note_verdict(1, false, 404),
            VerdictOutcome::Record {
                url: "https://a.example/".to_string(),
                typed: false,
                success: false,
                http_status: 404,
            },
            "an HTTP error page is a visit (verdict_records_visit)"
        );
    }

    #[test]
    fn pending_verdict_for_a_middle_entry_and_repeat_id_replaces() {
        let mut p = PendingVisit::new();
        p.note_candidate(1, "https://a.example/", false);
        p.note_candidate(2, "https://b.example/", false);
        p.note_candidate(3, "https://c.example/", false);
        // A repeat nav_id replaces its URL in place.
        assert_eq!(p.note_candidate(2, "https://b2.example/", false), None);
        assert_eq!(
            p.note_verdict(2, true, 200),
            VerdictOutcome::Record {
                url: "https://b2.example/".to_string(),
                typed: false,
                success: true,
                http_status: 200,
            }
        );
        // FIFO order of the rest is untouched.
        assert_eq!(
            p.flush_all(),
            vec![
                PendingRecord {
                    url: "https://a.example/".to_string(),
                    typed: false,
                },
                PendingRecord {
                    url: "https://c.example/".to_string(),
                    typed: false,
                }
            ]
        );
    }

    #[test]
    fn pending_late_verdict_after_flush_is_no_match() {
        let mut p = PendingVisit::new();
        p.note_candidate(7, "https://a.example/", false);
        assert_eq!(
            p.flush_all(),
            vec![PendingRecord {
                url: "https://a.example/".to_string(),
                typed: false,
            }]
        );
        assert_eq!(p.note_verdict(7, true, 200), VerdictOutcome::NoMatch);
        assert_eq!(p.note_verdict(99, true, 200), VerdictOutcome::NoMatch);
    }

    #[test]
    fn pending_eviction_returns_the_oldest() {
        let mut p = PendingVisit::new();
        for id in 1..=(MAX_PENDING_VISITS as u64) {
            assert_eq!(
                p.note_candidate(id, &format!("https://h{id}.example/"), false),
                None
            );
        }
        assert_eq!(
            p.note_candidate(99, "https://new.example/", false),
            Some(PendingRecord {
                url: "https://h1.example/".to_string(),
                typed: false,
            }),
            "the 9th candidate evicts the oldest for recording"
        );
        // The evicted id's late verdict decides nothing.
        assert_eq!(p.note_verdict(1, true, 200), VerdictOutcome::NoMatch);
        assert_eq!(p.flush_all().len(), MAX_PENDING_VISITS);
    }

    // -------------------------------------------------
    // deletion tombstones, unit half
    // -------------------------------------------------

    #[test]
    fn tombstones_record_and_fresh_actions_supersede() {
        let mut s = NavStore::default();
        s.record_visit("https://a.example/", "A", NOW - 3000);
        s.record_visit("https://b.example/", "B", NOW - 2000);
        assert!(s.remove_history("https://a.example/", NOW - 1000));
        assert_eq!(s.tombstones.len(), 1);
        assert_eq!(
            s.tombstones[0].key,
            tombstone_key_hash(&canonical_nav_key("https://a.example/")),
            "the tombstone stores the key's digest, never the URL"
        );
        assert_eq!(s.tombstones[0].at_ms, NOW - 1000);
        // A remove that matches nothing pushes nothing.
        assert!(!s.remove_history("https://absent.example/", NOW));
        assert_eq!(s.tombstones.len(), 1);
        // A fresh visit supersedes the deletion.
        assert!(s.record_visit("https://a.example/", "A2", NOW));
        assert!(s.tombstones.is_empty(), "the re-visit drops its tombstone");
        // Bookmarks: same discipline through toggle/remove.
        assert!(s.toggle_bookmark("https://b.example/", "B", NOW - 500));
        assert!(s.remove_bookmark("https://b.example/", NOW - 400));
        assert_eq!(s.tombstones.len(), 1);
        assert!(s.toggle_bookmark("https://b.example/", "B", NOW));
        assert!(
            s.tombstones.is_empty(),
            "re-bookmarking drops its tombstone"
        );
    }

    #[test]
    fn sanitized_applies_the_watermark_and_tombstones() {
        let mut s = NavStore {
            history_cleared_at: NOW - 1000,
            ..Default::default()
        };
        s.history.push(HistoryEntry {
            url: "https://old.example/".into(),
            title: "Old".into(),
            last_visited: NOW - 2000,
            visits: 1,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        });
        s.history.push(HistoryEntry {
            url: "https://new.example/".into(),
            title: "New".into(),
            last_visited: NOW - 500,
            visits: 1,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        });
        s.tombstones.push(Tombstone {
            key: canonical_nav_key("https://new.example/"),
            at_ms: NOW - 400,
        });
        s.bookmarks.push(Bookmark {
            url: "https://new.example/".into(),
            title: "New".into(),
            added_at: NOW - 500,
        });
        let s = s.sanitized(NOW);
        assert!(
            s.history.is_empty(),
            "watermark kills the old entry, tombstone the newer one: {:?}",
            s.history
        );
        assert!(s.bookmarks.is_empty(), "added before its tombstone");
    }

    #[test]
    fn ring_is_bounded_and_typed_visits_count() {
        let mut s = NavStore::default();
        for i in 0..15u64 {
            assert!(s.record_visit_full(
                "https://a.example/",
                "A",
                NOW + i,
                i % 3 == 0,
                Some((true, 200)),
            ));
        }
        let e = &s.history[0];
        assert_eq!(e.visits, 15);
        assert_eq!(
            e.recent_visits.len(),
            MAX_RECENT_VISITS,
            "ring capped at 10"
        );
        assert_eq!(
            e.recent_visits.first().copied(),
            Some(NOW + 5),
            "the oldest five samples fell off the ring"
        );
        assert_eq!(e.typed_visits, 5, "every third visit was typed");
        assert!(!e.unproven);
    }

    #[test]
    fn unproven_entries_hide_from_suggestions_until_a_success() {
        let mut s = NavStore::default();
        assert!(s.record_visit_full(
            "https://dead.example/",
            "Dead",
            NOW - 1000,
            false,
            Some((false, 404)),
        ));
        assert!(s.history[0].unproven);
        assert_eq!(s.search_history("dead").len(), 1, "history still shows it");
        assert_eq!(s.recent(1)[0].url, "https://dead.example/");
        assert!(
            s.suggestions("dead", NOW, 8).is_empty(),
            "suggestions skip unproven entries"
        );
        // Another error does not prove it.
        assert!(s.record_visit_full(
            "https://dead.example/",
            "Dead",
            NOW - 500,
            false,
            Some((false, 500)),
        ));
        assert!(s.history[0].unproven);
        // The first success proves it for good.
        assert!(s.record_visit_full(
            "https://dead.example/",
            "Alive",
            NOW,
            false,
            Some((true, 200)),
        ));
        assert!(!s.history[0].unproven);
        assert_eq!(s.suggestions("dead", NOW, 8).len(), 1);
        // A verdict-less flush record also proves (the
        // degrade-to-record doctrine).
        let mut s2 = NavStore::default();
        assert!(s2.record_visit_full(
            "https://flushed.example/",
            "F",
            NOW,
            false,
            Some((false, 404)),
        ));
        assert!(s2.history[0].unproven);
        assert!(s2.record_visit_full("https://flushed.example/", "F", NOW, false, None));
        assert!(!s2.history[0].unproven, "a flush record defaults to proven");
    }

    #[test]
    fn typed_entries_rank_ahead_within_the_history_tier() {
        let mut s = NavStore::default();
        // A heavily visited untyped page…
        for _ in 0..50 {
            s.record_visit("https://clicked.example/", "Clicked", NOW - 1000);
        }
        // …and a once-typed page: typed-ness wins the
        // tier (the comparator principle).
        assert!(s.record_visit_full(
            "https://typed.example/",
            "Typed",
            NOW - 1000,
            true,
            Some((true, 200)),
        ));
        let sug = s.suggestions("example", NOW, 8);
        assert_eq!(sug[0].url, "https://typed.example/");
        assert_eq!(sug[1].url, "https://clicked.example/");
    }

    #[test]
    fn bookmark_cap_refuses_new_and_never_prunes_existing() {
        let mut s = NavStore::default();
        for i in 0..MAX_BOOKMARKS {
            assert!(
                s.toggle_bookmark(&format!("https://b{i}.example/"), "B", NOW + i as u64),
                "bookmark {i} under the cap"
            );
        }
        assert_eq!(s.bookmarks.len(), MAX_BOOKMARKS);
        // At the cap the new bookmark is refused and —
        // the point — the OLDEST bookmark survives.
        assert!(!s.toggle_bookmark("https://overflow.example/", "X", NOW + 10_000));
        assert_eq!(s.bookmarks.len(), MAX_BOOKMARKS);
        assert!(
            s.is_bookmarked("https://b0.example/"),
            "oldest bookmark kept"
        );
        assert!(!s.is_bookmarked("https://overflow.example/"));
        // The sanitizer does not prune bookmarks either:
        // an over-cap file loads whole.
        let mut big = NavStore::default();
        for i in 0..(MAX_BOOKMARKS + 5) {
            big.bookmarks.push(Bookmark {
                url: format!("https://s{i}.example/"),
                title: "S".into(),
                added_at: NOW - i as u64,
            });
        }
        assert_eq!(big.sanitized(NOW).bookmarks.len(), MAX_BOOKMARKS + 5);
    }

    #[test]
    fn import_bookmarks_preserves_file_order_with_distinct_stamps() {
        let mut s = NavStore::default();
        s.toggle_bookmark("https://existing.example/", "Existing", NOW - 10_000);
        // File order is deliberately not alphabetical: a
        // shared stamp would let the sanitizer's sort
        // reorder the block by URL on the next load.
        let incoming: Vec<(String, String)> = [
            ("https://zeta.example/", "Zeta"),
            ("https://alpha.example/", "Alpha"),
            ("https://mid.example/", "Mid"),
        ]
        .iter()
        .map(|(u, t)| (u.to_string(), t.to_string()))
        .collect();
        assert_eq!(s.import_bookmarks(&incoming, NOW), 3);
        let urls: Vec<&str> = s.bookmarks.iter().map(|b| b.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://zeta.example/",
                "https://alpha.example/",
                "https://mid.example/",
                "https://existing.example/",
            ],
            "the imported block leads, in file order"
        );
        let stamps: Vec<u64> = s.bookmarks[..3].iter().map(|b| b.added_at).collect();
        assert_eq!(stamps, [NOW, NOW - 1, NOW - 2], "distinct stamps");
        // The order survives a save/load round through the
        // sanitizer's newest-first sort.
        let loaded = s.clone().sanitized(NOW);
        let urls: Vec<&str> = loaded.bookmarks.iter().map(|b| b.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://zeta.example/",
                "https://alpha.example/",
                "https://mid.example/",
                "https://existing.example/",
            ]
        );
    }

    #[test]
    fn import_bookmarks_skips_dupes_secrets_and_respects_the_cap() {
        let mut s = NavStore::default();
        s.toggle_bookmark("https://have.example/", "Have", NOW - 10_000);
        let incoming: Vec<(String, String)> = [
            ("https://have.example/", "Dupe of store"),
            ("https://new.example/", "New"),
            ("https://new.example/", "Dupe in batch"),
            ("https://secret.example/?access_token=abc", "Secret"),
            ("javascript:alert(1)", "Not recordable"),
        ]
        .iter()
        .map(|(u, t)| (u.to_string(), t.to_string()))
        .collect();
        assert_eq!(
            s.import_bookmarks(&incoming, NOW),
            1,
            "only the new one lands"
        );
        assert_eq!(s.bookmarks.len(), 2);
        assert_eq!(s.bookmarks[0].url, "https://new.example/");
        // At the cap the batch adds nothing and prunes
        // nothing; one slot free admits exactly the first
        // file entry.
        let mut full = NavStore::default();
        for i in 0..MAX_BOOKMARKS {
            full.bookmarks.push(Bookmark {
                url: format!("https://f{i}.example/"),
                title: "F".into(),
                added_at: NOW - i as u64,
            });
        }
        let two: Vec<(String, String)> = [
            ("https://one.example/", "One"),
            ("https://two.example/", "Two"),
        ]
        .iter()
        .map(|(u, t)| (u.to_string(), t.to_string()))
        .collect();
        assert_eq!(full.import_bookmarks(&two, NOW), 0);
        assert_eq!(full.bookmarks.len(), MAX_BOOKMARKS);
        full.bookmarks.pop();
        assert_eq!(full.import_bookmarks(&two, NOW), 1);
        assert_eq!(full.bookmarks[0].url, "https://one.example/");
        assert_eq!(full.bookmarks.len(), MAX_BOOKMARKS);
    }

    #[test]
    fn history_pruning_is_by_value_with_a_recency_protection() {
        let mut s = NavStore::default();
        // One high-value old entry: 500 visits, 30 days
        // out — a blind tail truncate would kill it
        // before any of the one-off entries below.
        s.history.push(HistoryEntry {
            url: "https://valuable.example/".into(),
            title: "V".into(),
            last_visited: NOW - 30 * 86_400_000,
            visits: 500,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        });
        // One fresh one-off (inside the 24 h protection).
        s.history.push(HistoryEntry {
            url: "https://fresh.example/".into(),
            title: "F".into(),
            last_visited: NOW,
            visits: 1,
            recent_visits: Vec::new(),
            typed_visits: 0,
            unproven: false,
        });
        for i in 0..MAX_HISTORY {
            s.history.push(HistoryEntry {
                url: format!("https://oneoff{i}.example/"),
                title: "O".into(),
                last_visited: NOW - 10 * 86_400_000,
                visits: 1,
                recent_visits: Vec::new(),
                typed_visits: 0,
                unproven: false,
            });
        }
        let s = s.sanitized(NOW);
        assert_eq!(s.history.len(), MAX_HISTORY);
        assert!(
            s.history
                .iter()
                .any(|e| e.url == "https://valuable.example/"),
            "the high-value entry survives value pruning"
        );
        assert!(
            s.history.iter().any(|e| e.url == "https://fresh.example/"),
            "the fresh entry is protected"
        );
    }

    #[test]
    fn v1_nav_file_loads_losslessly() {
        let dir = std::env::temp_dir().join(format!("pico-navstore-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        std::fs::write(
            &path,
            r#"{"version":1,"bookmarks":[{"url":"https://a.example/","title":"A","added_at":5}],"history":[{"url":"https://a.example/","title":"A","last_visited":10,"visits":7}]}"#,
        )
        .unwrap();
        match load_from_checked(&path, NOW) {
            NavLoadOutcome::Loaded(loaded) => {
                assert_eq!(loaded.history.len(), 1);
                assert_eq!(loaded.history[0].visits, 7);
                assert!(loaded.history[0].recent_visits.is_empty());
                assert_eq!(loaded.history[0].typed_visits, 0);
                assert!(!loaded.history[0].unproven);
                assert_eq!(loaded.bookmarks.len(), 1);
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_failure_keeps_the_complete_temp() {
        // 09 G2b: when the write phase succeeded but the
        // replace fails, the fsynced temp is the loader's
        // recovery copy and must NOT be deleted. Force a
        // replace failure by making the destination a
        // non-empty directory (rename over it fails on
        // every platform, non-transiently).
        let dir = std::env::temp_dir().join(format!("pico-navstore-g2b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("occupant"), "x").unwrap();
        let s = store_with_visits();
        assert!(save_to(&path, &s).is_err(), "the replace must fail");
        let tmp = dir.join(format!("nav.json.{}.tmp", std::process::id()));
        assert!(tmp.exists(), "the complete temp survives a failed replace");
        let text = std::fs::read_to_string(&tmp).unwrap();
        assert!(
            parse_nav(&text).is_some(),
            "the kept temp is a complete store"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn note_title_updates_the_entry() {
        let mut s = NavStore::default();
        s.record_visit("https://example.com/", "", NOW);
        assert_eq!(s.history[0].title, "example.com");
        assert!(s.note_title("https://example.com/", "Real Title"));
        assert_eq!(s.history[0].title, "Real Title");
        assert!(!s.note_title("https://example.com/", "Real Title"));
        assert!(!s.note_title("https://absent.example/", "Nope"));
    }

    #[test]
    fn deletion_tombstones_store_no_plaintext_url() {
        let mut s = NavStore::default();
        let secretish = "https://vault.example/private/report?view=full";
        s.record_visit(secretish, "Report", NOW - 1000);
        s.toggle_bookmark(secretish, "Report", NOW - 900);
        assert!(s.remove_history(secretish, NOW - 800));
        assert!(s.remove_bookmark(secretish, NOW - 700));
        assert_eq!(s.tombstones.len(), 1, "one key, one tombstone");
        assert!(is_tombstone_hash(&s.tombstones[0].key));
        let json = serde_json::to_string(&s).unwrap();
        assert!(
            !json.contains("vault.example"),
            "no plaintext host survives deletion: {json}"
        );
        assert!(
            !json.contains("/private/report"),
            "no plaintext path survives deletion: {json}"
        );
    }

    #[test]
    fn legacy_plaintext_tombstone_migrates_and_still_suppresses() {
        // A pre-hashing file: the tombstone key is the
        // canonical URL itself, and a stale copy of the
        // entry rides along. Load (sanitize) hashes the
        // tombstone and the entry stays deleted; a merge
        // against another stale copy keeps it deleted.
        let dir =
            std::env::temp_dir().join(format!("pico-navstore-legacy-tomb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        std::fs::write(
            &path,
            r#"{"version":2,"bookmarks":[{"url":"https://gone.example/page","title":"Gone","added_at":1000}],"history":[{"url":"https://gone.example/page","title":"Gone","last_visited":1000,"visits":3}],"tombstones":[{"key":"https://gone.example/page","at_ms":2000}]}"#,
        )
        .unwrap();
        let loaded = match load_from_checked(&path, NOW) {
            NavLoadOutcome::Loaded(loaded) => *loaded,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert!(
            loaded.history.is_empty(),
            "the legacy tombstone suppresses history"
        );
        assert!(
            loaded.bookmarks.is_empty(),
            "the legacy tombstone suppresses bookmarks"
        );
        assert_eq!(loaded.tombstones.len(), 1);
        assert!(
            is_tombstone_hash(&loaded.tombstones[0].key),
            "the plaintext key hashed during sanitization"
        );
        let json = serde_json::to_string(&loaded).unwrap();
        assert!(
            !json.contains("gone.example"),
            "no plaintext after migration: {json}"
        );
        // Merge: a stale peer still holding the entry
        // cannot resurrect it.
        let mut stale = NavStore::default();
        stale.record_visit("https://gone.example/page", "Gone", 1000);
        let merged = merge_nav_stores(&stale, &loaded);
        assert!(
            merged.history.is_empty(),
            "the migrated tombstone wins the merge"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_json_object_is_corrupt_not_an_empty_store() {
        assert!(parse_nav(r#"{"x":1}"#).is_none());
        assert!(parse_nav("{}").is_none());
        assert!(parse_nav("[]").is_none());
        // Any one known field makes it a nav store,
        // however empty.
        assert!(parse_nav(r#"{"version":2}"#).is_some());
        assert!(parse_nav(r#"{"history":[]}"#).is_some());
        // Through the loader: foreign JSON quarantines
        // instead of loading as empty history.
        let dir =
            std::env::temp_dir().join(format!("pico-navstore-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        std::fs::write(&path, r#"{"x":1}"#).unwrap();
        assert!(matches!(
            load_from_checked(&path, NOW),
            NavLoadOutcome::Corrupt(_)
        ));
        assert!(!path.exists(), "the foreign file moved to quarantine");
        assert_eq!(
            std::fs::read_to_string(dir.join("nav.json.corrupt")).unwrap(),
            r#"{"x":1}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_temp_is_not_recovered_and_complete_temp_promotes() {
        let dir = std::env::temp_dir().join(format!("pico-navstore-temp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        // Oversized temp: skipped from metadata, never
        // read, never promoted.
        let mut big = String::from(r#"{"version":2,"history":[]}"#);
        big.push_str(&" ".repeat((MAX_NAV_BYTES as usize) + 16));
        std::fs::write(dir.join("nav.json.4242.tmp"), big).unwrap();
        assert_eq!(load_from_checked(&path, NOW), NavLoadOutcome::Missing);
        assert!(!path.exists(), "the oversized temp did not promote");
        let _ = std::fs::remove_file(dir.join("nav.json.4242.tmp"));
        // Complete temp: recovered and promoted onto
        // the real path (the temp becomes the file).
        std::fs::write(
            dir.join("nav.json.4242.tmp"),
            r#"{"version":2,"history":[{"url":"https://a.example/","title":"A","last_visited":1000,"visits":1}]}"#,
        )
        .unwrap();
        match load_from_checked(&path, NOW) {
            NavLoadOutcome::Loaded(loaded) => assert_eq!(loaded.history.len(), 1),
            other => panic!("expected temp recovery, got {other:?}"),
        }
        assert!(path.exists(), "the recovered temp promoted to nav.json");
        assert!(
            !dir.join("nav.json.4242.tmp").exists(),
            "promotion moved the temp, not copied it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_tombstones_bounds_a_crafted_oversized_list() {
        // 50k distinct tombstones, ascending: the prune
        // completes (hash-map dedupe, bounded input)
        // and caps exactly — the newest MAX_TOMBSTONES
        // survive and the floor is the largest pruned
        // stamp.
        let mut tombstones: Vec<Tombstone> = (0..50_000u64)
            .map(|i| Tombstone {
                key: tombstone_key_hash(&format!("https://d{i}.example/")),
                at_ms: i,
            })
            .collect();
        let floor = prune_tombstones(&mut tombstones);
        assert_eq!(tombstones.len(), MAX_TOMBSTONES);
        assert_eq!(
            tombstones.first().map(|t| t.at_ms),
            Some(50_000 - MAX_TOMBSTONES as u64)
        );
        assert_eq!(tombstones.last().map(|t| t.at_ms), Some(49_999));
        assert_eq!(floor, 50_000 - MAX_TOMBSTONES as u64 - 1);
        // Duplicates within the bound dedupe to the max
        // stamp, exact semantics.
        let mut dupes = vec![
            Tombstone {
                key: tombstone_key_hash("https://a.example/"),
                at_ms: 10,
            },
            Tombstone {
                key: tombstone_key_hash("https://b.example/"),
                at_ms: 20,
            },
            Tombstone {
                key: tombstone_key_hash("https://a.example/"),
                at_ms: 30,
            },
        ];
        assert_eq!(prune_tombstones(&mut dupes), 0);
        assert_eq!(dupes.len(), 2);
        assert_eq!(dupes[0].at_ms, 20);
        assert_eq!(dupes[1].at_ms, 30);
    }

    #[test]
    fn remaster_pruned_tombstone_floor_blocks_resurrection() {
        // The persisted floor must still stop the merge from
        // resurrecting the entry.
        let victim = "https://victim.example/";
        let mut stale = NavStore::default();
        stale.record_visit(victim, "Victim", 1_000);
        // The live side: the victim is deleted at 2_000,
        // then 600 more deletions at increasing times
        // push its tombstone past the 512 cap.
        let mut live = NavStore::default();
        live.record_visit(victim, "Victim", 1_000);
        live.remove_history(victim, 2_000);
        assert!(live.history.is_empty());
        for i in 0..600u64 {
            let url = format!("https://d{i}.example/");
            live.record_visit(&url, "D", 3_000 + i * 2);
            live.remove_history(&url, 3_001 + i * 2);
        }
        assert!(
            !live
                .tombstones
                .iter()
                .any(|t| t.key == tombstone_key_hash(&canonical_nav_key(victim))),
            "the victim's tombstone scrolled out of the cap"
        );
        assert!(
            live.tombstone_floor_ms >= 2_000,
            "the floor remembers the pruned deletion horizon: {}",
            live.tombstone_floor_ms
        );
        let merged = merge_nav_stores(&stale, &live);
        assert!(
            !merged.history.iter().any(|e| e.url == victim),
            "the pruned deletion must not resurrect through the merge"
        );
        // A genuinely newer single-side entry (activity
        // past the other side's floor) still merges in.
        let mut stale2 = NavStore::default();
        stale2.record_visit(
            "https://fresh.example/",
            "Fresh",
            live.tombstone_floor_ms + 10_000,
        );
        let merged2 = merge_nav_stores(&stale2, &live);
        assert!(
            merged2
                .history
                .iter()
                .any(|e| e.url == "https://fresh.example/"),
            "an entry newer than the floor is a genuine record, not a resurrection"
        );
    }

    #[test]
    fn sanitized_at_caps_never_exceeds_loader_byte_cap() {
        // Worst case the caps allow: over-cap bookmarks +
        // MAX_HISTORY entries with near-max URLs and
        // max-length multibyte titles. The sanitized form
        // must fit the loader's MAX_NAV_BYTES, bookmarks
        // preserved ahead of history, oldest history
        // trimmed first.
        let mut store = NavStore::default();
        let filler = "a".repeat(1900);
        for i in 0..(MAX_BOOKMARKS + 50) {
            store.bookmarks.push(Bookmark {
                url: format!("https://b{i}.example/{filler}"),
                title: "\u{1f600}".repeat(MAX_NAV_TITLE_CHARS),
                added_at: NOW - (i as u64),
            });
        }
        for i in 0..MAX_HISTORY {
            store.history.push(HistoryEntry {
                url: format!("https://h{i}.example/{filler}"),
                title: "\u{1f600}".repeat(MAX_NAV_TITLE_CHARS),
                last_visited: NOW - (i as u64),
                visits: 1,
                recent_visits: vec![NOW - (i as u64)],
                typed_visits: 0,
                unproven: false,
            });
        }
        let clean = store.sanitized(NOW);
        assert_eq!(
            clean.bookmarks.len(),
            MAX_BOOKMARKS + 50,
            "sanitizer loads over-cap bookmarks whole"
        );
        let bytes = serde_json::to_string(&clean).unwrap().len() as u64;
        assert!(
            bytes <= MAX_NAV_BYTES,
            "writer output {bytes} exceeds loader cap {MAX_NAV_BYTES}"
        );
        assert!(
            clean.history.len() < MAX_HISTORY,
            "oldest history trimmed to fit"
        );
        // Newest history survives the trim; the oldest goes.
        assert!(clean.history.iter().any(|e| e.url.contains("h0.example")));
        assert!(!clean
            .history
            .iter()
            .any(|e| e.url.contains(&format!("h{}.example", MAX_HISTORY - 1))));
        // Bookmarks alone over the byte cap: oldest
        // bookmarks trim, invariant still holds.
        let mut store = NavStore::default();
        for i in 0..MAX_BOOKMARKS {
            store.bookmarks.push(Bookmark {
                url: format!("https://b{i}.example/{}", "a".repeat(2000)),
                title: "\u{1f600}".repeat(MAX_NAV_TITLE_CHARS),
                added_at: NOW - (i as u64),
            });
        }
        let clean = store.sanitized(NOW);
        let bytes = serde_json::to_string(&clean).unwrap().len() as u64;
        assert!(bytes <= MAX_NAV_BYTES, "bookmarks-only {bytes} over cap");
        assert!(clean.bookmarks.iter().any(|b| b.url.contains("b0.example")));

        // The count cap binds in merge and on write: two
        // disjoint 700-bookmark stores merge to the newest
        // MAX_BOOKMARKS, and a saved file never carries
        // more than the cap or the byte limit.
        let mut ours = NavStore::default();
        let mut disk = NavStore::default();
        for i in 0..700u64 {
            ours.bookmarks.push(Bookmark {
                url: format!("https://o{i}.example/"),
                title: "O".into(),
                added_at: NOW - i,
            });
            disk.bookmarks.push(Bookmark {
                url: format!("https://d{i}.example/"),
                title: "D".into(),
                added_at: NOW - 10_000 - i,
            });
        }
        let merged = merge_nav_stores(&ours, &disk);
        assert_eq!(merged.bookmarks.len(), MAX_BOOKMARKS);
        assert!(merged
            .bookmarks
            .iter()
            .any(|b| b.url.contains("o0.example")));
        assert!(!merged
            .bookmarks
            .iter()
            .any(|b| b.url.contains("d699.example")));
        let dir = std::env::temp_dir().join(format!("pico-nav-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nav.json");
        let mut big = merged;
        big.bookmarks.push(Bookmark {
            url: "https://extra.example/".into(),
            title: "X".into(),
            added_at: NOW,
        });
        save_merged(&path, &big, NOW).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_NAV_BYTES);
        match load_from_checked(&path, NOW) {
            NavLoadOutcome::Loaded(loaded) => {
                assert_eq!(loaded.bookmarks.len(), MAX_BOOKMARKS)
            }
            other => panic!("written nav file must load, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_deletion_stamps_clamp_to_now() {
        let future = NOW + 365 * 24 * 3_600_000;
        let mut store = NavStore::default();
        store.record_visit("https://example.com/a", "A", NOW - 1000);
        store.toggle_bookmark("https://example.com/b", "B", NOW - 1000);
        // Crafted / clock-rollback deletion records.
        store.tombstones.push(Tombstone {
            key: tombstone_key_hash(&canonical_nav_key("https://example.com/gone")),
            at_ms: future,
        });
        store.tombstone_floor_ms = future;
        store.history_cleared_ranges.push(HistoryClearRange {
            from_ms: future,
            to_ms: future + 1000,
        });
        store.history_cleared_ranges.push(HistoryClearRange {
            from_ms: NOW - 500,
            to_ms: future,
        });
        let clean = store.sanitized(NOW);
        assert!(clean.tombstones.iter().all(|t| t.at_ms <= NOW));
        assert!(clean.tombstone_floor_ms <= NOW);
        assert!(
            clean
                .history_cleared_ranges
                .iter()
                .all(|r| r.from_ms <= NOW && r.to_ms <= NOW),
            "ranges clamp, future ranges drop: {:?}",
            clean.history_cleared_ranges
        );
        // A future clear watermark clamps instead of
        // suppressing every future visit forever.
        let store = NavStore {
            history_cleared_at: future,
            ..NavStore::default()
        };
        let mut clean = store.sanitized(NOW);
        assert_eq!(clean.history_cleared_at, NOW);
        assert!(
            clean.record_visit("https://example.com/new", "N", NOW + 1),
            "a visit after the clamped watermark records"
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn parse_nav_wrong_typed_field_is_corrupt_not_empty() {
        assert!(parse_nav("{\"bookmarks\":{\"a\":1}}").is_none());
        assert!(parse_nav("{\"history\":\"x\"}").is_none());
        assert!(parse_nav("{\"version\":\"3\"}").is_none());
        assert!(parse_nav("{\"bookmarks\":[]}").is_some());
        assert!(parse_nav("{}").is_none());
    }

    #[test]
    fn overflow_eviction_skips_known_failed_candidate() {
        let mut pv = PendingVisit::new();
        // Failed verdict for an absent id is remembered.
        pv.note_verdict(1, false, 0);
        for id in 1..=(MAX_PENDING_VISITS as u64) {
            assert!(pv
                .note_candidate(id, &format!("https://e.example/{id}"), false)
                .is_none());
        }
        // Overflow: oldest (id 1, known-failed) is dropped
        // WITHOUT being recorded; queue is back within cap.
        assert!(pv
            .note_candidate(99, "https://e.example/99", false)
            .is_none());
        // Next overflow evicts the oldest recordable (id 2).
        let rec = pv
            .note_candidate(100, "https://e.example/100", false)
            .expect("a recordable candidate evicts");
        assert_eq!(rec.url, "https://e.example/2");
    }
}
