//! Bookmarks + history store (0.41.0, Workstream B) — the
//! user's own navigation record: pages they bookmarked and
//! pages they visited. Pure core: no GUI deps, no clock of
//! its own (timestamps are injected by the caller as
//! milliseconds since the Unix epoch), no I/O beyond the
//! one file this module owns.
//!
//! REVAMP 03/09: frecency is a legacy places-style
//! model over a ≤10-timestamp ring per entry, with a
//! typed-visit count and the hidden rule for
//! all-error entries (see [`frecency_score`] and
//! [`NavStore::record_visit_full`]); the final replace
//! of every save goes through
//! `core::persist::durable_replace` (write-through +
//! bounded retry), and a replace-failed save leaves its
//! complete temp for the loader's promotion path.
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
//! (defaults) — and, since 0.41.1, a corrupt file is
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
//! http — but the shell never offers them for recording
//! since 0.41.1: their port + root token are per-session,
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
//! CAPS. History is capped at [`MAX_HISTORY`] entries;
//! past the cap the LOWEST-frecency entries are pruned,
//! with entries visited in the last 24 h protected while
//! any older candidate exists (revamp 03, R6).
//! Bookmarks are capped at [`MAX_BOOKMARKS`] by REFUSAL:
//! a new bookmark past the cap is not added, and an
//! existing bookmark is never auto-pruned (revamp 03,
//! R5). Titles are capped
//! at 512 chars and stripped of control characters; URLs
//! longer than [`MAX_NAV_URL_CHARS`] are not recorded.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Schema version of the nav file (independent of the
/// state file's schema — the two files evolve separately).
/// v2 (revamp 03): history entries gained the per-visit
/// timestamp ring, the typed-visit count and the
/// unproven flag — all serde-defaulted, so a v1 file
/// loads losslessly and a downgrade to a v1 binary drops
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

/// One bookmark: the URL, the title the page reported
/// when it was bookmarked (or the host fallback), and
/// when it was added (ms since the Unix epoch).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub added_at: u64,
}

/// How many per-visit timestamps one history entry
/// keeps (revamp 03, R1): the frecency sample window,
/// The `MAX_VISITS_TO_SAMPLE`-shape bound of the
/// legacy places model. At the history cap the rings cost ~160 KB
/// worst case.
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
    /// The last ≤[`MAX_RECENT_VISITS`] visit timestamps
    /// (ms since the Unix epoch, oldest first) — the
    /// frecency sample (revamp 03, R1). Serde-defaulted
    /// (empty = a pre-v2 entry; frecency then falls back
    /// to the single-sample shape over `last_visited`).
    #[serde(default)]
    pub recent_visits: Vec<u64>,
    /// How many of this entry's visits were typed /
    /// picked from the address bar (revamp 03, R2) — the
    /// strongest ranking signal both reference browsers
    /// keep. Serde-defaulted (0 = never typed).
    #[serde(default)]
    pub typed_visits: u32,
    /// The hidden rule (revamp 03, R3): every
    /// visit so far carried an HTTP error status, so the
    /// entry shows in history but is skipped by
    /// suggestions until a successful visit proves it.
    /// Serde-defaulted (false = proven).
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

/// One deletion tombstone
/// the canonical key of an entry the user deleted, and
/// when (ms since the Unix epoch). Tombstones are what
/// make a deletion survive [`merge_nav_stores`]: the
/// merge is a union, so without them a second process
/// holding the pre-deletion snapshot resurrects every
/// cleared/removed entry on its next save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub key: String,
    pub at_ms: u64,
}

/// Hard cap on persisted tombstones; past it the
/// oldest (by `at_ms`) are pruned.
pub const MAX_TOMBSTONES: usize = 512;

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
    /// The clear-history watermark:
    /// a history entry survives a merge /
    /// sanitize only when it was visited AFTER this
    /// instant. Serde-defaulted (0 = never cleared), so
    /// every pre-0.41.3 nav.json loads unchanged.
    #[serde(default)]
    pub history_cleared_at: u64,
    /// Per-entry deletion tombstones.
    /// Serde-defaulted, same as above.
    #[serde(default)]
    pub tombstones: Vec<Tombstone>,
    /// The largest `at_ms` of any tombstone ever pruned
    /// by the [`MAX_TOMBSTONES`] cap (REMASTER 04-F6).
    /// Pruning used to re-open the resurrection the
    /// tombstones exist to prevent: once a key's
    /// tombstone scrolled out of the cap, a stale second
    /// process still holding the entry resurrected it
    /// through the merge union. The floor survives the
    /// prune: in [`merge_nav_stores`], an entry present
    /// in only ONE side whose newest activity is at or
    /// below the OTHER side's floor is treated as
    /// deleted and dropped. Serde-defaulted (0 = nothing
    /// ever pruned), so pre-remaster files load unchanged.
    #[serde(default)]
    pub tombstone_floor_ms: u64,
}

impl Default for NavStore {
    fn default() -> Self {
        NavStore {
            version: NAV_SCHEMA_VERSION,
            bookmarks: Vec::new(),
            history: Vec::new(),
            history_cleared_at: 0,
            tombstones: Vec::new(),
            tombstone_floor_ms: 0,
        }
    }
}

