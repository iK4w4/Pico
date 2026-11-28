//! Download manager core (0.32): the pure engine behind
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
//! after bytes land (see the brief's pause/persist law), so a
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
//! CONNECTION COUNT (the implemented semantics, verbatim
//! from the brief): a task's connection count may be changed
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
/// Smallest slice a fresh multi-connection plan will cut
/// (revamp 04, R4): below this, extra range requests cost
/// more (a handshake each, today) than the parallelism can
/// ever repay. The value is the reference
/// `kMinSliceSizeParallelDownload` (parallel_download_utils.cc),
/// adopted as-is under its BSD-style license.
pub const MIN_SEGMENT_SIZE: u64 = 1_365_333;
/// A segment is stolen from only when its owner would need
/// longer than this to finish it unaided at its measured
/// rate (revamp 04, R6 — the time-to-finish steal rule,
/// reimplemented from the behavior description; the
/// reference engine is GPL and no code was taken).
pub const STEAL_MIN_TIME_MS: u64 = 3_000;
/// Ceiling on a server-supplied `Retry-After` the retry
/// ladder will honor (revamp 04, R5): the server's word
/// floors the delay, but a hostile or broken server must
/// not be able to park a task for a year.
pub const RETRY_AFTER_CAP_MS: u64 = 300_000;
/// Window the per-segment straggler watchdog judges over
/// (revamp 04, R7): a segment whose rate over a full window
/// is under a quarter of its fair share of the task's rate
/// is restarted from its honest byte count.
pub const STRAGGLER_WINDOW_MS: u64 = 20_000;
/// On-disk version of a persisted task file.
pub const TASK_FILE_VERSION: u32 = 1;
/// Most automatic retries a failed task gets (0.33).
pub const AUTO_RETRY_MAX: u32 = 3;
/// Backoff before automatic retry #1/#2/#3, in ms (0.33).
pub const AUTO_RETRY_BACKOFF_MS: [u64; 3] = [5_000, 15_000, 45_000];

/// Largest task file `load_tasks` will even read (1 MiB) —
/// the real thing is a few hundred bytes of JSON.
const MAX_TASK_FILE_BYTES: u64 = 1024 * 1024;
/// A persisted task with more segments than this is corrupt,
/// not ambitious (32 connections, split by stealing, never
/// honestly reach it).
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
/// [`load_tasks`] skips that file (see the sanitizer rules
/// in the brief).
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
    /// "complete" — the label vocabulary is the brief's).
    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Queued => "queued",
            TaskStatus::Downloading => "downloading",
            TaskStatus::Paused => "paused",
            TaskStatus::Complete => "done",
            TaskStatus::Failed => "failed",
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
    /// `None` for session cookies. Serde-defaulted so task
    /// files written before 0.32.1 (which have no such field)
    /// still load. through 0.32 the
    /// capture never read the expiry, so a cookie the browser
    /// later expired stayed valid in the task file forever.
    #[serde(default)]
    pub expires_unix_ms: Option<u64>,
}

