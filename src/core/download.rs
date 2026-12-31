//! Download manager core: the pure engine behind
//! Pico's own download manager — segment planning with
//! work-stealing, filename / cookie safety, the resume
//! decision, persisted task state, and the speed / ETA
//! helpers the panel renders with. No network, no window:
//! the WinHTTP transport (`src/winhttp.rs`) and the manager
//! (`src/downloads.rs`) wire this to the OS; every decision
//! that can be made without either lives here and is pinned
//! by `tests/download_tests.rs`.
//!
//! SEGMENTS. A task's byte range is cut into [`Segment`]s
//! (end EXCLUSIVE). A segment's `done` counts bytes actually
//! written at `start + done` — progress only ever advances
//! after bytes land (the pause/persist law), so a
//! persisted segment map can under-claim but never splice
//! bytes that are not on disk.
//!
//! UNKNOWN TOTAL. A task whose size is unknown carries
//! `total: None` and exactly one segment `{start: 0, end: 0,
//! done: N}` — `end == start` is the open-ended marker. Such
//! a task is single-stream by construction (completion is
//! the stream's EOF, not the planner's `all_finished`) and
//! it CANNOT resume: with no total there is nothing to
//! validate a partial file against, so
//! [`resume_decision`] restarts it.
//!
//! CONNECTION COUNT (the implemented semantics): a task's connection count may be changed
//! at any time. For a queued task it is the plan used at
//! start. For a running or paused task it re-splits only the
//! not-yet-started byte ranges ([`Planner::replan_pending`]);
//! in-flight segments are never resized except by stealing.
//! If every remaining byte is already in flight, the new
//! count takes effect at the next steal / resume.
//!
//! WORK STEALING. When no fresh (unassigned, unfinished)
//! segment remains, [`Planner::claim`] splits the assigned
//! segment with the largest remaining range — but only when
//! that remainder exceeds [`STEAL_MIN_REMAINING`], so a
//! nearly-done segment is never churned for a sliver.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Fewest connections a task may use.
pub const MIN_CONNECTIONS: u32 = 1;
/// Most connections a task may use.
pub const MAX_CONNECTIONS: u32 = 32;
/// The connection count a fresh task (and a corrupt `0` in a
/// persisted task) falls back to.
pub const DEFAULT_CONNECTIONS: u32 = 8;
/// At most this many tasks download at once (manager law).
pub const MAX_ACTIVE_TASKS: usize = 3;
/// A segment is stolen from only when its remaining range
/// exceeds this (256 KiB) — below it, splitting costs more
/// (a new connection, a new range request) than it saves.
pub const STEAL_MIN_REMAINING: u64 = 256 * 1024;
/// Smallest slice a fresh multi-connection plan will cut:
/// below this, extra range requests cost
/// more (a handshake each, today) than the parallelism can
/// ever repay. The value is the reference
/// `kMinSliceSizeParallelDownload` (parallel_download_utils.cc),
/// adopted as-is under its BSD-style license.
pub const MIN_SEGMENT_SIZE: u64 = 1_365_333;
pub const STEAL_MIN_TIME_MS: u64 = 3_000;
/// Ceiling on a server-supplied `Retry-After` the retry
/// ladder will honor: the server's word
/// floors the delay, but a hostile or broken server must
/// not be able to park a task for a year.
pub const RETRY_AFTER_CAP_MS: u64 = 300_000;
/// Window the per-segment straggler watchdog judges over:
/// a segment whose rate over a full window
/// is under a quarter of its fair share of the task's rate
/// is restarted from its honest byte count.
pub const STRAGGLER_WINDOW_MS: u64 = 20_000;
/// On-disk version of a persisted task file.
pub const TASK_FILE_VERSION: u32 = 1;
/// Most automatic retries a failed task gets.
pub const AUTO_RETRY_MAX: u32 = 3;
/// Backoff before automatic retry #1/#2/#3, in ms.
pub const AUTO_RETRY_BACKOFF_MS: [u64; 3] = [5_000, 15_000, 45_000];

/// Largest task file `load_tasks` will even read (1 MiB) —
/// the real thing is a few hundred bytes of JSON.
const MAX_TASK_FILE_BYTES: u64 = 1024 * 1024;
/// A persisted task carries at most this many segments.
/// Stealing splits segments for the whole life of a large
/// download, so the writer coalesces adjacent segments
/// before persisting and the loader coalesces an over-cap
/// map that is otherwise honest, instead of discarding the
/// progress either way.
const MAX_SEGMENTS: usize = 4096;
/// Persisted cookies per task (a page's jar slice, host
/// scoped — dozens is generous).
const MAX_COOKIES: usize = 64;
/// Byte cap on one persisted cookie name / value.
const MAX_COOKIE_PART_BYTES: usize = 8192;
/// Character cap on a persisted error string (it renders in
/// one panel line; the log keeps the same discipline).
const MAX_ERROR_CHARS: usize = 300;
/// Character cap on a sanitized file name.
const MAX_FILE_NAME_CHARS: usize = 200;
/// Trailing window the speed meter rates over.
const SPEED_WINDOW_MS: u64 = 5_000;
/// Intervals shorter than this say nothing about a rate.
const SPEED_MIN_DT_MS: u64 = 250;

// ---------------------------------------------------------------------------
// Task model
// ---------------------------------------------------------------------------

/// Where a task is in its life. Serialized snake_case; an
/// unknown string in a task file fails the parse, and
/// [`load_tasks`] skips that file (see the sanitizer rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Downloading,
    Paused,
    Complete,
    Failed,
}

impl TaskStatus {
    /// The short word the panel shows ("done", not
    /// "complete").
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Complete => "done",
            Self::Failed => "failed",
        }
    }
}

/// One byte range of a task: `[start, end)` with `done`
/// bytes of it already on disk. See the module header for
/// the open-ended marker (`end == start`, unknown total).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub done: u64,
}

impl Segment {
    /// Length of the range (`end` is exclusive).
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Bytes of this segment not yet on disk.
    pub fn remaining(&self) -> u64 {
        self.len().saturating_sub(self.done)
    }

    /// Absolute file offset the next byte belongs at.
    pub fn position(&self) -> u64 {
        self.start.saturating_add(self.done)
    }

    /// True when every byte of the range is on disk. For the
    /// open-ended marker this follows `remaining()` (the
    /// marker's length is 0); single-stream completion is
    /// EOF-driven and never consults this — see the module
    /// header.
    pub fn is_finished(&self) -> bool {
        self.remaining() == 0
    }

    /// True for an empty range: the open-ended marker (or a
    /// zero-byte task's only segment).
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// One cookie captured from a tab's WebView2 cookie manager,
/// already normalized by the capture side: `domain` is
/// lowercase with no leading dot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookiePair {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub secure: bool,
    pub path: String,
    /// Absolute expiry (unix ms) when the cookie has one;
    /// `None` for session cookies.
    #[serde(default)]
    pub expires_unix_ms: Option<u64>,
}

/// Wall-clock unix milliseconds (the core's only clock use:
/// cookie expiry judgments in [`sanitize_cookie`] and
/// [`cookie_header`]).
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Convert an `ICoreWebView2Cookie::Expires` value (an OLE
/// Automation DATE: days since 1899-12-30, fractional) to
/// unix milliseconds. Session cookies read as ≤ 0 (and a NaN
/// is meaningless): both become `None` — a session cookie —
/// rather than a 19th-century expiry.
pub fn cookie_expiry_unix_ms(webview_date: f64) -> Option<u64> {
    if !webview_date.is_finite() || webview_date <= 0.0 {
        return None;
    }
    // Days between 1899-12-30 and 1970-01-01.
    const EPOCH_OFFSET_DAYS: f64 = 25_569.0;
    let ms = (webview_date - EPOCH_OFFSET_DAYS) * 86_400_000.0;
    if ms > 0.0 {
        Some(ms as u64)
    } else {
        None
    }
}

/// A download task as persisted (one `<id>.json` file per
/// task) and as the manager keeps it in memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskState {
    pub version: u32,
    pub id: u64,
    pub url: String,
    pub file_name: String,
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub connections: u32,
    pub status: TaskStatus,
    pub added_ms: u64,
    pub segments: Vec<Segment>,
    pub cookies: Vec<CookiePair>,
    pub error: Option<String>,
    /// The page that referred this download, sent as the
    /// transport's Referer on probe/fetch.
    #[serde(default)]
    pub referer: Option<String>,
    /// SHA-256 of the finished file, 64 lowercase
    /// hex chars when present. When a value is already on
    /// the record BEFORE completion it is an EXPECTED
    /// digest: the manager verifies the finished bytes
    /// against it at finalize and fails the task on a
    /// mismatch. On a completed record
    /// the field instead holds the digest the manager
    /// computed over the finished file for display. (Before
    /// the nothing ever set an expected digest and
    /// nothing compared — the field only ever carried the
    /// computed value, despite this comment's old claim.)
    #[serde(default)]
    pub sha256: Option<String>,
    /// How many automatic retries this task has already
    /// spent; clamped to [`AUTO_RETRY_MAX`].
    #[serde(default)]
    pub auto_retries: u32,
    /// Wall-clock unix ms at which a pending automatic
    /// retry becomes due (0 = no retry pending). Persisted
    /// so a pending retry survives a restart: on load the
    /// manager re-arms the timer from this deadline (a past
    /// deadline retries promptly) instead of silently
    /// abandoning the retry. Serde-defaulted so task files
    /// written before this field existed still load.
    #[serde(default)]
    pub retry_not_before: u64,
    /// The pending automatic retry is a from-zero restart,
    /// not a resume. Persisted alongside
    /// `retry_not_before`; meaningless (and ignored) when
    /// no retry is pending.
    #[serde(default)]
    pub retry_restart: bool,
    /// The plain-language hint for the task's failure,
    /// from [`failure_hint`]; rendered under the
    /// error line on the downloads page.
    #[serde(default)]
    pub error_hint: Option<String>,
    /// Runtime-only progress epoch: bumped every time the
    /// segment map is reset (restart, rebind-restart, a
    /// supervisor restart decision) and the `.part` bytes
    /// it claimed are discarded. A snapshot carries the
    /// epoch it was taken under; the manager refuses to
    /// persist a snapshot from an older epoch, so a
    /// persist whose fsync straddled a restart cannot
    /// resurrect the pre-restart segment map over the
    /// fresh record — those bytes no longer exist.
    /// Never serialized: a loaded record starts at 0,
    /// matching its runtime.
    #[serde(skip)]
    pub progress_epoch: u64,
}

impl TaskState {
    /// Bytes on disk across all segments.
    pub fn downloaded(&self) -> u64 {
        self.segments
            .iter()
            .fold(0u64, |acc, s| acc.saturating_add(s.done))
    }

    /// Sanitize a task that came from disk (or anywhere
    /// untrusted). `None` is unrecoverable — the URL is not
    /// downloadable at all, so there is no task to salvage.
    ///
    /// The segment map gets the honest treatment: it must be
    /// sorted by start, gapless, non-overlapping, `done <=
    /// len` per segment and within the total. ANY violation
    /// rebuilds a fresh zero-progress plan from the total —
    /// a corrupt progress map must never splice wrong bytes,
    /// and re-downloading is always cheaper than a silently
    /// corrupt file. (For an unknown total the only honest
    /// map is the single open-ended segment; anything else
    /// rebuilds to it, zeroed.)
    pub fn sanitized(mut self) -> Option<Self> {
        if !is_downloadable_url(&self.url) {
            // One salvage: a REJECTED download's record —
            // born Failed, carrying only the redacted
            // scheme+host form of its URI (see
            // `redacted_rejected_uri`). It is a record this
            // writer produced on purpose, so reloading it
            // must not quarantine it as corrupt. Everything
            // that could make it fetchable or resumable is
            // stripped: no cookies, no validators, no
            // progress map, no pending retry. Any other
            // non-downloadable URL (a full `blob:`/`data:`/
            // `ftp:` URI, or a redacted shape on a live
            // status) is not salvageable.
            if !matches!(self.status, TaskStatus::Failed) || !is_redacted_rejected_uri(&self.url) {
                return None;
            }
            self.total = None;
            self.etag = None;
            self.last_modified = None;
            self.segments = Vec::new();
            self.cookies = Vec::new();
            self.referer = None;
            self.sha256 = None;
            self.retry_not_before = 0;
            self.retry_restart = false;
            self.auto_retries = 0;
        }
        // Embedded credentials never
        // persist — the transport strips userinfo for the
        // connect anyway, so the stored URL drops it too.
        self.url = strip_url_userinfo(&self.url);
        // An empty validator is NO
        // validator. Left as Some(""), it could never equal a
        // real probe value, yet vs a probe None it silently
        // fell through to total-only resume.
        self.etag = self.etag.filter(|s| !s.trim().is_empty());
        self.last_modified = self.last_modified.filter(|s| !s.trim().is_empty());
        self.version = TASK_FILE_VERSION;
        self.connections = if self.connections == 0 {
            DEFAULT_CONNECTIONS
        } else {
            self.connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS)
        };
        self.file_name = sanitize_file_name(&self.file_name);
        match self.total {
            Some(total) => {
                if self.segments.len() > MAX_SEGMENTS
                    && segment_map_shape_is_honest(&self.segments, total)
                {
                    // Over the cap but otherwise honest: a
                    // long download with many steal cycles
                    // accumulates finished segments. Coalesce
                    // them and keep the progress instead of
                    // discarding the whole map for its length.
                    self.segments = coalesce_segments_capped(&self.segments);
                }
                if !segment_map_is_honest(&self.segments, total) {
                    self.segments = plan_segments_capped(total, self.connections);
                }
            }
            None => {
                let honest = self.segments.len() == 1
                    && self
                        .segments
                        .first()
                        .is_some_and(|s| s.start == 0 && s.end == 0);
                if !honest {
                    self.segments = vec![Segment {
                        start: 0,
                        end: 0,
                        done: 0,
                    }];
                }
            }
        }
        // Repair it from the segment map's progress sum (the
        // map was made honest just above).
        if matches!(self.status, TaskStatus::Complete) && self.total.is_none() {
            // Install the finished map too: leaving the
            // open-ended {0,0,done} segment under a known
            // total made the next load rebuild zero
            // progress on a Complete record.
            let n = self.downloaded();
            self.total = Some(n);
            self.segments = vec![Segment {
                start: 0,
                end: n,
                done: n,
            }];
        }
        // `added_ms` is a wall-clock unix
        // stamp; a crafted record can carry a value outside
        // the JS Date range, which the downloads page renders
        // as the literal text "Invalid Date". Anything past
        // the year-9999 stamp is not a date — zero it
        // (unknown; the renderers skip a zero stamp).
        if self.added_ms > 253_402_300_799_999 {
            self.added_ms = 0;
        }
        self.cookies = sanitize_cookies(self.cookies);
        // A completed task never fetches again, so its
        // cookies are pure credential residue on disk:
        // drop them (a re-download starts a fresh task).
        if matches!(self.status, TaskStatus::Complete) {
            self.cookies = Vec::new();
        }
        if let Some(error) = &self.error {
            self.error = Some(error.chars().take(MAX_ERROR_CHARS).collect());
        }
        // The fields get the same untrusted-
        // input treatment. A referer is a URL the transport
        // will send: userinfo never persists (same rule as
        // the task URL), http/https only, capped at 2048
        // chars — anything else is no referer at all.
        self.referer = self.referer.take().and_then(|r| {
            let stripped = strip_url_userinfo(&r);
            if stripped.chars().count() <= 2048 && is_downloadable_url(&stripped) {
                Some(stripped)
            } else {
                None
            }
        });
        // A checksum is kept only in its exact shape: 64
        // hex chars, stored lowercased. Anything else was
        // never a checksum.
        self.sha256 = self.sha256.take().and_then(|s| {
            if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(s.to_ascii_lowercase())
            } else {
                None
            }
        });
        self.auto_retries = self.auto_retries.min(AUTO_RETRY_MAX);
        // A retry deadline only means anything on a Failed
        // record: any other status carrying one is a stale
        // leftover, and reviving it would resurrect a retry
        // the task's owner already cancelled or completed.
        if !matches!(self.status, TaskStatus::Failed) {
            self.retry_not_before = 0;
            self.retry_restart = false;
        }
        if let Some(hint) = &self.error_hint {
            self.error_hint = Some(hint.chars().take(200).collect());
        }
        Some(self)
    }
}

/// The segment-map honesty check for a known total: sorted,
/// gapless from 0 to `total`, every `done` within its
/// segment, and no more than `MAX_SEGMENTS` entries.
fn segment_map_is_honest(segments: &[Segment], total: u64) -> bool {
    segments.len() <= MAX_SEGMENTS && segment_map_shape_is_honest(segments, total)
}

