//! Filter-list acquisition.
//!
//! The public edition carries NO list content: the lists are
//! downloaded on first run from their canonical sources — the
//! same way uBlock Origin fetches them — and cached as plain
//! text in `<data dir>/lists/`. This module is the whole
//! policy: the closed source table, cache resolution, download
//! orchestration, and the validation every byte passes before
//! the Shield compiler may see it. The transport itself is
//! injected (the app passes a WinHTTP getter); everything here
//! is pure and host-testable.
//!
//! A sublist that cannot be fetched fails its parent list
//! whole — but never the other lists. Each list is
//! independent: it is cached the moment it validates, the
//! engine compiles from whatever valid lists are present
//! (partial coverage beats none on a slow or filtered
//! connection, where one unreachable host must not mean
//! zero protection and a multi-megabyte re-download on
//! every retry), and missing or stale lists keep retrying
//! in the background. Each list also has mirror URLs tried
//! in order, so one blocked host is not fatal either.
//!
//! Failure is fail-open by the Shield's standing law: the
//! caller logs the per-list reasons and keeps retrying
//! acquisition on a backoff (60 s, 2 m, 5 m, then every
//! 10 m) until the set is complete — while Pico works
//! normally with whatever coverage it has.

use std::path::Path;
use std::time::{Duration, SystemTime};

use super::shield::ShieldEngine;

/// One downloadable list: its cache file name, a plain
/// label for status text, its source URLs in try-order
/// (canonical first, then mirrors of the same list — the
/// only URLs the downloader will ever be pointed at), and
/// the hard size cap enforced while streaming and
/// re-checked here. Caps carry ~3–4× headroom over the
/// genuine sizes verified on 2026-11-02 (2,043,354 /
/// 1,444,742 / 471,693 / 184,591 raw bytes; mirrors
/// re-verified live 2026-12-21: ABP distribution
/// 2,199,823 / 1,458,136, jsDelivr 455,117 / 186,343),
/// so a list can grow substantially before a cap needs a
/// human decision.
pub struct ListSource {
    pub file_name: &'static str,
    pub label: &'static str,
    pub urls: &'static [&'static str],
    pub max_bytes: usize,
}

impl ListSource {
    /// The canonical (first) source URL.
    pub fn url(&self) -> &'static str {
        self.urls[0]
    }
}

const MIB: usize = 1024 * 1024;

/// The four list sources — EasyList, EasyPrivacy, and
/// uBlock Origin's filters + privacy lists. Mirrors: the
/// EasyList project's lists via Adblock Plus's official
/// distribution host, and uAssets via the jsDelivr CDN
/// (same repository content). A mirror is only ever a
/// fallback for the same list, and every byte from any
/// host passes the same validation (see SOURCES.md).
pub const LIST_SOURCES: &[ListSource] = &[
    ListSource {
        file_name: "easylist.txt",
        label: "EasyList",
        urls: &[
            "https://easylist.to/easylist/easylist.txt",
            "https://easylist-downloads.adblockplus.org/easylist.txt",
        ],
        max_bytes: 8 * MIB,
    },
    ListSource {
        file_name: "easyprivacy.txt",
        label: "EasyPrivacy",
        urls: &[
            "https://easylist.to/easylist/easyprivacy.txt",
            "https://easylist-downloads.adblockplus.org/easyprivacy.txt",
        ],
        max_bytes: 4 * MIB,
    },
    ListSource {
        file_name: "ublock-filters.txt",
        label: "uBlock filters",
        urls: &[
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt",
            "https://cdn.jsdelivr.net/gh/uBlockOrigin/uAssets@master/filters/filters.txt",
        ],
        // The cap bounds the EXPANDED list (parent +
        // inlined !#include sublists), not the 455 KB
        // parent file: expanded, uBlock filters is ~2.5 MB
        // (verified 2026-12-21). The old 2 MiB cap made
        // every expansion fail, which under the old
        // all-or-nothing acquisition meant no Shield for
        // anyone. 6 MiB keeps ~2.4x headroom.
        max_bytes: 6 * MIB,
    },
    ListSource {
        file_name: "ublock-privacy.txt",
        label: "uBlock privacy",
        urls: &[
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/privacy.txt",
            "https://cdn.jsdelivr.net/gh/uBlockOrigin/uAssets@master/filters/privacy.txt",
        ],
        max_bytes: MIB,
    },
];

/// Fetch order for missing/stale lists: smallest first, so
/// partial coverage installs as early as possible on a
/// slow link instead of after the multi-megabyte lists.
const FETCH_ORDER: [usize; 4] = [3, 2, 1, 0];

/// The host part of a source URL, for status/error text
/// (these URLs are public constants; no response content
/// is ever included).
pub fn url_host(url: &str) -> &str {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    rest.split('/').next().unwrap_or(rest)
}

/// The lists directory inside Pico's data dir.
pub fn lists_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("lists")
}