/// Wall-clock unix milliseconds (the core's only clock use:
/// cookie expiry judgments in [`sanitize_cookie`] and
/// [`cookie_header`]).
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Convert an `ICoreWebView2Cookie::Expires` value (an OLE
/// Automation DATE: days since 1899-12-30, fractional) to
/// unix milliseconds. Session cookies read as ≤ 0 (and a NaN
/// is meaningless): both become `None` — a session cookie —
/// rather than a 19th-century expiry..
pub fn cookie_expiry_unix_ms(webview_date: f64) -> Option<u64> {
    if !webview_date.is_finite() || webview_date <= 0.0 {
        return None;
    }
    // Days between 1899-12-30 and 1970-01-01.
    const EPOCH_OFFSET_DAYS: f64 = 25_569.0;
    let ms = (webview_date - EPOCH_OFFSET_DAYS) * 86_400_000.0;
    if ms <= 0.0 {
        None
    } else {
        Some(ms as u64)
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
    /// The page that referred this download (0.33), sent as
    /// the transport's Referer on probe/fetch. Serde-defaulted
    /// so task files written before 0.33 still load.
    #[serde(default)]
    pub referer: Option<String>,
    /// SHA-256 of the finished file (0.33), 64 lowercase
    /// hex chars when present. When a value is already on
    /// the record BEFORE completion it is an EXPECTED
    /// digest: the manager verifies the finished bytes
    /// against it at finalize and fails the task on a
    /// mismatch (revamp 04, R6/G6). On a completed record
    /// the field instead holds the digest the manager
    /// computed over the finished file for display. (Before
    /// the revamp nothing ever set an expected digest and
    /// nothing compared — the field only ever carried the
    /// computed value, despite this comment's old claim.)
    #[serde(default)]
    pub sha256: Option<String>,
    /// How many automatic retries this task has already
    /// spent (0.33); clamped to [`AUTO_RETRY_MAX`].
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
    /// The plain-language hint for the task's failure
    /// (0.33), from [`failure_hint`]; rendered under the
    /// error line on the downloads page.
    #[serde(default)]
    pub error_hint: Option<String>,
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
    pub fn sanitized(mut self) -> Option<TaskState> {
        if !is_downloadable_url(&self.url) {
            return None;
        }
        // embedded credentials never
        // persist — the transport strips userinfo for the
        // connect anyway, so the stored URL drops it too.
        self.url = strip_url_userinfo(&self.url);
        // an empty validator is NO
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
        // a Complete record's total is
        // the finished file's size — live completion forces
        // it (`finalize_complete` in downloads.rs), but a
        // legacy record can carry `total: null`, which the
        // renderers draw as an unfinished bar on a done row.
        // Repair it from the segment map's progress sum
        // (the map was made honest just above).
        if matches!(self.status, TaskStatus::Complete) && self.total.is_none() {
            self.total = Some(self.downloaded());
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
        if let Some(error) = &self.error {
            self.error = Some(error.chars().take(MAX_ERROR_CHARS).collect());
        }
        // the 0.33 fields get the same untrusted-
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
/// segment, and no more than [`MAX_SEGMENTS`] entries.
fn segment_map_is_honest(segments: &[Segment], total: u64) -> bool {
    if segments.is_empty() || segments.len() > MAX_SEGMENTS {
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

/// One persisted cookie, cleaned: control characters are
/// stripped from name / value / domain, the domain is
/// normalized (lowercase, no leading dot), name and value
/// are capped at [`MAX_COOKIE_PART_BYTES`]. A cookie whose
/// name is empty after stripping carried nothing — dropped.
/// a `;` in the value (or a `;` / `=`
/// in the name) is ALSO dropped — `cookie_header` joins
/// pairs as `name=value` with `"; "`, so those characters
/// would mint extra, attacker-shaped pairs inside a header
/// the cookie legitimately belongs to. And (P2-4) a cookie
/// already past its expiry is dropped, not stored.
fn sanitize_cookie(mut c: CookiePair) -> Option<CookiePair> {
    c.name = strip_controls(&c.name);
    c.value = strip_controls(&c.value);
    c.domain = strip_controls(&c.domain).to_lowercase();
    if let Some(stripped) = c.domain.strip_prefix('.') {
        c.domain = stripped.to_string();
    }
    if c.name.is_empty() || c.name.contains([';', '=']) || c.value.contains(';') {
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

/// Clean a whole captured cookie list (the sanitizer above,
/// plus the per-task count cap). The manager runs every
/// capture through this at add time (through 0.32 only the disk-load path sanitized, so the
/// live path stored cookies verbatim).
pub fn sanitize_cookies(cookies: Vec<CookiePair>) -> Vec<CookiePair> {
    cookies
        .into_iter()
        .filter_map(sanitize_cookie)
        .take(MAX_COOKIES)
        .collect()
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

/// The plan a REAL download starts from (revamp 04, R4):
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
    /// Per-segment progress samples for the time-aware
    /// steal rule (revamp 04, R6): `(ms, done)` pairs,
    /// oldest-in-window and newest, fed by
    /// [`Planner::progress_at`]. Parallel to `segments`;
    /// `None` until a timed progress report lands. Plain
    /// [`Planner::progress`] never touches them, so a
    /// planner fed only untimed reports keeps the legacy
    /// byte-only steal rule.
    rate_first: Vec<Option<(u64, u64)>>,
    rate_last: Vec<Option<(u64, u64)>>,
    /// Unknown-total mode: the single segment is the
    /// open-ended marker, claimable exactly once (its
    /// `is_finished` is vacuous — length 0 — so without this
    /// flag no worker would ever fetch the stream).
    open_ended: bool,
}

impl Planner {
    pub fn new(segments: Vec<Segment>) -> Planner {
        let assigned = vec![false; segments.len()];
        let rate_first = vec![None; segments.len()];
        let rate_last = vec![None; segments.len()];
        Planner {
            segments,
            assigned,
            rate_first,
            rate_last,
            open_ended: false,
        }
    }

    /// A planner for an unknown-total (single-stream) task:
    /// its open-ended marker segment is claimable.
    pub fn new_open_ended(segments: Vec<Segment>) -> Planner {
        let assigned = vec![false; segments.len()];
        let rate_first = vec![None; segments.len()];
        let rate_last = vec![None; segments.len()];
        Planner {
            segments,
            assigned,
            rate_first,
            rate_last,
            open_ended: true,
        }
    }

    pub fn from_task(t: &TaskState) -> Planner {
        Planner::new(t.segments.clone())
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
        // Victim choice (revamp 04, R6): when any candidate
        // carries a measured rate, the victim is the one
        // whose estimated TIME-TO-FINISH is longest, and
        // the steal happens only when that time clears
        // STEAL_MIN_TIME_MS — splitting a segment its owner
        // would finish in two seconds buys a handshake, not
        // time. With no measurements at all (a planner fed
        // only untimed progress), the legacy rule stands:
        // largest remainder wins. Both rules keep the
        // STEAL_MIN_REMAINING byte floor.
        let mut best: Option<usize> = None;
        let mut best_remaining = 0u64;
        let mut best_ttf_secs: Option<f64> = None;
        let mut any_measured = false;
        for (i, s) in self.segments.iter().enumerate() {
            if self.assigned.get(i).copied().unwrap_or(false) && !s.is_finished() {
                let remaining = s.remaining();
                if let Some(rate) = self.segment_rate(i) {
                    any_measured = true;
                    let ttf = if rate > 0.0 {
                        remaining as f64 / rate
                    } else {
                        f64::INFINITY
                    };
                    if best_ttf_secs.map(|b| ttf > b).unwrap_or(true) {
                        best = Some(i);
                        best_remaining = remaining;
                        best_ttf_secs = Some(ttf);
                    }
                } else if !any_measured && remaining > best_remaining {
                    best = Some(i);
                    best_remaining = remaining;
                }
            }
        }
        let from = best?;
        if best_remaining <= STEAL_MIN_REMAINING {
            return None;
        }
        if let Some(ttf) = best_ttf_secs {
            if ttf * 1000.0 <= STEAL_MIN_TIME_MS as f64 {
                return None;
            }
        }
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

    /// [`Planner::progress`] with a clock (revamp 04, R6):
    /// the same monotonic, clamped recording, plus a rate
    /// sample for the time-aware steal rule. Samples keep
    /// the oldest point inside the trailing
    /// [`SPEED_WINDOW_MS`] window and the newest point, the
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
        self.segments.iter().all(|s| s.is_finished())
    }

    /// Re-split only the not-yet-started ranges for a new
    /// connection count (the brief's connection rule).
    /// Segments with `done == 0` that are unassigned and
    /// unfinished are removed; their ranges are merged and
    /// re-split into `k` fresh segments, where
    /// `k = connections - started` and `started` counts only
    /// the kept segments that still NEED a connection
    /// (in-flight or partially downloaded — a finished
    /// segment is inert and must not eat the budget), at least 1 when merged bytes exist and
    /// at most the merged byte count. In-flight, finished and
    /// partial segments are never touched, and the rebuilt
    /// list stays sorted by start (P4-A2). Open-ended
    /// (unknown-total) planners: no-op — there is nothing to
    /// re-split.
    pub fn replan_pending(&mut self, connections: u32) {
        if self.segments.iter().any(|s| s.is_empty()) {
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
        // kept ones would leave the map unsorted (P4-A2).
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
    /// persist point for pause / progress saves).
    pub fn sync_into(&self, t: &mut TaskState) {
        t.segments = self.segments.clone();
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}

// ---------------------------------------------------------------------------
// File names
// ---------------------------------------------------------------------------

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

const RESERVED_STEMS: [&str; 24] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "CONIN$",
    "CONOUT$",
];

/// Truncate to at most `max_chars` characters AND at most
/// `max_units` UTF-16 code units, on a char boundary.
/// the name cap used to count chars
/// only — 200 astral chars are 400 UTF-16 units, over
/// NTFS's 255-unit component limit.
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
fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{00ad}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206f}'
        | '\u{feff}')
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
    let stem_key = stem.trim_end_matches([' ', '.']).to_uppercase();
    let prefixed = if RESERVED_STEMS.contains(&stem_key.as_str()) {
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
            let stem_part = truncate_to(stem, keep_chars, keep_units);
            format!("{stem_part}.{ext}")
        }
        _ => truncate_to(&prefixed, MAX_FILE_NAME_CHARS, MAX_FILE_NAME_CHARS),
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
            // charset'lang'percent-encoded — the charset is
            // taken on trust (the brief's probes are UTF-8).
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
/// returning the first free name. The counter runs to
/// 99_999 before giving up (and returns the last tried name
/// then): the old 999 cap returned a
/// name that EXISTED in exactly the exhausted case, and the
/// caller's rename on Windows replaces, silently breaking
/// the never-overwrite promise. Candidates are also fitted
/// to the name cap (P1-17): the suffix never pushes a
/// capped name past it.
/// is a candidate file name
/// taken ON DISK — the file itself or its `.part` — in
/// the current downloads folder OR the legacy one?
/// Through 0.41.0 the name-claiming dedupe closures only
/// consulted the current folder: a same-named
/// re-download shadowed a legacy finished file (the old
/// task's Open-file then resolved to the NEW file), and
/// a disposition rename could claim an orphan legacy
/// `.part`'s name, finalizing a NEW download INTO the
/// legacy folder Pico promised to leave alone.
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
    if host.is_empty() {
        None
    } else {
        Some(host.to_lowercase())
    }
}

/// Downloads ride plain HTTP(S) only — no file:, no ftp:,
/// no script schemes, and a host must be present.
pub fn is_downloadable_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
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

/// Triage one download URI the content view tried to hand
/// Pico: through 0.32.1 a refusal at
/// this boundary logged one line and showed the user
/// NOTHING — the click simply vanished. Acceptance is
/// exactly [`is_downloadable_url`]; every rejection carries
/// the reason, so the caller can record a Failed task the
/// user can see. The scheme (the text before the first
/// `:`) is extracted BEFORE the "has ://" question, so a
/// `blob:https://…` URI — which contains "://" inside
/// itself — lands on the scheme branch, never on the
/// no-scheme branch.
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

/// How the tab came to exist (0.32.4): a tab the SITE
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
/// The 0.32.4 extension: a tab the site opened only to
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
/// - `live_url` — the tab's live URL (the load-start
///   adoption included);
/// - `committed_url` — the history machine's current
///   entry: the last page that actually committed;
/// - `prev_committed_url` — the entry before the current
///   one, when there is one;
/// - `captured_url` — the URL the download was captured
///   from (the POST-redirect `DownloadOperation.Uri`);
/// - `chain` — every URL the captured navigation has
///   occupied: its initial target plus each redirect hop,
///   ending at `captured_url` (0.35, WS2). Through 0.34
///   the capture carried only `captured_url` and the
///   first gate compared it against `live_url` by exact
///   string: a navigation that redirected (the soft98
///   shape — the tab's live URL is the PRE-redirect hop
///   while the handler hands over the POST-redirect URI)
///   could never match, so its fate silently decided
///   None and the site-opened download tab never closed;
/// - `traversal_pending` — a back/forward intent is
///   already in flight for this tab.
/// - `origin` — how the tab came to exist (0.32.4): a
///   tab the site opened (`UnwindOrigin::Adopted`, a
///   new-window/popup adoption) vs one the user opened
///   (`UnwindOrigin::User`);
/// - `only_tab` — whether this is the window's only tab
///   (0.32.4): a window never ends with zero tabs, so an
///   only tab never closes.
///
/// Rules, in order: a capture whose tab's live URL is
/// not IN the chain is not this tab's navigation (None)
/// — the chain form of the old exact-match gate, and
/// the invariant that still refuses a genuine user
/// navigation, whose URL is by construction outside the
/// captured navigation's chain; a pending traversal
/// owns the tab's next landing (None); those two gates
/// stay first and dominate `origin`. Committed and
/// previous entries are then judged as before, except
/// that an entry which is itself a chain member is
/// dropped before judging: a redirect hop is not a page
/// the user read (the 0.33 `drop_top_entry` idea,
/// generalised from the single file URL to the whole
/// chain). So: if a chain member committed as the
/// current entry, go Back to the previous entry when a
/// real (non-chain) one exists — the tab had a life
/// before the file — unless there is none or it is also
/// a chain member, which would loop or land on a hop:
/// then CloseTab when the tab is adopted and not the
/// only tab, else StartPage. If a different, real page
/// is committed, reload it (NavigateTo) — unchanged and
/// origin-independent. If nothing (or only a chain
/// member) ever committed, the tab was opened for this
/// download: CloseTab when it is adopted and not the
/// only tab, else StartPage.
// The fact list is the decision's whole input, kept flat
// like the coordinator's `CaptureFacts` it mirrors (the
// downloads manager's own precedent for this allow is in
// src/downloads.rs).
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
    // Chain membership. The chain includes `captured_url`
    // by construction; an empty chain (a caller that has
    // no navigation record) falls back to the pre-0.35
    // exact match against the captured URL alone, so the
    // gate never widens on missing data.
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
    // only to carry this download: close it (0.32.4). A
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

/// A run-generation gate: the pure
/// decision behind instant pause/cancel. Every supervisor
/// run of a task carries a token minted by
/// [`GenerationGate::begin`]; a manager action that must
/// retire the run (pause, cancel, shutdown) calls
/// [`GenerationGate::invalidate`], after which the old
/// token is rejected everywhere it is checked — the
/// supervisor's state writes and the workers' sink — so a
/// stale run can never write over the manager's own
/// snapshot. Token 0 is never valid: a fresh gate accepts
/// nothing, and `begin` saturates upward from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationGate {
    current: u64,
}

impl GenerationGate {
    pub fn new() -> Self {
        GenerationGate { current: 0 }
    }

    /// Mint the token for a new run: advances the current
    /// generation (saturating) and returns it.
    pub fn begin(&mut self) -> u64 {
        self.current = self.current.saturating_add(1);
        self.current
    }

    /// Retire the live run without minting one: advances
    /// the current generation (saturating) and returns it,
    /// so every previously minted token is now rejected.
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
    match rest.find('/') {
        Some(i) => {
            let p = &rest[i..];
            let end = p.find(['?', '#']).unwrap_or(p.len());
            &p[..end]
        }
        None => "/",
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
/// captured cookies apply to `url`. A cookie applies when
/// `(host_only && host == domain) || (!host_only && (host ==
/// domain || host.ends_with("." + domain)))`; secure cookies
/// ride https only; the cookie's PATH scope is honored
/// (RFC 6265 §5.1.4) and an expired cookie never applies.
/// through 0.32 the path was
/// ignored — harmless on the first request (WebView2 had
/// path-matched at capture) but a leak on redirect hops,
/// where this function is recomputed for a new path — and
/// expiry was never checked at all. Pairs join as
/// `name=value` with `"; "`; `None` when no cookie applies.
pub fn cookie_header(cookies: &[CookiePair], url: &str) -> Option<String> {
    let host = url_host(url)?;
    let is_https = url
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"));
    let request_path = url_path(url);
    let now = unix_now_ms();
    let mut pairs: Vec<String> = Vec::new();
    for c in cookies {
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
        if domain.is_empty() {
            continue;
        }
        let applies = if c.host_only {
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

/// May the cookies of the page at `page_url` be captured for
/// a download of `download_url`? Only when the two hosts are
/// the same site, pragmatically: equal, or either is a
/// subdomain of the other (`example.com` ↔
/// `cdn.example.com`, `www.example.com` ↔ `example.com`).
/// capture used to be scoped only to
/// the DOWNLOAD's host, so any page could make Pico fire an
/// authenticated GET at an arbitrary host with that host's
/// profile cookies — a blind CSRF-by-download (the body
/// lands in a file, but side-effecting GETs still fire).
/// Cross-site downloads still work; they just carry no
/// cookies.
pub fn cookie_capture_allowed(page_url: &str, download_url: &str) -> bool {
    let (Some(page_host), Some(dl_host)) = (url_host(page_url), url_host(download_url)) else {
        return false;
    };
    page_host == dl_host
        || dl_host.ends_with(&format!(".{page_host}"))
        || page_host.ends_with(&format!(".{dl_host}"))
}

/// Remove any `user[:pass]@` userinfo from a URL's
/// authority. An `@` in the path/query is not userinfo and
/// is left alone..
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
///   absent on both sides (revamp 04, R2): it is never
///   compared, never sent in `If-Range`, and never waives
///   the manager's spot check.
///
/// The etag as a STRONG validator, or `None` when it is
/// weak (revamp 04, R2). RFC 9110 §13.1.5: a client MUST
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
// Failure taxonomy, retry policy and link refresh (0.33)
// ---------------------------------------------------------------------------

/// What KIND of failure stopped a task (0.33). The class —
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
            FailureClass::Network => "network",
            FailureClass::Server => "server",
            FailureClass::RateLimited => "rate-limited",
            FailureClass::NotFound => "not-found",
            FailureClass::Auth => "auth",
            FailureClass::Disk => "disk",
            FailureClass::RangeLost => "range-lost",
            FailureClass::Changed => "changed",
            FailureClass::Other => "other",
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
            && digits[..3].iter().all(|b| b.is_ascii_digit())
            && digits.get(3).map(|b| !b.is_ascii_digit()).unwrap_or(true)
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

/// Classify one of the manager's real failure strings
/// (0.33). A carried HTTP status decides first; without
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
    if message.contains("unsupported URL") || message.contains("transport unavailable") {
        return FailureClass::Other;
    }
    FailureClass::Network
}

/// What the manager should do with a failed task (0.33).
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
/// automatic retries already spent (0.33): transient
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

/// [`retry_policy`] with the server's `Retry-After` honored
/// (revamp 04, R5; RFC 9110 §10.2.3): when the failing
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
        let secs: u64 = value.parse().ok()?;
        return Some(secs.saturating_mul(1000));
    }
    let date_ms = parse_http_date_ms(value)?;
    Some(date_ms.saturating_sub(now_ms))
}

/// Days from the civil date (Howard Hinnant's algorithm):
/// days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`,
/// the only HTTP-date form a sender may generate) into
/// unix milliseconds. `None` on any shape violation.
fn parse_http_date_ms(value: &str) -> Option<u64> {
    let (_, rest) = value.split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month: i64 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
        || year < 1970
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let ms = (days * 86_400 + hour * 3_600 + min * 60 + sec) * 1_000;
    u64::try_from(ms).ok()
}

/// The plain-language hint for a failure class (0.33) —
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

/// The link-refresh decision (0.33): after the user pastes
/// a fresh URL for a task, may the partial file resume
/// against it, or must the task restart?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshDecision {
    RebindResume,
    RebindRestart,
}

/// Decide from the saved state and a probe OF THE NEW URL
/// (0.33). Resume only when every fact agrees: some bytes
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

// ---------------------------------------------------------------------------
// Speed limiting (0.33)
// ---------------------------------------------------------------------------

/// A token bucket for the global speed limit (0.33):
/// capacity is ONE SECOND of rate (a one-second burst),
/// refilled continuously. Rate 0 is unlimited/off: every
/// take succeeds and no wait is ever owed. Tokens are
/// tracked in milli-tokens (1 token = 1000 milli) so many
/// small refills accumulate exactly — a refill of 1 ms at
/// 3 tokens/s adds 3 milli-tokens instead of rounding to
/// zero and drifting forever (the no-drift law).
///
/// The balance is SIGNED (revamp 04, R1): [`TokenBucket::drain`]
/// may drive it negative — curl's debt-drain shape
/// (`lib/ratelimit.c`, reimplemented from the algorithm;
/// curl license). The pre-revamp all-or-nothing take could
/// NEVER grant a chunk larger than the whole capacity, so
/// any limit under ~64 kbps (capacity < one 64 KiB chunk)
/// wedged the sink in a sleep loop forever. With debt, a
/// chunk always proceeds when the balance is non-negative
/// and the overdraft is repaid by waiting before the next
/// drain — the average rate is unchanged, the deadlock
/// class is gone.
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
        TokenBucket {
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
        // Milli-tokens accrue at `rate` per millisecond:
        // exact integer math, no fractional loss.
        // (Saturating multiply: the signed balance's range
        // is half the old unsigned one, so an absurd
        // rate × elapsed product can overflow where u128
        // barely fit — saturation is the clamped result,
        // per the note below.)
        let add = i128::from(elapsed).saturating_mul(i128::from(self.rate_per_sec));
        // Saturating (AUDIT 0.40.2's concern, kept): for
        // absurd (rate × elapsed) products the clamp to
        // capacity makes saturation the correct result.
        // The clamp is one-sided — a negative (debt)
        // balance is never forgiven by a refill, only
        // repaid toward zero and beyond.
        self.tokens_milli = self
            .tokens_milli
            .saturating_add(add)
            .min(self.capacity_milli());
    }

    /// Change the rate: refill at the OLD rate first, then
    /// clamp the balance to the NEW capacity (= new rate).
    /// A debt balance survives the change (it is below any
    /// capacity by construction) and is repaid at the new
    /// rate.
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

    /// Drain `want` tokens with debt allowed (revamp 04,
    /// R1): when the balance is non-negative the full cost
    /// is subtracted at once — even past zero, even past
    /// the whole capacity — and the call succeeds. When the
    /// bucket is already in debt it refuses (returns
    /// false) and the caller waits [`TokenBucket::debt_wait_ms`]
    /// for the balance to climb back to zero first, so the
    /// overdraft never exceeds one caller's chunk. Rate 0
    /// always succeeds.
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
// Straggler watchdog (revamp 04, R7)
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
/// samples, rated over the last [`SPEED_WINDOW_MS`] of the
/// newest sample. Bytes going backwards reset the baseline
/// (a restart must not print a negative or absurd rate).
#[derive(Debug, Clone, Default)]
pub struct SpeedMeter {
    samples: Vec<(u64, u64)>,
}

impl SpeedMeter {
    pub fn new() -> SpeedMeter {
        SpeedMeter {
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
    /// under [`SPEED_MIN_DT_MS`], or a backwards step.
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

/// Move a corrupt task file out of the load path
/// (revamp 09, R7): renamed to `<name>.corrupt` beside the
/// original — the nav store's quarantine pattern
/// (`core::navstore`) — so the bytes survive for inspection
/// instead of being silently dropped while their `.part`
/// is orphaned. Best-effort: a failed rename changes
/// nothing about the load outcome.
fn quarantine_task_file(path: &Path) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "task.json".to_string());
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

/// Load every task file in `dir`: `*.json` files up to
/// 1 MiB, parsed and sanitized. A file that exists but is
/// oversized or unparseable is CORRUPT: it is quarantined
/// to `<name>.corrupt` (revamp 09, R7) rather than skipped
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
/// hardening of the load: a task persisted as `Queued` ALSO loads as
/// `Paused` (a queued task has no supervisor after a
/// restart and the panel offers it no resume — parked is
/// the actionable state, exactly like Downloading); a
/// second file carrying an id already loaded is dropped
/// (two rows aliasing one task); and a non-Complete task
/// whose file name is already claimed by an earlier task is
/// deduped (two live tasks must never share one `.part`).
/// Sweep crash-leftover save temps in the task dir
/// (REMASTER 04-F4): `save_task` writes
/// `<id>.json.tmp-<pid>-<seq>` and a crash between the
/// fsync and the rename leaves one behind; the loader
/// below skips them (the extension is not `json`) but
/// nothing ever deleted them. Same age gate as the
/// house stale-temp cleaners (>1 h), so a live peer's
/// in-flight save is never touched. Best-effort.
fn sweep_stale_task_temps(entries: &[PathBuf]) {
    const STALE_TEMP: std::time::Duration = std::time::Duration::from_secs(3600);
    for path in entries {
        let is_temp = path
            .file_name()
            .map(|n| n.to_string_lossy().contains(".json.tmp-"))
            .unwrap_or(false);
        if !is_temp {
            continue;
        }
        let stale = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .map(|t| t.elapsed().map(|age| age > STALE_TEMP).unwrap_or(false))
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn load_tasks(dir: &Path) -> Vec<TaskState> {
    let mut out: Vec<TaskState> = Vec::new();
    let Ok(entry_list) = std::fs::read_dir(dir) else {
        return out;
    };
    let entries: Vec<PathBuf> = entry_list.flatten().map(|e| e.path()).collect();
    sweep_stale_task_temps(&entries);
    let entries = entries.into_iter();
    let mut seen_ids: HashSet<u64> = HashSet::new();
    let mut claimed_names: HashSet<String> = HashSet::new();
    for path in entries {
        match path.extension() {
            Some(ext) if ext == "json" => {}
            _ => continue,
        }
        match std::fs::metadata(&path) {
            Ok(meta) if meta.len() <= MAX_TASK_FILE_BYTES => {}
            Ok(_) => {
                quarantine_task_file(&path);
                continue;
            }
            Err(_) => continue,
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(task) = serde_json::from_str::<TaskState>(&text) else {
            quarantine_task_file(&path);
            continue;
        };
        if let Some(mut task) = task.sanitized() {
            if matches!(task.status, TaskStatus::Downloading | TaskStatus::Queued) {
                task.status = TaskStatus::Paused;
            }
            if !seen_ids.insert(task.id) {
                continue;
            }
            if task.status != TaskStatus::Complete && claimed_names.contains(&task.file_name) {
                task.file_name = dedupe_file_name(&task.file_name, |c| claimed_names.contains(c));
            }
            claimed_names.insert(task.file_name.clone());
            out.push(task);
        } else {
            // REMASTER 04-F10: a file that parses but
            // fails sanitized() (a hand-edited URL that is
            // no longer downloadable, say) gets the same
            // quarantine as a parse failure — through the
            // remaster it was silently dropped, the task
            // vanished, and no evidence remained to explain
            // where it went.
            quarantine_task_file(&path);
        }
    }
    out.sort_by(|a, b| a.added_ms.cmp(&b.added_ms).then(a.id.cmp(&b.id)));
    out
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
/// Two-process guard for task-state saves (0.41.0).
///
/// CHOICE (documented per the 0.41.0 brief): a lock FILE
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
/// [`SAVE_LOCK_STALE_MS`] is treated as a crashed holder's
/// leftover and broken. If the lock cannot be taken within
/// [`SAVE_LOCK_WAIT_MS`] the save proceeds WITHOUT it —
/// the atomic rename remains the correctness floor and a
/// stuck lock must never lose a state update outright.
const SAVE_LOCK_STALE_MS: u64 = 30_000;
const SAVE_LOCK_WAIT_MS: u64 = 2_000;

pub struct SaveLock {
    path: PathBuf,
    held: bool,
    /// The exact token line this holder wrote at claim
    /// time. `Drop` removes
    /// the lock file only while it still carries OUR
    /// token: through 0.41.0 the release deleted by path
    /// unconditionally, so a holder whose lock had been
    /// stale-broken (and re-claimed by a successor) deleted
    /// the SUCCESSOR's live lock on its way out.
    token: Option<String>,
}

/// The token a claim writes into the lock file: process
/// id + a per-process sequence + a time nonce, so two
/// claims never share a token — not even two claims by
/// one process. (Public for the regression tests, like
/// the other pure helpers in this module.)
pub fn save_lock_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}:{}:{}", std::process::id(), n, nanos)
}

/// Does the lock file at `path` currently carry `token`?
/// The claim-confirmation read of
/// `SaveLock::acquire_named` re-reads through this after
/// creating its claim, and the guard's Drop applies the
/// same comparison before removing the file. A missing
/// or unreadable file holds nothing. (Public for the
/// regression tests, like the other pure helpers in this
/// module.)
pub fn save_lock_holds_token(path: &Path, token: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|contents| contents.trim() == token)
        .unwrap_or(false)
}

/// the wait budget ran out —
/// break the lock and retry, or proceed unlocked? A live
/// holder's critical section is milliseconds, so a lock
/// whose mtime has not moved across the WHOLE wait is
/// not making progress (a crashed holder's leftover, or
/// a wedged one): break it, once. Through 0.41.0 the
/// leftover taxed EVERY save the full wait for up to
/// the 30 s stale horizon — a shutdown persisting ~50
/// tasks could hang ~100 s. If the mtime moved (a live
/// claim/release cycle is in flight) or we already broke
/// one lock this acquire, proceed unlocked as before.
#[derive(Debug, PartialEq, Eq)]
pub enum LockWaitVerdict {
    BreakAndRetry,
    ProceedUnlocked,
}

pub fn lock_wait_verdict(
    first_mtime: Option<std::time::SystemTime>,
    now_mtime: Option<std::time::SystemTime>,
    already_broke: bool,
) -> LockWaitVerdict {
    if !already_broke && first_mtime.is_some() && first_mtime == now_mtime {
        LockWaitVerdict::BreakAndRetry
    } else {
        LockWaitVerdict::ProceedUnlocked
    }
}

impl SaveLock {
    pub fn acquire(dir: &Path) -> SaveLock {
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

    /// The same lock under a caller-chosen file name —
    /// the nav store's merge-on-save (0.41.1, Front B
    /// F9) guards its own file with the same discipline.
    pub fn acquire_named(dir: &Path, name: &str) -> SaveLock {
        let path = dir.join(name);
        let start = std::time::Instant::now();
        let mut first_mtime: Option<std::time::SystemTime> = None;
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
                    // confirm
                    // the claim before trusting it. The
                    // stale-break paths above remove a lock
                    // by PATH — a second process doing the
                    // same in the same window can break
                    // THIS fresh claim and create its own,
                    // leaving two processes both believing
                    // they hold the lock. Re-read: if the
                    // file no longer carries this claim's
                    // token, someone else won — fall back
                    // to the bounded wait / unheld guard
                    // instead of proceeding as holder. (The
                    // check runs on every successful
                    // creation, not only after a break: the
                    // same interleave is possible whenever
                    // two acquirers race a just-freed path.)
                    if save_lock_holds_token(&path, &token) {
                        return SaveLock {
                            path,
                            held: true,
                            token: Some(token),
                        };
                    }
                    if start.elapsed().as_millis() as u64 >= SAVE_LOCK_WAIT_MS {
                        return SaveLock {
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
                    if first_mtime.is_none() {
                        first_mtime = mtime;
                    }
                    // an
                    // mtime in the FUTURE (clock skew)
                    // makes `elapsed()` fail — that is
                    // not evidence of staleness, and
                    // through 0.41.0 it made the lock
                    // instantly "stale" and breakable.
                    let stale = mtime
                        .map(|t| {
                            t.elapsed()
                                .map(|age| age.as_millis() as u64 > SAVE_LOCK_STALE_MS)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        first_mtime = None;
                        continue;
                    }
                    if start.elapsed().as_millis() as u64 >= SAVE_LOCK_WAIT_MS {
                        match lock_wait_verdict(first_mtime, mtime, broke) {
                            LockWaitVerdict::BreakAndRetry => {
                                let _ = std::fs::remove_file(&path);
                                broke = true;
                                first_mtime = None;
                                continue;
                            }
                            LockWaitVerdict::ProceedUnlocked => {
                                return SaveLock {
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
                    return SaveLock {
                        path,
                        held: false,
                        token: None,
                    }
                }
            }
        }
    }
}

impl Drop for SaveLock {
    fn drop(&mut self) {
        if self.held {
            // remove the lock
            // only while it still carries OUR token. If
            // the file now holds a successor's token (ours
            // was stale-broken while we worked), it is
            // theirs — leave it. If the file cannot be
            // read it is gone or unreadable; leaving it is
            // safe either way (the stale horizon reaps a
            // true leftover).
            if let Some(token) = &self.token {
                if let Ok(contents) = std::fs::read_to_string(&self.path) {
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
    std::fs::create_dir_all(dir)?;
    // 0.41.0: serialize the write+rename across processes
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
    // Revamp 09 (G1+G2): durable, retried replace — the
    // shared helper every writer uses
    // (`core::persist::durable_replace`).
    crate::core::persist::durable_replace(&tmp, &dest)
}

/// Remove a task's state file (best-effort: cancel paths
/// call this whether or not the file is still there).
pub fn delete_task_file(dir: &Path, id: u64) {
    let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
}

/// Where downloads land (0.41.0): a user-changed downloads
/// directory (a settings value, when one exists — none does
/// yet) wins; else the standard Windows Downloads folder
/// (FOLDERID_Downloads / `%USERPROFILE%\Downloads`, resolved
/// by `core::state::user_downloads_dir`); else, as the last
/// resort, a `Downloads` folder inside Pico's AppData home.
/// NEVER beside the exe: through 0.40 the default was
/// `<exe dir>\Downloads` when the exe folder was writable,
/// which is exactly the beside-exe write 0.41.0 abolishes.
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

/// Resolve ONE task file against the current downloads
/// folder, with the legacy beside-exe folder as fallback
/// (0.41.0 Workstream D, F-A1). A task record stores only
/// a file NAME; through the 0.41.0 relocation that name
/// was resolved against the CURRENT folder alone, so a
/// file finished (or a `.part` left) under ≤0.40.3 in
/// `<exe>\Downloads` was missed by Open-file/Open-folder
/// and by every `.part` resume check after the move.
///
/// The rule, with existence injected so it is pure and
/// unit-testable:
///
/// - the file exists in the current folder → there
///   (current wins when it exists in both);
/// - else it exists in the legacy folder (when one is
///   set and differs from the current folder) → there;
/// - else → the current folder's path (the historical
///   answer: callers that create, or that report a path
///   for a file not on disk yet/anymore, behave exactly
///   as before). A legacy folder that no longer exists
///   on disk therefore degrades to current-only, because
///   nothing in it can pass the existence check.
///
/// Nothing is moved, copied, or rewritten by resolving:
/// the legacy file stays exactly where it is.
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
    resolve_task_file_with_exists(current_dir, legacy_dir, file_name, |p| p.exists())
}

/// The `.part` twin of [`resolve_task_file`]: a task's
/// partial file is its file name plus `.part`, resolved
/// by exactly the same current-then-legacy rule.
pub fn resolve_task_part_file(
    current_dir: &Path,
    legacy_dir: Option<&Path>,
    file_name: &str,
) -> PathBuf {
    resolve_task_file(current_dir, legacy_dir, &format!("{file_name}.part"))
}

// ---------------------------------------------------------------------------
// REMASTER 04-F4 / 04-F10: load_tasks evidence discipline.
// ---------------------------------------------------------------------------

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
}
