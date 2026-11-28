//! Filter-list acquisition.
//!
//! The private 0.31 embedded the four Shield lists in the
//! executable (`include_bytes!` of gzip assets). The public
//! edition carries NO list content: the lists are downloaded
//! on first run from their canonical sources — the same way
//! uBlock Origin fetches them — and cached as plain text in
//! `<data dir>/lists/`. This module is the whole policy:
//! the closed source table, cache resolution, download
//! orchestration, and the validation every byte passes
//! before the Shield compiler may see it. The transport
//! itself is injected (the app passes a WinHTTP getter);
//! everything here is pure and host-testable.
//!
//! Resolution order (per launch, on the Shield's background
//! thread):
//! 1. A complete, valid cache in `lists/` wins — no network,
//!    UNLESS a list is older than its own `! Expires:` header
//!    allows (revamp 05, G2): then only the stale lists are
//!    re-downloaded, and the refreshed set replaces the cache
//!    only after it validates and compiles sane. A failed or
//!    degenerate refresh changes nothing — the standing cache
//!    serves, exactly as before.
//! 2. Otherwise the four lists are downloaded in table
//!    order. All four must arrive and validate; the set is
//!    all-or-nothing, so a half-fetched Shield never runs.
//! 3. A downloaded set is compiled as a final sanity gate
//!    and only then written to the cache (atomically, the
//!    pstore temp+rename discipline), so a failed validation
//!    is never cached and a corrupt page can never become
//!    the standing lists.
//!
//! Downloads are EXPANDED before any of that (revamp 05,
//! G1): a list's `!#include` directives are resolved against
//! sibling files in the SAME directory as the list's
//! canonical URL — the closed source table grows by directory
//! rule, never into a general fetcher — and the expanded text
//! is what validates, compiles and is cached. A sublist that
//! cannot be fetched fails its parent list whole.
//!
//! Failure is fail-open by the Shield's standing law: the
//! caller logs `shield: lists unavailable (…); retrying in
//! …s` and keeps retrying acquisition on a backoff
//! (60 s, 2 m, 5 m, then every 10 m) until an engine
//! installs — while Pico works normally with the Shield's
//! network/cosmetic/scriptlet layers idle. (ROUND 3 SH-7:
//! this header used to claim the Shield "stays idle until
//! the next launch"; that has not been true since the
//! in-session retry landed.)

use std::path::Path;
use std::time::{Duration, SystemTime};

use super::shield::ShieldEngine;

/// One downloadable list: its cache file name, its canonical
/// URL (the only URLs the downloader will ever be pointed
/// at), and the hard size cap enforced while streaming and
/// re-checked here. Caps carry ~3–4× headroom over the
/// genuine sizes verified on 2026-11-02 (2,043,354 /
/// 1,444,742 / 471,693 / 184,591 raw bytes), so a list can
/// grow substantially before a cap needs a human decision.
pub struct ListSource {
    pub file_name: &'static str,
    pub url: &'static str,
    pub max_bytes: usize,
}

const MIB: usize = 1024 * 1024;

/// The four canonical list sources — EasyList, EasyPrivacy,
/// and uBlock Origin's filters + privacy lists, fetched from
/// the projects' own distribution points (see SOURCES.md).
pub const LIST_SOURCES: &[ListSource] = &[
    ListSource {
        file_name: "easylist.txt",
        url: "https://easylist.to/easylist/easylist.txt",
        max_bytes: 8 * MIB,
    },
    ListSource {
        file_name: "easyprivacy.txt",
        url: "https://easylist.to/easylist/easyprivacy.txt",
        max_bytes: 4 * MIB,
    },
    ListSource {
        file_name: "ublock-filters.txt",
        url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt",
        max_bytes: 2 * MIB,
    },
    ListSource {
        file_name: "ublock-privacy.txt",
        url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/privacy.txt",
        max_bytes: MIB,
    },
];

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
/// corpus. The floors sit ~20× below the lists' actual
/// size (2026-10: ~200k lines, ~41k network rules), so
/// only garbage — an HTML page that slipped the shape
/// check, a truncated set — can fail them.
fn compile_sane(texts: &[String]) -> Option<ShieldEngine> {
    let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
    let engine = ShieldEngine::compile(&refs);
    let r = engine.report();
    if r.total_lines >= 10_000
        && r.network_rules + r.network_exceptions >= 5_000
        && r.cosmetic_generic + r.cosmetic_specific_rules >= 100
    {
        Some(engine)
    } else {
        None
    }
}