/// The honesty check without the count cap: sorted, gapless
/// from 0 to `total`, every `done` within its segment. The
/// loader uses it to tell an over-cap map worth coalescing
/// from a corrupt map worth discarding.
fn segment_map_shape_is_honest(segments: &[Segment], total: u64) -> bool {
    if segments.is_empty() {
        return false;
    }
    let mut cursor = 0u64;
    for s in segments {
        if s.start != cursor || s.end < s.start || s.done > s.len() {
            return false;
        }
        cursor = s.end;
    }
    cursor == total
}

/// Merge adjacent segments wherever the merged `done` still
/// claims exactly the bytes the pair claims and the merge
/// costs the resume plan nothing: the first segment is
/// finished (its bytes run contiguously into the second
/// segment's progress), or neither has progress yet (the
/// merged zero range re-splits at resume exactly like the
/// pair did). A partial segment never absorbs the zero
/// range after it — that range is pending work the resume
/// plan splits across connections. Finished runs collapse
/// to one segment, so a map the writer persists never grows
/// past the loader's cap just because stealing split it
/// many times. The downloaded total is preserved exactly.
pub fn coalesce_segments(segments: &[Segment]) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::with_capacity(segments.len());
    for s in segments {
        match out.last_mut() {
            Some(prev)
                if prev.end == s.start
                    && (prev.is_finished() || (prev.done == 0 && s.done == 0)) =>
            {
                prev.end = s.end;
                prev.done = prev.done.saturating_add(s.done);
            }
            _ => out.push(*s),
        }
    }
    out
}

/// [`coalesce_segments`] plus the count cap: when honest
/// merging alone still leaves more than `MAX_SEGMENTS`
/// entries (alternating partial segments), adjacent pairs
/// merge with the safe `done` — the first segment's progress
/// alone when it is unfinished, under-claiming the second
/// segment's bytes so they are simply re-fetched, never
/// spliced. The result always fits the loader's cap, so the
/// writer never produces a map the loader rejects.
pub fn coalesce_segments_capped(segments: &[Segment]) -> Vec<Segment> {
    let mut out = coalesce_segments(segments);
    while out.len() > MAX_SEGMENTS {
        let before = out.len();
        let mut merged: Vec<Segment> = Vec::with_capacity(out.len().div_ceil(2));
        let mut iter = out.into_iter();
        while let Some(first) = iter.next() {
            match iter.next() {
                Some(second) if first.end == second.start => {
                    let done = if first.is_finished() {
                        first.done.saturating_add(second.done)
                    } else {
                        first.done
                    };
                    merged.push(Segment {
                        start: first.start,
                        end: second.end,
                        done,
                    });
                }
                Some(second) => {
                    merged.push(first);
                    merged.push(second);
                }
                None => merged.push(first),
            }
        }
        if merged.len() >= before {
            // Non-adjacent segments cannot merge; the map is
            // not gapless, and the loader's honesty check is
            // the judge from here. (A gapless map always
            // halves, so this arm is unreachable for one.)
            return merged;
        }
        out = merged;
    }
    out
}

/// One persisted cookie, cleaned: control characters are
/// stripped from name / value / domain, the domain is
/// normalized (lowercase, no leading dot), name and value
/// are capped at [`MAX_COOKIE_PART_BYTES`]. A cookie whose
/// name is empty after stripping carried nothing — dropped.
/// a `;` in the value (or a `;` / `=`
/// in the name) is ALSO dropped — `cookie_header` joins
/// pairs as `name=value` with `"; "`, so those characters
/// would mint extra, attacker-shaped pairs inside a header
/// the cookie legitimately belongs to. And a cookie
/// already past its expiry is dropped, not stored.
fn sanitize_cookie(mut c: CookiePair) -> Option<CookiePair> {
    c.name = strip_controls(&c.name);
    c.value = strip_controls(&c.value);
    c.domain = strip_controls(&c.domain).trim().to_lowercase();
    c.path = strip_controls(&c.path);
    if let Some(stripped) = c.domain.strip_prefix('.') {
        c.domain = stripped.to_string();
    }
    // A trailing dot is the same host (`example.com.` ==
    // `example.com`); stored verbatim it never matched a
    // request host, so the cookie silently never rode.
    while c.domain.ends_with('.') {
        c.domain.pop();
    }
    if c.name.is_empty()
        || c.name.contains([';', '='])
        || c.name.chars().any(char::is_whitespace)
        || c.value.contains(';')
    {
        return None;
    }
    if let Some(exp) = c.expires_unix_ms {
        if exp <= unix_now_ms() {
            return None;
        }
    }
    c.name = truncate_bytes(&c.name, MAX_COOKIE_PART_BYTES);
    c.value = truncate_bytes(&c.value, MAX_COOKIE_PART_BYTES);
    Some(c)
}

/// Clean a whole captured cookie list (the sanitizer above, plus the per-task count cap).
/// The cumulative byte cap matters as much as the count:
/// 64 cookies at the per-part cap serialize past the task
/// loader's 1 MiB file cap, and the record would quarantine
/// itself on the next launch.
pub fn sanitize_cookies(cookies: Vec<CookiePair>) -> Vec<CookiePair> {
    const MAX_COOKIE_TOTAL_BYTES: usize = 256 * 1024;
    let mut total = 0usize;
    let mut out = Vec::new();
    for cookie in cookies.into_iter().filter_map(sanitize_cookie) {
        let size = cookie.name.len() + cookie.value.len() + cookie.domain.len() + cookie.path.len();
        if out.len() >= MAX_COOKIES || total.saturating_add(size) > MAX_COOKIE_TOTAL_BYTES {
            continue;
        }
        total += size;
        out.push(cookie);
    }
    out
}

fn strip_controls(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Truncate to at most `max` BYTES on a char boundary.
fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = 0usize;
    for (i, c) in s.char_indices() {
        let next = i + c.len_utf8();
        if next > max {
            break;
        }
        end = next;
    }
    s[..end].to_string()
}

// ---------------------------------------------------------------------------
// Segment planning
// ---------------------------------------------------------------------------

/// Cut `total` bytes into a fresh segment plan: connections
/// clamped to `1..=32`; `total == 0` is a single empty
/// segment; otherwise `n = min(connections, total)` near-even
/// segments (the first `total % n` are one byte longer). No
/// empty segments, no gaps.
pub fn plan_segments(total: u64, connections: u32) -> Vec<Segment> {
    let connections = connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
    if total == 0 {
        return vec![Segment {
            start: 0,
            end: 0,
            done: 0,
        }];
    }
    let n = u64::from(connections).min(total);
    let base = total / n;
    let extra = total % n;
    let mut out = Vec::with_capacity(n as usize);
    let mut cursor = 0u64;
    for i in 0..n {
        let size = base + u64::from(i < extra);
        out.push(Segment {
            start: cursor,
            end: cursor + size,
            done: 0,
        });
        cursor += size;
    }
    out
}

/// The plan a REAL download starts from:
/// [`plan_segments`] with the connection count first capped
/// so no slice comes out under [`MIN_SEGMENT_SIZE`] — a
/// small file is fetched in one stream, not shredded into a
/// range request per connection. `plan_segments` itself
/// stays the unopinionated splitter the planner tests pin;
/// every production plan site (fresh plan, missing-`.part`
/// replan, corrupt-map rebuild) goes through here.
pub fn plan_segments_capped(total: u64, connections: u32) -> Vec<Segment> {
    let by_size = total / MIN_SEGMENT_SIZE;
    let effective =
        u64::from(connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS)).min(by_size.max(1));
    plan_segments(total, u32::try_from(effective).unwrap_or(MAX_CONNECTIONS))
}

/// What [`Planner::claim`] hands a worker. Segments are
/// addressed by their START offset everywhere in the planner
/// a start can never be moved by
/// a split, a steal or a replan, while a vector index could
/// silently come to name a different byte range when the
/// list was rebuilt mid-flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// An existing segment (identified by its start) that
    /// nobody was working on.
    Fresh(u64),
    /// A new segment split off the segment starting at
    /// `from`, already assigned to the claimant; the new
    /// segment starts at `start`.
    Steal { from: u64, start: u64 },
}

/// One segment's rate samples as [`Planner::replan_pending`]
/// carries them across a re-split: the segment's start plus
/// its oldest-in-window and newest `(ms, done)` samples.
type RateSnapshot = (u64, Option<(u64, u64)>, Option<(u64, u64)>);

/// The segment list plus who is working on what. The planner
/// is the single writer of a running task's progress: workers
/// report through it, and [`Planner::sync_into`] is how a
/// task's persisted map is refreshed.
///
/// INVARIANT: `segments` is always sorted by `start` (the
/// persisted map's honesty check demands exactly that, and
/// found steal/replan breaking it, which
/// made the loader discard ALL progress on the next launch).
/// Every mutation below — steal insertion, replan merge —
/// preserves the sort.
#[derive(Debug, Clone)]
pub struct Planner {
    segments: Vec<Segment>,
    assigned: Vec<bool>,
    /// Per-segment progress samples for the time-aware steal
    /// rule: `(ms, done)` pairs, oldest-in-window and newest,
    /// fed by [`Planner::progress_at`]. Parallel to `segments`;
    /// `None` until a timed progress report lands.
    rate_first: Vec<Option<(u64, u64)>>,
    rate_last: Vec<Option<(u64, u64)>>,
    /// Unknown-total mode: the single segment is the
    /// open-ended marker, claimable exactly once (its
    /// `is_finished` is vacuous — length 0 — so without this
    /// flag no worker would ever fetch the stream).
    open_ended: bool,
}

impl Planner {
    pub fn new(segments: Vec<Segment>) -> Self {
        let assigned = vec![false; segments.len()];
        let rate_first = vec![None; segments.len()];
        let rate_last = vec![None; segments.len()];
        Self {
            segments,
            assigned,
            rate_first,
            rate_last,
            open_ended: false,
        }
    }

    /// A planner for an unknown-total (single-stream) task:
    /// its open-ended marker segment is claimable.
    pub fn new_open_ended(segments: Vec<Segment>) -> Self {
        let assigned = vec![false; segments.len()];
        let rate_first = vec![None; segments.len()];
        let rate_last = vec![None; segments.len()];
        Self {
            segments,
            assigned,
            rate_first,
            rate_last,
            open_ended: true,
        }
    }

    pub fn from_task(t: &TaskState) -> Self {
        Self::new(t.segments.clone())
    }

    fn index_of(&self, start: u64) -> Option<usize> {
        // The list is short (≤ MAX_SEGMENTS, in practice ≤ a
        // few hundred) and lookups happen per chunk, not per
        // byte: a linear scan is the honest cost.
        self.segments.iter().position(|s| s.start == start)
    }

    /// Claim the next piece of work:
    ///
    /// 1. The lowest unassigned unfinished segment →
    ///    [`Claim::Fresh`]. (In an open-ended planner the
    ///    marker counts: it is claimable once, and the
    ///    stream's EOF — not the planner — ends it.)
    /// 2. Else, the assigned unfinished segment with the
    ///    largest remaining range, when that remainder is
    ///    `> STEAL_MIN_REMAINING`: split it at
    ///    `position + remaining / 2` — the original keeps
    ///    `[start, split)` with its progress, the new segment
    ///    `[split, old_end)` is inserted in sorted position,
    ///    created already assigned, and returned as
    ///    [`Claim::Steal`].
    /// 3. Else `None`. Finished segments are never
    ///    candidates for either step.
    pub fn claim(&mut self) -> Option<Claim> {
        for (i, s) in self.segments.iter().enumerate() {
            let claimable = !s.is_finished() || (self.open_ended && s.is_empty());
            if !self.assigned.get(i).copied().unwrap_or(false) && claimable {
                if let Some(slot) = self.assigned.get_mut(i) {
                    *slot = true;
                }
                return Some(Claim::Fresh(s.start));
            }
        }
        // Victim choice: a candidate with a measured rate is
        // judged by estimated TIME-TO-FINISH — the longest
        // wins, and the steal happens only when that time
        // clears STEAL_MIN_TIME_MS (splitting a segment its
        // owner would finish in two seconds buys a handshake,
        // not time). An UNMEASURED candidate has no rate to
        // judge, so it is judged by remaining bytes alone.
        // The two pools are tracked separately: a measured
        // candidate that fails either gate must not veto the
        // steal of a DOMINANT unmeasured one (the old
        // single-best scan let a small measured segment claim
        // the victim slot, fail the time gate, and return
        // None while an unmeasured segment held orders of
        // magnitude more). A measured candidate that clears
        // BOTH gates is the proven straggler and wins. When
        // none clears them, the largest unmeasured remainder
        // is stolen only when it dwarfs every measured
        // remainder (8x): an unmeasured segment merely a
        // few times a fast measured one is left alone — its
        // owner just started, and the measured segment's
        // worker will be free in seconds to take it whole.
        // Both rules keep the STEAL_MIN_REMAINING byte floor.
        let mut best_measured: Option<usize> = None;
        let mut best_ttf_secs = 0.0f64;
        let mut largest_measured_remaining = 0u64;
        let mut best_unmeasured: Option<usize> = None;
        let mut best_unmeasured_remaining = 0u64;
        for (i, s) in self.segments.iter().enumerate() {
            if self.assigned.get(i).copied().unwrap_or(false) && !s.is_finished() {
                let remaining = s.remaining();
                if let Some(rate) = self.segment_rate(i) {
                    largest_measured_remaining = largest_measured_remaining.max(remaining);
                    let ttf = if rate > 0.0 {
                        remaining as f64 / rate
                    } else {
                        f64::INFINITY
                    };
                    // Only a candidate clearing both gates can
                    // be the measured victim: a zero-rate
                    // sliver has infinite time-to-finish and
                    // must not shadow a measured segment that
                    // is genuinely worth splitting.
                    if remaining > STEAL_MIN_REMAINING
                        && ttf * 1000.0 > STEAL_MIN_TIME_MS as f64
                        && (best_measured.is_none() || ttf > best_ttf_secs)
                    {
                        best_measured = Some(i);
                        best_ttf_secs = ttf;
                    }
                } else if remaining > best_unmeasured_remaining {
                    best_unmeasured = Some(i);
                    best_unmeasured_remaining = remaining;
                }
            }
        }
        let from = match best_measured {
            Some(i) => i,
            None => match best_unmeasured {
                Some(i)
                    if best_unmeasured_remaining > STEAL_MIN_REMAINING
                        && best_unmeasured_remaining
                            > largest_measured_remaining.saturating_mul(8) =>
                {
                    i
                }
                _ => return None,
            },
        };
        let original = self.segments.get(from).copied()?;
        let split = original.position().saturating_add(original.remaining() / 2);
        if let Some(slot) = self.segments.get_mut(from) {
            slot.end = split;
        }
        // Sorted insertion: split lies strictly inside the
        // original's range, so the new segment belongs
        // immediately after it (the next segment, if any,
        // starts at the original's old end).
        self.segments.insert(
            from + 1,
            Segment {
                start: split,
                end: original.end,
                done: 0,
            },
        );
        self.assigned.insert(from + 1, true);
        self.rate_first.insert(from + 1, None);
        self.rate_last.insert(from + 1, None);
        Some(Claim::Steal {
            from: original.start,
            start: split,
        })
    }

    /// Give a segment back (its `done` is kept — the bytes
    /// are on disk whoever picks it up next).
    pub fn release(&mut self, start: u64) {
        if let Some(i) = self.index_of(start) {
            if let Some(slot) = self.assigned.get_mut(i) {
                *slot = false;
            }
        }
    }

    /// Record a segment's progress: monotonic (a lower value
    /// is ignored) and clamped to the segment's length. The
    /// open-ended marker has no length to clamp to, so its
    /// progress is taken as reported (still monotonic).
    pub fn progress(&mut self, start: u64, done: u64) {
        let Some(i) = self.index_of(start) else {
            return;
        };
        if let Some(s) = self.segments.get_mut(i) {
            let cap = if s.end > s.start { s.len() } else { u64::MAX };
            let clamped = done.min(cap);
            if clamped > s.done {
                s.done = clamped;
            }
        }
    }

    /// [`Planner::progress`] with a clock:
    /// the same monotonic, clamped recording, plus a rate
    /// sample for the time-aware steal rule. Samples keep
    /// the oldest point inside the trailing
    /// `SPEED_WINDOW_MS` window and the newest point, the
    /// same two-point shape [`SpeedMeter`] rates over.
    pub fn progress_at(&mut self, start: u64, done: u64, now_ms: u64) {
        self.progress(start, done);
        let Some(i) = self.index_of(start) else {
            return;
        };
        let Some(seg) = self.segments.get(i).copied() else {
            return;
        };
        let done = seg.done;
        if let (Some(first_slot), Some(last_slot)) =
            (self.rate_first.get_mut(i), self.rate_last.get_mut(i))
        {
            match (*first_slot, *last_slot) {
                (None, _) => {
                    *first_slot = Some((now_ms, done));
                    *last_slot = Some((now_ms, done));
                }
                (Some(first), Some(last)) if now_ms >= last.0 => {
                    if now_ms.saturating_sub(first.0) > SPEED_WINDOW_MS {
                        *first_slot = Some(last);
                    }
                    *last_slot = Some((now_ms, done));
                }
                _ => {}
            }
        }
    }