/// Byte-level gate: size within the source's cap, strict
/// UTF-8 (a leading BOM is stripped — some mirrors add one),
/// then the text shape check. `None` = never compiled, never
/// cached.
pub fn validate_list_bytes(bytes: &[u8], max_bytes: usize) -> Option<String> {
    if bytes.is_empty() || bytes.len() > max_bytes {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !validate_list_text(text) {
        return None;
    }
    Some(text.to_string())
}

/// Byte-level gate for an included sublist: the same size
/// cap and strict UTF-8 check as a top-level list (a leading
/// BOM is stripped), plus a check that the body is not an
/// HTML error page. Sublists carry no line-count floor and
/// no rule-ratio floor: a small sublist is a normal shape,
/// and the parent list's own validation and the compile
/// gate judge the expanded whole.
pub fn validate_sublist_bytes(bytes: &[u8], max_bytes: usize) -> Option<String> {
    if bytes.is_empty() || bytes.len() > max_bytes {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if looks_like_html_page(text) {
        return None;
    }
    Some(text.to_string())
}

/// Whether a body reads as an HTML page rather than list
/// text: the trimmed content opens with a markup marker, or
/// an HTML doctype / `<html` tag appears in the head region
/// (the first 1,024 characters, case-insensitive).
fn looks_like_html_page(text: &str) -> bool {
    if text.trim_start().starts_with('<') {
        return true;
    }
    let head: String = text.chars().take(1024).collect();
    let head = head.to_ascii_lowercase();
    head.contains("<!doctype") || head.contains("<html")
}

/// The shape of a filter list, as opposed to an HTML error
/// page or a truncated transfer: at least 100 lines, a
/// header/comment line near the top (`[Adblock …]` or a
/// `!`/`#` comment), and — across the first 400 content
/// lines — at least half that look like rules (they carry
/// `##`, `||`, `@@`, a `$` option string, or open with the
/// `/regex/` form). Deliberately loose about everything
/// else: the compiler's own accounting is the strict judge.
pub fn validate_list_text(text: &str) -> bool {
    if looks_like_html_page(text) {
        return false;
    }
    let mut lines = 0usize;
    let mut header_seen = false;
    let mut sampled = 0usize;
    let mut rule_like = 0usize;
    for (i, raw) in text.lines().enumerate() {
        lines += 1;
        let line = raw.trim();
        if i < 12
            && (line.starts_with("[Adblock") || line.starts_with('!') || line.starts_with('#'))
        {
            header_seen = true;
        }
        if line.is_empty() || line.starts_with('!') {
            continue;
        }
        if sampled < 400 {
            sampled += 1;
            if line.contains("##")
                || line.contains("||")
                || line.starts_with("@@")
                || line.contains('$')
                || line.starts_with('/')
            {
                rule_like += 1;
            }
        }
    }
    lines >= 100 && header_seen && sampled > 0 && rule_like * 2 >= sampled
}

/// The final sanity gate before a set of lists may drive
/// the Shield: the real compiler must account for a real
/// corpus. The floors are sized for PARTIAL coverage — a
/// single genuine list must install on its own (the
/// smallest, uBlock privacy, is ~3.4k lines) — while still
/// sitting far above anything an HTML page or a truncated
/// stub that slipped the shape check could produce. The
/// full set is ~200k lines / ~41k network rules, so these
/// floors only ever reject garbage.
fn compile_sane(texts: &[String]) -> Option<ShieldEngine> {
    let refs: Vec<&str> = texts.iter().map(std::string::String::as_str).collect();
    let engine = ShieldEngine::compile(&refs);
    let r = engine.report();
    // No cosmetic floor: uBlock privacy alone compiles
    // to 943 network rules but only 6 cosmetic rules
    // (verified 2026-12-21) — a cosmetic floor would
    // reject a genuine list. Lines + network rules are
    // the gate; the shape check already rejected pages.
    if r.total_lines >= 1_000 && r.network_rules + r.network_exceptions >= 500 {
        Some(engine)
    } else {
        None
    }
}

/// May a freshly downloaded list REPLACE the standing
/// cached copy of the same list? The shape check alone
/// accepts a ~100-line stub, and the combined-set compile
/// gate cannot see one list collapsing while the others
/// carry the totals — so a stub refresh (a truncated or
/// substituted response that still looks list-shaped)
/// must never overwrite a good multi-megabyte cache.
/// Two per-list checks, both far inside genuine-list
/// territory (the smallest shipped list is ~3.4k lines /
/// ~943 network rules, and genuine lists do not lose
/// three quarters of their bytes between refreshes):
/// the candidate compiles sane ON ITS OWN, and it is not
/// a drastic shrink against the standing copy. The
/// compiles-sane half gates a first-ever fetch too (see
/// the acquisition loop): with no standing cache a stub
/// must not be stored or counted Ready, or its fresh
/// mtime suppresses the retry that would replace it for
/// a whole TTL — partial coverage beats none only when
/// the partial list is a real list.
/// Cheap per-list sanity for a CACHED list, mirroring the
/// [`compile_sane`] floors (1,000 lines, 500 network rules)
/// without a full compile per list at launch: a cached
/// shape-valid stub must not count as Ready/complete, or
/// its fresh mtime suppresses the retry that would replace
/// it for a whole TTL. Network-ish = a non-comment line
/// that is not cosmetic/scriptlet family.
fn cached_list_sane(text: &str) -> bool {
    let mut lines = 0usize;
    let mut network = 0usize;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        lines += 1;
        // Cosmetic/scriptlet family in every spelling
        // (`##`, `#@#`, `#$#`, `#@$#`, `#?#`, `#@?#`):
        // the two-char prefixes cover them all. Counting
        // `#@$#` lines as network rules let a cosmetic-
        // only cache pass as coverage compile_sane
        // would reject.
        if line.starts_with('!')
            || line.starts_with('[')
            || line.contains("##")
            || line.contains("#@")
            || line.contains("#$")
            || line.contains("#?")
        {
            continue;
        }
        network += 1;
    }
    lines >= 1_000 && network >= 500
}

fn replacement_sane(standing: &str, candidate: &str) -> bool {
    candidate.len().saturating_mul(4) >= standing.len()
        && compile_sane(&[candidate.to_string()]).is_some()
}

/// `modified` is `None` when the platform cannot say — treated
/// as stale, so the refresh path gets its chance.
struct CachedList {
    text: String,
    modified: Option<SystemTime>,
}

/// Read one cache file within its byte cap: the metadata
/// length is checked before any read, and the read itself
/// is bounded to `max_bytes + 1`, so a planted or corrupted
/// huge cache file is refused without ever landing in
/// memory whole. Returns the bytes and the mtime from the
/// same metadata snapshot.
fn read_cache_file(path: &Path, max_bytes: usize) -> Option<(Vec<u8>, Option<SystemTime>)> {
    use std::io::Read;
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > max_bytes as u64 {
        return None;
    }
    let modified = meta.modified().ok();
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    Some((bytes, modified))
}

/// Read and validate ONE cached list. `None` = missing,
/// oversized, or corrupt — that list alone is treated as
/// absent; the others still serve.
fn load_cached_one(dir: &Path, src: &ListSource) -> Option<CachedList> {
    let path = dir.join(src.file_name);
    let (bytes, modified) = read_cache_file(&path, src.max_bytes)?;
    let text = validate_list_bytes(&bytes, src.max_bytes)?;
    Some(CachedList { text, modified })
}

/// Phase one of a set store: write one validated list to
/// its temp name and fsync it (a pid-unique temp name). The
/// temp is NOT moved over the target here — that is phase
/// two, so a whole set's temps can be ready before any
/// target changes. On failure the temp is removed and
/// `None` comes back.
fn prepare_one(dir: &Path, src: &ListSource, text: &str) -> Option<std::path::PathBuf> {
    use std::io::Write;
    // create_new with a retrying suffix: the pid-only name
    // is predictable, and File::create would truncate
    // through a pre-planted symlink/hardlink at that path.
    let mut tmp = dir.join(format!(".{}.{}.tmp", src.file_name, std::process::id()));
    let mut attempt = 0u32;
    let file = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => break Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
                tmp = dir.join(format!(
                    ".{}.{}.{}.tmp",
                    src.file_name,
                    std::process::id(),
                    attempt
                ));
            }
            Err(_) => break None,
        }
    };
    let mut file = file?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(tmp)
}

/// Phase two of a set store: move one prepared temp over
/// its target (the durable, retried replace — the shared
/// helper, `core::persist`). Best-effort: a failed replace
/// only means the next launch downloads again; the temp is
/// removed either way once this runs.
fn replace_prepared(dir: &Path, src: &ListSource, tmp: &Path) {
    let target = dir.join(src.file_name);
    if let Ok(meta) = std::fs::metadata(&target) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&target, perms);
        }
    }
    if crate::core::persist::durable_replace(tmp, &target).is_err() {
        let _ = std::fs::remove_file(tmp);
    }
}

/// Persist ONE validated list atomically: temp file +
/// fsync, then the durable replace over its target. A
/// crash or error mid-store leaves either the old list or
/// the new one, never a torn file, and never touches the
/// other lists. Best-effort: a failed store only means
/// the next launch downloads this list again.
fn store_one(dir: &Path, src: &ListSource, text: &str) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Some(tmp) = prepare_one(dir, src, text) {
        replace_prepared(dir, src, &tmp);
    }
}

/// Shortest refresh cadence a list header may ask for.
/// The ABP mirror declares `! Expires: 1 hours`; honoring
/// that literally would re-download megabytes hourly on a
/// slow link for no protection gain. One day is the floor:
/// a tiny declared TTL never turns into a download on
/// every launch.
const MIN_EXPIRES: Duration = Duration::from_secs(86_400);
/// Longest refresh cadence a list header may ask for: a
/// huge or infinite declared TTL never suppresses refresh
/// for longer than this.
const MAX_EXPIRES: Duration = Duration::from_secs(30 * 86_400);