/// One cached list: its validated text and the cache file's
/// modification time (the refresh clock's start, revamp 05
/// G2). `modified` is `None` when the platform cannot say —
/// treated as stale, so the refresh path gets its chance.
struct CachedList {
    text: String,
    modified: Option<SystemTime>,
}

/// Read and validate the cached set. All four files must
/// exist and pass; anything less is "no cache".
fn load_cache(dir: &Path) -> Option<Vec<CachedList>> {
    let mut out = Vec::with_capacity(LIST_SOURCES.len());
    for src in LIST_SOURCES {
        let path = dir.join(src.file_name);
        let bytes = std::fs::read(&path).ok()?;
        let text = validate_list_bytes(&bytes, src.max_bytes)?;
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        out.push(CachedList { text, modified });
    }
    Some(out)
}

/// Phase one of a set store: write one validated list to
/// its temp name and fsync it (a pid-unique temp name). The
/// temp is NOT moved over the target here — that is phase
/// two, so a whole set's temps can be ready before any
/// target changes. On failure the temp is removed and
/// `None` comes back.
fn prepare_one(dir: &Path, src: &ListSource, text: &str) -> Option<std::path::PathBuf> {
    use std::io::Write;
    let tmp = dir.join(format!(".{}.{}.tmp", src.file_name, std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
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

/// Persist a validated set in two phases: every file is
/// written to its temp name and fsynced FIRST, and only
/// when the whole set is prepared are the temps replaced
/// over their targets one by one. A failure while preparing
/// aborts the store with every target untouched, so a crash
/// or error mid-store cannot leave a mixed-generation cache
/// behind from the write phase; the replace phase itself is
/// the short window that remains.
fn store_set(dir: &Path, entries: &[(&ListSource, &str)]) {
    let mut prepared: Vec<(&ListSource, std::path::PathBuf)> = Vec::with_capacity(entries.len());
    for (src, text) in entries {
        match prepare_one(dir, src, text) {
            Some(tmp) => prepared.push((src, tmp)),
            None => {
                for (_, tmp) in &prepared {
                    let _ = std::fs::remove_file(tmp);
                }
                return;
            }
        }
    }
    for (src, tmp) in &prepared {
        replace_prepared(dir, src, tmp);
    }
}

/// Persist a validated set, two-phase (see [`store_set`]).
fn store_cache(dir: &Path, texts: &[String]) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let entries: Vec<(&ListSource, &str)> = LIST_SOURCES
        .iter()
        .zip(texts.iter())
        .map(|(src, text)| (src, text.as_str()))
        .collect();
    store_set(dir, &entries);
}

/// The TTL a list asks for in its own header
/// (`! Expires: 4 days`), parsed from the first lines
/// (revamp 05, G2). The shipped lists declare 4/5/7 days.
/// An absent or unparseable header falls back to
/// [`DEFAULT_EXPIRES`] at the call site.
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
        return Some(Duration::from_secs(secs as u64));
    }
    None
}

/// Refresh cadence for a list whose header declares none:
/// the shortest cadence among the shipped lists.
const DEFAULT_EXPIRES: Duration = Duration::from_secs(4 * 86_400);

/// The injected list transport: given a URL and the byte
/// cap it returns the response body or a short error string.
type ListFetch<'a> = dyn Fn(&str, usize) -> Result<Vec<u8>, String> + 'a;