/// Normalize a tombstone list in place: dedupe by key
/// keeping the max `at_ms`, sort by (`at_ms`, key) so
/// two runs agree, and cap at [`MAX_TOMBSTONES`]
/// pruning the oldest by `at_ms`. Returns the largest
/// `at_ms` the cap pruned (0 when nothing was pruned),
/// so the caller can advance its persisted
/// `tombstone_floor_ms` (REMASTER 04-F6): the pruned
/// records are gone, but the floor keeps their deletion
/// horizon enforceable in a later merge.
fn prune_tombstones(tombstones: &mut Vec<Tombstone>) -> u64 {
    let mut deduped: Vec<Tombstone> = Vec::with_capacity(tombstones.len());
    for t in tombstones.drain(..) {
        match deduped.iter_mut().find(|x| x.key == t.key) {
            Some(existing) => existing.at_ms = existing.at_ms.max(t.at_ms),
            None => deduped.push(t),
        }
    }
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

/// The canonical identity of a recorded URL.
/// Through 0.41.0 a record's
/// identity was its exact string, so one page split
/// into several entries across spellings that name the
/// same resource: fragment variants, a trailing-dot
/// host, an explicit default port, host case. The key
/// lowercases scheme+host (via `web_origin`, which also
/// fills the default port — dropped here), drops the
/// default port and one trailing host dot, and drops
/// the fragment; path and query stay byte-exact (they
/// are case-sensitive data). The STORED string is
/// untouched — the first-seen spelling is what the UI
/// shows and opens; the key only decides sameness.
/// Non-web URLs (file://) key on the string minus its
/// fragment.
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
            // an empty path
            // tail normalizes to "/" — `https://example.com`
            // and `https://example.com/` are one page and
            // now share one key (a query-only tail gets
            // the "/" in front of its `?` for the same
            // reason).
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

/// Is this URL one of Pico's internal pages in wry's
/// folded spelling, tolerant of the case/port/
/// trailing-dot variation WebView2 can hand us? `normalize_pico_url` folds
/// case-SENSITIVELY, so `https://PICO.start/`,
/// `https://pico.start:443/` and `https://pico.start./`
/// all escaped the recordability gate's internal test
/// through 0.41.0. This check is deliberately LOCAL to
/// the nav store — the shared fold feeds navigation
/// gates whose exact-spelling discipline is a security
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
    // Secret-bearing URLs are never recorded either: a
    // query or fragment carrying a true secret value
    // (core::tabcmd::has_persisted_secret, query AND
    // fragment) must not persist in history or bookmarks.
    // The STRICT predicate is the one wired here (round 3,
    // audit 02 F2): the loose `has_query_secret` was built
    // to over-fire for ephemeral screening (closed-tab
    // stack, new-Pico command line), and running it as the
    // recording gate silently deleted benign bookmarks
    // (`country_code`, `promo_code`, `?key=`, `?auth=`) on
    // load and silently refused new stars. Because this
    // gate is the single predicate every write path and
    // the sanitizer run, entries persisted before this rule
    // that carry a TRUE secret are dropped on load by
    // `sanitized` (history and bookmarks alike), benign
    // entries survive, and suggestions / history search
    // can never surface a true-secret entry.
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
/// page was DISPLAYED at its URL (0.41.2)? The verdict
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
/// This replaces the 0.41.1 gate (Front B F1), which
/// compared the committed URL against the tab's "last
/// failed source" — a mark written by a SEPARATE event
/// stream, keyed by the core's LIVE Source property
/// read at dispatch time (the completed args carry no
/// URL). When a new navigation started before the
/// previous page finished loading — the normal pattern
/// on a slow connection, where a page is clickable
/// seconds before NavigationCompleted fires — the
/// aborted navigation's failure verdict was stamped
/// with the NEW page's URL (Source advances before
/// ContentLoading), and the new page's own record was
/// then refused. First navigations in a fresh tab
/// survived (empty mark); later ones were refused
/// whenever a matching mark existed. See BUILD_NOTES
/// (0.41.2). Per-tab session history never consults
/// this: Back must keep working to and from error
/// pages.
pub fn verdict_records_visit(success: bool, http_status: i32) -> bool {
    success || http_status != 0
}

/// One tab's pending history visits (0.41.2; the
/// id-keyed candidate queue). A navigation has committed (its page is
/// displayed), but its completion verdict has not been
/// processed yet. The commit STASHES the URL here
/// instead of recording at once; the verdict decides
/// it via [`PendingVisit::note_verdict`].
///
/// Through 0.41.2 this was a SINGLE slot: the verdict
/// carries no URL, so it decided whatever candidate
/// happened to be current — and the pairing argument
/// ("a verdict is always processed before the next
/// commit") was a queue-order assumption about the
/// shell, not a property of the data. Candidates and
/// verdicts are now paired by the navigation's own id
/// (`nav_id`, supplied by the shell): a verdict finds
/// ITS candidate by id, wherever it sits in the queue,
/// so interleaved commits can never stamp one
/// navigation's verdict onto another's URL. A verdict
/// for an id that is not queued (already flushed or
/// evicted) decides NOTHING ([`VerdictOutcome::NoMatch`]).
/// A candidate still pending when the tab goes away
/// is flushed as a record by [`PendingVisit::flush_all`]
/// — it committed and displayed. A lost verdict
/// therefore degrades to recording (the pre-0.41.1
/// behavior), never to silence; a candidate pushed out
/// of the bounded queue is returned by
/// [`PendingVisit::note_candidate`] for the same
/// immediate recording (the lost-verdict doctrine).
#[derive(Debug, Default, Clone)]
pub struct PendingVisit {
    queue: Vec<(u64, String, bool)>,
    /// Polish F14: nav ids whose verdict is KNOWN to have
    /// failed (a transport failure proved no page was
    /// displayed). A candidate is normally removed by its own
    /// verdict, but a verdict can also arrive for an id whose
    /// candidate was already flushed/evicted in a race; the
    /// flush paths consult this set so a known-failed candidate
    /// is never recorded after the fact. Bounded like the queue.
    failed_verdicts: Vec<u64>,
}

/// One flushed candidate, ready to record (revamp 03):
/// the URL and whether its navigation was typed /
/// picked from the address bar (the R2 signal, stashed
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

/// What one verdict did to its candidate (0.41.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictOutcome {
    /// The verdict proves a page was displayed: record
    /// this URL. The verdict's own `success` /
    /// `http_status` ride along (revamp 03, R3) so the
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

    /// Polish F14: has a verdict already proved navigation
    /// `nav_id` displayed no page?
    pub fn has_failed_verdict(&self, nav_id: u64) -> bool {
        self.failed_verdicts.contains(&nav_id)
    }

    /// A navigation committed: `(nav_id, url, typed)`
    /// becomes a pending candidate (`typed` = the
    /// navigation was submitted from the address bar /
    /// a suggestion pick, revamp 03 R2). A repeat
    /// `nav_id` replaces its URL in place (same queue
    /// position). When the queue exceeds
    /// [`MAX_PENDING_VISITS`], the OLDEST candidate is
    /// evicted and returned for immediate recording (the
    /// lost-verdict doctrine); otherwise `None`.
    pub fn note_candidate(&mut self, nav_id: u64, url: &str, typed: bool) -> Option<PendingRecord> {
        if let Some(slot) = self.queue.iter_mut().find(|(id, _, _)| *id == nav_id) {
            slot.1 = url.to_string();
            slot.2 = typed;
            return None;
        }
        self.queue.push((nav_id, url.to_string(), typed));
        if self.queue.len() > MAX_PENDING_VISITS {
            let (_, url, typed) = self.queue.remove(0);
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
            // Polish F14: even with no candidate queued, a
            // failed verdict is remembered — a flush that
            // re-queues or still holds this navigation must
            // not record a visit the verdict system rejected.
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
            // Polish F14: remember the failure so a later
            // flush of a re-queued candidate for this id (or a
            // flush racing this verdict) cannot record it.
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
        // Polish F14: a candidate whose verdict is already
        // known-failed is dropped, never flushed into history.
        // Candidates with NO verdict still flush (the
        // lost-verdict doctrine above, incl. shutdown).
        let failed = std::mem::take(&mut self.failed_verdicts);
        self.queue
            .drain(..)
            .filter(|(id, _, _)| !failed.contains(id))
            .map(|(_, url, typed)| PendingRecord { url, typed })
            .collect()
    }
}

/// Case-insensitive substring match of an ALREADY-LOWERCASED
/// query (`q`, produced once per search by the caller) against
/// a record's title, URL, and host. An empty query matches
/// everything (the dropdown's "just focused" shape and the
/// history page's unfiltered list both rely on it).
///
/// PERF (0.41.2): through 0.41.1 this function lowercased the
/// QUERY on every call — one allocation per store entry per
/// keystroke — on top of the per-entry title/URL lowercases.
/// The query lowercase is now hoisted to the two call sites
/// (computed once per search, not once per entry); the three
/// disjuncts below are the original expressions verbatim
/// (`str::to_lowercase` is kept rather than a hand-rolled
/// lowering: it alone applies the Greek final-sigma context
/// rule). An allocation-free ASCII byte scan was tried and
/// REVERTED on measurement: it replaced memchr-backed
/// `str::contains` with a naive window scan and made
/// miss-heavy searches slower. Equivalence is pinned by the
/// differential tests in `tests/perf_equiv.rs`.
// Lane D (F3): the query paths below run through the
// scratch matcher (`matches_scratch`); this original
// per-entry form is retained as the reference the
// scratch's differential test pins against.
#[allow(dead_code)]
fn matches_query(q: &str, title: &str, url: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    title.to_lowercase().contains(q) || url.to_lowercase().contains(q) || host_of(url).contains(q)
}

/// Perf (Lane D, F3): the per-query scratch for one entry —
/// its lowercase title, lowercase URL and host, computed
/// ONCE per query pass instead of once per `matches_query`
/// call (the old shape allocated two fresh Strings and ran
/// a host parse for every entry on every keystroke). The
/// scratch lives only for the duration of one
/// `search_history` / `suggestions` call, so there is no
/// cached copy to invalidate when an entry mutates. The
/// match verdict is byte-identical to `matches_query`:
/// the same `to_lowercase` results and the same `host_of`
/// result, merely hoisted out of the per-entry call.
struct QueryScratch {
    title_l: String,
    url_l: String,
    host: String,
}

fn query_scratch(title: &str, url: &str) -> QueryScratch {
    QueryScratch {
        title_l: title.to_lowercase(),
        url_l: url.to_lowercase(),
        host: host_of(url),
    }
}

fn matches_scratch(q: &str, s: &QueryScratch) -> bool {
    if q.is_empty() {
        return true;
    }
    s.title_l.contains(q) || s.url_l.contains(q) || s.host.contains(q)
}

/// The recency weight of ONE visit at a given age —
/// the legacy places bucket curve (revamp 03,
/// R1; the reference query anchors are the same numbers):
///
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
/// (revamp 03, R3)? A successful navigation is never an
/// error visit; an unsuccessful one with a 4xx/5xx
/// status is — it displayed the server's error page,
/// not a page the user can rely on being suggestible.
fn verdict_is_error_visit(success: bool, http_status: i32) -> bool {
    !success && (400..=599).contains(&http_status)
}

/// The frecency score of one history entry at `now_ms`
/// (revamp 03, R1 — the legacy places model,
/// reimplemented from its published formula, never its
/// code): each SAMPLED visit (the entry's last
/// ≤[`MAX_RECENT_VISITS`] timestamps) contributes the
/// bucket weight of ITS OWN age; the sampled mean is
/// then scaled by the TOTAL visit count —
///
/// ```text
/// points   = Σ bucket_weight(age of sampled visit)
/// score    = ceil(visits * points / sampled) + typed_visits * 100
/// ```
///
/// The pre-revamp formula multiplied the total count by
/// the LAST visit's weight alone, so one fresh visit
/// resurrected a hundred ancient ones at full weight;
/// here 100 ancient visits + 1 fresh one sample as
/// 1 fresh + 9 ancient and score an order of magnitude
/// lower. A pre-v2 entry (empty ring) falls back to the
/// single-sample shape: `visits * bucket_weight(age of
/// last_visited)`. The typed term is R2's flat bonus
/// (The reference model weights a typed visit ×20 a link visit;
/// the count of typed visits is what Pico stores, so
/// the bonus is per typed visit at the base weight).
/// Ordering ties break on `last_visited` (newer first),
/// then URL ascending — the full ordering is total, so
/// two runs over the same store always agree (pinned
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
    let base = (entry.visits as u64)
        .saturating_mul(points)
        .div_ceil(sampled.max(1));
    base.saturating_add((entry.typed_visits as u64).saturating_mul(100))
}