    /// The measured byte rate of the segment at index `i`
    /// from its timed samples: `None` until two samples at
    /// least [`SPEED_MIN_DT_MS`] apart exist. A flat pair
    /// (no bytes across a real span) honestly reports 0.
    fn segment_rate(&self, i: usize) -> Option<f64> {
        let first = self.rate_first.get(i).copied()??;
        let last = self.rate_last.get(i).copied()??;
        let dt = last.0.saturating_sub(first.0);
        if dt < SPEED_MIN_DT_MS {
            return None;
        }
        Some(last.1.saturating_sub(first.1) as f64 / (dt as f64 / 1000.0))
    }

    pub fn segment(&self, start: u64) -> Option<Segment> {
        self.index_of(start)
            .and_then(|i| self.segments.get(i).copied())
    }

    pub fn downloaded(&self) -> u64 {
        self.segments
            .iter()
            .fold(0u64, |acc, s| acc.saturating_add(s.done))
    }

    pub fn all_finished(&self) -> bool {
        self.segments.iter().all(Segment::is_finished)
    }

    /// Re-split only the not-yet-started ranges for a new
    /// connection count.
    /// Segments with `done == 0` that are unassigned and
    /// unfinished are removed; their ranges are merged and
    /// re-split into `k` fresh segments, where
    /// `k = connections - started` and `started` counts only
    /// the kept segments that still NEED a connection
    /// (in-flight or partially downloaded — a finished
    /// segment is inert and must not eat the budget), at least 1 when merged bytes exist and
    /// at most the merged byte count. In-flight, finished and
    /// partial segments are never touched, and the rebuilt
    /// list stays sorted by start. Open-ended
    /// (unknown-total) planners: no-op — there is nothing to
    /// re-split.
    pub fn replan_pending(&mut self, connections: u32) {
        if self.segments.iter().any(Segment::is_empty) {
            return;
        }
        let connections = connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
        let mut kept_segments: Vec<Segment> = Vec::new();
        let mut kept_assigned: Vec<bool> = Vec::new();
        let mut removed: Vec<(u64, u64)> = Vec::new();
        for (i, s) in self.segments.iter().enumerate() {
            let is_assigned = self.assigned.get(i).copied().unwrap_or(false);
            if s.done == 0 && !is_assigned && !s.is_finished() {
                removed.push((s.start, s.end));
            } else {
                kept_segments.push(*s);
                kept_assigned.push(is_assigned);
            }
        }
        if removed.is_empty() {
            return;
        }
        // Merge the removed ranges (sorted; adjacent or
        // overlapping ranges coalesce).
        removed.sort_unstable();
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (start, end) in removed {
            match ranges.last_mut() {
                Some((_, last_end)) if start <= *last_end => {
                    *last_end = (*last_end).max(end);
                }
                _ => ranges.push((start, end)),
            }
        }
        let started = kept_segments.iter().filter(|s| !s.is_finished()).count() as u32;
        let mut k = connections.saturating_sub(started);
        if k == 0 {
            k = 1;
        }
        // Start from one fresh segment per merged range, then
        // split the largest piece until the target count is
        // reached (splitting stops on its own at one byte per
        // segment, which is the merged-byte-count cap).
        let mut fresh: Vec<Segment> = ranges
            .iter()
            .map(|(start, end)| Segment {
                start: *start,
                end: *end,
                done: 0,
            })
            .collect();
        while (fresh.len() as u32) < k {
            let mut widest: Option<usize> = None;
            let mut widest_len = 0u64;
            for (i, s) in fresh.iter().enumerate() {
                if s.len() > widest_len {
                    widest = Some(i);
                    widest_len = s.len();
                }
            }
            let Some(i) = widest else { break };
            if widest_len < 2 {
                break;
            }
            let s = fresh[i];
            let mid = s.start.saturating_add(s.len() / 2);
            if let Some(slot) = fresh.get_mut(i) {
                slot.end = mid;
            }
            fresh.insert(
                i + 1,
                Segment {
                    start: mid,
                    end: s.end,
                    done: 0,
                },
            );
        }
        // Merge kept + fresh back into ONE sorted list: a
        // kept partial segment can sit between two removed
        // ranges, so appending the fresh pieces after the
        // kept ones would leave the map unsorted.
        // Kept segments carry their rate samples with them
        // (matched by start — starts are never reused);
        // fresh segments start unmeasured.
        let mut all: Vec<(Segment, bool)> = kept_segments
            .into_iter()
            .zip(kept_assigned)
            .chain(fresh.into_iter().map(|s| (s, false)))
            .collect();
        all.sort_by_key(|(s, _)| s.start);
        let old_rates: Vec<RateSnapshot> = self
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| {
                (
                    s.start,
                    self.rate_first.get(i).copied().unwrap_or(None),
                    self.rate_last.get(i).copied().unwrap_or(None),
                )
            })
            .collect();
        self.segments = all.iter().map(|(s, _)| *s).collect();
        self.assigned = all.iter().map(|(_, a)| *a).collect();
        self.rate_first = self
            .segments
            .iter()
            .map(|s| {
                old_rates
                    .iter()
                    .find(|(start, _, _)| *start == s.start)
                    .and_then(|(_, f, _)| *f)
            })
            .collect();
        self.rate_last = self
            .segments
            .iter()
            .map(|s| {
                old_rates
                    .iter()
                    .find(|(start, _, _)| *start == s.start)
                    .and_then(|(_, _, l)| *l)
            })
            .collect();
    }

    /// Write the planner's segment map back into a task (the
    /// persist point for pause / progress saves). The map is
    /// coalesced on the way out — finished adjacent segments
    /// merge — so a long download's persisted map stays
    /// within the loader's segment cap. The planner's own
    /// list is untouched; workers keep their assignments.
    pub fn sync_into(&self, t: &mut TaskState) {
        t.segments = coalesce_segments_capped(&self.segments);
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}

// ---------------------------------------------------------------------------
// File names
// ---------------------------------------------------------------------------

/// The comparison key for a file name: the Unicode
/// lowercase fold. The downloads folder's filesystem treats
/// `File.bin` and `file.bin` as one name, so every collision
/// check — task names, foreign reservations, load-time
/// dedupe, name-claim hashing — compares keys, never raw
/// spellings. The display name itself is never folded.
pub fn name_key(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

/// The extension split shared by the sanitizer and the
/// deduper: the last `.` suffix, when it is at most 10 chars
/// and not the name's first char. Returns `(stem, Some(ext))`
/// or `(name, None)`.
fn split_extension(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => {
            let ext = &name[dot + 1..];
            if !ext.is_empty() && ext.chars().count() <= 10 {
                return (&name[..dot], Some(ext));
            }
            (name, None)
        }
        _ => (name, None),
    }
}

/// Device names Windows reserves in every directory, with or without
/// an extension. The superscript-digit ports and the `0` ports are
/// reserved too (Win32 path normalization treats them as devices).
const RESERVED_STEMS: [&str; 32] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
    "CONIN$",
    "CONOUT$",
];

/// True when `stem` (a file name up to its first or last dot) names a
/// Windows device. Trailing spaces and dots are ignored, as Win32 path
/// normalization ignores them (`"CON  .txt"` still opens the console).
pub fn is_windows_device_name(stem: &str) -> bool {
    let key = stem.trim_end_matches([' ', '.']).to_uppercase();
    RESERVED_STEMS.contains(&key.as_str())
}

fn truncate_to(s: &str, max_chars: usize, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for (i, c) in s.chars().enumerate() {
        if i >= max_chars || units + c.len_utf16() > max_units {
            break;
        }
        units += c.len_utf16();
        out.push(c);
    }
    out
}

/// True when `s` fits the file-name cap on both measures.
fn within_name_cap(s: &str) -> bool {
    s.chars().count() <= MAX_FILE_NAME_CHARS && s.encode_utf16().count() <= MAX_FILE_NAME_CHARS
}

/// Make an untrusted name safe to create on disk (and on
/// Windows in particular): keep only the last path component
/// (split on `/` and `\`), remove control characters and
/// `<>:"|?*`, trim trailing dots and spaces and leading
/// spaces, prefix Windows reserved device names with `_`,
/// and cap the result at 200 chars preserving the extension.
/// An empty result becomes `"download"`.
/// Unicode format characters (category Cf) stripped from
/// file names: the bidi controls can render a
/// name's extension reversed in Explorer and other UIs
/// (`invoice\u{202e}fdp.exe` is the classic spoof), and the
/// zero-width marks / BOM / soft hyphen serve no legitimate
/// purpose in a downloaded file's name. `char::is_control`
/// covers only category Cc, so these are named explicitly.
///
/// This delegates to the ONE shared set (`core::redact`),
/// which is what the log, the URL screen and the state
/// sanitizer use. The local copy that used to live here was
/// narrower: it missed the Unicode Tags range
/// (U+E0001 and U+E0020..U+E007F, the "invisible text" spoof set) and
/// the U+2028/U+2029 line/paragraph separators, so a hostile
/// Content-Disposition could still land a name carrying
/// invisible tag characters on disk. One set, one rule.
fn is_format_char(c: char) -> bool {
    crate::core::redact::is_invisible_format(c)
}

pub fn sanitize_file_name(raw: &str) -> String {
    let last = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| {
            !c.is_control()
                && !is_format_char(*c)
                && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
        .collect::<String>();
    let trimmed = last
        .trim_start_matches(' ')
        .trim_end_matches(['.', ' '])
        .to_string();
    if trimmed.is_empty() {
        return "download".to_string();
    }
    // Reserved device names: the stem before the FIRST dot,
    // case-insensitive, with or without an extension.
    // Win32 trims trailing spaces and
    // dots from a component before resolving it, so
    // "CON .txt" IS the CON device — the comparison stem
    // gets the same trim, or the check is bypassed by one
    // space.
    let stem = match trimmed.find('.') {
        Some(dot) => &trimmed[..dot],
        None => &trimmed[..],
    };
    // A leading-dot name (`.env`) is prefixed like a device
    // name: it is never traversal, but it has no business
    // landing in the downloads folder dressed as a dotfile.
    let prefixed = if is_windows_device_name(stem) || trimmed.starts_with('.') {
        format!("_{trimmed}")
    } else {
        trimmed
    };
    if within_name_cap(&prefixed) {
        return prefixed;
    }
    match split_extension(&prefixed) {
        (stem, Some(ext)) => {
            let keep_chars = MAX_FILE_NAME_CHARS
                .saturating_sub(1)
                .saturating_sub(ext.chars().count());
            let keep_units = MAX_FILE_NAME_CHARS
                .saturating_sub(1)
                .saturating_sub(ext.encode_utf16().count());
            // Truncation never leaves the stem ending in a
            // dot or space: Windows normalization strips
            // those, so the created name would differ from
            // the recorded one.
            let stem_part = truncate_to(stem, keep_chars, keep_units);
            let stem_part = stem_part.trim_end_matches(['.', ' ']);
            let stem_part = if stem_part.is_empty() {
                "download"
            } else {
                stem_part
            };
            format!("{stem_part}.{ext}")
        }
        _ => {
            let truncated = truncate_to(&prefixed, MAX_FILE_NAME_CHARS, MAX_FILE_NAME_CHARS);
            let truncated = truncated.trim_end_matches(['.', ' ']);
            if truncated.is_empty() {
                "download".to_string()
            } else {
                truncated.to_string()
            }
        }
    }
}

/// Percent-decode exactly once: valid `%XX` escapes become
/// their byte, invalid escapes stay literal. The byte stream
/// is then read as UTF-8 (lossy — a hostile name degrades to
/// replacement chars, never to a panic).
fn percent_decode_once(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The file name a URL suggests: its last non-empty path
/// segment, percent-decoded exactly once, sanitized. Query
/// and fragment never contribute; no usable segment →
/// `"download"`.
pub fn file_name_from_url(url: &str) -> String {
    let after_scheme = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let path = match after_scheme.find('/') {
        Some(i) => {
            let p = &after_scheme[i..];
            let end = p.find(['?', '#']).unwrap_or(p.len());
            &p[..end]
        }
        None => "",
    };
    let segment = path.split('/').rfind(|s| !s.is_empty());
    match segment {
        Some(seg) => sanitize_file_name(&percent_decode_once(seg)),
        None => "download".to_string(),
    }
}

/// Split a header parameter list on `;` without splitting
/// inside a quoted string.
fn split_params(header: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for c in header.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if in_quotes && c == '\\' {
            current.push(c);
            escaped = true;
        } else if c == '"' {
            in_quotes = !in_quotes;
            current.push(c);
        } else if c == ';' && !in_quotes {
            out.push(current);
            current = String::new();
        } else {
            current.push(c);
        }
    }
    out.push(current);
    out
}

/// Unquote a `filename="..."` value (backslash escapes are
/// resolved); a bare token passes through trimmed.
fn unquote_value(value: &str) -> String {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for c in rest.chars() {
            if escaped {
                out.push(c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                break;
            } else {
                out.push(c);
            }
        }
        out
    } else {
        value.to_string()
    }
}

/// Extract the file name from a `Content-Disposition`
/// header: the RFC 5987 `filename*` form (percent-decoded)
/// is preferred, then a quoted or token `filename`. Returns
/// the RAW extracted name — sanitizing it is the caller's
/// step. `None` when absent or empty.
pub fn file_name_from_disposition(header: &str) -> Option<String> {
    let mut star: Option<String> = None;
    let mut plain: Option<String> = None;
    for (i, part) in split_params(header).into_iter().enumerate() {
        if i == 0 {
            continue; // the disposition type itself
        }
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_lowercase();
        let value = value.trim();
        if key == "filename*" {
            // Charset'lang'percent-encoded — the charset is
            // taken on trust (probes are UTF-8).
            let decoded = match (value.find('\''), value.rfind('\'')) {
                (Some(first), Some(last)) if last > first => {
                    percent_decode_once(&value[last + 1..])
                }
                _ => percent_decode_once(value),
            };
            if !decoded.trim().is_empty() {
                star = Some(decoded);
            }
        } else if key == "filename" {
            let name = unquote_value(value);
            if !name.trim().is_empty() {
                plain = Some(name);
            }
        }
    }
    star.or(plain)
}

/// If `exists(name)`, try `base (1).ext`, `base (2).ext`, …
/// returning the first free name.
pub fn name_taken_in_dirs(dir: &Path, legacy: Option<&Path>, candidate: &str) -> bool {
    dir.join(candidate).exists()
        || dir.join(format!("{candidate}.part")).exists()
        || legacy.is_some_and(|d| {
            d.join(candidate).exists() || d.join(format!("{candidate}.part")).exists()
        })
}

pub fn dedupe_file_name(name: &str, exists: impl Fn(&str) -> bool) -> String {
    if !exists(name) {
        return name.to_string();
    }
    let (stem, ext) = split_extension(name);
    let mut last_tried = name.to_string();
    for i in 1..=99_999u32 {
        let suffix = format!(" ({i})");
        let tail = match ext {
            Some(ext) => format!("{suffix}.{ext}"),
            None => suffix,
        };
        let stem_part = truncate_to(
            stem,
            MAX_FILE_NAME_CHARS.saturating_sub(tail.chars().count()),
            MAX_FILE_NAME_CHARS.saturating_sub(tail.encode_utf16().count()),
        );
        // The same truncation rule as the sanitizer: the
        // stem never ends in a dot or space before the
        // dedupe suffix.
        let stem_part = stem_part.trim_end_matches(['.', ' ']);
        let stem_part = if stem_part.is_empty() {
            "download"
        } else {
            stem_part
        };
        let candidate = format!("{stem_part}{tail}");
        if !exists(&candidate) {
            return candidate;
        }
        last_tried = candidate;
    }
    last_tried
}

// ---------------------------------------------------------------------------
// URLs and cookies
// ---------------------------------------------------------------------------

/// The host of an http(s)-style URL, lowercased: userinfo and
/// port stripped, a bracketed IPv6 literal unbracketed.
/// `None` when there is no authority to speak of.
pub fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    // A trailing dot is the same host; trim it so every
    // host comparison (cookie domain, capture allowance)
    // judges `example.com.` and `example.com` alike.
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host.to_lowercase())
    }
}