/// Resolve a downloaded list's `!#include` directives
/// (revamp 05, G1): siblings come from the SAME directory as
/// the list's canonical URL, pass the sublist byte
/// validation under the parent's size cap (UTF-8 + cap +
/// not-an-HTML-page, with no top-level line-count or
/// rule-ratio floor), and are inlined by
/// [`super::shield::expand_includes`] with its cycle/depth
/// guards. `None` = a sublist could not be fetched or did
/// not validate, which fails the parent list whole.
fn expand_downloaded(src: &ListSource, text: &str, fetch: &ListFetch<'_>) -> Option<String> {
    if !text.contains("!#include") {
        return Some(text.to_string());
    }
    let dir = src.url.rsplit_once('/')?.0;
    let outcome = super::shield::expand_includes(text, &|name| {
        let url = format!("{dir}/{name}");
        let bytes = fetch(&url, src.max_bytes).ok()?;
        validate_sublist_bytes(&bytes, src.max_bytes)
    })?;
    // ROUND 3 SH-5: guard-dropped include lines (cycle,
    // depth, invalid name) used to vanish silently — the
    // expanded list still serves, but it is a PARTIAL
    // engine and that must not be silent. Core has no log
    // facade (the `log` module is binary-side and no new
    // crates may be added), so the warning goes to stderr
    // in the same shape the app logs Shield lines.
    if outcome.dropped > 0 {
        eprintln!(
            "shield lists: warning: {} include line(s) dropped by the expansion guards ({} sublist(s) resolved) in {}; the engine built from this list is partial",
            outcome.dropped, outcome.resolved, src.file_name
        );
    }
    Some(outcome.text)
}

/// Fetch one canonical list and everything it needs:
/// transport, byte validation, include expansion. The error
/// string names the file (never response content).
fn fetch_valid_expanded(src: &ListSource, fetch: &ListFetch<'_>) -> Result<String, String> {
    let bytes = fetch(src.url, src.max_bytes)
        .map_err(|e| format!("download of {} failed: {e}", src.file_name))?;
    let text = validate_list_bytes(&bytes, src.max_bytes).ok_or_else(|| {
        format!(
            "{} failed validation (size, encoding or list shape)",
            src.file_name
        )
    })?;
    expand_downloaded(src, &text, fetch).ok_or_else(|| {
        format!(
            "a sublist of {} could not be fetched or failed validation",
            src.file_name
        )
    })
}

/// The outcome of one acquisition attempt.
pub enum AcquireOutcome {
    /// A compiled engine, ready to install (boxed: the
    /// engine is large and the unavailable path is not).
    Ready(Box<ShieldEngine>),
    /// No usable lists this attempt; the string is a short,
    /// log-safe reason (file names, URLs' file parts and OS
    /// error text only — never response content).
    Unavailable(String),
}

/// One acquisition attempt: cache first (with the G2
/// refresh), download second, as documented at the head of
/// this module. `fetch` is the transport: given a URL and
/// the byte cap it returns the response body or a short
/// error string; it must itself enforce the cap while
/// streaming (this module re-checks the length before
/// validating). The URL is always one of the canonical
/// sources or a `!#include` sibling in a canonical source's
/// own directory — never anything else.
pub fn acquire_lists(cache_dir: &Path, fetch: &ListFetch<'_>) -> AcquireOutcome {
    acquire_lists_at(cache_dir, fetch, SystemTime::now())
}

/// ROUND 3 SH-4: compile an engine from the standing cache
/// ONLY — no network, no staleness check, no refresh, no
/// store. `Some` when a complete, valid cache exists and
/// compiles sane (exactly the `load_cache` + `compile_sane`
/// pair the full acquisition runs first). The app uses
/// this to put protection live from the cached lists
/// immediately at launch, before the first full
/// acquisition attempt (which may refresh stale lists over
/// the network) replaces it with its own result.
pub fn compile_from_cache(cache_dir: &Path) -> Option<ShieldEngine> {
    let cached = load_cache(cache_dir)?;
    let texts: Vec<String> = cached.iter().map(|c| c.text.clone()).collect();
    compile_sane(&texts)
}