/// The TTL a list asks for in its own header
/// (`! Expires: 4 days`), parsed from the first lines and
/// clamped to `MIN_EXPIRES`..=`MAX_EXPIRES`.
/// The shipped lists declare 4/5/7 days.
/// An absent or unparseable header falls back to
/// `DEFAULT_EXPIRES` at the call site.
pub fn parse_expires(text: &str) -> Option<Duration> {
    for line in text.lines().take(24) {
        let Some(rest) = line.trim().strip_prefix('!') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(value) = rest.strip_prefix("Expires:") else {
            continue;
        };
        let mut parts = value.split_whitespace();
        let n: f64 = parts.next()?.parse().ok()?;
        let unit = parts.next().unwrap_or("days");
        let secs = match unit {
            "day" | "days" => n * 86_400.0,
            "hour" | "hours" => n * 3_600.0,
            _ => return None,
        };
        if secs.is_nan() || secs <= 0.0 {
            return None;
        }
        let clamped = secs.clamp(MIN_EXPIRES.as_secs() as f64, MAX_EXPIRES.as_secs() as f64);
        return Some(Duration::from_secs(clamped as u64));
    }
    None
}

/// Is a cached list stale at `now` under its TTL? An
/// unknown mtime is stale (the refresh path gets its
/// chance), and so is a future mtime — clock skew or a
/// planted timestamp never suppresses refresh.
fn cache_is_stale(modified: Option<SystemTime>, ttl: Duration, now: SystemTime) -> bool {
    match modified {
        Some(m) => match now.duration_since(m) {
            Ok(age) => age > ttl,
            Err(_) => true,
        },
        None => true,
    }
}

/// Refresh cadence for a list whose header declares none:
/// the shortest cadence among the shipped lists.
const DEFAULT_EXPIRES: Duration = Duration::from_secs(4 * 86_400);

/// The injected list transport: given a URL and the byte
/// cap it returns the response body or a short error string.
type ListFetch<'a> = dyn Fn(&str, usize) -> Result<Vec<u8>, String> + 'a;

/// One fetched list, expanded, with the warning its
/// expansion produced (if any) carried back for the caller
/// to log — core has no log facade, and a warning printed
/// to stderr from a GUI process reaches no log at all.
struct ExpandedList {
    text: String,
    warning: Option<String>,
}

/// Resolve a downloaded list's `!#include` directives:
/// siblings come from the SAME directory as the URL that
/// actually served the parent (canonical or mirror), pass the sublist byte
/// validation under the parent's size cap (UTF-8 + cap +
/// not-an-HTML-page, with no top-level line-count or
/// rule-ratio floor), and are inlined by
/// [`super::shield::expand_includes_capped`] with its
/// cycle/depth guards and the parent's own byte cap as the
/// total expanded cap, so the cached expansion is always a
/// size the cache loader accepts back. `None` = a sublist
/// could not be fetched, did not validate, or the
/// expansion exceeded its caps, which fails the parent
/// list whole.
fn expand_downloaded(
    src: &ListSource,
    served_url: &str,
    text: &str,
    fetch: &ListFetch<'_>,
) -> Option<ExpandedList> {
    if !text.contains("!#include") {
        return Some(ExpandedList {
            text: text.to_string(),
            warning: None,
        });
    }
    let dir = served_url.rsplit_once('/')?.0;
    let outcome = super::shield::expand_includes_capped(
        text,
        &|name| {
            let url = format!("{dir}/{name}");
            let bytes = fetch(&url, src.max_bytes).ok()?;
            validate_sublist_bytes(&bytes, src.max_bytes)
        },
        src.max_bytes,
        super::shield::MAX_INCLUDE_COUNT,
    )?;
    let warning = if outcome.dropped > 0 {
        Some(format!(
            "shield lists: warning: {} include line(s) dropped by the expansion guards ({} sublist(s) resolved) in {}; the engine built from this list is partial",
            outcome.dropped, outcome.resolved, src.file_name
        ))
    } else {
        None
    };
    Some(ExpandedList {
        text: outcome.text,
        warning,
    })
}

/// Fetch one list from ONE source URL and everything it
/// needs: transport, byte validation, include expansion
/// (siblings resolved against this URL's directory). The
/// error string names the host and the transport's reason
/// (never response content).
fn fetch_from_url(
    src: &ListSource,
    url: &str,
    fetch: &ListFetch<'_>,
) -> Result<ExpandedList, String> {
    let host = url_host(url);
    let bytes = fetch(url, src.max_bytes).map_err(|e| format!("{host}: {e}"))?;
    let text = validate_list_bytes(&bytes, src.max_bytes)
        .ok_or_else(|| format!("{host}: downloaded data was not a valid filter list"))?;
    expand_downloaded(src, url, &text, fetch).ok_or_else(|| {
        format!(
            "{host}: a sublist of {} could not be fetched or failed validation",
            src.label
        )
    })
}

/// Fetch one list, trying its canonical URL then each
/// mirror in order. `on_try` fires before each attempt
/// with the host, for progress display. `gate` is the
/// per-list sanity check a downloaded candidate must
/// pass to be accepted from THIS host: a shape-valid
/// stub from the canonical host is a failure of that
/// host, not of the list, so the mirror gets its turn
/// before the list is given up on. On total failure
/// the error joins every host's reason, so the log and
/// the tooltip say exactly what failed where.
fn fetch_valid_expanded(
    src: &ListSource,
    fetch: &ListFetch<'_>,
    on_try: &dyn Fn(&str),
    gate: &dyn Fn(&str) -> Result<(), String>,
) -> Result<ExpandedList, String> {
    let mut reasons: Vec<String> = Vec::new();
    for url in src.urls {
        on_try(url_host(url));
        match fetch_from_url(src, url, fetch) {
            Ok(expanded) => match gate(&expanded.text) {
                Ok(()) => return Ok(expanded),
                Err(why) => reasons.push(format!("{}: {why}", url_host(url))),
            },
            Err(why) => reasons.push(why),
        }
    }
    Err(reasons.join("; "))
}

/// The outcome of one acquisition attempt.
pub enum AcquireOutcome {
    /// A compiled engine, ready to install (boxed: the
    /// engine is large and the unavailable path is not).
    /// May be PARTIAL coverage — see the report's `have`.
    Ready(Box<ShieldEngine>),
    /// No usable lists at all this attempt; the string is
    /// a short, log-safe reason (list labels, hosts and
    /// transport error text only — never response content).
    Unavailable(String),
}

/// One list's standing after (or during) an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListState {
    /// Present, valid, and fresh enough.
    Ready,
    /// A valid cached copy is serving, but its refresh
    /// failed; the string is the plain-words reason.
    Stale(String),
    /// No valid copy; the string is the plain-words reason
    /// the last fetch failed (empty before any attempt).
    Missing(String),
}

/// Per-list status for the log and the shell snapshot.
#[derive(Clone, Debug)]
pub struct ListStatus {
    pub label: &'static str,
    pub file_name: &'static str,
    pub state: ListState,
}

impl ListStatus {
    /// Plain-words one-liner, e.g. `EasyList ready` or
    /// `uBlock filters failed: could not resolve
    /// raw.githubusercontent.com`.
    pub fn describe(&self) -> String {
        match &self.state {
            ListState::Ready => format!("{} ready", self.label),
            ListState::Stale(why) => {
                format!("{} ready (refresh failed: {why})", self.label)
            }
            ListState::Missing(why) if why.is_empty() => {
                format!("{} missing", self.label)
            }
            ListState::Missing(why) => format!("{} failed: {why}", self.label),
        }
    }
}

/// Progress events during an attempt, for the shell's
/// status display. `Installed` fires the moment the
/// present set grows and compiles sane, so partial
/// protection goes live mid-attempt instead of after the
/// slowest list; the final outcome carries the same (or
/// a fuller) engine again.
pub enum AcquireEvent {
    Fetching {
        label: &'static str,
        host: String,
        /// 1-based position among the lists this attempt
        /// still has to fetch, and that count.
        index: usize,
        total: usize,
    },
    Installed {
        engine: Box<ShieldEngine>,
        have: usize,
        total: usize,
    },
}