/// Downloads ride plain HTTP(S) only — no file:, no ftp:,
/// no script schemes, and a host must be present.
pub fn is_downloadable_url(url: &str) -> bool {
    // The transport refuses raw controls/spaces outright and
    // cannot connect to a non-numeric or out-of-range port;
    // accepting such a URL here only queued a task that was
    // guaranteed to fail as "unsupported URL" (and overwrote
    // the honest rejection reason). A backslash in the
    // authority is refused too: browsers read it as a path
    // separator, this parser reads it as authority text, and
    // the two readings name different hosts.
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('\\') {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or("");
    // Unbracketed multi-colon authority (host:80:90, a bare
    // IPv6 literal) skipped port validation entirely.
    if !host_port.starts_with('[') && host_port.matches(':').count() > 1 {
        return false;
    }
    if let Some(bracketed) = host_port.strip_prefix('[') {
        // Bracketed literal: optional :port after the ']',
        // numeric and in range when present.
        let Some((host, after)) = bracketed.split_once(']') else {
            return false;
        };
        if host.is_empty() {
            return false;
        }
        match after.strip_prefix(':') {
            Some(port) => {
                if port.is_empty()
                    || !port.bytes().all(|b| b.is_ascii_digit())
                    || port.parse::<u16>().is_err()
                {
                    return false;
                }
            }
            None if !after.is_empty() => return false,
            None => {}
        }
    } else if host_port.matches(':').count() == 1 {
        let Some((host, port)) = host_port.rsplit_once(':') else {
            return false;
        };
        if host.is_empty()
            || port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
    }
    url_host(url).is_some()
}

/// The verdict of [`triage_download_uri`]: accept the URL
/// for download, or reject it with a PLAIN reason that
/// renders verbatim in the panel's error line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadTriage {
    Accept,
    Reject(&'static str),
}

/// Acceptance is exactly [`is_downloadable_url`]; every
/// rejection carries the reason, so the caller can record a
/// Failed task the user can see. The scheme (the text before
/// the first `:`) is extracted BEFORE the "has ://" question,
/// so a `blob:https://…` URI — which contains "://" inside
/// itself — lands on the scheme branch, never on the no-scheme
/// branch.
pub fn triage_download_uri(uri: &str) -> DownloadTriage {
    if uri.trim().is_empty() {
        return DownloadTriage::Reject("empty link");
    }
    if is_downloadable_url(uri) {
        return DownloadTriage::Accept;
    }
    // Not acceptable: name the reason. A scheme is the text
    // before the first `:` when that colon precedes any
    // path/query/fragment delimiter (`data:…`, `file:…`,
    // `blob:…`); a colon later in the string is path text,
    // not a scheme.
    let scheme = match uri.find(':') {
        Some(colon) if !uri[..colon].contains(['/', '?', '#']) => Some(&uri[..colon]),
        _ => None,
    };
    match scheme {
        // An http/https spelling that is not downloadable
        // failed the one remaining check: it has no host.
        Some(s) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => {
            DownloadTriage::Reject("the link has no host")
        }
        Some(_) => DownloadTriage::Reject("Pico can only download http/https links"),
        None => DownloadTriage::Reject("not a web link"),
    }
}

/// The only form in which a REJECTED download's URI may be
/// persisted: scheme, plus the host when one can be named,
/// and nothing else — `data:`, `blob://example.com`,
/// `ftp://example.com`, `unknown:` for text with no scheme.
/// A rejected URI is never fetched, so its path, query and
/// payload have no use in the record; a `data:` URI's payload
/// or a signed link's token must not sit in the plaintext
/// task file (unbounded, it could also grow the record past
/// the loader's size cap and get the record quarantined).
/// The host is kept so the downloads page can still say
/// where the refused link pointed. Idempotent: redacting a
/// redacted URI returns it unchanged, which is how the
/// loader recognizes its own rejected records.
pub fn redacted_rejected_uri(uri: &str) -> String {
    let scheme = match uri.find(':') {
        Some(colon) if !uri[..colon].contains(['/', '?', '#']) => {
            let raw = &uri[..colon];
            let valid = !raw.is_empty()
                && raw.len() <= 32
                && raw.as_bytes()[0].is_ascii_alphabetic()
                && raw
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
            if valid {
                raw.to_ascii_lowercase()
            } else {
                "unknown".to_string()
            }
        }
        _ => "unknown".to_string(),
    };
    // The host, when the URI (or, for `blob:https://…`, the
    // URI it wraps) carries an authority. `url_host` already
    // drops userinfo and port and lowercases; the charset
    // check keeps a crafted authority from smuggling path or
    // payload text into the stored form.
    let host = url_host(uri).or_else(|| uri.split_once(':').and_then(|(_, rest)| url_host(rest)));
    match host {
        Some(host)
            if host.len() <= 253
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':')) =>
        {
            if host.contains(':') {
                format!("{scheme}://[{host}]")
            } else {
                format!("{scheme}://{host}")
            }
        }
        _ => format!("{scheme}:"),
    }
}

/// Is `uri` already in the persisted rejected-record form
/// (see [`redacted_rejected_uri`])? The loader salvages a
/// Failed record carrying exactly this shape; anything else
/// non-downloadable is not a record this writer produced.
pub fn is_redacted_rejected_uri(uri: &str) -> bool {
    !is_downloadable_url(uri) && redacted_rejected_uri(uri) == uri
}

/// How the tab came to exist: a tab the SITE
/// opened (new-window/popup adoption) vs one the USER
/// opened (new-tab gesture, startup, typed navigation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnwindOrigin {
    Adopted,
    User,
}

/// What the shell should do with a tab whose main-frame
/// navigation was just captured as a download.
///
/// The extension: a tab the site opened only to
/// carry this download (an adopted new-window/popup tab
/// with no page of its own) closes instead of converting
/// to the start page — it was never the user's tab to
/// keep. A user's own tab, and the window's only tab in
/// every case, never closes this way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnwindAction {
    /// Leave the tab alone: the capture was not this tab's
    /// in-flight main-frame navigation (a subframe or
    /// download-attribute capture, or the user has already
    /// moved the tab elsewhere), or a traversal landing is
    /// already in flight and will reconcile the tab itself.
    None,
    /// The captured URL itself is the tab's current history
    /// entry (it somehow committed): traverse back to the
    /// previous entry through the history machinery, the
    /// same landing a user's own Back produces.
    Back,
    /// Reload the tab's last committed page: the captured
    /// navigation never committed (the standard case), so
    /// the committed page is where the user still is.
    NavigateTo(String),
    /// The tab has no committed page to return to (a fresh
    /// tab or popup whose first navigation was the file):
    /// convert it to the start page rather than leaving it
    /// parked on the file URL.
    StartPage,
    /// The tab exists only to carry this download (site-
    /// opened, no page of its own, not the window's only
    /// tab): close it through the ordinary tab-close path.
    CloseTab,
}

/// Decide the unwind for one download capture.
/// The mechanism
/// this answers: a main-frame navigation to a file URL is
/// adopted by the tab's URL state at load start (the
/// address bar shows the file URL, the tab shows Loading),
/// then the download handler cancels WebView2's download
/// — and no load-finish event ever reconciles the tab, so
/// without an unwind it sits on the file URL forever. The
/// decision is pure over the tab state the shell already
/// tracks:
///
/// So: if a chain member committed as the current entry, go
/// Back to the previous entry when a real (non-chain) one
/// exists — the tab had a life before the file — unless there
/// is none or it is also a chain member, which would loop or
/// land on a hop: then CloseTab when the tab is adopted and not
/// the only tab, else StartPage. If nothing (or only a chain
/// member) ever committed, the tab was opened for this
/// download: CloseTab when it is adopted and not the only tab,
/// else StartPage.
#[allow(clippy::too_many_arguments)]
pub fn unwind_action(
    live_url: &str,
    committed_url: Option<&str>,
    prev_committed_url: Option<&str>,
    captured_url: &str,
    chain: &[String],
    traversal_pending: bool,
    origin: UnwindOrigin,
    only_tab: bool,
) -> UnwindAction {
    if captured_url.is_empty() {
        return UnwindAction::None;
    }
    let in_chain = |u: &str| -> bool {
        if chain.is_empty() {
            u == captured_url
        } else {
            chain.iter().any(|c| c == u)
        }
    };
    if !in_chain(live_url) {
        return UnwindAction::None;
    }
    if traversal_pending {
        return UnwindAction::None;
    }
    // A site-opened tab with no page of its own exists
    // only to carry this download: close it. A
    // user's own tab, and the window's only tab, fall
    // back to the start page instead.
    let close_or_start = if origin == UnwindOrigin::Adopted && !only_tab {
        UnwindAction::CloseTab
    } else {
        UnwindAction::StartPage
    };
    // A previous entry that is itself a chain member is
    // a redirect hop, not a page: dropped before judging.
    let real_prev = prev_committed_url.filter(|prev| !in_chain(prev));
    match committed_url {
        Some(committed) if in_chain(committed) => match real_prev {
            Some(_) => UnwindAction::Back,
            _ => close_or_start,
        },
        Some(committed) => UnwindAction::NavigateTo(committed.to_string()),
        None => close_or_start,
    }
}

/// A run-generation gate: the pure decision behind instant
/// pause/cancel. Token 0 is never valid: a fresh gate accepts
/// nothing, and `begin` saturates upward from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationGate {
    current: u64,
}

impl GenerationGate {
    pub fn new() -> Self {
        Self { current: 0 }
    }

    /// Mint the token for a new run: advances the current
    /// generation (saturating) and returns it.
    pub fn begin(&mut self) -> u64 {
        self.current = self.current.saturating_add(1);
        self.current
    }

    pub fn invalidate(&mut self) -> u64 {
        self.current = self.current.saturating_add(1);
        self.current
    }

    /// True only for the live token: never 0, and only the
    /// current generation.
    pub fn accepts(&self, token: u64) -> bool {
        token != 0 && token == self.current
    }

    pub fn current(&self) -> u64 {
        self.current
    }
}

impl Default for GenerationGate {
    fn default() -> Self {
        Self::new()
    }
}

/// The request path of a URL (everything from the first
/// `/` after the authority, query/fragment excluded); `/`
/// when the URL has no path.
fn url_path(url: &str) -> &str {
    let rest = match url.split_once("://") {
        Some((_, r)) => r,
        None => url,
    };
    // A '?'/'#' before the first '/' means the request
    // path is "/" — the slash inside the query/fragment
    // (https://host?next=/private) is not a path, and
    // cookie path-matching must not see it as one.
    match rest.find(['/', '?', '#']) {
        Some(i) if rest.as_bytes()[i] == b'/' => {
            let p = &rest[i..];
            let end = p.find(['?', '#']).unwrap_or(p.len());
            &p[..end]
        }
        _ => "/",
    }
}

/// RFC 6265 §5.1.4 path-match: the request path equals the
/// cookie path, or the cookie path is a prefix ending in
/// `/`, or it is a prefix and the next request-path char is
/// `/`. An empty or non-`/` cookie path means `/`.
fn cookie_path_matches(cookie_path: &str, request_path: &str) -> bool {
    let cp = if cookie_path.is_empty() || !cookie_path.starts_with('/') {
        "/"
    } else {
        cookie_path
    };
    if request_path == cp {
        return true;
    }
    request_path.starts_with(cp)
        && (cp.ends_with('/') || request_path.as_bytes().get(cp.len()) == Some(&b'/'))
}

/// The `Cookie` header for one request: which of the task's
/// captured cookies apply to `url`. Pairs join as `name=value`
/// with `"; "`; `None` when no cookie applies.
pub fn cookie_header(cookies: &[CookiePair], url: &str) -> Option<String> {
    let host = url_host(url)?;
    let is_https = url
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"));
    let request_path = url_path(url);
    let now = unix_now_ms();
    let mut pairs: Vec<String> = Vec::new();
    for c in cookies {
        // Defense in depth for a list that never passed the
        // sanitizer: a name/value that could mint extra
        // pairs or split the header never rides.
        if c.name.is_empty()
            || c.name.contains([';', '='])
            || c.name
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
            || c.value.contains(';')
            || c.value.chars().any(char::is_control)
        {
            continue;
        }
        if c.secure && !is_https {
            continue;
        }
        if let Some(exp) = c.expires_unix_ms {
            if exp <= now {
                continue;
            }
        }
        if !cookie_path_matches(&c.path, request_path) {
            continue;
        }
        let domain = c.domain.to_lowercase();
        let domain = domain.strip_prefix('.').unwrap_or(&domain);
        // Both sides of the comparison shed the trailing
        // dot: the request host via `url_host`, the cookie
        // domain here (a record persisted before the
        // sanitizer trimmed it still has to match).
        let domain = domain.trim_end_matches('.');
        if domain.is_empty() {
            continue;
        }
        // Domain-match suffix rules apply to domain names
        // only (RFC 6265 §5.1.3): an IP host matches a cookie
        // domain exactly or not at all — `1.2.3.4` must not
        // receive a cookie scoped to `2.3.4`.
        let host_is_ip = host.parse::<std::net::IpAddr>().is_ok();
        let applies = if c.host_only || host_is_ip {
            host == domain
        } else {
            host == domain || host.ends_with(&format!(".{domain}"))
        };
        if applies {
            pairs.push(format!("{}={}", c.name, c.value));
        }
    }
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

/// May the cookies of the page at `page_url` be captured for a
/// download of `download_url`? Cross-site downloads still work;
/// they just carry no cookies.
pub fn cookie_capture_allowed(page_url: &str, download_url: &str) -> bool {
    let (Some(page_host), Some(dl_host)) = (url_host(page_url), url_host(download_url)) else {
        return false;
    };
    if page_host == dl_host {
        return true;
    }
    // Suffix kinship is a domain-name notion; IP hosts are
    // kin only when identical (handled above).
    if page_host.parse::<std::net::IpAddr>().is_ok() || dl_host.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    dl_host.ends_with(&format!(".{page_host}")) || page_host.ends_with(&format!(".{dl_host}"))
}

/// Remove any `user[:pass]@` userinfo from a URL's
/// authority. An `@` in the path/query is not userinfo and
/// is left alone.
pub fn strip_url_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let auth_end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    match authority.rfind('@') {
        Some(at) => format!("{scheme}://{}{}", &authority[at + 1..], &rest[auth_end..]),
        None => url.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Probe / resume
// ---------------------------------------------------------------------------

/// What a probe (HEAD, or the ranged-GET fallback) learned
/// about the resource a task points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFacts {
    pub status: u16,
    pub total: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// The supervisor's call at (re)start: download fresh,
/// resume the partial file, or throw it away and restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDecision {
    Fresh,
    Resume,
    Restart,
}

/// Decide from the saved state and a fresh probe:
///
/// - Nothing downloaded yet → [`ResumeDecision::Fresh`].
/// - Else [`ResumeDecision::Restart`] when: the totals
///   differ (both known, unequal); the saved total is known
///   but the probe's is not; the saved task's total is
///   unknown (an open-ended partial can never resume);
///   etag / last-modified are present on both sides and
///   differ; or the probe lost range support.
/// - Else [`ResumeDecision::Resume`]. A validator absent on
///   one side only falls back to the remaining checks —
///   total equality is the floor. A WEAK etag counts as
///   absent on both sides: it is never
///   compared, never sent in `If-Range`, and never waives
///   the manager's spot check.
///
/// The etag as a STRONG validator, or `None` when it is
/// weak. RFC 9110 §13.1.5: a client MUST
/// NOT send a weak entity tag (`W/"…"`) in `If-Range` —
/// a weak tag asserts only semantic equivalence (§8.8.1),
/// so two different byte streams may share one and string
/// equality proves nothing about byte identity. Every
/// place Pico would trust an etag — the resume decision,
/// the refresh decision, the `If-Range` the manager sends,
/// the spot-check waiver — goes through this filter, so a
/// weak tag is treated exactly like no tag at all.
pub fn strong_etag(etag: &str) -> Option<&str> {
    let etag = etag.trim();
    if etag.starts_with("W/") {
        None
    } else {
        Some(etag)
    }
}

pub fn resume_decision(saved: &TaskState, probe: &ProbeFacts) -> ResumeDecision {
    if saved.downloaded() == 0 {
        return ResumeDecision::Fresh;
    }
    if saved.total.is_none() || probe.total.is_none() {
        return ResumeDecision::Restart;
    }
    if saved.total != probe.total {
        return ResumeDecision::Restart;
    }
    if let (Some(a), Some(b)) = (
        saved.etag.as_deref().and_then(strong_etag),
        probe.etag.as_deref().and_then(strong_etag),
    ) {
        if a != b {
            return ResumeDecision::Restart;
        }
    }
    if let (Some(a), Some(b)) = (&saved.last_modified, &probe.last_modified) {
        if a != b {
            return ResumeDecision::Restart;
        }
    }
    if !probe.accept_ranges {
        return ResumeDecision::Restart;
    }
    ResumeDecision::Resume
}

// ---------------------------------------------------------------------------
// Failure taxonomy, retry policy and link refresh
// ---------------------------------------------------------------------------

/// What KIND of failure stopped a task. The class —
/// not the raw message — drives the retry policy and the
/// hint the downloads page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    Network,
    Server,
    RateLimited,
    NotFound,
    Auth,
    Disk,
    RangeLost,
    Changed,
    Other,
}