/// [`acquire_lists`] with the clock injected, so the refresh
/// cadence is host-testable without touching file times.
fn acquire_lists_at(cache_dir: &Path, fetch: &ListFetch<'_>, now: SystemTime) -> AcquireOutcome {
    if let Some(cached) = load_cache(cache_dir) {
        let texts: Vec<String> = cached.iter().map(|c| c.text.clone()).collect();
        // Per-list staleness (revamp 05, G2): each list ages
        // against its OWN `! Expires:` cadence, measured from
        // its cache file's mtime.
        let stale: Vec<bool> = cached
            .iter()
            .map(|c| {
                let ttl = parse_expires(&c.text).unwrap_or(DEFAULT_EXPIRES);
                match c.modified {
                    Some(m) => now.duration_since(m).map(|age| age > ttl).unwrap_or(false),
                    None => true,
                }
            })
            .collect();
        if stale.iter().any(|s| *s) {
            // Refresh ONLY the stale lists. The refreshed set
            // must validate and compile sane as a whole before
            // anything is stored; any failure leaves the
            // standing cache untouched and serving.
            let mut refreshed_texts = texts.clone();
            let mut refreshed: Vec<usize> = Vec::new();
            let mut refresh_ok = true;
            for (i, src) in LIST_SOURCES.iter().enumerate() {
                if !stale[i] {
                    continue;
                }
                match fetch_valid_expanded(src, fetch) {
                    Ok(t) => {
                        refreshed_texts[i] = t;
                        refreshed.push(i);
                    }
                    Err(_) => {
                        refresh_ok = false;
                        break;
                    }
                }
            }
            if refresh_ok {
                if let Some(engine) = compile_sane(&refreshed_texts) {
                    if std::fs::create_dir_all(cache_dir).is_ok() {
                        // Two-phase, like the first-download
                        // store: every refreshed file's temp
                        // is written and fsynced before any
                        // target is replaced.
                        let entries: Vec<(&ListSource, &str)> = refreshed
                            .iter()
                            .map(|&i| (&LIST_SOURCES[i], refreshed_texts[i].as_str()))
                            .collect();
                        store_set(cache_dir, &entries);
                    }
                    return AcquireOutcome::Ready(Box::new(engine));
                }
            }
        }
        if let Some(engine) = compile_sane(&texts) {
            return AcquireOutcome::Ready(Box::new(engine));
        }
        // A cache that validates line-by-line but compiles
        // degenerate is treated as no cache: fall through
        // and try the network rather than run a husk.
    }
    let mut texts = Vec::with_capacity(LIST_SOURCES.len());
    for src in LIST_SOURCES {
        match fetch_valid_expanded(src, fetch) {
            Ok(t) => texts.push(t),
            Err(why) => return AcquireOutcome::Unavailable(why),
        }
    }
    match compile_sane(&texts) {
        Some(engine) => {
            store_cache(cache_dir, &texts);
            AcquireOutcome::Ready(Box::new(engine))
        }
        None => AcquireOutcome::Unavailable(
            "downloaded lists compiled degenerate (sanity floor not met)".to_string(),
        ),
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
    fn sane_set() -> Vec<String> {
        let mut first = synthetic_list(6_000);
        for i in 0..150 {
            first.push_str(&format!("##.ad-slot-{i}\n"));
        }
        vec![
            first,
            synthetic_list(2_000),
            synthetic_list(2_000),
            synthetic_list(2_000),
        ]
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("pico-lists-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("create temp dir");
        d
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

    /// Map a fetch URL back to its source-table index (the
    /// revamp-05 fetch seam is URL + cap, not the source row).
    fn idx_of(url: &str) -> usize {
        LIST_SOURCES
            .iter()
            .position(|s| s.url == url)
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
    fn one_bad_download_fails_the_set_and_caches_nothing() {
        let dir = temp_dir("bad");
        let set = sane_set();
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if url == LIST_SOURCES[3].url {
                return Ok(b"<html>definitely not a list</html>".to_vec());
            }
            Ok(set[idx_of(url)].clone().into_bytes())
        };
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => panic!("a bad file must fail the whole set"),
            AcquireOutcome::Unavailable(why) => assert!(why.contains("ublock-privacy")),
        }
        for src in LIST_SOURCES {
            assert!(
                !dir.join(src.file_name).exists(),
                "a failed set is never cached ({})",
                src.file_name
            );
        }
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
            AcquireOutcome::Unavailable(why) => assert!(why.contains("degenerate")),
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

    // -- revamp 05: G2 refresh + G1 includes -------------------

    #[test]
    fn expires_header_parses_days_and_hours() {
        assert_eq!(
            parse_expires("[Adblock Plus 2.0]\n! Expires: 4 days\n"),
            Some(Duration::from_secs(4 * 86_400))
        );
        assert_eq!(
            parse_expires("! Expires: 12 hours\n"),
            Some(Duration::from_secs(12 * 3_600))
        );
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
        match acquire_lists_at(&dir, &fetch, now) {
            AcquireOutcome::Ready(_) => {}
            AcquireOutcome::Unavailable(why) => panic!("refresh should serve: {why}"),
        }
        assert_eq!(
            calls.borrow().as_slice(),
            [LIST_SOURCES[0].url.to_string()],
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
        match acquire_lists_at(&dir, &fetch, now) {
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
    fn include_sibling_is_fetched_from_the_parents_directory() {
        // The ublock-filters source gains an include line; the
        // sibling must be requested from the SAME directory as
        // filters.txt and its rules must reach the engine.
        let mut set = sane_set();
        set[2].push_str("!#include sub-extra.txt\n");
        let sub = synthetic_list(150).replace("ads", "subads");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if let Some(idx) = LIST_SOURCES.iter().position(|s| s.url == url) {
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
        let expanded = expand_downloaded(&LIST_SOURCES[2], parent, &fetch)
            .expect("a small valid sublist expands");
        assert!(expanded.contains("small0.example-corp.invalid"));
        assert!(!expanded.contains("!#include"));
    }

    #[test]
    fn html_error_page_sublist_still_fails() {
        let html = "<!doctype html>\n<html>\n<head><title>404</title></head>\n<body>not found</body>\n</html>\n";
        assert!(validate_sublist_bytes(html.as_bytes(), MIB).is_none());
        let parent = "[Adblock Plus 2.0]\n!#include missing.txt\n";
        let fetch = |_: &str, _: usize| -> Result<Vec<u8>, String> { Ok(html.as_bytes().to_vec()) };
        assert!(
            expand_downloaded(&LIST_SOURCES[2], parent, &fetch).is_none(),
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
        assert!(expand_downloaded(&LIST_SOURCES[2], parent, &fetch).is_none());
    }

    #[test]
    fn unfetchable_sublist_fails_the_parent_set() {
        let mut set = sane_set();
        set[2].push_str("!#include sub-extra.txt\n");
        let fetch = |url: &str, _: usize| -> Result<Vec<u8>, String> {
            if let Some(idx) = LIST_SOURCES.iter().position(|s| s.url == url) {
                return Ok(set[idx].clone().into_bytes());
            }
            Err("sibling 404".to_string())
        };
        let dir = temp_dir("includefail");
        match acquire_lists(&dir, &fetch) {
            AcquireOutcome::Ready(_) => panic!("a missing sublist must fail the set"),
            AcquireOutcome::Unavailable(why) => assert!(why.contains("ublock-filters")),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