/// One acquisition attempt plus everything the caller
/// needs to log and display: per-list statuses, coverage
/// counts, and whether this attempt made progress (a list
/// newly cached — the retry ladder resets on progress).
pub struct AcquireReport {
    pub outcome: AcquireOutcome,
    pub warnings: Vec<String>,
    pub statuses: Vec<ListStatus>,
    pub have: usize,
    pub total: usize,
    pub newly_cached: usize,
}

impl AcquireReport {
    /// Every list present (stale-but-serving counts).
    pub fn complete(&self) -> bool {
        self.have >= self.total
    }
    /// The joined per-list plain-words detail.
    pub fn detail(&self) -> String {
        self.statuses
            .iter()
            .map(ListStatus::describe)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// One acquisition attempt: each list independent, as
/// documented at the head of this module. `fetch` is the
/// transport: given a URL and the byte cap it returns the
/// response body or a short error string; it must itself
/// enforce the cap while streaming (this module re-checks
/// the length before validating). URLs are always from
/// the closed source table or a `!#include` sibling in a
/// serving URL's own directory — never anything else.
pub fn acquire_lists(cache_dir: &Path, fetch: &ListFetch<'_>) -> AcquireOutcome {
    acquire_lists_observed(cache_dir, fetch, &|_| {}).outcome
}

/// [`acquire_lists`] with its full report returned.
pub fn acquire_lists_reported(cache_dir: &Path, fetch: &ListFetch<'_>) -> AcquireReport {
    acquire_lists_observed(cache_dir, fetch, &|_| {})
}

/// [`acquire_lists_reported`] with progress events.
pub fn acquire_lists_observed(
    cache_dir: &Path,
    fetch: &ListFetch<'_>,
    observer: &dyn Fn(AcquireEvent),
) -> AcquireReport {
    acquire_lists_at(cache_dir, fetch, SystemTime::now(), observer)
}

/// Whatever valid lists are already cached, compiled, with
/// the coverage count — the app installs this immediately
/// at launch so protection (partial or full) is live
/// before the first network attempt. `None` when nothing
/// cached compiles sane.
pub fn compile_from_cache(cache_dir: &Path) -> Option<(ShieldEngine, usize)> {
    let texts: Vec<String> = LIST_SOURCES
        .iter()
        .filter_map(|src| load_cached_one(cache_dir, src).map(|c| c.text))
        .filter(|text| cached_list_sane(text))
        .collect();
    let have = texts.len();
    compile_sane(&texts).map(|engine| (engine, have))
}

/// [`acquire_lists_observed`] with the clock injected, so
/// the refresh cadence is host-testable without touching
/// file times.
fn acquire_lists_at(
    cache_dir: &Path,
    fetch: &ListFetch<'_>,
    now: SystemTime,
    observer: &dyn Fn(AcquireEvent),
) -> AcquireReport {
    let mut warnings: Vec<String> = Vec::new();
    // Standing cache, per list: a corrupt or missing file
    // is that list absent, never the set absent.
    let mut present: Vec<Option<String>> = Vec::with_capacity(LIST_SOURCES.len());
    let mut needs_fetch: Vec<bool> = Vec::with_capacity(LIST_SOURCES.len());
    for src in LIST_SOURCES {
        match load_cached_one(cache_dir, src) {
            // A cached stub is absent, however fresh: it
            // neither counts toward coverage nor suppresses
            // the fetch that replaces it.
            Some(cached) if cached_list_sane(&cached.text) => {
                let ttl = parse_expires(&cached.text).unwrap_or(DEFAULT_EXPIRES);
                needs_fetch.push(cache_is_stale(cached.modified, ttl, now));
                present.push(Some(cached.text));
            }
            _ => {
                needs_fetch.push(true);
                present.push(None);
            }
        }
    }
    let mut statuses: Vec<ListStatus> = LIST_SOURCES
        .iter()
        .zip(present.iter())
        .map(|(src, p)| ListStatus {
            label: src.label,
            file_name: src.file_name,
            state: if p.is_some() {
                ListState::Ready
            } else {
                ListState::Missing(String::new())
            },
        })
        .collect();
    let fetch_total = needs_fetch.iter().filter(|n| **n).count();
    let mut fetch_index = 0usize;
    let mut newly_cached = 0usize;
    // Smallest first: partial coverage installs early.
    for (fetch_pos, &i) in FETCH_ORDER.iter().enumerate() {
        if !needs_fetch[i] {
            continue;
        }
        fetch_index += 1;
        let src = &LIST_SOURCES[i];
        let index = fetch_index;
        let on_try = |host: &str| {
            observer(AcquireEvent::Fetching {
                label: src.label,
                host: host.to_string(),
                index,
                total: fetch_total,
            });
        };
        // The per-list sanity gate, applied to every
        // host's candidate before it may be stored (see
        // `replacement_sane`): with a standing cache a
        // shape-valid stub keeps the good copy serving;
        // with none, the same compiles-sane floor keeps
        // the stub from being cached or counted Ready
        // (a fresh stub mtime would suppress the retry
        // for a whole TTL). Either way the rejection is
        // per-host, so the mirror is tried next, and a
        // list every host stubs reports Stale/Missing —
        // acquisition keeps retrying it.
        let gate = |candidate: &str| -> Result<(), String> {
            match &present[i] {
                Some(standing) if !replacement_sane(standing, candidate) => Err(format!(
                    "downloaded {} was far smaller than the cached copy; keeping the cached copy",
                    src.label
                )),
                None if compile_sane(std::slice::from_ref(&candidate.to_string())).is_none() => {
                    Err(format!(
                        "downloaded {} was far smaller than a real filter list; not cached",
                        src.label
                    ))
                }
                _ => Ok(()),
            }
        };
        match fetch_valid_expanded(src, fetch, &on_try, &gate) {
            Ok(expanded) => {
                if let Some(w) = expanded.warning {
                    warnings.push(w);
                }
                // Cache this list NOW, atomically, before
                // touching the next one: a later failure
                // (or a power cut) never throws away a
                // list that already validated.
                store_one(cache_dir, src, &expanded.text);
                if present[i].is_none() {
                    newly_cached += 1;
                }
                present[i] = Some(expanded.text);
                statuses[i].state = ListState::Ready;
                // Install partial coverage the moment the
                // present set compiles sane — unless no
                // fetch remains after this one: the final
                // compile below then builds the identical
                // set moments later, and a partial install
                // here would compile (and, in the shell,
                // rebuild the document script) twice for
                // the same engine. Failed fetches after
                // this one leave `present` untouched, so
                // the final set is this set either way.
                let fetch_remains = FETCH_ORDER[fetch_pos + 1..].iter().any(|&j| needs_fetch[j]);
                if fetch_remains {
                    let texts: Vec<String> = present.iter().filter_map(|p| p.clone()).collect();
                    if let Some(engine) = compile_sane(&texts) {
                        observer(AcquireEvent::Installed {
                            engine: Box::new(engine),
                            have: texts.len(),
                            total: LIST_SOURCES.len(),
                        });
                    }
                }
            }
            Err(why) => {
                // This list failed; the others are
                // unaffected. A standing cached copy keeps
                // serving (Stale); no copy means Missing.
                statuses[i].state = if present[i].is_some() {
                    ListState::Stale(why)
                } else {
                    ListState::Missing(why)
                };
            }
        }
    }
    let texts: Vec<String> = present.iter().filter_map(|p| p.clone()).collect();
    let have = texts.len();
    let detail = statuses
        .iter()
        .map(ListStatus::describe)
        .collect::<Vec<_>>()
        .join(" · ");
    let outcome = if texts.is_empty() {
        AcquireOutcome::Unavailable(detail)
    } else {
        match compile_sane(&texts) {
            Some(engine) => AcquireOutcome::Ready(Box::new(engine)),
            None => AcquireOutcome::Unavailable(format!(
                "downloaded lists compiled degenerate (sanity floor not met); {detail}"
            )),
        }
    };
    AcquireReport {
        outcome,
        warnings,
        statuses,
        have,
        total: LIST_SOURCES.len(),
        newly_cached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// A synthetic list text that passes the shape check:
    /// header lines plus `n` rule lines (all hand-written
    /// fixture content on .invalid hosts).
    fn synthetic_list(n: usize) -> String {
        let mut s = String::from("[Adblock Plus 2.0]\n! Title: Pico synthetic test list\n");
        for i in 0..n {
            s.push_str(&format!("||ads{i}.example-corp.invalid^\n"));
        }
        s
    }

    /// A full four-list set whose COMBINED compile clears
    /// the sanity floors: ~12k lines, ~12k network rules,
    /// and 150 generic cosmetics in the first list.
    #[test]
    fn cached_cosmetic_only_list_is_not_sane() {
        let mut text = String::from("! header\n");
        for i in 0..1000 {
            text.push_str(&format!("example{i}.com#@$#scriptlet\n"));
        }
        assert!(!cached_list_sane(&text));
        let mut real = String::from("! header\n");
        for i in 0..1000 {
            real.push_str(&format!("||ads{i}.example.com^\n"));
        }
        assert!(cached_list_sane(&real));
    }

    fn sane_set() -> Vec<String> {
        // Every list carries cosmetics so any ONE of them
        // clears the partial-coverage sanity floors alone.
        let mut first = synthetic_list(6_000);
        for i in 0..150 {
            first.push_str(&format!("##.ad-slot-{i}\n"));
        }
        let mut rest = Vec::new();
        for _ in 0..3 {
            let mut l = synthetic_list(2_000);
            for i in 0..20 {
                l.push_str(&format!("##.ad-slot-{i}\n"));
            }
            rest.push(l);
        }
        vec![first, rest[0].clone(), rest[1].clone(), rest[2].clone()]
    }

    /// Test-only whole-set store (production stores per
    /// list, atomically, as each validates).
    fn store_cache(dir: &Path, texts: &[String]) {
        for (src, text) in LIST_SOURCES.iter().zip(texts.iter()) {
            store_one(dir, src, text);
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("pico-lists-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("create temp dir");
        d
    }

    #[test]
    fn ublock_filters_cap_covers_its_expanded_size() {
        // Regression (2026-12-21, found with the real
        // lists): uBlock filters expands to 2,500,607
        // bytes with its !#include sublists inlined. A cap
        // at or below that fails every expansion — and
        // under all-or-nothing acquisition that silently
        // meant no Shield at all. Keep real headroom.
        assert!(
            LIST_SOURCES[2].max_bytes >= 4 * MIB,
            "cap {} must cover the ~2.5 MB expanded list",
            LIST_SOURCES[2].max_bytes
        );
    }

    #[test]
    fn validation_accepts_list_shapes_and_rejects_pages() {
        assert!(validate_list_text(&synthetic_list(150)));
        let html = "<!doctype html>\n<html>\n<head><title>404</title></head>\n<body>not found</body>\n</html>\n".repeat(30);
        assert!(!validate_list_text(&html), "an HTML page is not a list");
        assert!(!validate_list_text("||ads.example^\n"), "too few lines");
        assert!(!validate_list_text(&"x".repeat(500)), "no header, no rules");
    }

    #[test]
    fn validation_bytes_enforces_cap_utf8_and_bom() {
        let good = synthetic_list(150);
        assert!(validate_list_bytes(good.as_bytes(), MIB).is_some());
        assert!(
            validate_list_bytes(good.as_bytes(), 100).is_none(),
            "over the cap"
        );
        assert!(
            validate_list_bytes(&[0xff, 0xfe, 0x00], MIB).is_none(),
            "not UTF-8"
        );
        let bom = format!("\u{feff}{good}");
        assert!(
            validate_list_bytes(bom.as_bytes(), MIB).is_some(),
            "BOM tolerated"
        );
        assert!(validate_list_bytes(&[], MIB).is_none(), "empty");
    }

    fn idx_of(url: &str) -> usize {
        LIST_SOURCES
            .iter()
            .position(|s| s.urls.contains(&url))
            .expect("canonical source URL")
    }

    #[test]
    fn cache_hit_never_touches_the_network() {
        let dir = temp_dir("hit");
        store_cache(&dir, &sane_set());
        let calls = RefCell::new(0usize);
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> {
            *calls.borrow_mut() += 1;
            Err("network must not be consulted".to_string())
        };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("cache should have served: {why}"),
        }
        assert_eq!(*calls.borrow(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_cached_stub_is_refetched_not_counted_complete() {
        // A shape-valid stub that reached the cache (older
        // build, planted file, torn store) must not count
        // as Ready/complete: its fresh mtime would suppress
        // the retry for a whole TTL while that list's
        // coverage is effectively absent.
        let dir = temp_dir("cached-stub");
        let set = sane_set();
        let mut cached = set.clone();
        cached[3] = synthetic_list(150);
        store_cache(&dir, &cached);
        // Network down: partial serves, stub does not count.
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Err("network down".to_string()) };
        let report = acquire_lists_reported(&dir, &fetch);
        assert_eq!(report.have, 3, "{}", report.detail());
        assert!(!report.complete());
        assert!(matches!(report.outcome, AcquireOutcome::Ready(_)));
        let (_, have) = compile_from_cache(&dir).expect("partial cache compiles");
        assert_eq!(have, 3, "stub must not inflate cache coverage");
        // Network up: only the stub list is fetched.
        let calls = RefCell::new(Vec::new());
        let fetch2 = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            calls.borrow_mut().push(url.to_string());
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let report2 = acquire_lists_reported(&dir, &fetch2);
        assert!(report2.complete(), "{}", report2.detail());
        assert_eq!(calls.borrow().len(), 1, "only the stub list fetched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_success_is_cached_for_next_time() {
        let dir = temp_dir("dl");
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("download should have served: {why}"),
        }
        for src in LIST_SOURCES {
            assert!(
                dir.join(src.file_name).exists(),
                "validated download must be cached: {}",
                src.file_name
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_bad_download_installs_partial_and_caches_the_rest() {
        // New semantics (2026-12-21): lists are independent.
        // One list failing validation on every host must not
        // zero out protection or throw away the lists that
        // did download — the engine installs partial and
        // the good lists are cached for the retry.
        let dir = temp_dir("bad");
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if LIST_SOURCES[3].urls.contains(&url) {
                return Ok(b"<html>definitely not a list</html>".to_vec());
            }
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let report = acquire_lists_reported(&dir, &fetch);
        match report.outcome {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => {
                panic!("partial coverage must install: {why}")
            }
        }
        assert_eq!(report.have, 3);
        assert!(!report.complete());
        assert_eq!(report.newly_cached, 3);
        assert!(
            report.detail().contains("uBlock privacy failed"),
            "{}",
            report.detail()
        );
        for src in &LIST_SOURCES[..3] {
            assert!(
                dir.join(src.file_name).exists(),
                "validated download cached: {}",
                src.file_name
            );
        }
        assert!(
            !dir.join(LIST_SOURCES[3].file_name).exists(),
            "the bad list is never cached"
        );
        // The retry only needs the missing list: with the
        // network now healthy it completes, fetching
        // nothing that is already cached and fresh.
        let calls = RefCell::new(Vec::new());
        let fetch2 = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            calls.borrow_mut().push(url.to_string());
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let report2 = acquire_lists_reported(&dir, &fetch2);
        assert!(report2.complete(), "{}", report2.detail());
        assert_eq!(calls.borrow().len(), 1, "only the missing list fetched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_is_tried_after_canonical_host_fails() {
        // raw.githubusercontent.com unreachable (the classic
        // filtered host): the jsDelivr mirror of the same
        // list must serve, in order, and the attempt order
        // is canonical first.
        let dir = temp_dir("mirror");
        let set = sane_set();
        let calls = RefCell::new(Vec::new());
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            calls.borrow_mut().push(url.to_string());
            if url.contains("raw.githubusercontent.com") {
                return Err("could not resolve host name".to_string());
            }
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let report = acquire_lists_reported(&dir, &fetch);
        assert!(report.complete(), "{}", report.detail());
        let calls = calls.borrow();
        let first_raw = calls
            .iter()
            .position(|u| u.contains("raw.githubusercontent.com"))
            .expect("canonical tried");
        let first_mirror = calls
            .iter()
            .position(|u| u.contains("cdn.jsdelivr.net"))
            .expect("mirror tried");
        assert!(first_raw < first_mirror, "canonical before mirror");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_hosts_down_is_unavailable_with_per_list_reasons() {
        let dir = temp_dir("alldown");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            Err(format!("could not resolve {}", url_host(url)))
        };
        let report = acquire_lists_reported(&dir, &fetch);
        assert_eq!(report.have, 0);
        match report.outcome {
            AcquireOutcome::Ready(_) => panic!("nothing downloaded, nothing installs"),
            AcquireOutcome::Unavailable(why) => {
                assert!(why.contains("EasyList failed"), "{why}");
                assert!(why.contains("easylist.to"), "{why}");
                assert!(why.contains("easylist-downloads.adblockplus.org"), "{why}");
                assert!(why.contains("raw.githubusercontent.com"), "{why}");
                assert!(why.contains("cdn.jsdelivr.net"), "{why}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_install_fires_mid_attempt() {
        // The observer gets an Installed event as soon as
        // the present set compiles sane — protection goes
        // live before the slowest list finishes.
        let dir = temp_dir("midinstall");
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let installs = RefCell::new(Vec::new());
        let report = acquire_lists_observed(&dir, &fetch, &|ev| {
            if let AcquireEvent::Installed { have, .. } = ev {
                installs.borrow_mut().push(have);
            }
        });
        assert!(report.complete());
        assert_eq!(
            installs.borrow().first(),
            Some(&1),
            "first (smallest) list installs alone"
        );
        // No partial install for the LAST fetch: its set is
        // the final set, compiled once for the outcome —
        // a partial there would compile the identical
        // engine twice.
        assert_eq!(*installs.borrow(), vec![1, 2, 3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_cached_list_is_missing_alone_others_serve() {
        let dir = temp_dir("corrupt-one");
        store_cache(&dir, &sane_set());
        std::fs::write(dir.join("easylist.txt"), b"<html>nope</html>").expect("corrupt");
        // Network down: the three good cached lists serve.
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Err("network down".to_string()) };
        let report = acquire_lists_reported(&dir, &fetch);
        assert_eq!(report.have, 3);
        assert!(matches!(report.outcome, AcquireOutcome::Ready(_)));
        assert!(
            report.detail().contains("EasyList failed"),
            "{}",
            report.detail()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn degenerate_compile_is_unavailable_not_installed() {
        let dir = temp_dir("degen");
        // Shape-valid but far below the sanity floors.
        let small = synthetic_list(150);
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(small.clone().into_bytes()) };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => panic!("degenerate set must not install"),
            // The per-list gate now rejects each stub at
            // download time, before the combined compile
            // gate ever sees a set.
            AcquireOutcome::Unavailable(why) => {
                assert!(why.contains("far smaller than a real filter list"), "{why}")
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_cache_falls_through_to_download() {
        let dir = temp_dir("corrupt");
        store_cache(&dir, &sane_set());
        // Corrupt one cached file after the fact.
        std::fs::write(dir.join("easylist.txt"), b"<html>nope</html>").expect("corrupt");
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("download should rescue: {why}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expires_header_parses_days_and_hours() {
        assert_eq!(
            parse_expires("[Adblock Plus 2.0]\n! Expires: 4 days\n"),
            Some(Duration::from_secs(4 * 86_400))
        );
        // Sub-day cadences floor at one day (the ABP
        // mirror declares 1 hour; honoring it would
        // re-download megabytes hourly on a slow link).
        assert_eq!(parse_expires("! Expires: 12 hours\n"), Some(MIN_EXPIRES));
        assert_eq!(parse_expires("! Title: no cadence here\n"), None);
        assert_eq!(parse_expires("! Expires: whenever\n"), None);
    }

    /// A set where ONLY the first list is short-lived
    /// (`! Expires: 1 day`); the rest ride the 4-day default.
    fn cadenced_set() -> Vec<String> {
        let mut set = sane_set();
        set[0] = set[0].replacen(
            "! Title: Pico synthetic test list\n",
            "! Title: Pico synthetic test list\n! Expires: 1 day\n",
            1,
        );
        set
    }

    #[test]
    fn stale_list_refreshes_alone_on_its_own_cadence() {
        let dir = temp_dir("refresh");
        store_cache(&dir, &cadenced_set());
        // Two days later: list 0 (1-day cadence) is stale, the
        // 4-day-default lists are not. Only list 0 may be
        // fetched, and the refreshed text must be what lands.
        let fresh = cadenced_set();
        let calls = RefCell::new(Vec::new());
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            calls.borrow_mut().push(url.to_string());
            Ok(fresh[idx_of(url)].clone().into_bytes())
        };
        let now = SystemTime::now() + Duration::from_secs(2 * 86_400);
        match acquire_lists_at(&dir, &fetch, now, &|_| {}).outcome {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("refresh should serve: {why}"),
        }
        assert_eq!(
            calls.borrow().as_slice(),
            [LIST_SOURCES[0].url().to_string()],
            "exactly the stale list is re-fetched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_refresh_changes_nothing() {
        let dir = temp_dir("refreshfail");
        let original = cadenced_set();
        store_cache(&dir, &original);
        // Ten days later everything is stale — and the network
        // is down. The standing cache must serve, byte for
        // byte, and nothing on disk may change.
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Err("network down".to_string()) };
        let now = SystemTime::now() + Duration::from_secs(10 * 86_400);
        match acquire_lists_at(&dir, &fetch, now, &|_| {}).outcome {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => {
                panic!("the standing cache must serve on refresh failure: {why}")
            }
        }
        for (src, text) in LIST_SOURCES.iter().zip(original.iter()) {
            let on_disk = std::fs::read_to_string(dir.join(src.file_name)).expect("cache file");
            assert_eq!(&on_disk, text, "a failed refresh rewrites nothing");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_failed_refresh_does_not_block_refreshing_others() {
        // Everything stale; EasyList's hosts are down but
        // the rest refresh fine. The refreshed lists land,
        // EasyList keeps serving its standing copy, and
        // coverage stays complete.
        let dir = temp_dir("refresh-mixed");
        let original = sane_set();
        store_cache(&dir, &original);
        let mut fresh = sane_set();
        fresh[1] = fresh[1].replace("ads", "freshads");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if LIST_SOURCES[0].urls.contains(&url) {
                return Err("could not connect".to_string());
            }
            Ok(fresh[idx_of(url)].clone().into_bytes())
        };
        let now = SystemTime::now() + Duration::from_secs(10 * 86_400);
        let report = acquire_lists_at(&dir, &fetch, now, &|_| {});
        assert!(report.complete(), "{}", report.detail());
        assert!(
            report.detail().contains("EasyList ready (refresh failed"),
            "{}",
            report.detail()
        );
        let on_disk =
            std::fs::read_to_string(dir.join("easyprivacy.txt")).expect("refreshed cache");
        assert!(on_disk.contains("freshads"), "the other list refreshed");
        let easylist = std::fs::read_to_string(dir.join("easylist.txt")).expect("standing cache");
        assert_eq!(easylist, original[0], "standing copy untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_sibling_is_fetched_from_the_parents_directory() {
        // The ublock-filters source gains an include line; the
        // sibling must be requested from the SAME directory as
        // filters.txt and its rules must reach the engine.
        let mut set = sane_set();
        set[2].push_str("!#include sub-extra.txt\n");
        let sub = synthetic_list(150).replace("ads", "subads");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if let Some(idx) = LIST_SOURCES.iter().position(|s| s.urls.contains(&url)) {
                return Ok(set[idx].clone().into_bytes());
            }
            assert!(
                url.ends_with("/filters/sub-extra.txt"),
                "sibling must come from the parent's directory: {url}"
            );
            Ok(sub.clone().into_bytes())
        };
        let dir = temp_dir("include");
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(engine) => {
                let r = engine.report();
                // The four synthetic lists share their first
                // 2,000 rules by construction, so the unique
                // total is 6,000 + the sublist's own 150 —
                // exactly 6,150 proves the sublist compiled in.
                assert_eq!(r.network_rules, 6_150, "sublist rules compiled in: {r:?}");
            }
            AcquireOutcome::Unavailable(why) => panic!("include set should serve: {why}"),
        }
        // The cached copy is the EXPANDED text.
        let cached = std::fs::read_to_string(dir.join("ublock-filters.txt")).expect("cached");
        assert!(!cached.contains("!#include"), "cache stores expanded text");
        assert!(cached.contains("subads0.example-corp.invalid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_sublist_expands_without_the_top_level_floors() {
        // A 12-line sublist is far below the top-level
        // 100-line floor (and would fail the top-level shape
        // check), but it is a normal sublist shape and must
        // expand into its parent.
        let mut sub = String::from("! Title: small sublist\n");
        for i in 0..11 {
            sub.push_str(&format!("||small{i}.example-corp.invalid^\n"));
        }
        assert_eq!(sub.lines().count(), 12);
        assert!(
            validate_list_bytes(sub.as_bytes(), MIB).is_none(),
            "the fixture really does fail the top-level gate"
        );
        assert!(validate_sublist_bytes(sub.as_bytes(), MIB).is_some());
        let parent = "[Adblock Plus 2.0]\n!#include small.txt\n";
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(sub.clone().into_bytes()) };
        let expanded = expand_downloaded(&LIST_SOURCES[2], LIST_SOURCES[2].url(), parent, &fetch)
            .expect("a small valid sublist expands");
        assert!(expanded.text.contains("small0.example-corp.invalid"));
        assert!(!expanded.text.contains("!#include"));
        assert!(
            expanded.warning.is_none(),
            "a clean expansion warns about nothing"
        );
    }

    #[test]
    fn html_error_page_sublist_still_fails() {
        let html = "<!doctype html>\n<html>\n<head><title>404</title></head>\n<body>not found</body>\n</html>\n";
        assert!(validate_sublist_bytes(html.as_bytes(), MIB).is_none());
        let parent = "[Adblock Plus 2.0]\n!#include missing.txt\n";
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(html.as_bytes().to_vec()) };
        assert!(
            expand_downloaded(&LIST_SOURCES[2], LIST_SOURCES[2].url(), parent, &fetch).is_none(),
            "an HTML error page must fail its parent whole"
        );
    }

    #[test]
    fn sublist_over_the_byte_cap_still_fails() {
        let sub = synthetic_list(150);
        assert!(
            validate_sublist_bytes(sub.as_bytes(), 100).is_none(),
            "over the cap"
        );
        assert!(
            validate_sublist_bytes(&[0xff, 0xfe, 0x00], MIB).is_none(),
            "not UTF-8"
        );
        // Through the expansion path, under the parent's own
        // cap: a body one byte over it fails the parent.
        let big = vec![b'x'; LIST_SOURCES[2].max_bytes + 1];
        let parent = "[Adblock Plus 2.0]\n!#include big.txt\n";
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(big.clone()) };
        assert!(
            expand_downloaded(&LIST_SOURCES[2], LIST_SOURCES[2].url(), parent, &fetch).is_none()
        );
    }

    #[test]
    fn unfetchable_sublist_fails_only_its_parent_list() {
        // New semantics: a missing sublist fails its parent
        // list whole, but the other lists still install.
        let mut set = sane_set();
        set[2].push_str("!#include sub-extra.txt\n");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if let Some(idx) = LIST_SOURCES.iter().position(|s| s.urls.contains(&url)) {
                return Ok(set[idx].clone().into_bytes());
            }
            Err("sibling 404".to_string())
        };
        let dir = temp_dir("includefail");
        let report = acquire_lists_reported(&dir, &fetch);
        assert_eq!(report.have, 3, "{}", report.detail());
        assert!(matches!(report.outcome, AcquireOutcome::Ready(_)));
        assert!(
            report.detail().contains("uBlock filters failed"),
            "{}",
            report.detail()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn includes_resolve_against_the_serving_mirror() {
        // Canonical host down, mirror serves the parent:
        // its !#include siblings must come from the
        // MIRROR's directory, not the canonical one.
        let mut set = sane_set();
        set[2].push_str("!#include sub-extra.txt\n");
        let sub = synthetic_list(150).replace("ads", "subads");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if url.contains("raw.githubusercontent.com") {
                return Err("could not resolve host name".to_string());
            }
            if let Some(idx) = LIST_SOURCES.iter().position(|s| s.urls.contains(&url)) {
                return Ok(set[idx].clone().into_bytes());
            }
            assert!(
                url.starts_with("https://cdn.jsdelivr.net/gh/uBlockOrigin/uAssets@master/filters/"),
                "sibling must come from the serving mirror: {url}"
            );
            Ok(sub.clone().into_bytes())
        };
        let dir = temp_dir("mirror-include");
        let report = acquire_lists_reported(&dir, &fetch);
        assert!(report.complete(), "{}", report.detail());
        let cached = std::fs::read_to_string(dir.join("ublock-filters.txt")).expect("cached");
        assert!(cached.contains("subads0.example-corp.invalid"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expires_ttl_is_clamped_both_ways() {
        // A tiny declared TTL floors at one day, never a
        // download on every launch.
        assert_eq!(
            parse_expires("! Expires: 0.000001 days\n"),
            Some(MIN_EXPIRES)
        );
        assert_eq!(parse_expires("! Expires: 1 hours\n"), Some(MIN_EXPIRES));
        // A huge or infinite declared TTL caps at 30 days,
        // never a near-eternal suppression of refresh.
        assert_eq!(parse_expires("! Expires: 3650 days\n"), Some(MAX_EXPIRES));
        assert_eq!(parse_expires("! Expires: inf days\n"), Some(MAX_EXPIRES));
        assert_eq!(parse_expires("! Expires: 30 days\n"), Some(MAX_EXPIRES));
        // Ordinary cadences pass through unclamped.
        assert_eq!(
            parse_expires("! Expires: 4 days\n"),
            Some(Duration::from_secs(4 * 86_400))
        );
    }

    #[test]
    fn future_cache_mtime_counts_as_stale() {
        let now = SystemTime::now();
        let ttl = Duration::from_secs(4 * 86_400);
        assert!(
            cache_is_stale(Some(now + Duration::from_secs(86_400)), ttl, now),
            "a future mtime never suppresses refresh"
        );
        assert!(!cache_is_stale(
            Some(now - Duration::from_secs(86_400)),
            ttl,
            now
        ));
        assert!(cache_is_stale(
            Some(now - Duration::from_secs(5 * 86_400)),
            ttl,
            now
        ));
        assert!(cache_is_stale(None, ttl, now));
        // End to end: a cache whose mtimes sit in the future
        // relative to the injected clock refreshes instead of
        // serving as fresh.
        let dir = temp_dir("future-mtime");
        store_cache(&dir, &sane_set());
        let set = sane_set();
        let calls = RefCell::new(0usize);
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            *calls.borrow_mut() += 1;
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        let past = SystemTime::now() - Duration::from_secs(86_400);
        match acquire_lists_at(&dir, &fetch, past, &|_| {}).outcome {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("refresh should serve: {why}"),
        }
        assert!(*calls.borrow() > 0, "future mtimes trigger a refresh fetch");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_cache_file_is_refused_without_a_full_read() {
        let dir = temp_dir("oversized-cache");
        store_cache(&dir, &sane_set());
        // Plant a cache file far past its source cap (sparse:
        // the metadata length alone must refuse it).
        let victim = dir.join(LIST_SOURCES[3].file_name);
        let f = std::fs::File::create(&victim).expect("create oversized cache");
        f.set_len((LIST_SOURCES[3].max_bytes as u64) * 8)
            .expect("size oversized cache");
        drop(f);
        assert!(
            read_cache_file(&victim, LIST_SOURCES[3].max_bytes).is_none(),
            "metadata over the cap refuses before reading"
        );
        assert!(
            load_cached_one(&dir, &LIST_SOURCES[3]).is_none(),
            "that list alone is absent, not a huge read"
        );
        // The other three still serve: partial coverage.
        let (_, have) = compile_from_cache(&dir).expect("partial cache compiles");
        assert_eq!(have, 3);
        // Acquisition falls through to the download path and
        // recovers.
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("download should rescue: {why}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_include_warning_is_returned_not_printed() {
        // An invalid include name is dropped by the guards;
        // the partial-expansion warning comes back to the
        // caller instead of going to stderr.
        let parent = "[Adblock Plus 2.0]\n!#include ../evil.txt\n||main.example^\n";
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> {
            Err("must not be fetched".to_string())
        };
        let expanded = expand_downloaded(&LIST_SOURCES[2], LIST_SOURCES[2].url(), parent, &fetch)
            .expect("a guard drop still expands");
        let warning = expanded.warning.expect("the drop is reported");
        assert!(warning.contains("1 include line(s) dropped"), "{warning}");
        assert!(warning.contains("ublock-filters.txt"), "{warning}");
        assert!(expanded.text.contains("||main.example^"));
    }

    #[test]
    fn stub_refresh_is_rejected_and_the_good_cache_is_preserved() {
        // Every list is stale and every host now serves a
        // shape-valid ~150-line stub. The standing caches
        // must keep serving byte for byte: nothing is
        // stored over them, each list reports a failed
        // refresh (so acquisition retries), and coverage
        // stays complete on the good copies.
        let dir = temp_dir("stub-refresh");
        let original = sane_set();
        store_cache(&dir, &original);
        let stub = synthetic_list(150);
        assert!(validate_list_text(&stub), "the stub passes the shape check");
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(stub.clone().into_bytes()) };
        let now = SystemTime::now() + Duration::from_secs(10 * 86_400);
        let report = acquire_lists_at(&dir, &fetch, now, &|_| {});
        assert!(report.complete(), "{}", report.detail());
        assert!(
            matches!(report.outcome, AcquireOutcome::Ready(_)),
            "the good cache keeps serving: {}",
            report.detail()
        );
        assert_eq!(report.newly_cached, 0);
        for status in &report.statuses {
            assert!(
                matches!(status.state, ListState::Stale(_)),
                "{} must report the rejected refresh, not Ready",
                status.label
            );
        }
        assert!(
            report.detail().contains("far smaller than the cached copy"),
            "{}",
            report.detail()
        );
        for (src, text) in LIST_SOURCES.iter().zip(original.iter()) {
            let on_disk = std::fs::read_to_string(dir.join(src.file_name)).expect("cache file");
            assert_eq!(&on_disk, text, "a stub refresh rewrites nothing");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacement_sanity_catches_shrink_above_the_compile_floor() {
        // A candidate can clear the per-list compile floor
        // and still be a drastic shrink against the
        // standing copy; both checks must hold. A sane
        // refresh of comparable size passes.
        let standing = synthetic_list(6_000);
        let shrunk = synthetic_list(1_000);
        assert!(
            compile_sane(std::slice::from_ref(&shrunk)).is_some(),
            "the shrunk candidate clears the compile floor alone"
        );
        assert!(
            !replacement_sane(&standing, &shrunk),
            "a shrink to a sixth of the standing copy is rejected"
        );
        assert!(replacement_sane(&standing, &synthetic_list(2_000)));
        assert!(replacement_sane(&standing, &standing.clone()));
    }

    #[test]
    fn first_fetch_stub_is_not_cached_or_ready_and_retries() {
        // With no standing cache the per-list sanity floor
        // still applies: a shape-valid stub is not stored,
        // does not count as present or Ready, and reports
        // Missing so the next attempt retries it — a cached
        // stub's fresh mtime would otherwise suppress the
        // retry for a whole TTL.
        let dir = temp_dir("first-stub");
        let stub = synthetic_list(150);
        assert!(validate_list_text(&stub), "the stub passes the shape check");
        let fetch =
            |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(stub.clone().into_bytes()) };
        let report = acquire_lists_reported(&dir, &fetch);
        assert_eq!(report.have, 0, "stubs do not count as present");
        assert!(!report.complete());
        assert_eq!(report.newly_cached, 0);
        match report.outcome {
            AcquireOutcome::Ready(_) => panic!("a stub set must not install"),
            AcquireOutcome::Unavailable(why) => {
                assert!(why.contains("far smaller than a real filter list"), "{why}")
            }
        }
        for status in &report.statuses {
            assert!(
                matches!(status.state, ListState::Missing(_)),
                "{} must report Missing, not Ready",
                status.label
            );
        }
        for src in LIST_SOURCES {
            assert!(
                !dir.join(src.file_name).exists(),
                "a first-fetch stub is never cached: {}",
                src.file_name
            );
        }
        // The retry, with the mirror doing the rescue:
        // every canonical host still serves the stub, each
        // mirror serves the real list. The stub rejection
        // is per-host, so the same attempt acquires them
        // all — nothing about the stub round (no cache,
        // no fresh mtime) stands in its way.
        let real = sane_set();
        let by_name = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            let idx = LIST_SOURCES
                .iter()
                .position(|src| src.urls.contains(&url))
                .expect("known list url");
            if url == LIST_SOURCES[idx].urls[0] {
                Ok(stub.clone().into_bytes())
            } else {
                Ok(real[idx].clone().into_bytes())
            }
        };
        let report = acquire_lists_reported(&dir, &by_name);
        assert!(report.complete(), "{}", report.detail());
        assert!(
            matches!(report.outcome, AcquireOutcome::Ready(_)),
            "the retry installs: {}",
            report.detail()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn expansion_past_the_parent_cap_fails_the_parent() {
        // Each sublist validates under the parent cap alone,
        // but inlined together they exceed it: the expansion
        // fails whole instead of caching text the loader
        // would reject next launch.
        let sub = synthetic_list(2_000);
        let parent = format!("[Adblock Plus 2.0]\n{}", "!#include sub.txt\n".repeat(20));
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(sub.clone().into_bytes()) };
        assert!(
            expand_downloaded(&LIST_SOURCES[3], LIST_SOURCES[3].url(), &parent, &fetch).is_none(),
            "20 inlined sublists exceed the 1 MiB parent cap"
        );
    }
}