impl FailureClass {
    /// Stable log / wire spelling.
    pub fn label(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Server => "server",
            Self::RateLimited => "rate-limited",
            Self::NotFound => "not-found",
            Self::Auth => "auth",
            Self::Disk => "disk",
            Self::RangeLost => "range-lost",
            Self::Changed => "changed",
            Self::Other => "other",
        }
    }
}

/// Find the HTTP status a failure message carries: the
/// first `HTTP <3-digit>` token (the manager's strings are
/// "HTTP {status}", "unfollowable redirect (HTTP
/// {status})", "HTTP 416", "short response (HTTP 206)", …).
/// A digit run longer than three is not a status token.
pub fn http_status_of(message: &str) -> Option<u16> {
    let bytes = message.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = message[from..].find("HTTP ") {
        let start = from + rel + 5;
        let digits = &bytes[start.min(bytes.len())..];
        if digits.len() >= 3
            && digits[..3].iter().all(u8::is_ascii_digit)
            && digits.get(3).is_none_or(|b| !b.is_ascii_digit())
        {
            // Three ASCII digits always parse into a u16.
            let value = digits[..3]
                .iter()
                .fold(0u16, |acc, b| acc * 10 + u16::from(b - b'0'));
            return Some(value);
        }
        from = from + rel + 5;
    }
    None
}

/// Classify one of the manager's real failure strings.
/// A carried HTTP status decides first; without
/// one, the known message shapes decide, and anything
/// unrecognized is a network failure (the transport's
/// ordinary way to die).
pub fn classify_failure(message: &str) -> FailureClass {
    if let Some(status) = http_status_of(message) {
        return match status {
            404 => FailureClass::NotFound,
            401 | 403 => FailureClass::Auth,
            429 => FailureClass::RateLimited,
            416 => FailureClass::RangeLost,
            500..=599 => FailureClass::Server,
            _ => FailureClass::Other,
        };
    }
    if message.contains("not enough disk space")
        || message.contains("disk nearly full")
        || message.contains("cannot prepare file")
        || message.contains("cannot open file")
        || message.contains("cannot move finished file")
        || message.contains("write failed")
        || message.contains("seek failed")
    {
        return FailureClass::Disk;
    }
    if message.contains("server stopped honoring ranges") {
        return FailureClass::RangeLost;
    }
    if message.contains("size mismatch") || message.contains("checksum mismatch") {
        return FailureClass::Changed;
    }
    if message.contains("unsupported URL")
        || message.contains("transport unavailable")
        // Permanent redirect refusals: retrying the same
        // URL re-walks the same chain to the same refusal.
        || message.contains("redirect from https to http refused")
        || message.contains("redirect from a public address")
        || message.contains("unfollowable redirect")
        || message.contains("too many redirects")
        || message.contains("invalid request header")
    {
        return FailureClass::Other;
    }
    FailureClass::Network
}

/// What the manager should do with a failed task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPolicy {
    /// Retry in place after this many milliseconds.
    Retry { after_ms: u64 },
    /// Restart the task from zero, once.
    RestartOnce,
    /// Do not retry automatically.
    FailNow,
}

/// The retry policy for a failure class and the number of
/// automatic retries already spent: transient
/// classes retry on the [`AUTO_RETRY_BACKOFF_MS`] ladder
/// until [`AUTO_RETRY_MAX`]; a lost range or a changed
/// file restarts once from zero; everything else fails.
pub fn retry_policy(class: FailureClass, auto_retries: u32) -> RetryPolicy {
    match class {
        FailureClass::Network | FailureClass::Server | FailureClass::RateLimited => {
            if auto_retries < AUTO_RETRY_MAX {
                let idx = (auto_retries as usize).min(AUTO_RETRY_BACKOFF_MS.len() - 1);
                match AUTO_RETRY_BACKOFF_MS.get(idx) {
                    Some(ms) => RetryPolicy::Retry { after_ms: *ms },
                    None => RetryPolicy::FailNow,
                }
            } else {
                RetryPolicy::FailNow
            }
        }
        FailureClass::RangeLost | FailureClass::Changed => {
            if auto_retries == 0 {
                RetryPolicy::RestartOnce
            } else {
                RetryPolicy::FailNow
            }
        }
        FailureClass::NotFound | FailureClass::Auth | FailureClass::Disk | FailureClass::Other => {
            RetryPolicy::FailNow
        }
    }
}

/// [`retry_policy`] with the server's `Retry-After` honored:
/// when the failing
/// response carried the header, the retry delay is FLOORED
/// at its value — the server chose that delay explicitly,
/// and Pico's fixed ladder may only ever wait LONGER than
/// it asked, never less. The honored value is capped at
/// [`RETRY_AFTER_CAP_MS`] so a hostile or broken server
/// cannot park a task indefinitely. Non-retry outcomes
/// (RestartOnce, FailNow) are untouched: a restart is not
/// a retry the header speaks to.
pub fn retry_policy_with_retry_after(
    class: FailureClass,
    auto_retries: u32,
    retry_after_ms: Option<u64>,
) -> RetryPolicy {
    let policy = retry_policy(class, auto_retries);
    if let (RetryPolicy::Retry { after_ms }, Some(hint)) = (policy, retry_after_ms) {
        let honored = hint.min(RETRY_AFTER_CAP_MS);
        return RetryPolicy::Retry {
            after_ms: after_ms.max(honored),
        };
    }
    policy
}

/// Parse a `Retry-After` header value into a delay in
/// milliseconds (RFC 9110 §10.2.3: `delay-seconds` or an
/// HTTP-date). `now_ms` is the caller's wall clock (unix
/// ms) for the date form; a date in the past is a zero
/// delay. Anything unparseable is `None` — the caller
/// falls back to its own ladder, exactly as if the header
/// had not been sent.
pub fn parse_retry_after_ms(value: &str, now_ms: u64) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        // An absurdly long delay saturates instead of being
        // dropped: the caller caps it to its own maximum.
        let secs = value.parse::<u64>().unwrap_or(u64::MAX);
        return Some(secs.saturating_mul(1000));
    }
    let date_ms = parse_http_date_ms(value)?;
    Some(date_ms.saturating_sub(now_ms))
}

/// Parse an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`)
/// into unix milliseconds, sharing the server's strict
/// parser so both sides agree on what a valid date is.
fn parse_http_date_ms(value: &str) -> Option<u64> {
    crate::core::server::parse_http_date(value)?.checked_mul(1000)
}

/// The plain-language hint for a failure class —
/// shown under the error on the downloads page. Only the
/// classes where a hint tells the user something the raw
/// message does not have one.
pub fn failure_hint(class: FailureClass) -> Option<&'static str> {
    match class {
        FailureClass::Auth => Some("the link may have expired — use Refresh link"),
        FailureClass::NotFound => Some("the file is gone from the server (404)"),
        FailureClass::Disk => {
            Some("a disk problem stopped this download — free space, then Resume")
        }
        FailureClass::RangeLost => Some("the server stopped honoring ranges"),
        FailureClass::Changed => Some("the file changed on the server"),
        _ => None,
    }
}

/// The link-refresh decision: after the user pastes
/// a fresh URL for a task, may the partial file resume
/// against it, or must the task restart?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshDecision {
    RebindResume,
    RebindRestart,
}

/// Decide from the saved state and a probe OF THE NEW URL.
/// Resume only when every fact agrees: some bytes
/// are on disk, the probe answered in 200..400, both
/// totals are known and equal, neither validator is
/// contradicted (present on both sides and different),
/// and the new endpoint still honors ranges.
pub fn refresh_decision(saved: &TaskState, probe: &ProbeFacts) -> RefreshDecision {
    if saved.downloaded() == 0 {
        return RefreshDecision::RebindRestart;
    }
    if !(200..400).contains(&probe.status) {
        return RefreshDecision::RebindRestart;
    }
    match (saved.total, probe.total) {
        (Some(a), Some(b)) if a == b => {}
        _ => return RefreshDecision::RebindRestart,
    }
    if let (Some(a), Some(b)) = (
        saved.etag.as_deref().and_then(strong_etag),
        probe.etag.as_deref().and_then(strong_etag),
    ) {
        if a != b {
            return RefreshDecision::RebindRestart;
        }
    }
    if let (Some(a), Some(b)) = (&saved.last_modified, &probe.last_modified) {
        if a != b {
            return RefreshDecision::RebindRestart;
        }
    }
    if !probe.accept_ranges {
        return RefreshDecision::RebindRestart;
    }
    RefreshDecision::RebindResume
}

/// True when a refresh rebind carries a validator the old
/// file never proved: the probe states a strong etag or a
/// Last-Modified that the saved record does not already
/// hold identically. Such a validator says nothing about
/// the bytes already on disk — the new URL may serve a
/// different same-size file — so the manager clears the
/// saved validators on rebind and the next resume runs its
/// spot-check instead of waiving it on the new validator's
/// say-so. A weak etag is no validator at all, on either
/// side.
pub fn refresh_validators_unverified(saved: &TaskState, probe: &ProbeFacts) -> bool {
    let etag_new = match probe.etag.as_deref().and_then(strong_etag) {
        Some(new) => saved.etag.as_deref().and_then(strong_etag) != Some(new),
        None => false,
    };
    let modified_new = match &probe.last_modified {
        Some(new) => saved.last_modified.as_ref() != Some(new),
        None => false,
    };
    etag_new || modified_new
}

// ---------------------------------------------------------------------------
// Speed limiting
// ---------------------------------------------------------------------------

/// A token bucket for the global speed limit:
/// capacity is ONE SECOND of rate (a one-second burst),
/// refilled continuously. Rate 0 is unlimited/off: every
/// take succeeds and no wait is ever owed. Tokens are
/// tracked in milli-tokens (1 token = 1000 milli) so many
/// small refills accumulate exactly — a refill of 1 ms at
/// 3 tokens/s adds 3 milli-tokens instead of rounding to
/// zero and drifting forever (the no-drift law).
///
/// The balance is SIGNED: [`TokenBucket::drain`] may drive it
/// negative — curl's debt-drain shape (`lib/ratelimit.c`,
/// reimplemented from the algorithm; curl license).
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate_per_sec: u64,
    tokens_milli: i128,
    last_ms: u64,
}

impl TokenBucket {
    /// A bucket that starts FULL at `rate_per_sec`
    /// (tokens = rate; rate 0 = unlimited/off).
    pub fn new(rate_per_sec: u64, now_ms: u64) -> Self {
        Self {
            rate_per_sec,
            tokens_milli: i128::from(rate_per_sec) * 1000,
            last_ms: now_ms,
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate_per_sec
    }

    fn capacity_milli(&self) -> i128 {
        i128::from(self.rate_per_sec) * 1000
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        self.last_ms = self.last_ms.max(now_ms);
        if elapsed == 0 || self.rate_per_sec == 0 {
            return;
        }
        // Milli-tokens accrue at `rate` per millisecond: exact
        // integer math, no fractional loss.
        let add = i128::from(elapsed).saturating_mul(i128::from(self.rate_per_sec));
        // Saturating: for absurd (rate × elapsed)
        // products the clamp to capacity makes
        // saturation the correct result. The clamp is
        // one-sided — a negative (debt) balance is
        // never forgiven by a refill, only repaid
        // toward zero and beyond.
        self.tokens_milli = self
            .tokens_milli
            .saturating_add(add)
            .min(self.capacity_milli());
    }

    /// A debt balance survives the change (it is below any
    /// capacity by construction) and is repaid at the new rate.
    pub fn set_rate(&mut self, rate_per_sec: u64, now_ms: u64) {
        self.refill(now_ms);
        self.rate_per_sec = rate_per_sec;
        let cap = self.capacity_milli();
        if self.tokens_milli > cap {
            self.tokens_milli = cap;
        }
        // Note: coming OFF unlimited (old rate 0) starts
        // empty — refill() added nothing at rate 0, so the
        // balance was 0 and the clamp keeps it there. No
        // free refill is granted on a rate change.
    }

    /// Whole tokens available right now (refills first).
    /// Unlimited (rate 0) reports `u64::MAX`; a bucket in
    /// debt reports 0.
    pub fn available(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        if self.rate_per_sec == 0 {
            return u64::MAX;
        }
        if self.tokens_milli <= 0 {
            return 0;
        }
        u64::try_from(self.tokens_milli / 1000).unwrap_or(u64::MAX)
    }

    /// Take exactly `want` tokens: succeeds only when the
    /// FULL want is available. Rate 0 always succeeds.
    pub fn try_take(&mut self, want: u64, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.rate_per_sec == 0 {
            return true;
        }
        let cost = i128::from(want) * 1000;
        if self.tokens_milli >= cost {
            self.tokens_milli -= cost;
            true
        } else {
            false
        }
    }

    /// When the bucket is already in debt it refuses (returns
    /// false) and the caller waits [`TokenBucket::debt_wait_ms`]
    /// for the balance to climb back to zero first, so the
    /// overdraft never exceeds one caller's chunk. Rate 0 always
    /// succeeds.
    pub fn drain(&mut self, want: u64, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.rate_per_sec == 0 {
            return true;
        }
        if self.tokens_milli < 0 {
            return false;
        }
        self.tokens_milli -= i128::from(want) * 1000;
        true
    }

    /// Milliseconds until a debt balance returns to zero:
    /// 0 when the balance is non-negative or the rate is 0.
    pub fn debt_wait_ms(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        if self.rate_per_sec == 0 || self.tokens_milli >= 0 {
            return 0;
        }
        let deficit_milli = -self.tokens_milli;
        let rate = i128::from(self.rate_per_sec);
        let wait = (deficit_milli + rate - 1) / rate;
        u64::try_from(wait).unwrap_or(u64::MAX)
    }

    /// Milliseconds until `want` tokens are available: 0
    /// when a take would succeed now, when the rate is 0,
    /// or when `want` is 0; otherwise
    /// `ceil((want - tokens) * 1000 / rate)` in exact math.
    /// A debt balance simply deepens the deficit — the wait
    /// prices the overdraft's repayment first.
    pub fn wait_ms_for(&mut self, want: u64, now_ms: u64) -> u64 {
        self.refill(now_ms);
        if self.rate_per_sec == 0 || want == 0 {
            return 0;
        }
        let cost = i128::from(want) * 1000;
        if self.tokens_milli >= cost {
            return 0;
        }
        let deficit_milli = cost - self.tokens_milli;
        // Milli-tokens accrue at `rate` per ms, so the wait
        // is ceil(deficit_milli / rate) — the same value as
        // ceil((want - tokens) * 1000 / rate) over exact
        // (fractional) tokens.
        let rate = i128::from(self.rate_per_sec);
        let wait = (deficit_milli + rate - 1) / rate;
        u64::try_from(wait).unwrap_or(u64::MAX)
    }
}

/// Parse a `Content-Range` header (`bytes 0-1023/2048`) into
/// `(start, end INCLUSIVE, total)`. An unknown total (`*`),
/// a unit-range form, or numbers that do not cohere
/// (start past end, end at or past the total) are `None`.
pub fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let header = header.trim();
    let rest = header
        .get(..5)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes"))
        .map(|_| &header[5..])?
        .trim_start();
    let (range, total) = rest.split_once('/')?;
    let total: u64 = total.trim().parse().ok()?;
    let (start, end) = range.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if start > end || total == 0 || end >= total {
        return None;
    }
    Some((start, end, total))
}

// ---------------------------------------------------------------------------
// Straggler watchdog
// ---------------------------------------------------------------------------

/// Decide whether a segment is a straggler worth
/// restarting: over a full [`STRAGGLER_WINDOW_MS`] window
/// it delivered at under a QUARTER of its fair share of
/// the task's current rate (the task rate divided by the
/// unfinished segment count). Judged RELATIVE to the task
/// — never against an absolute floor — so a uniformly slow
/// link (every segment at its fair share) never trips it,
/// and neither does a task whose aggregate rate is zero or
/// unknown. Restarting is cheap and safe in Pico's shape:
/// the segment's bytes on disk are honest, and the retry
/// resumes from exactly that count on a fresh connection.
pub fn straggler_abort(
    window_ms: u64,
    segment_bytes_in_window: u64,
    task_rate_bps: f64,
    unfinished_segments: u64,
) -> bool {
    if window_ms < STRAGGLER_WINDOW_MS || unfinished_segments == 0 {
        return false;
    }
    if !task_rate_bps.is_finite() || task_rate_bps <= 0.0 {
        return false;
    }
    let fair_share = task_rate_bps / unfinished_segments as f64;
    let segment_rate = segment_bytes_in_window as f64 / (window_ms as f64 / 1000.0);
    segment_rate * 4.0 < fair_share
}

// ---------------------------------------------------------------------------
// Speed / ETA
// ---------------------------------------------------------------------------