/// Polish F11: what a bookmark toggle actually did.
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
    /// untrusted): drop unrecordable URLs, clean titles,
    /// fill empty titles with the fallback, dedupe by
    /// canonical key (bookmarks keep the first/newest;
    /// history merges duplicates by summing visits and
    /// taking the latest visit/title), re-sort both
    /// lists newest-first, and enforce both caps.
    /// `now_ms` is the caller's clock (this module keeps
    /// none of its own): timestamps from the future are
    /// clamped to it (through
    /// 0.41.0 a hand-grown future `last_visited` pinned
    /// an entry to the top of the recency sort and the
    /// frecency table indefinitely).
    pub fn sanitized(mut self, now_ms: u64) -> Self {
        self.version = NAV_SCHEMA_VERSION;
        // a loaded store
        // self-cleans against its own deletion record —
        // the same survival filters `merge_nav_stores`
        // applies (see there for the rules and the
        // same-millisecond caveat). Tombstones are
        // normalized first so the lookups below see one
        // entry per key at its max `at_ms`.
        let pruned_floor = prune_tombstones(&mut self.tombstones);
        self.tombstone_floor_ms = self.tombstone_floor_ms.max(pruned_floor);
        let tombstone_at: std::collections::HashMap<&str, u64> = self
            .tombstones
            .iter()
            .map(|t| (t.key.as_str(), t.at_ms))
            .collect();
        // PERF (0.41.2): both dedupe passes below used to
        // recompute the canonical key of every already-kept
        // entry for every candidate — O(N²) key computations
        // (a key is a URL parse plus allocations), measured
        // at ~0.3–8.7 s for a full store on the bench host.
        // Keys are now computed once per entry and carried in
        // a set/index map; the kept set never holds two
        // entries with the same key, so set membership /
        // first-index lookup is exactly the old linear scan's
        // verdict. Pinned by the differential tests in
        // `tests/perf_equiv.rs`.
        let mut bookmarks: Vec<Bookmark> = Vec::new();
        let mut bookmark_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for mut b in self.bookmarks {
            if !is_recordable_url(&b.url) {
                continue;
            }
            let key = canonical_nav_key(&b.url);
            // a bookmark survives only
            // when it was added after its tombstone.
            if let Some(&at) = tombstone_at.get(key.as_str()) {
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
        // sort by added_at
        // (through 0.41.0 bookmarks were ordered by file
        // position; the history half already sorted).
        // Revamp 03 (R5): NO truncation — bookmarks are
        // never auto-pruned, here or anywhere (the
        // reference expiration policy refuses to expire a
        // bookmarked page outright); the cap is enforced by REFUSING a
        // new bookmark in `toggle_bookmark`, never by
        // silently dropping an existing one.
        bookmarks.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.url.cmp(&b.url)));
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
            // Revamp 03 (R1): normalize the frecency
            // ring — timestamps clamped to now like
            // `last_visited`, sorted oldest-first,
            // capped at the sample bound.
            for ts in e.recent_visits.iter_mut() {
                *ts = (*ts).min(now_ms);
            }
            e.recent_visits.sort_unstable();
            if e.recent_visits.len() > MAX_RECENT_VISITS {
                e.recent_visits
                    .drain(..e.recent_visits.len() - MAX_RECENT_VISITS);
            }
            // a history entry survives
            // only when visited after the clear watermark
            // AND after its tombstone (when one exists).
            if e.last_visited <= self.history_cleared_at {
                continue;
            }
            let key = canonical_nav_key(&e.url);
            if let Some(&at) = tombstone_at.get(key.as_str()) {
                if e.last_visited <= at {
                    continue;
                }
            }
            if let Some(&idx) = history_index.get(&key) {
                let existing = &mut history[idx];
                existing.visits = existing.visits.saturating_add(e.visits);
                // Revamp 03: the dedupe merge sums the
                // typed counts like the visit counts,
                // unions the frecency rings, and keeps
                // the entry unproven only when BOTH
                // spellings are unproven.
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
        // Revamp 03 (R6): the cap prunes by VALUE
        // (lowest frecency first, recent entries
        // protected), not by a blind tail truncate.
        self.prune_history(now_ms);
        self
    }

    /// Prune history down to [`MAX_HISTORY`] by value
    /// (revamp 03, R6 — the reference expiration shape,
    /// scaled): victims are the LOWEST-frecency entries;
    /// an entry visited within the last 24 h is never
    /// pruned while any older candidate exists. Ties
    /// break oldest-visited first, then URL descending,
    /// so the victim set is a total, deterministic
    /// function of the store and `now_ms`. A bookmarked
    /// page's HISTORY entry may prune — the bookmark
    /// itself is a separate record and always survives
    /// (R5).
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
        // Canonical identity (0.41.1, Front B F5): a
        // spelling variant of a bookmarked page IS the
        // bookmark.
        let key = canonical_nav_key(url);
        // Revamp 03 (G8, prefilter half): every stored
        // key is computed exactly once into a vector up
        // front; the scan below is a plain string
        // compare, never a re-parse per comparison.
        let keys: Vec<String> = self
            .bookmarks
            .iter()
            .map(|b| canonical_nav_key(&b.url))
            .collect();
        keys.contains(&key)
    }

    /// The stored entries' canonical keys, computed
    /// once (revamp 03, G8 prefilter): used by the one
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

    /// Record a deletion tombstone for `key` at
    /// `now_ms`: deduped by
    /// key keeping the max `at_ms`, capped by
    /// [`prune_tombstones`].
    fn push_tombstone(&mut self, key: &str, now_ms: u64) {
        match self.tombstones.iter_mut().find(|t| t.key == key) {
            Some(existing) => existing.at_ms = existing.at_ms.max(now_ms),
            None => self.tombstones.push(Tombstone {
                key: key.to_string(),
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
        self.tombstones
            .retain(|t| !(t.key == key && t.at_ms <= now_ms));
    }

    /// Toggle one URL's bookmark. Returns the NEW state
    /// (`true` = now bookmarked). An unrecordable URL
    /// changes nothing and returns `false`.
    /// Polish F11: the distinguishable outcome of a bookmark
    /// toggle — a cap refusal is NOT an un-bookmark, and the
    /// shell needs to tell them apart to give feedback.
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
        // Revamp 03 (R5): at the cap a NEW bookmark is
        // REFUSED — the caller's star simply does not
        // light — instead of the pre-revamp truncate,
        // which silently destroyed the oldest bookmark.
        // Bookmarks are never auto-pruned, anywhere.
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            return false;
        }
        // bookmarking is a fresh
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

    /// Remove one bookmark AND tombstone its canonical
    /// key at `now_ms` (the
    /// `now_ms` parameter follows this module's standing
    /// pattern: no clock of its own, callers inject time
    /// exactly as `record_visit`/`toggle_bookmark`
    /// already did; the remove/clear verbs were the only
    /// ones taking no time, because through 0.41.2 a
    /// deletion needed no timestamp). A tombstone is
    /// pushed only when an entry was actually removed:
    /// a remove that matched nothing (a toggle's probe,
    /// a stale UI row) must not suppress another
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

    /// Record one visit. Returns `true` when the store
    /// changed (a new entry, or an in-place update).
    /// Unrecordable URLs change nothing. This plain
    /// shape is a proven, untyped visit (the shape every
    /// pre-revamp caller and test uses); the verdict
    /// path records through [`NavStore::record_visit_full`].
    pub fn record_visit(&mut self, url: &str, title: &str, now_ms: u64) -> bool {
        self.record_visit_full(url, title, now_ms, false, None)
    }

    /// Record one visit with its revamp-03 signals:
    /// `typed` (the navigation was submitted from the
    /// address bar / a suggestion pick, R2) and
    /// `verdict` — `Some((success, http_status))` from
    /// the navigation's own completion verdict, or
    /// `None` for a verdict-less flush record (tab/app
    /// close, queue eviction). The hidden rule (R3): an
    /// entry whose visits ALL carried an HTTP error
    /// status is `unproven` — shown in history, skipped
    /// by suggestions; the first non-error visit proves
    /// it. A `None` verdict counts as proven (the
    /// degrade-to-record doctrine: flush records must
    /// never hide a dev-server page that merely closed
    /// before its verdict landed).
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

    /// Polish F14 (flow B): a verdict-less FLUSH record (tab
    /// close, app close, next-navigation CommitStart). Unlike a
    /// verdict-confirmed record, a flush record must respect the
    /// `history_cleared_at` watermark: when the caller knows the
    /// visit began at or before the clear (`began_at_ms`), a
    /// flush landing after the clear must not resurrect it. The
    /// shell passes its flush watermark check through
    /// [`NavStore::flush_record_allowed`]; this entry point
    /// refuses when the store's watermark is newer than the
    /// visit's own start stamp carried in `now_ms` semantics —
    /// see the shell helper, which only calls this when the
    /// pending visit predates the clear.
    pub fn record_visit_flush(&mut self, url: &str, title: &str, now_ms: u64, typed: bool) -> bool {
        self.record_visit_inner(url, title, now_ms, typed, None, true)
    }

    /// Polish F14: may a flush-originated record for a visit
    /// that STARTED at `began_at_ms` be recorded, given the
    /// clear watermark? A visit that began at or before the
    /// last clear belongs to the cleared history.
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
        // Polish F14: a flush-originated record whose visit
        // stamp is at or before the clear watermark belongs to
        // the history the user cleared — refuse it here, at the
        // record layer, not only in `sanitized`/merge.
        if flush_originated
            && self.history_cleared_at > 0
            && now_ms <= self.history_cleared_at
            && !self.flush_record_allowed(now_ms)
        {
            return false;
        }
        let error_visit = verdict
            .map(|(success, status)| verdict_is_error_visit(success, status))
            .unwrap_or(false);
        let title = clean_title(title);
        let key = canonical_nav_key(url);
        // a fresh visit supersedes a
        // deletion of the same key (see drop_tombstone).
        self.drop_tombstone(&key, now_ms);
        // Revamp 03 (G8, perf-amended): the position
        // scan exits at the first canonical match — the
        // store is most-recent-first, so a repeat visit
        // finds its entry within the first few positions.
        // (The first G8 shape computed every stored key
        // up front; the coordinator's bench caught that
        // making EVERY record pay a full-store pass —
        // ~6 ms per call at the 2,000-entry cap against
        // the early-exit scan's amortized ~50 µs. The
        // prefilter survives where a scan is exhaustive
        // by nature: `remove_history`'s retain.)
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
        // Cap: prune by value (R6), never a blind tail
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
    /// canonical key at `now_ms` (see `remove_bookmark` for the timestamp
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
        // Perf (Lane D, F3): one scratch per entry per pass.
        self.history
            .iter()
            .filter(|e| matches_scratch(&q, &query_scratch(&e.title, &e.url)))
            .cloned()
            .collect()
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
        let mut out: Vec<Suggestion> = Vec::new();
        for b in &self.bookmarks {
            if out.len() >= limit {
                return out;
            }
            // Perf (Lane D, F3): scratch built once per entry.
            if matches_scratch(&q, &query_scratch(&b.title, &b.url)) {
                out.push(Suggestion {
                    url: b.url.clone(),
                    title: b.title.clone(),
                    kind: SuggestionKind::Bookmark,
                });
            }
        }
        // PERF (0.41.2): the bookmark/history dedupe used to
        // recompute BOTH sides' canonical keys for every
        // (bookmark × history-entry) comparison — O(B·H) key
        // computations, each a URL parse plus allocations.
        // The bookmark keys are now computed once into a set
        // and each history entry's key once: membership in
        // the set is exactly the old `any(==)` verdict. The
        // empty-set short-circuit preserves the old cost
        // profile when no bookmark matched (the old `any()`
        // over an empty `out` computed no keys at all).
        //
        // Revamp 03 (G8 + R3 + R2, perf-amended):
        // unproven entries (all visits so far were HTTP
        // errors) are skipped here and ONLY here — the
        // history page and Recent tiles still show them.
        // Canonical keys are computed only for entries
        // that pass the text filters, and only when a
        // bookmark actually matched (the dedupe is their
        // only consumer): canonicalizing the whole store
        // on every keystroke cost ~2.7 ms at the cap for
        // a filter that usually keeps a handful of rows.
        let bookmark_keys: std::collections::HashSet<String> =
            out.iter().map(|s| canonical_nav_key(&s.url)).collect();
        // Perf (Lane D, F3): the scratch pass runs once over
        // the store; frecency scores are then precomputed
        // ONCE per surviving entry and carried into the sort,
        // instead of being recomputed on both sides of every
        // comparison. The comparator below applies the exact
        // original ordering keys in the exact original order,
        // so the sorted result is byte-identical.
        let mut hist: Vec<(&HistoryEntry, u64)> = self
            .history
            .iter()
            .filter(|e| !e.unproven)
            .filter(|e| matches_scratch(&q, &query_scratch(&e.title, &e.url)))
            .filter(|e| {
                bookmark_keys.is_empty() || !bookmark_keys.contains(&canonical_nav_key(&e.url))
            })
            .map(|e| (e, frecency_score(e, now_ms)))
            .collect();
        hist.sort_by(|(a, a_score), (b, b_score)| {
            // R2: the comparator principle —
            // has-been-typed beats never-typed, ahead of
            // the frecency order itself.
            (b.typed_visits > 0)
                .cmp(&(a.typed_visits > 0))
                .then_with(|| b_score.cmp(a_score))
                .then_with(|| b.last_visited.cmp(&a.last_visited))
                .then_with(|| a.url.cmp(&b.url))
        });
        for (e, _score) in hist {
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

/// Parse a nav file's text: strict first (the shape
/// Pico writes), then the tolerant per-entry parse
/// (through 0.41.0 the
/// all-or-nothing struct parse let ONE malformed entry
/// poison the whole file: every bookmark and every
/// history entry gone for one bad row).
fn parse_nav(text: &str) -> Option<NavStore> {
    if let Ok(store) = serde_json::from_str::<NavStore>(text) {
        return Some(store);
    }
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let mut store = NavStore::default();
    if let Some(v) = obj.get("version").and_then(|v| v.as_u64()) {
        store.version = v as u32;
    }
    if let Some(arr) = obj.get("bookmarks").and_then(|v| v.as_array()) {
        store.bookmarks = arr
            .iter()
            .filter_map(|e| serde_json::from_value::<Bookmark>(e.clone()).ok())
            .collect();
    }
    if let Some(arr) = obj.get("history").and_then(|v| v.as_array()) {
        store.history = arr
            .iter()
            .filter_map(|e| serde_json::from_value::<HistoryEntry>(e.clone()).ok())
            .collect();
    }
    // the deletion record rides the
    // tolerant parse too — a file whose strict parse
    // failed on one entry must not lose its tombstones
    // with it.
    if let Some(v) = obj.get("history_cleared_at").and_then(|v| v.as_u64()) {
        store.history_cleared_at = v;
    }
    if let Some(arr) = obj.get("tombstones").and_then(|v| v.as_array()) {
        store.tombstones = arr
            .iter()
            .filter_map(|e| serde_json::from_value::<Tombstone>(e.clone()).ok())
            .collect();
    }
    // REMASTER 04-F6: the prune floor rides the tolerant
    // parse too, for the same reason as the tombstones.
    if let Some(v) = obj.get("tombstone_floor_ms").and_then(|v| v.as_u64()) {
        store.tombstone_floor_ms = v;
    }
    Some(store)
}

/// Move an unusable nav file aside:
/// through 0.41.0 a corrupt file was left
/// in place and the in-memory store started empty — so
/// the FIRST save of the session (a window close saves
/// unconditionally) silently overwrote the only copy of
/// the user's record with near-empty defaults. The
/// corrupt bytes now move to `nav.json.corrupt` at load
/// time, before any save can happen; a previous
/// quarantine is replaced (the newest corruption is the
/// interesting one). Best-effort: a failed rename leaves
/// the file where it was and changes nothing else.
fn quarantine_corrupt(path: &Path) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "nav.json".to_string());
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

/// The save temps sitting next to the nav file
/// (`nav.json.<pid>.tmp` — see `save_to`), newest first.
/// the state loader has
/// recovered interrupted saves from temps since v28;
/// the nav loader never looked, so a crash between the
/// temp's fsync and its rename lost the newest store
/// even though a complete copy sat beside the file.
fn temp_siblings(path: &Path) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else {
        return Vec::new();
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "nav.json".to_string());
    let prefix = format!("{name}.");
    let mut temps: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.starts_with(&prefix) && fname.ends_with(".tmp") {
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
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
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
            .map(|t| temp_age_ms(t, now_ms) > STALE_TEMP_MS)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(&temp);
        }
    }
}