/// A trailing-window transfer rate: `(ms, total_bytes)`
/// samples, rated over the last `SPEED_WINDOW_MS` of the
/// newest sample. Bytes going backwards reset the baseline
/// (a restart must not print a negative or absurd rate).
#[derive(Debug, Clone, Default)]
pub struct SpeedMeter {
    samples: Vec<(u64, u64)>,
}

impl SpeedMeter {
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    /// Record the task's total downloaded bytes at `now_ms`.
    /// Samples older than the window (relative to `now_ms`)
    /// are dropped; a total below the previous sample resets
    /// the baseline to this sample alone.
    pub fn record(&mut self, now_ms: u64, total_bytes: u64) {
        if let Some((_, last_total)) = self.samples.last() {
            if total_bytes < *last_total {
                self.samples.clear();
            }
        }
        self.samples.push((now_ms, total_bytes));
        let floor = now_ms.saturating_sub(SPEED_WINDOW_MS);
        self.samples.retain(|(t, _)| *t >= floor);
    }

    /// Bytes per second over the window ending at `now_ms`:
    /// `(bytes_newest - bytes_oldest_in_window) / dt`. `0.0`
    /// with fewer than two samples in the window, a span
    /// under `SPEED_MIN_DT_MS`, or a backwards step.
    pub fn rate(&self, now_ms: u64) -> f64 {
        let floor = now_ms.saturating_sub(SPEED_WINDOW_MS);
        let mut first: Option<(u64, u64)> = None;
        let mut last: Option<(u64, u64)> = None;
        let mut count = 0usize;
        for &sample in &self.samples {
            if sample.0 >= floor {
                if first.is_none() {
                    first = Some(sample);
                }
                last = Some(sample);
                count += 1;
            }
        }
        if count < 2 {
            return 0.0;
        }
        let (Some((t0, b0)), Some((t1, b1))) = (first, last) else {
            return 0.0;
        };
        let dt = t1.saturating_sub(t0);
        if dt < SPEED_MIN_DT_MS || b1 < b0 {
            return 0.0;
        }
        (b1 - b0) as f64 / (dt as f64 / 1000.0)
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }
}

/// Seconds left at `rate` bytes/sec, when the total is
/// known and the rate is usable. A finished (or
/// over-finished) task has 0 seconds left.
pub fn eta_seconds(total: Option<u64>, downloaded: u64, rate: f64) -> Option<u64> {
    let total = total?;
    if downloaded >= total {
        return Some(0);
    }
    if !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    let remaining = (total - downloaded) as f64;
    Some((remaining / rate).ceil() as u64)
}

/// Completion percentage in `0.0..=100.0`; `None` for an
/// unknown total. A zero-byte total is trivially complete.
pub fn percent(downloaded: u64, total: Option<u64>) -> Option<f64> {
    let total = total?;
    if total == 0 {
        return Some(100.0);
    }
    Some((downloaded as f64 / total as f64 * 100.0).min(100.0))
}

/// `humanize_bytes(rate) + "/s"` — the one byte humanizer
/// (`core::stats`) does the formatting, as everywhere else.
pub fn speed_text(rate: f64) -> String {
    let bytes = if rate.is_finite() && rate > 0.0 {
        rate.round() as u64
    } else {
        0
    };
    format!("{}/s", crate::core::stats::humanize_bytes(bytes))
}

/// `"—"` for an unknown ETA, else the shared duration
/// humanizer over the seconds.
pub fn eta_text(eta: Option<u64>) -> String {
    match eta {
        None => "—".to_string(),
        Some(seconds) => crate::core::stats::humanize_duration(seconds.saturating_mul(1000)),
    }
}

// ---------------------------------------------------------------------------
// Persisted task files
// ---------------------------------------------------------------------------

/// Move a corrupt task file out of the load path:
/// renamed to `<name>.corrupt` beside the
/// original — the nav store's quarantine pattern
/// (`core::navstore`) — so the bytes survive for inspection
/// instead of being silently dropped while their `.part`
/// is orphaned. Best-effort: a failed rename changes
/// nothing about the load outcome.
fn quarantine_task_file(path: &Path) {
    let name = path.file_name().map_or_else(
        || "task.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

/// Load every task file in `dir`: `*.json` files up to
/// 1 MiB, parsed and sanitized. A file that exists but is
/// oversized or unparseable is CORRUPT: it is quarantined
/// to `<name>.corrupt` rather than skipped
/// silently — the manager's startup sweep can then reap
/// the `.part` its record vouched for, and the user keeps
/// the evidence. (A file that cannot even be stat'ed or
/// read is left alone: another process may hold it, and
/// absence of evidence is not corruption.) A task that was
/// `Downloading` on disk loads as `Paused` — nothing is
/// running after a restart until the user (or the scheduler)
/// resumes it. Sorted by `added_ms`, then id. A missing
/// directory is an empty list.
///
/// Hardening of the load: a task persisted as `Queued` ALSO loads as
/// `Paused` (a queued task has no supervisor after a restart and the
/// panel offers it no resume — parked is the actionable state,
/// exactly like Downloading); a second file carrying an id already
/// loaded is dropped (two rows aliasing one task); and a
/// non-Complete task whose file name is already claimed by an
/// earlier task is deduped (two live tasks must never share one
/// `.part`). Sweep crash-leftover save temps in the task dir:
/// `save_task` writes `<id>.json.tmp-<pid>-<seq>` and a crash
/// between the fsync and the rename leaves one behind; the loader
/// below skips them (the extension is not `json`) but nothing ever
/// deleted them. Same age gate as the house stale-temp cleaners (>1
/// h), so a live peer's in-flight save is never touched.
/// Best-effort. A temp that just recovered a task is kept: until
/// the next save lands, it is the only complete copy.
/// A parseable main file always wins over its temps (a crash
/// between fsync and rename loses only that one update, never
/// resurrects an older state); only a missing or quarantined
/// main file recovers from the newest complete temp, and
/// deleting a task removes its temps too, so a deleted task
/// stays deleted.
fn sweep_stale_task_temps(entries: &[PathBuf], keep: &HashSet<PathBuf>) {
    const STALE_TEMP: std::time::Duration = std::time::Duration::from_secs(3600);
    for path in entries {
        let is_temp = path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().contains(".json.tmp-"));
        if !is_temp || keep.contains(path) {
            continue;
        }
        let stale = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > STALE_TEMP));
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The task id a save temp belongs to, when `name` is exactly
/// `<id>.json.tmp-<pid>-<seq>` with digit-only parts — a
/// hand-placed lookalike is never read as a recovery copy.
fn task_temp_id(name: &str) -> Option<u64> {
    let (id, rest) = name.split_once(".json.tmp-")?;
    let (pid, seq) = rest.split_once('-')?;
    if [id, pid, seq]
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    id.parse().ok()
}

pub fn load_tasks(dir: &Path) -> Vec<TaskState> {
    let mut out: Vec<TaskState> = Vec::new();
    let Ok(entry_list) = std::fs::read_dir(dir) else {
        return out;
    };
    let entries: Vec<PathBuf> = entry_list.flatten().map(|e| e.path()).collect();
    let mut seen_ids: HashSet<u64> = HashSet::new();
    let mut claimed_names: HashSet<String> = HashSet::new();
    // Main files that exist but could not be read: a peer may
    // hold them, so their temps are not recovery copies either.
    let mut unreadable_ids: HashSet<u64> = HashSet::new();
    let accept = |mut task: TaskState,
                  seen: &mut HashSet<u64>,
                  claimed: &mut HashSet<String>,
                  out: &mut Vec<TaskState>| {
        if matches!(task.status, TaskStatus::Downloading | TaskStatus::Queued) {
            task.status = TaskStatus::Paused;
        }
        if !seen.insert(task.id) {
            return;
        }
        // Name claims compare folded keys: `File.bin`
        // and `file.bin` are one name on the downloads
        // filesystem and must never load as two tasks
        // sharing a `.part`.
        if task.status != TaskStatus::Complete && claimed.contains(&name_key(&task.file_name)) {
            task.file_name = dedupe_file_name(&task.file_name, |c| claimed.contains(&name_key(c)));
        }
        claimed.insert(name_key(&task.file_name));
        out.push(task);
    };
    for path in &entries {
        match path.extension() {
            Some(ext) if ext == "json" => {}
            _ => continue,
        }
        let file_id = path
            .file_stem()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u64>().ok());
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() <= MAX_TASK_FILE_BYTES => {}
            Ok(_) => {
                quarantine_task_file(path);
                continue;
            }
            Err(_) => {
                if let Some(id) = file_id {
                    unreadable_ids.insert(id);
                }
                continue;
            }
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            if let Some(id) = file_id {
                unreadable_ids.insert(id);
            }
            continue;
        };
        let Ok(task) = serde_json::from_str::<TaskState>(&text) else {
            quarantine_task_file(path);
            continue;
        };
        // The record must carry the id its file name claims
        // — the same rule temp recovery and
        // `reload_task_record` already enforce, in its exact
        // spelling: the stem must be `task.id`'s decimal form
        // and nothing else. Any other stem (`foo`, `007`,
        // `+7` for id 7) would load a task whose record
        // `delete_task_file` can never remove, so it
        // resurrects after every delete: quarantine it as
        // corrupt evidence instead. The temp recovery below
        // may still restore the file's own id from a
        // complete save temp.
        let stem_matches = path
            .file_stem()
            .and_then(|n| n.to_str())
            .is_some_and(|stem| stem == task.id.to_string());
        if !stem_matches {
            quarantine_task_file(path);
            continue;
        }
        if let Some(task) = task.sanitized() {
            accept(task, &mut seen_ids, &mut claimed_names, &mut out);
        } else {
            quarantine_task_file(path);
        }
    }
    // Recovery: a missing or quarantined main file falls back
    // to its newest complete save temp. Torn or oversized
    // temps are skipped for the next older complete one; the
    // record inside must carry the id its name claims.
    let mut temps: Vec<(u64, PathBuf)> = entries
        .iter()
        .filter_map(|path| {
            let id = task_temp_id(path.file_name()?.to_str()?)?;
            Some((id, path.clone()))
        })
        .filter(|(id, _)| !seen_ids.contains(id) && !unreadable_ids.contains(id))
        .collect();
    temps.sort_by(|a, b| {
        let modified = |p: &PathBuf| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        };
        modified(&b.1).cmp(&modified(&a.1)).then(b.1.cmp(&a.1))
    });
    let mut recovered_from: HashSet<PathBuf> = HashSet::new();
    for (id, path) in &temps {
        if seen_ids.contains(id) {
            continue;
        }
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() <= MAX_TASK_FILE_BYTES => {}
            _ => continue,
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(task) = serde_json::from_str::<TaskState>(&text) else {
            continue;
        };
        if task.id != *id {
            continue;
        }
        if let Some(task) = task.sanitized() {
            accept(task, &mut seen_ids, &mut claimed_names, &mut out);
            if seen_ids.contains(id) {
                recovered_from.insert(path.clone());
            }
        }
    }
    sweep_stale_task_temps(&entries, &recovered_from);
    out.sort_by(|a, b| a.added_ms.cmp(&b.added_ms).then(a.id.cmp(&b.id)));
    out
}

/// The outcome of re-reading ONE task record from disk,
/// for the foreign-reclaim path: the in-memory snapshot
/// of a foreign task is as old as the peer's last save
/// this process happened to load, so reclaiming from it
/// resurrects stale name/url/cookies/segments — and a
/// record the peer DELETED must stay deleted.
#[derive(Debug)]
pub enum TaskRecordReload {
    /// `<id>.json` is gone: the task was deleted (or
    /// cleared) by its owner. Drop the runtime entry;
    /// never resurrect it from the stale snapshot, and
    /// never recover it from a save temp either.
    Gone,
    /// The record on disk, parsed and sanitized exactly
    /// as [`load_tasks`] sanitizes (`Downloading`/`Queued`
    /// park as `Paused`: nothing is running in THIS
    /// process yet). Adopt it before claiming.
    Present(Box<TaskState>),
    /// The file exists but cannot be read or parsed
    /// (oversized, torn, wrong id, unsanitizable): no
    /// evidence either way. Do not reclaim from the
    /// stale snapshot and do not drop the entry; a later
    /// beat retries. Unlike [`load_tasks`] this never
    /// quarantines — the file may be a live peer's.
    Unreadable,
}

pub fn reload_task_record(dir: &Path, id: u64) -> TaskRecordReload {
    let path = dir.join(format!("{id}.json"));
    let text = match std::fs::metadata(&path) {
        Ok(meta) if meta.len() <= MAX_TASK_FILE_BYTES => match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return TaskRecordReload::Gone,
            Err(_) => return TaskRecordReload::Unreadable,
        },
        Ok(_) => return TaskRecordReload::Unreadable,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return TaskRecordReload::Gone,
        Err(_) => return TaskRecordReload::Unreadable,
    };
    let Ok(task) = serde_json::from_str::<TaskState>(&text) else {
        return TaskRecordReload::Unreadable;
    };
    if task.id != id {
        return TaskRecordReload::Unreadable;
    }
    match task.sanitized() {
        Some(mut task) => {
            if matches!(task.status, TaskStatus::Downloading | TaskStatus::Queued) {
                task.status = TaskStatus::Paused;
            }
            TaskRecordReload::Present(Box::new(task))
        }
        None => TaskRecordReload::Unreadable,
    }
}

/// Atomically replace a small text file's contents:
/// write a unique sibling temp, fsync, rename over the
/// destination. Used to repair a torn (empty/unparseable)
/// claim file in place — a plain `write` could tear
/// again on crash, and `create_new` can never succeed
/// while the torn file exists. Returns false on any
/// failure, leaving the destination as it was (the temp
/// is cleaned up best-effort).
pub fn atomic_replace_text(path: &Path, content: &str) -> bool {
    static REPLACE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = REPLACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return false;
    };
    let tmp = path.with_file_name(format!("{name}.repair-{}-{seq}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if crate::core::persist::durable_replace(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Persist one task atomically: serialize to
/// `<id>.json.tmp-<pid>-<seq>`, fsync, rename over
/// `<id>.json` — the same tmp+rename pattern as
/// `core::state`'s save, so a crash mid-write never tears
/// the previous file. The `<seq>` is a process-wide atomic
/// counter: the pid alone made every
/// concurrent save of the same task — supervisor, UI action,
/// shutdown — collide on ONE temp path, losing updates and
/// occasionally renaming a torn write into place.
/// Two-process guard for task-state saves.
///
/// CHOICE: a lock FILE
/// with a stale timeout, not read-merge-write. Pico has no
/// single-instance mutex, and two running Picos share the
/// one AppData state dir; each task file is already saved
/// atomically (per-pid+seq temp + rename), so the worst
/// case was never a torn file — it is two processes
/// interleaving saves of the SAME task and the older
/// snapshot winning the last rename. The lock serializes
/// the write+rename window across processes: `save.lock`
/// is claimed with `create_new` (atomic on Windows and
/// POSIX), held only for the milliseconds a save takes,
/// and released on drop. A lock older than
/// `SAVE_LOCK_STALE_MS` is treated as a crashed holder's
/// leftover and broken. If the lock cannot be taken within
/// [`SAVE_LOCK_WAIT_MS`] the save proceeds WITHOUT it —
/// the atomic rename remains the correctness floor and a
/// stuck lock must never lose a state update outright.
const SAVE_LOCK_STALE_MS: u64 = 30_000;
const SAVE_LOCK_WAIT_MS: u64 = 2_000;

pub struct SaveLock {
    path: PathBuf,
    held: bool,
    /// The exact token line this holder wrote at claim time.
    token: Option<String>,
}

/// The token a claim writes into the lock file: process id + a
/// per-process sequence + a time nonce, so two claims never
/// share a token — not even two claims by one process.
pub fn save_lock_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}:{}:{}", std::process::id(), n, nanos)
}

/// Does the lock file at `path` currently carry `token`? The
/// claim-confirmation read of `SaveLock::acquire_named`
/// re-reads through this after creating its claim, and the
/// guard's Drop applies the same comparison before removing the
/// file. A missing or unreadable file holds nothing.
pub fn save_lock_holds_token(path: &Path, token: &str) -> bool {
    read_small_text(path).is_some_and(|contents| contents.trim() == token)
}

/// Read a small coordination file (lock/claim token) with a
/// hard cap: these files are a few dozen bytes by design,
/// and an unbounded `read_to_string` on a planted multi-GB
/// lock file would OOM the process on a heartbeat beat.
pub fn read_small_text(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(8192).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// The wait budget ran out — break the lock and retry, or
/// proceed unlocked? Breaking is reserved for a lock
/// whose mtime is older than the stale horizon
/// (`SAVE_LOCK_STALE_MS`): a lock younger than that may
/// belong to a live holder in a slow critical section
/// (a save fsync on a busy disk), and a waiter that merely
/// waited out its own 2 s budget must never break it —
/// that put two processes in the write window at once.
/// A young lock means the waiter proceeds WITHOUT the
/// lock (the atomic rename remains the correctness
/// floor, per the SaveLock design) or, for callers that
/// check `is_held`, walks away.
#[derive(Debug, PartialEq, Eq)]
pub enum LockWaitVerdict {
    BreakAndRetry,
    ProceedUnlocked,
}

pub fn lock_wait_verdict(
    first_mtime: Option<std::time::SystemTime>,
    now_mtime: Option<std::time::SystemTime>,
    already_broke: bool,
    now: std::time::SystemTime,
) -> LockWaitVerdict {
    let lock_age_ms = now_mtime.and_then(|mtime| {
        now.duration_since(mtime)
            .ok()
            .map(|age| age.as_millis() as u64)
    });
    if !already_broke
        && first_mtime.is_some()
        && first_mtime == now_mtime
        && lock_age_ms.is_some_and(|age| age > SAVE_LOCK_STALE_MS)
    {
        LockWaitVerdict::BreakAndRetry
    } else {
        LockWaitVerdict::ProceedUnlocked
    }
}

impl SaveLock {
    pub fn acquire(dir: &Path) -> Self {
        Self::acquire_named(dir, "save.lock")
    }

    /// Did this guard actually take the lock? `acquire`
    /// deliberately falls back to an UNHELD guard when the
    /// lock cannot be taken in time (a save must not be
    /// lost over a stuck lock), but callers doing
    /// destructive work under the lock's protection — like
    /// reaping a stale ownership claim — must know the
    /// difference: unheld means another process may be in
    /// the same window right now, so the protected action
    /// is not safe to perform.
    pub fn is_held(&self) -> bool {
        self.held
    }

    pub fn acquire_named(dir: &Path, name: &str) -> Self {
        let path = dir.join(name);
        // `start` is the current holder's wait clock: it
        // resets whenever the holder changes, so a waiter
        // never proceeds unlocked (or breaks the lock)
        // against a holder who only just claimed it.
        // `total_start` bounds the whole wait so a stream
        // of holders cannot starve a save forever.
        let mut start = std::time::Instant::now();
        let total_start = std::time::Instant::now();
        let mut first_mtime: Option<std::time::SystemTime> = None;
        let mut seen_token: Option<String> = None;
        let mut broke = false;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    let token = save_lock_token();
                    let _ = writeln!(f, "{token}");
                    drop(f);
                    // Confirm the claim before trusting it.
                    // The stale-break paths above remove a
                    // lock by PATH — a second process doing
                    // the same in the same window can break
                    // THIS fresh claim and create its own,
                    // leaving two processes both believing
                    // they hold the lock. (The check runs on
                    // every successful creation, not only
                    // after a break: the same interleave is
                    // possible whenever two acquirers race a
                    // just-freed path.)
                    if save_lock_holds_token(&path, &token) {
                        return Self {
                            path,
                            held: true,
                            token: Some(token),
                        };
                    }
                    if start.elapsed().as_millis() as u64 >= SAVE_LOCK_WAIT_MS {
                        return Self {
                            path,
                            held: false,
                            token: None,
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                    if mtime.is_none() {
                        // Released between the claim attempt
                        // and the stat: retry the claim
                        // instead of proceeding unlocked
                        // against a lock that is now free.
                        // Bounded: a lock that exists but can
                        // never be stat'ed (persistent metadata
                        // failure) must not hang every save.
                        if total_start.elapsed().as_millis() as u64 >= SAVE_LOCK_STALE_MS {
                            return Self {
                                path,
                                held: false,
                                token: None,
                            };
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    // A new holder means progress: restart
                    // this holder's wait clock. The token
                    // is the identity; mtime alone can
                    // repeat across fast handovers.
                    let token = read_small_text(&path).map(|contents| contents.trim().to_string());
                    if seen_token.is_some() && token != seen_token {
                        start = std::time::Instant::now();
                        first_mtime = mtime;
                    }
                    if token.is_some() {
                        seen_token = token;
                    }
                    if first_mtime.is_none() {
                        first_mtime = mtime;
                    }
                    if total_start.elapsed().as_millis() as u64 >= SAVE_LOCK_STALE_MS {
                        return Self {
                            path,
                            held: false,
                            token: None,
                        };
                    }
                    let stale = mtime.is_some_and(|t| {
                        t.elapsed()
                            .is_ok_and(|age| age.as_millis() as u64 > SAVE_LOCK_STALE_MS)
                    });
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        first_mtime = None;
                        seen_token = None;
                        start = std::time::Instant::now();
                        continue;
                    }
                    if start.elapsed().as_millis() as u64 >= SAVE_LOCK_WAIT_MS {
                        match lock_wait_verdict(
                            first_mtime,
                            mtime,
                            broke,
                            std::time::SystemTime::now(),
                        ) {
                            LockWaitVerdict::BreakAndRetry => {
                                let _ = std::fs::remove_file(&path);
                                broke = true;
                                first_mtime = None;
                                seen_token = None;
                                start = std::time::Instant::now();
                                continue;
                            }
                            LockWaitVerdict::ProceedUnlocked => {
                                return Self {
                                    path,
                                    held: false,
                                    token: None,
                                };
                            }
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => {
                    return Self {
                        path,
                        held: false,
                        token: None,
                    };
                }
            }
        }
    }
}

impl Drop for SaveLock {
    fn drop(&mut self) {
        if self.held {
            // Remove the lock only while it still carries
            // OUR token. If the file now holds a
            // successor's token (ours was stale-broken
            // while we worked), it is theirs — leave it.
            // If the file cannot be read it is gone or
            // unreadable; leaving it is safe either way
            // (the stale horizon reaps a true leftover).
            if let Some(token) = &self.token {
                if let Some(contents) = read_small_text(&self.path) {
                    if contents.trim() == token.as_str() {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
            }
        }
    }
}

pub fn save_task(dir: &Path, t: &TaskState) -> std::io::Result<()> {
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
    // The writer never produces a segment map the loader
    // rejects: a known-total map is coalesced (finished
    // adjacent segments merge) and capped on the way to
    // disk, whatever path built the snapshot.
    let coalesced;
    let t = if t.total.is_some() && t.segments.len() > 1 {
        coalesced = {
            let mut owned = t.clone();
            owned.segments = coalesce_segments_capped(&owned.segments);
            owned
        };
        &coalesced
    } else {
        t
    };
    std::fs::create_dir_all(dir)?;
    // Serialize the write+rename across processes
    // (see SaveLock). Held for the whole save, released by
    // the guard's Drop on every exit path.
    let _lock = SaveLock::acquire(dir);
    let name = format!("{}.json", t.id);
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.tmp-{}-{seq}", std::process::id()));
    let text = serde_json::to_string_pretty(t)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    let dest = dir.join(name);
    if let Ok(meta) = std::fs::metadata(&dest) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&dest, perms);
        }
    }
    crate::core::persist::durable_replace(&tmp, &dest)
}

/// Remove a task's state file and any save temps it left
/// (best-effort: cancel paths call this whether or not the
/// file is still there). The temps go too, or the loader's
/// recovery would resurrect a deleted task.
pub fn delete_task_file(dir: &Path, id: u64) {
    // Serialized with `save_task` under the same lock: an
    // unlocked delete racing a save could remove the main
    // file before the save's rename landed, resurrecting
    // the deleted task (or leaving its temp to recover).
    let _lock = SaveLock::acquire(dir);
    let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
    if let Ok(entries) = std::fs::read_dir(dir) {
        for path in entries.flatten().map(|e| e.path()) {
            let is_own_temp = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(task_temp_id)
                == Some(id);
            if is_own_temp {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Where downloads land: a user-changed downloads directory (a
/// settings value, when one exists — none does yet) wins; else
/// the standard Windows Downloads folder (FOLDERID_Downloads /
/// `%USERPROFILE%\Downloads`, resolved by
/// `core::state::user_downloads_dir`); else, as the last
/// resort, a `Downloads` folder inside Pico's AppData home.
/// Existing tasks are unaffected in their records — a task
/// stores a file NAME, and its `.part`/finished file stays
/// wherever it already is on disk; only NEW downloads pick
/// their folder from this resolution.
pub fn resolve_downloads_dir(
    custom_dir: Option<&Path>,
    user_downloads: Option<&Path>,
    pico_home: &Path,
) -> PathBuf {
    if let Some(custom) = custom_dir.filter(|p| !p.as_os_str().is_empty()) {
        return custom.to_path_buf();
    }
    if let Some(user) = user_downloads.filter(|p| !p.as_os_str().is_empty()) {
        return user.to_path_buf();
    }
    pico_home.join("Downloads")
}

/// The rule, with existence injected so it is pure and
/// unit-testable:
pub fn resolve_task_file_with_exists(
    current_dir: &Path,
    legacy_dir: Option<&Path>,
    file_name: &str,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let current = current_dir.join(file_name);
    if exists(&current) {
        return current;
    }
    if let Some(legacy) = legacy_dir.filter(|p| !p.as_os_str().is_empty() && *p != current_dir) {
        let legacy_path = legacy.join(file_name);
        if exists(&legacy_path) {
            return legacy_path;
        }
    }
    current
}

/// [`resolve_task_file_with_exists`] against the real
/// filesystem.
pub fn resolve_task_file(
    current_dir: &Path,
    legacy_dir: Option<&Path>,
    file_name: &str,
) -> PathBuf {
    resolve_task_file_with_exists(current_dir, legacy_dir, file_name, std::path::Path::exists)
}

pub fn resolve_task_part_file(
    current_dir: &Path,
    legacy_dir: Option<&Path>,
    file_name: &str,
) -> PathBuf {
    resolve_task_file(current_dir, legacy_dir, &format!("{file_name}.part"))
}

// ---------------------------------------------------------------------------
// load_tasks evidence discipline.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod audit_batch2_tests {
    use super::*;

    fn cookie(domain: &str, host_only: bool) -> CookiePair {
        CookiePair {
            name: "s".into(),
            value: "v".into(),
            domain: domain.into(),
            host_only,
            secure: false,
            path: "/".into(),
            expires_unix_ms: None,
        }
    }

    #[test]
    fn ip_host_cookie_domain_matches_exactly_only() {
        let cookies = vec![cookie("2.3.4", false)];
        assert_eq!(cookie_header(&cookies, "http://1.2.3.4/f"), None);
        let exact = vec![cookie("1.2.3.4", false)];
        assert!(cookie_header(&exact, "http://1.2.3.4/f").is_some());
        assert!(!cookie_capture_allowed("http://1.2.3.4/", "http://2.3.4/f"));
        assert!(cookie_capture_allowed(
            "http://1.2.3.4/",
            "http://1.2.3.4/f"
        ));
        assert!(cookie_capture_allowed(
            "https://sub.example.com/",
            "https://example.com/f"
        ));
    }

    #[test]
    fn cookie_header_never_mints_pairs() {
        let mut bad = cookie("example.com", false);
        bad.name = "a; injected".into();
        assert_eq!(cookie_header(&[bad], "https://example.com/f"), None);
        let mut spaced = cookie(" example.com ", false);
        spaced.path = "/\r\nX: y".into();
        let cleaned = sanitize_cookies(vec![spaced]);
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0].domain, "example.com");
        assert!(!cleaned[0].path.contains('\r'));
    }

    #[test]
    fn permanent_redirect_refusals_do_not_auto_retry() {
        for msg in [
            "redirect from https to http refused",
            "redirect from a public address to a local or private address refused",
            "unfollowable redirect (HTTP 302)",
            "too many redirects",
        ] {
            assert_eq!(classify_failure(msg), FailureClass::Other, "{msg}");
            assert_eq!(retry_policy(FailureClass::Other, 0), RetryPolicy::FailNow);
        }
        assert_eq!(
            classify_failure("connection stalled"),
            FailureClass::Network
        );
    }

    #[test]
    fn sanitize_cookies_caps_cumulative_bytes() {
        let big = CookiePair {
            name: "n".into(),
            value: "v".repeat(8192),
            domain: "example.com".into(),
            host_only: true,
            secure: true,
            path: "/".into(),
            expires_unix_ms: None,
        };
        let cleaned = sanitize_cookies(vec![big; 64]);
        let total: usize = cleaned.iter().map(|c| c.value.len()).sum();
        assert!(total <= 256 * 1024, "cumulative cap: {total}");
        assert!(!cleaned.is_empty());
    }

    #[test]
    fn downloadable_url_refuses_what_transport_refuses() {
        for bad in [
            "https://exa mple.com/f",
            "https://example.com/a b",
            "https://example.com:99999/f",
            "https://example.com:abc/f",
            "https://example.com:/f",
            "https://example.com\\@evil.example/f",
            "https://[::1:99999/f",
            "https://[::1]x/f",
        ] {
            assert!(!is_downloadable_url(bad), "refuse {bad}");
        }
        for ok in [
            "https://example.com/f",
            "https://example.com:8443/f",
            "http://127.0.0.1:8080/f",
            "https://[::1]:8443/f",
            "https://user@example.com/f",
        ] {
            assert!(is_downloadable_url(ok), "allow {ok}");
        }
    }
}

#[cfg(test)]
mod remaster_load_tests {
    use super::*;

    fn task_json(id: u64, url: &str) -> String {
        format!(
            r#"{{"version":1,"id":{id},"url":"{url}","file_name":"f{id}.bin","total":null,"etag":null,"last_modified":null,"connections":1,"status":"paused","added_ms":1,"segments":[{{"start":0,"end":0,"done":0}}],"cookies":[],"error":null}}"#
        )
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pico-remaster-dl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn remaster_unsanitizable_task_is_quarantined_not_dropped() {
        let dir = scratch("quarantine");
        std::fs::write(dir.join("7.json"), task_json(7, "ftp://example.com/f.bin")).unwrap();
        std::fs::write(
            dir.join("8.json"),
            task_json(8, "https://example.com/f.bin"),
        )
        .unwrap();
        let loaded = load_tasks(&dir);
        assert_eq!(loaded.len(), 1, "only the valid task loads");
        assert_eq!(loaded[0].id, 8);
        assert!(
            dir.join("7.json.corrupt").exists(),
            "the unsanitizable task's evidence is preserved as .corrupt"
        );
        assert!(!dir.join("7.json").exists(), "the original moved aside");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remaster_stale_task_temps_swept_fresh_kept() {
        let dir = scratch("temps");
        std::fs::write(
            dir.join("8.json"),
            task_json(8, "https://example.com/f.bin"),
        )
        .unwrap();
        let stale = dir.join("8.json.tmp-4242-3");
        std::fs::write(&stale, b"torn").unwrap();
        let f = std::fs::File::options().write(true).open(&stale).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
        drop(f);
        let fresh = dir.join("8.json.tmp-4242-4");
        std::fs::write(&fresh, b"live").unwrap();
        let loaded = load_tasks(&dir);
        assert_eq!(loaded.len(), 1);
        assert!(!stale.exists(), "the stale crash leftover is swept");
        assert!(fresh.exists(), "a fresh temp may be a live peer's save");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_missing_main_recovers_newest_complete_temp() {
        let dir = scratch("recover");
        // Corrupt main, torn newer temp, complete older temp.
        std::fs::write(dir.join("9.json"), "{not json").unwrap();
        let complete = dir.join("9.json.tmp-4242-3");
        std::fs::write(&complete, task_json(9, "https://example.com/f.bin")).unwrap();
        let torn = dir.join("9.json.tmp-4242-4");
        std::fs::write(&torn, "{\"id\":9").unwrap();
        // Missing main entirely; lookalike and id-mismatch
        // temps must never be read.
        std::fs::write(
            dir.join("10.json.tmp-4242-1"),
            task_json(10, "https://example.com/g.bin"),
        )
        .unwrap();
        std::fs::write(
            dir.join("11.json.bak.tmp"),
            task_json(11, "https://example.com/h.bin"),
        )
        .unwrap();
        std::fs::write(
            dir.join("12.json.tmp-4242-1"),
            task_json(13, "https://example.com/i.bin"),
        )
        .unwrap();
        let loaded = load_tasks(&dir);
        let ids: Vec<u64> = loaded.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![9, 10], "only complete matching temps recover");
        assert!(dir.join("9.json.corrupt").exists(), "evidence kept");
        assert!(complete.exists(), "recovery copy kept until next save");
        // Deleting removes the record and its temps, so the
        // task cannot come back on the next load.
        delete_task_file(&dir, 9);
        assert!(!complete.exists() && !torn.exists());
        let ids: Vec<u64> = load_tasks(&dir).iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![10]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_task_record_distinguishes_gone_present_unreadable() {
        let dir = scratch("reload");
        // Gone: no file, and a save temp does NOT resurrect.
        std::fs::write(
            dir.join("5.json.tmp-4242-1"),
            task_json(5, "https://example.com/f.bin"),
        )
        .unwrap();
        assert!(matches!(
            reload_task_record(&dir, 5),
            TaskRecordReload::Gone
        ));
        // Present: on-disk fields win, Downloading parks.
        let mut text = task_json(6, "https://example.com/new.bin");
        text = text.replace("\"paused\"", "\"downloading\"");
        std::fs::write(dir.join("6.json"), text).unwrap();
        match reload_task_record(&dir, 6) {
            TaskRecordReload::Present(task) => {
                assert_eq!(task.url, "https://example.com/new.bin");
                assert_eq!(task.status, TaskStatus::Paused);
            }
            other => panic!("expected Present, got {other:?}"),
        }
        // Unreadable: torn JSON, and a record carrying a
        // different id than its file name.
        std::fs::write(dir.join("7.json"), "{not json").unwrap();
        assert!(matches!(
            reload_task_record(&dir, 7),
            TaskRecordReload::Unreadable
        ));
        std::fs::write(
            dir.join("8.json"),
            task_json(9, "https://example.com/f.bin"),
        )
        .unwrap();
        assert!(matches!(
            reload_task_record(&dir, 8),
            TaskRecordReload::Unreadable
        ));
        // Reload never quarantines a peer's file.
        assert!(dir.join("7.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_file_id_mismatch_is_quarantined_not_loaded() {
        let dir = scratch("idmismatch");
        // Embedded id 9 in 8.json may not load: delete and
        // claims key on the file name's id, so it would be
        // unremovable and alias task 9's identity.
        std::fs::write(
            dir.join("8.json"),
            task_json(9, "https://example.com/f.bin"),
        )
        .unwrap();
        // A complete save temp for 8 still recovers id 8:
        // the quarantined main file does not block it.
        std::fs::write(
            dir.join("8.json.tmp-4242-1"),
            task_json(8, "https://example.com/f.bin"),
        )
        .unwrap();
        let loaded = load_tasks(&dir);
        let ids: Vec<u64> = loaded.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![8], "only the matching temp recovers");
        assert!(dir.join("8.json.corrupt").exists(), "mismatch quarantined");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_record_redacts_and_reloads_without_quarantine() {
        // Redaction: scheme + host only, never payload/token.
        assert_eq!(
            redacted_rejected_uri("data:text/plain;base64,SECRETTOKEN"),
            "data:"
        );
        assert_eq!(
            redacted_rejected_uri("blob:https://example.com/9f2c-secret"),
            "blob://example.com"
        );
        assert_eq!(
            redacted_rejected_uri("ftp://user:pass@example.com:21/f?token=x"),
            "ftp://example.com"
        );
        assert_eq!(
            redacted_rejected_uri("file:///C:/Users/x/secret.txt"),
            "file:"
        );
        assert_eq!(redacted_rejected_uri("not a link ?token=x"), "unknown:");
        assert!(is_redacted_rejected_uri("data:"));
        assert!(is_redacted_rejected_uri("blob://example.com"));
        assert!(!is_redacted_rejected_uri("data:text/plain,hi"));
        assert!(!is_redacted_rejected_uri("https://example.com"));

        // The record the writer persists for a rejection
        // reloads as itself — never quarantined as corrupt.
        let dir = scratch("rejected");
        let mut task: TaskState = serde_json::from_str(&task_json(4, "data:")).unwrap();
        task.status = TaskStatus::Failed;
        task.error = Some("Pico can only download http/https links".to_string());
        save_task(&dir, &task).unwrap();
        let loaded = load_tasks(&dir);
        assert_eq!(loaded.len(), 1, "own rejected record reloads");
        assert_eq!(loaded[0].url, "data:");
        assert_eq!(loaded[0].status, TaskStatus::Failed);
        assert!(dir.join("4.json").exists(), "not quarantined");
        assert!(!dir.join("4.json.corrupt").exists());
        // The same shape on a live status is not salvageable,
        // and neither is an unredacted payload URI.
        let mut live = task.clone();
        live.status = TaskStatus::Paused;
        assert!(live.sanitized().is_none());
        let mut payload = task;
        payload.url = "data:text/plain;base64,SECRET".to_string();
        assert!(payload.sanitized().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_replace_text_repairs_a_torn_file() {
        let dir = scratch("repair");
        let claim = dir.join("3.claim");
        std::fs::write(&claim, "").unwrap();
        assert!(atomic_replace_text(&claim, "token\n123\n3\nf.bin\n"));
        assert_eq!(
            std::fs::read_to_string(&claim).unwrap(),
            "token\n123\n3\nf.bin\n"
        );
        // No repair temp left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".repair-"))
            .collect();
        assert!(leftovers.is_empty(), "repair temp cleaned: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::*;

    fn seg(start: u64, end: u64, done: u64) -> Segment {
        Segment { start, end, done }
    }

    fn bare_task(segments: Vec<Segment>, total: Option<u64>) -> TaskState {
        TaskState {
            version: TASK_FILE_VERSION,
            id: 1,
            url: "https://example.com/file.bin".to_string(),
            file_name: "file.bin".to_string(),
            total,
            etag: None,
            last_modified: None,
            connections: 8,
            status: TaskStatus::Paused,
            added_ms: 1,
            segments,
            cookies: Vec::new(),
            error: None,
            referer: None,
            sha256: None,
            auto_retries: 0,
            retry_not_before: 0,
            retry_restart: false,
            error_hint: None,
            progress_epoch: 0,
        }
    }

    #[test]
    fn name_key_folds_case_variants_together() {
        assert_eq!(name_key("File.bin"), name_key("file.bin"));
        assert_eq!(name_key("FILE.BIN"), "file.bin");
        assert_ne!(name_key("file.bin"), name_key("file (1).bin"));
    }

    #[test]
    fn load_tasks_dedupes_case_variant_names() {
        let dir = std::env::temp_dir().join(format!("pico-dl-casefold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = bare_task(vec![seg(0, 10, 0)], Some(10));
        a.id = 1;
        a.file_name = "File.bin".to_string();
        let mut b = bare_task(vec![seg(0, 10, 0)], Some(10));
        b.id = 2;
        b.file_name = "file.bin".to_string();
        std::fs::write(dir.join("1.json"), serde_json::to_string(&a).unwrap()).unwrap();
        std::fs::write(dir.join("2.json"), serde_json::to_string(&b).unwrap()).unwrap();
        let loaded = load_tasks(&dir);
        assert_eq!(loaded.len(), 2);
        let keys: HashSet<String> = loaded.iter().map(|t| name_key(&t.file_name)).collect();
        assert_eq!(
            keys.len(),
            2,
            "case variants never share one .part: {loaded:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coalesce_merges_finished_and_zero_runs_honestly() {
        let map = vec![
            seg(0, 100, 100),
            seg(100, 200, 100),
            seg(200, 300, 40),
            seg(300, 400, 0),
            seg(400, 500, 0),
        ];
        let out = coalesce_segments(&map);
        assert_eq!(
            out,
            vec![seg(0, 300, 240), seg(300, 500, 0)],
            "the finished run absorbs the partial; the zero run stays pending work"
        );
        let before: u64 = map.iter().map(|s| s.done).sum();
        let after: u64 = out.iter().map(|s| s.done).sum();
        assert_eq!(before, after, "downloaded total is preserved exactly");
    }

    #[test]
    fn coalesce_capped_never_exceeds_the_loader_cap() {
        // 6000 finished segments: honest merging collapses
        // them to one.
        let finished: Vec<Segment> = (0..6000u64).map(|i| seg(i * 10, i * 10 + 10, 10)).collect();
        let out = coalesce_segments_capped(&finished);
        assert_eq!(out, vec![seg(0, 60_000, 60_000)]);
        // 6000 alternating partial segments: no honest merge
        // exists, so the cap merge under-claims instead of
        // producing a map the loader rejects.
        let partial: Vec<Segment> = (0..6000u64).map(|i| seg(i * 10, i * 10 + 10, 5)).collect();
        let out = coalesce_segments_capped(&partial);
        assert!(out.len() <= MAX_SEGMENTS, "capped: {}", out.len());
        assert!(segment_map_is_honest(&out, 60_000), "still an honest map");
        let claimed: u64 = out.iter().map(|s| s.done).sum();
        assert!(claimed <= 30_000, "never over-claims: {claimed}");
    }

    #[test]
    fn over_cap_honest_map_survives_sanitizing() {
        let segments: Vec<Segment> = (0..6000u64).map(|i| seg(i * 10, i * 10 + 10, 10)).collect();
        let task = bare_task(segments, Some(60_000));
        let clean = task.sanitized().expect("recoverable");
        assert_eq!(
            clean.downloaded(),
            60_000,
            "progress is kept, not replanned"
        );
        assert!(clean.segments.len() <= MAX_SEGMENTS);
    }

    #[test]
    fn planner_sync_into_coalesces_finished_segments() {
        let segments: Vec<Segment> = (0..5000u64).map(|i| seg(i * 10, i * 10 + 10, 10)).collect();
        let planner = Planner::new(segments);
        let mut task = bare_task(Vec::new(), Some(50_000));
        planner.sync_into(&mut task);
        assert_eq!(task.segments, vec![seg(0, 50_000, 50_000)]);
    }

    #[test]
    fn sanitizer_strips_the_remaining_format_chars() {
        assert_eq!(
            sanitize_file_name("a\u{061c}b\u{180e}c\u{2065}d\u{fff9}e\u{fffb}.txt"),
            "abcde.txt"
        );
    }

    #[test]
    fn sanitizer_strips_the_unicode_tags_and_line_separators() {
        // The local format-char set used to be narrower than
        // the shared one (`core::redact::is_invisible_format`):
        // the Unicode Tags range (U+E0001, U+E0020..U+E007F, the
        // "invisible text" spoof set) and the U+2028/U+2029
        // line/paragraph separators survived into a downloaded
        // file's name. A hostile Content-Disposition could land
        // them on disk. One shared set now covers both.
        assert_eq!(
            sanitize_file_name("invoice\u{E0041}\u{E0042}.exe"),
            "invoice.exe"
        );
        assert_eq!(sanitize_file_name("a\u{2028}b.txt"), "ab.txt");
        assert_eq!(sanitize_file_name("a\u{2029}b.txt"), "ab.txt");
        assert_eq!(sanitize_file_name("a\u{E0001}b.txt"), "ab.txt");
        assert_eq!(sanitize_file_name("a\u{E007F}b.txt"), "ab.txt");
        // The shared set still keeps the ordinary characters.
        assert_eq!(sanitize_file_name("report-2026.pdf"), "report-2026.pdf");
    }

    #[test]
    fn sanitizer_prefixes_leading_dot_names() {
        assert_eq!(sanitize_file_name(".env"), "_.env");
        assert_eq!(sanitize_file_name(".hidden.txt"), "_.hidden.txt");
        assert_eq!(sanitize_file_name("normal.txt"), "normal.txt");
    }

    #[test]
    fn sanitizer_truncation_never_leaves_a_dot_or_space_stem() {
        // The cut lands right after a run of dots/spaces.
        let dotted = format!("{}... .txt", "a".repeat(193));
        let out = sanitize_file_name(&dotted);
        let stem = out.strip_suffix(".txt").expect("extension kept");
        assert!(!stem.ends_with(['.', ' ']), "stem ends cleanly: {out:?}");
        let spaced = format!("{} {}", "b".repeat(199), "c".repeat(50));
        let out = sanitize_file_name(&spaced);
        assert!(!out.ends_with(['.', ' ']), "no trailing dot/space: {out:?}");
        assert!(out.chars().count() <= 200);
    }

    #[test]
    fn refresh_new_validator_is_unverified_against_the_partial() {
        let mut saved = bare_task(vec![seg(0, 100, 50)], Some(100));
        let probe = ProbeFacts {
            status: 200,
            total: Some(100),
            accept_ranges: true,
            etag: Some("\"new\"".to_string()),
            last_modified: None,
        };
        assert!(
            refresh_validators_unverified(&saved, &probe),
            "a validator appearing from nowhere proves nothing about the partial"
        );
        saved.etag = Some("\"new\"".to_string());
        assert!(
            !refresh_validators_unverified(&saved, &probe),
            "the same strong etag on both sides is proven equal"
        );
        let probe_modified = ProbeFacts {
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string()),
            ..probe.clone()
        };
        assert!(
            refresh_validators_unverified(&saved, &probe_modified),
            "any newly appearing validator forces the spot-check"
        );
        let probe_weak = ProbeFacts {
            etag: Some("W/\"new\"".to_string()),
            last_modified: None,
            ..probe
        };
        saved.etag = None;
        assert!(
            !refresh_validators_unverified(&saved, &probe_weak),
            "a weak etag is no validator and waives nothing either way"
        );
    }

    #[test]
    fn steal_measured_small_does_not_veto_unmeasured_huge() {
        // Segment 0: measured, fast, little left (fails the
        // time gate). Segment 1: unmeasured, huge. Either
        // order, the steal must take segment 1 — a small
        // measured candidate never vetoes the huge one.
        for measured_first in [true, false] {
            let small = seg(0, 400_000, 100_000);
            let huge = seg(400_000, 40_400_000, 0);
            let segments = if measured_first {
                vec![small, huge]
            } else {
                vec![seg(0, 40_000_000, 0), seg(40_000_000, 40_400_000, 100_000)]
            };
            let measured_start = if measured_first { 0 } else { 40_000_000 };
            let huge_start = if measured_first { 400_000 } else { 0 };
            let mut p = Planner::new(segments);
            assert_eq!(p.claim(), Some(Claim::Fresh(0)));
            let second = if measured_first { 400_000 } else { 40_000_000 };
            assert_eq!(p.claim(), Some(Claim::Fresh(second)));
            // Measured rate on the small segment only:
            // 100_000 bytes in 1 s with 200_000 left — under
            // both the byte floor and the time gate.
            p.progress_at(measured_start, 100_000, 1_000);
            p.progress_at(measured_start, 200_000, 2_000);
            match p.claim() {
                Some(Claim::Steal { from, .. }) => {
                    assert_eq!(from, huge_start, "steal takes the unmeasured huge segment")
                }
                other => panic!("expected steal from huge segment, got {other:?}"),
            }
        }
        // But an unmeasured segment only a few times a
        // fast measured one is NOT stolen: its owner just
        // started and the measured worker frees in seconds.
        let mib = 1024 * 1024u64;
        let mut p = Planner::new(vec![seg(0, mib, 0), seg(mib, 2 * mib, 0)]);
        assert_eq!(p.claim(), Some(Claim::Fresh(0)));
        assert_eq!(p.claim(), Some(Claim::Fresh(mib)));
        p.progress_at(0, 524_288, 0);
        p.progress_at(0, mib - 300_000, 1_000);
        assert_eq!(p.claim(), None, "non-dominant unmeasured: no steal");
        // A measured candidate clearing both gates still
        // wins over an unmeasured one: it is the proven
        // straggler.
        let mut p = Planner::new(vec![seg(0, 40_000_000, 0), seg(40_000_000, 80_000_000, 0)]);
        assert_eq!(p.claim(), Some(Claim::Fresh(0)));
        assert_eq!(p.claim(), Some(Claim::Fresh(40_000_000)));
        p.progress_at(40_000_000, 0, 1_000);
        p.progress_at(40_000_000, 1_000, 2_000);
        match p.claim() {
            Some(Claim::Steal { from, .. }) => {
                assert_eq!(from, 40_000_000, "proven straggler wins")
            }
            other => panic!("expected steal from measured segment, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn complete_unknown_total_repairs_to_finished_map() {
        let mut t = TaskState {
            version: TASK_FILE_VERSION,
            id: 7,
            url: "https://files.example.com/movie.mkv".to_string(),
            file_name: "movie.mkv".to_string(),
            total: None,
            etag: None,
            last_modified: None,
            connections: DEFAULT_CONNECTIONS,
            status: TaskStatus::Complete,
            added_ms: 1_000,
            segments: vec![Segment {
                start: 0,
                end: 0,
                done: 500,
            }],
            cookies: Vec::new(),
            error: None,
            referer: None,
            sha256: None,
            auto_retries: 0,
            retry_not_before: 0,
            retry_restart: false,
            error_hint: None,
            progress_epoch: 0,
        };
        t = t.sanitized().expect("salvageable");
        assert_eq!(t.total, Some(500));
        assert_eq!(t.downloaded(), 500);
        // Second load (now known-total) keeps the progress.
        let t2 = t.sanitized().expect("still salvageable");
        assert_eq!(t2.downloaded(), 500);
    }

    #[test]
    fn multi_colon_authority_and_query_slash() {
        assert!(!is_downloadable_url("http://example.com:80:90/x"));
        assert!(is_downloadable_url("http://example.com:8080/x"));
        assert!(is_downloadable_url("http://[::1]:8080/x"));
        assert_eq!(url_path("https://host.example?next=/private"), "/");
        assert_eq!(url_path("https://host.example/a/b?x=/c"), "/a/b");
        assert_eq!(url_path("https://host.example"), "/");
    }
}