/// Promote the newest COMPLETE save temp over a missing
/// or corrupt main file (0.41.1, Front B F10). Returns
/// the recovered store; the temp is renamed onto the
/// real path (best-effort — the store is returned either
/// way, and the next save rewrites the file properly).
fn recover_from_temp(path: &Path, now_ms: u64) -> Option<NavStore> {
    for temp in temp_siblings(path) {
        let Ok(text) = std::fs::read_to_string(&temp) else {
            continue;
        };
        if let Some(store) = parse_nav(&text) {
            let _ = std::fs::rename(&temp, path);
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
    // REMASTER 04-F6: capture each side's key sets BEFORE
    // the union — the floor filter below needs to know
    // which entries exist in only one side.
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
    // PERF (0.41.2): same O(N²)-key trap as `sanitized` —
    // the membership/find scans recomputed the canonical
    // key of every entry already in `out` for every disk
    // entry. Keys are now computed once per entry: a set
    // for bookmarks (updated as disk extras land, exactly
    // like the old scan over the growing `out`) and a
    // first-index map for history (the old `find` returns
    // the FIRST match; the map is built first-wins and
    // extended as disk extras are pushed). Pinned by the
    // differential tests in `tests/perf_equiv.rs`.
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
                // Revamp 03: the new fields merge by the
                // same shared-base rules — typed counts
                // MAX (never sum, like visits), rings
                // union, and an entry is unproven only
                // when BOTH sides are (either side's
                // successful visit proves it).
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
    // the union above is
    // deletion-blind — a store that still holds an entry
    // another process cleared or removed would resurrect
    // it here. The merged deletion record is the max
    // clear watermark plus the union of both sides'
    // tombstones; the merged entries are then filtered
    // by it: a history entry survives iff it was visited
    // after the watermark AND after its key's tombstone
    // (when one exists); a bookmark survives iff it was
    // added after its key's tombstone. Causality within
    // the SAME millisecond is not representable in these
    // stamps — a delete and a re-visit stamped with the
    // same `now_ms` resolve to the deletion (the strict
    // `>` survival rule), which is the safe direction
    // for a privacy record.
    // REMASTER 04-F6: the floor filter. An entry present
    // in only ONE side, whose newest activity is at or
    // below the OTHER side's tombstone floor, falls in
    // the horizon of tombstones that side pruned away —
    // it is treated as deleted and dropped, instead of
    // resurrecting through the union. An entry present
    // in BOTH sides is untouched by this rule (both
    // processes hold it live), and an entry newer than
    // the other side's floor postdates every pruned
    // deletion, so it survives as a genuine record.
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
    out.history.retain(|e| {
        e.last_visited > cleared_at
            && tombstone_at
                .get(canonical_nav_key(&e.url).as_str())
                .is_none_or(|&at| e.last_visited > at)
    });
    out.bookmarks.retain(|b| {
        tombstone_at
            .get(canonical_nav_key(&b.url).as_str())
            .is_none_or(|&at| b.added_at > at)
    });
    out
}

/// Save with the two-process merge:
/// Move to New Window spawns a second
/// Pico, and through 0.41.0 both processes saved their
/// startup snapshot over the same file — whichever
/// saved last silently erased the other's whole
/// session of bookmarks and history. The save now
/// re-reads the on-disk store under a lock file
/// (`nav.lock`, the downloads SaveLock discipline) and
/// merges before writing, so neither process's records
/// are lost. (The in-memory store is not updated with
/// the merged result; the other process's entries
/// appear at next launch, and every later save merges
/// again, so nothing is ever overwritten away.)
/// Perf (Lane D, F1): the stat-guard fast path for
/// `save_merged`. This process remembers, per nav file, the
/// fingerprint of the bytes it last wrote there — length,
/// mtime, and an FNV-1a hash of the serialized bytes — plus
/// the sanitized store those bytes hold. On a later save,
/// if the file on disk still matches that fingerprint
/// exactly (stat first, then a hash of the bytes), the
/// load + parse of the on-disk store is skipped: the disk
/// store IS the remembered store. ANY mismatch or doubt —
/// different length, different mtime, different hash, an
/// unreadable file, no memory of writing it — takes the
/// full load + merge path below, so a second process's
/// records are never overwritten away (the two-process
/// safety the merge exists for is the invariant; the fast
/// path only ever fires on a file provably untouched since
/// this process wrote it).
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

/// How many saves have taken the F1 fast path in this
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
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "nav.json".to_string());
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
    let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let _lock = crate::core::download::SaveLock::acquire_named(&dir, "nav.lock");
    // F1 fast path: the file is provably the one this
    // process last wrote (length + mtime + content hash
    // all match the memory), so the disk store is the
    // remembered store — no load, no parse.
    if let Some((len, mtime, hash, remembered, pure)) = last_written_get(path) {
        let stat_matches = std::fs::metadata(path)
            .map(|m| m.len() == len && m.modified().ok() == Some(mtime))
            .unwrap_or(false);
        if stat_matches {
            let hash_matches = std::fs::read(path)
                .map(|bytes| fnv1a(&bytes) == hash)
                .unwrap_or(false);
            if hash_matches {
                let merged = if pure && adopt {
                    // The adopting caller's store descends
                    // from the remembered one (see
                    // `LastWritten`): write it directly.
                    ours.clone()
                } else {
                    merge_nav_stores(ours, &remembered)
                };
                let written = merged.sanitized(now_ms);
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
        NavLoadOutcome::Loaded(disk) => merge_nav_stores(ours, &disk),
        _ => ours.clone(),
    };
    let written = merged.sanitized(now_ms);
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

/// `save_merged` for a caller that ADOPTS the result
/// (Lane D, F1): on success `ours` is replaced with the
/// merged, sanitized store that was actually written, so
/// this process's in-memory store and the file it last
/// wrote are the same lineage — the precondition for the
/// fast path's direct write on later saves. On error
/// `ours` is untouched.
pub fn save_merged_adopt(path: &Path, ours: &mut NavStore, now_ms: u64) -> std::io::Result<()> {
    let written = save_merged_impl(path, ours, now_ms, true)?;
    *ours = written;
    Ok(())
}

/// Write the store as JSON via a per-process temp
/// sibling, an fsync, and a durable replace — the house
/// discipline (`core::persist::durable_replace`): a
/// crash mid-write can never leave a torn file at the
/// real path. Revamp 03 (09 G2b): the temp is removed
/// ONLY when the WRITE phase failed (a torn temp must
/// never be promoted); when the write completed and
/// fsynced but the REPLACE phase failed — the AV-scanner
/// race the retry in `durable_replace` exists for — the
/// temp is LEFT in place, because it is exactly the
/// complete copy `recover_from_temp` promotes on the
/// next load. (Through the revamp this writer deleted
/// the temp on ANY failure, destroying its own recovery
/// copy; the state writer never did.) Revamp 03 (R4):
/// the serialization is compact, not pretty — at the
/// caps the pretty form roughly doubled the bytes every
/// save rewrote, for a file no human reads.
pub fn save_to(path: &Path, store: &NavStore) -> std::io::Result<()> {
    // Lane D (F1): a direct `save_to` write is not a
    // `save_merged` write the stat guard may trust — it is
    // exactly how another writer's save would look — so it
    // invalidates the guard for this path and the next
    // `save_merged` takes the full merge path.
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
        // Round 3 (audit 02 F2): the recording gate uses
        // the STRICT persisted-secret predicate, not the
        // loose ephemeral screen.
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
        // Round 3 (audit 02 F2): `sanitized` routes both
        // bookmarks and history through `is_recordable_url`,
        // so on load a benign-param entry survives and a
        // true-secret entry is scrubbed, in both lists.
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
        // Score function itself, at the bucket edges
        // (empty ring = the pre-v2 single-sample shape:
        // visits * bucket_weight(age of last_visited)).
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
        // The sampled model (R1): 101 visits whose last
        // 10 sample as 1 fresh + 9 ancient score
        // ceil(101 * 190 / 10) = 1919 — NOT the old
        // formula's 101 * 100 = 10100, where the single
        // fresh visit weighted the whole count.
        let mut sampled = e(101, 0);
        sampled.recent_visits = std::iter::once(NOW - 400 * DAY)
            .cycle()
            .take(9)
            .chain(std::iter::once(NOW))
            .collect();
        assert_eq!(frecency_score(&sampled, NOW), 1919);
        // The typed bonus (R2): +100 per typed visit.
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
    fn lane_d_f3_scratch_matches_reference_verdicts() {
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
        ];
        for (q, title, url) in cases {
            let scratch = query_scratch(title, url);
            assert_eq!(
                matches_query(q, title, url),
                matches_scratch(q, &scratch),
                "q={q} title={title} url={url}"
            );
        }
    }

    #[test]
    fn sanitized_drops_internal_and_merges_dupes() {
        let raw = NavStore {
            version: 99,
            // the F3 fields ride along at
            // their defaults (never cleared, no deletions).
            history_cleared_at: 0,
            tombstones: Vec::new(),
            tombstone_floor_ms: 0,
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
        assert_eq!(s.tombstones[0].key, canonical_nav_key("https://a.example/"));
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

    // -------------------------------------------------
    // REVAMP 03 — frecency ring / typed / hidden rule /
    // bookmark protection / value pruning; 09 G2b
    // -------------------------------------------------

    #[test]
    fn revamp_ring_is_bounded_and_typed_visits_count() {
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
    fn revamp_unproven_entries_hide_from_suggestions_until_a_success() {
        let mut s = NavStore::default();
        // A 404-only entry: recorded (the user saw the
        // server's error page) but unproven.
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
    fn revamp_typed_entries_rank_ahead_within_the_history_tier() {
        let mut s = NavStore::default();
        // A heavily visited untyped page…
        for _ in 0..50 {
            s.record_visit("https://clicked.example/", "Clicked", NOW - 1000);
        }
        // …and a once-typed page: typed-ness wins the
        // tier (the comparator principle, R2).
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
    fn revamp_bookmark_cap_refuses_new_and_never_prunes_existing() {
        let mut s = NavStore::default();
        for i in 0..MAX_BOOKMARKS {
            assert!(
                s.toggle_bookmark(&format!("https://b{i}.example/"), "B", NOW + i as u64),
                "bookmark {i} under the cap"
            );
        }
        assert_eq!(s.bookmarks.len(), MAX_BOOKMARKS);
        // At the cap the new bookmark is refused and —
        // the R5 point — the OLDEST bookmark survives.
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
    fn revamp_history_pruning_is_by_value_with_a_recency_protection() {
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
    fn revamp_v1_nav_file_loads_losslessly() {
        // A v1-shaped file: no ring / typed / unproven
        // fields anywhere, version 1.
        let dir = std::env::temp_dir().join(format!("pico-navstore-v1-{}", std::process::id()));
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
    fn revamp_replace_failure_keeps_the_complete_temp() {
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
    fn remaster_pruned_tombstone_floor_blocks_resurrection() {
        // REMASTER 04-F6, the audit scenario: a stale
        // process still holds an entry; the live process
        // deleted it, then >MAX_TOMBSTONES further
        // deletions scrolled its tombstone out of the
        // cap. The persisted floor must still stop the
        // merge from resurrecting the entry.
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
                .any(|t| t.key == canonical_nav_key(victim)),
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
}
