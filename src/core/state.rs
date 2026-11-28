//! Persisted app state: theme + recent files + window geometry
//! + the Shield's flag and lifetime counter.
//!
//! Stored as JSON in Pico's data directory. **0.41.0 reverses
//! the v27 portable design by the user's explicit order:**
//! ALL persistent state now lives in `%LOCALAPPDATA%\Pico\` —
//! state, log, downloads task state, and the WebView2 profile
//! (`%LOCALAPPDATA%\Pico\WebView2`). NOTHING is written beside
//! the exe ever again: no `data\`, no log, no `Downloads`
//! folder. The home is resolved ONCE by [`resolve_data_dir`]
//! over injected facts (the Windows known-folder value for
//! FOLDERID_LocalAppData first, then the `LOCALAPPDATA`
//! environment variable, then an APPDATA-derived Local path,
//! then a home-based path) and cached; the pure resolver is
//! host-tested with the values injected, exactly like the
//! patterns before it. On the first 0.41 run the legacy
//! homes — `<exe dir>/data/` (v27–0.40) and `%APPDATA%\Pico`
//! (pre-v27 / the v27 fallback) — are migrated into the new
//! home BEFORE anything reads state: copied, verified, and
//! only then (for the beside-exe tree) removed. See
//! [`migrate_legacy_home`]. Downloaded FILES are not state:
//! they land in the user's Windows Downloads folder
//! (`core::download::resolve_downloads_dir`).
//!
//! Schema **version 3** (v21 added `shield_on` and
//! `blocked_total`; v22's header finally says so — v21's said
//! "version 2" while shipping 3). Migration is
//! structural, not coded per-version: v1 files (v12.x:
//! `{theme, recents}`, no `version` key) and v2 files load
//! transparently because every field a later schema added
//! carries a serde default, and the next save writes v3.
//! Unknown *newer* versions are also loaded best-effort (serde
//! ignores unknown fields) because every field is independently
//! sanitized before use. A corrupt file never breaks startup:
//! [`load_from_checked`] reports the failure so the app can log
//! it, and the caller proceeds with defaults — the file itself
//! is left on disk untouched for inspection.
//!
//! v24 adds ONE field on the same structural rule:
//! `recents_hidden` (the start page's Recents section collapsed)
//! is serde-defaulted, so a verbatim v3 file from v21–v23 loads
//! with it `false` — schema stays 3, no migration.
//!
//! v25 adds ONE more field the same way: `lite_on` (Lite Mode).
//! Its serde default is `false` — Lite is opt-in, so files from
//! every earlier version load with it off.
//!
//! v27 adds `theme_id` (the palette; the mode stays in
//! `theme`). Its serde default is the EMPTY string, which is
//! the migration sentinel: a pre-v27 file has no palette, and
//! the app resolves empty → [`DEFAULT_THEME_ID`] on the first
//! v27 run and logs the migration (the user's
//! "use this as the new theme" wins over silently preserving
//! the v26 look; Violet stays one picker click away). Unknown
//! non-empty ids sanitize to the default.
//!
//! 0.30 adds `stats` (the savings book) the same
//! structural way: serde-defaulted to a zero book, sanitized
//! on load by the stats module's own caps. The legacy
//! `blocked_total` stays as the downgrade-era mirror of the
//! Shield's lifetime count (the app keeps them equal), and a
//! pre-0.30 file's `blocked_total` seeds the book once at
//! startup when the book itself is empty. Authority inverted
//! in 0.30: the BOOK is now the source of
//! truth — a hand-edit to `blocked_total` alone is
//! overwritten from the book on the next save.
//!
//! 0.32 adds `download_connections` (the download manager's
//! global default connection count) the same structural way:
//! serde-defaulted to 8, and sanitized by clamping — 0 becomes
//! 8 and anything above 32 becomes 32 (the bounds are
//! `core::download`'s `DEFAULT_CONNECTIONS`/`MAX_CONNECTIONS`,
//! named here as literals so this module stays independent of
//! the download module).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MAX_RECENTS: usize = 10;
pub const SCHEMA_VERSION: u32 = 3;

/// Hard cap on persisted recents tombstones (ROUND 3
/// ST-1); past it the oldest (by `removed_at_ms`) are
/// pruned, mirroring the nav store's tombstone cap
/// discipline (`navstore::MAX_TOMBSTONES` = 512; recents
/// are a 10-entry list, so 256 is generous headroom while
/// keeping state.json small).
pub const MAX_RECENTS_TOMBSTONES: usize = 256;

/// One recents deletion tombstone (ROUND 3 ST-1): the
/// path the user removed from Recents, and when (ms since
/// the Unix epoch). Tombstones are what make a recents
/// removal survive [`merge_state_for_save`]: the merge
/// has a union component, so without them a second
/// process holding the pre-removal snapshot resurrects
/// every removed/cleared entry on its next save — the
/// exact failure the nav store's `Tombstone` exists to
/// prevent (see `navstore.rs`). Recents entries themselves
/// are plain path strings and carry NO timestamp, so the
/// tombstone cannot be compared against an entry's own
/// time the way nav compares `added_at`/`last_visited`;
/// the merge instead uses baseline membership to decide
/// which copies a tombstone may filter (documented on
/// [`merge_state_for_save_at`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentsTombstone {
    pub path: String,
    pub removed_at_ms: u64,
}

/// Normalize a recents-tombstone list in place, mirroring
/// nav's `prune_tombstones`: dedupe by path keeping the
/// max `removed_at_ms`, sort by (`removed_at_ms`, path)
/// so two runs agree, and cap at
/// [`MAX_RECENTS_TOMBSTONES`] pruning the oldest.
fn prune_recents_tombstones(tombstones: &mut Vec<RecentsTombstone>) {
    let mut deduped: Vec<RecentsTombstone> = Vec::with_capacity(tombstones.len());
    for t in tombstones.drain(..) {
        match deduped.iter_mut().find(|x| x.path == t.path) {
            Some(existing) => existing.removed_at_ms = existing.removed_at_ms.max(t.removed_at_ms),
            None => deduped.push(t),
        }
    }
    deduped.sort_by(|a, b| {
        a.removed_at_ms
            .cmp(&b.removed_at_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
    if deduped.len() > MAX_RECENTS_TOMBSTONES {
        let excess = deduped.len() - MAX_RECENTS_TOMBSTONES;
        deduped.drain(..excess);
    }
    *tombstones = deduped;
}

/// Window geometry persisted across runs (logical pixels, the
/// units tao's window builder accepts). Every component is
/// validated before it is allowed anywhere near the window
/// builder: a hand-edited state file must not place the window
/// off-screen or at a nonsense size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    #[serde(default)]
    pub maximized: bool,
}

/// Smallest window the app itself allows (matches the builder).
pub const MIN_WINDOW_W: u32 = 760;
pub const MIN_WINDOW_H: u32 = 500;
/// Largest believable coordinate/size for a single desktop.
/// Values beyond this are treated as corrupt, not clamped
/// silently — a window must land somewhere a human can see it.
const MAX_COORD: i32 = 32_768;
const MAX_SIZE: u32 = 16_384;

impl WindowRect {
    /// Is this rectangle sane enough to hand to the window
    /// builder?
    pub fn is_valid(&self) -> bool {
        // the coordinate check runs in i64.
        // In release arithmetic i32::MIN.abs() wraps back to
        // i32::MIN (still negative, still passing `<= MAX_COORD`
        // comparisons in the wrong direction) — a crafted state
        // file could validate an off-screen-forever window.
        self.w >= MIN_WINDOW_W
            && self.h >= MIN_WINDOW_H
            && self.w <= MAX_SIZE
            && self.h <= MAX_SIZE
            && (self.x as i64).abs() <= MAX_COORD as i64
            && (self.y as i64).abs() <= MAX_COORD as i64
    }

    /// The rectangle if valid, else `None` (caller uses
    /// defaults).
    pub fn validated(self) -> Option<Self> {
        if self.is_valid() {
            Some(self)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistState {
    /// Schema version of this value. Absent in v1 files (= 0).
    #[serde(default)]
    pub version: u32,
    /// "light" or "dark". this was the
    /// one field without a serde default — a state file missing
    /// it failed to parse at all and was treated as corrupt.
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Most-recent-first list of opened file/folder paths.
    #[serde(default)]
    pub recents: Vec<String>,
    /// Recents deletion tombstones (ROUND 3 ST-1; see
    /// [`RecentsTombstone`]). Serde-defaulted to empty, so
    /// every pre-ST-1 state file loads unchanged and the
    /// next save writes the field.
    #[serde(default)]
    pub recents_tombstones: Vec<RecentsTombstone>,
    /// Last window geometry, when known.
    #[serde(default)]
    pub window: Option<WindowRect>,
    /// Shield (ad blocker) enabled — v3 field. Defaults ON for
    /// files written before the Shield existed, matching the
    /// feature's shipped default.
    #[serde(default = "default_true")]
    pub shield_on: bool,
    /// Lifetime count of requests the Shield has blocked,
    /// across all sessions — v3 field. A count, not a history:
    /// no hosts or URLs are ever persisted.
    #[serde(default)]
    pub blocked_total: u64,
    /// Start page: the Recents section is collapsed to its
    /// header line — v24 field riding schema v3 via the serde
    /// default (see the module header).
    #[serde(default)]
    pub recents_hidden: bool,
    /// Lite Mode (v25): block images/fonts/media on public
    /// pages. Opt-in — the serde default is `false`, so every
    /// pre-v25 state file loads with Lite off.
    #[serde(default)]
    pub lite_on: bool,
    /// The palette id (v27; `core::themes`). Empty = pre-v27
    /// file, resolved by the app at first v27 run (see the
    /// module header). The light/dark MODE stays in `theme`.
    #[serde(default)]
    pub theme_id: String,
    /// set by `sanitized()` when it had to
    /// replace an unknown non-empty palette id with the
    /// default. Never persisted; the app reads it once at
    /// startup and logs the rewrite, so a hand-edited or
    /// corrupt id no longer vanishes silently (and the next
    /// save makes the replacement permanent — the log line is
    /// the only trace, which is the point of having one).
    #[serde(skip)]
    pub theme_id_replaced: bool,
    /// The savings book's LIFETIME half (0.30): per-engine
    /// blocked counts, estimated bytes/time credited, the
    /// Shield's exact pruned-payload figures, and the
    /// response-size/duration calibration ledger those
    /// estimates are computed from. Counts and totals only —
    /// no hosts, no URLs, ever (the `blocked_total` rule).
    /// Serde-defaulted: pre-0.30 files load with a zero book.
    #[serde(default)]
    pub stats: crate::core::stats::Savings,
    /// The download manager's global default connection count
    /// (0.32): the count every newly added task starts with.
    /// Serde-defaulted to 8, so every pre-0.32 file loads with
    /// the standard default; `sanitized()` clamps it into the
    /// core range (0 → 8, > 32 → 32).
    #[serde(default = "default_download_connections")]
    pub download_connections: u32,
    /// How many downloads may run at once (0.33): the
    /// manager's concurrency cap, user-settable from the
    /// downloads page. Serde-defaulted to 3, so every
    /// pre-0.33 file loads with the standard default;
    /// `sanitized()` maps 0 → 3 and clamps into 1..=5.
    #[serde(default = "default_downloads_max_concurrent")]
    pub downloads_max_concurrent: u32,
    /// The global download speed limit in KiB/s (0.33);
    /// 0 = off. Serde-defaulted, so pre-0.33 files load
    /// unlimited; `sanitized()` caps it at 1_000_000.
    #[serde(default)]
    pub downloads_speed_limit_kbps: u64,
    /// The legacy beside-exe downloads folder
    /// (`<exe>\Downloads`, 0.41.0 Workstream D / F-A1):
    /// set ONCE by the app during the first-0.41 startup
    /// migration when that folder exists and differs from
    /// the new default downloads folder, and never set on
    /// a fresh install. Task file resolution
    /// (`core::download::resolve_task_file`) falls back
    /// to it when a task's file is not in the current
    /// downloads folder — the files themselves are never
    /// moved or copied and task records are never
    /// rewritten. Serde-defaulted to `None`, so every
    /// pre-WS-D file loads with no legacy folder;
    /// `sanitized()` drops anything that is not a
    /// plausible local path string (the recents rule).
    #[serde(default)]
    pub legacy_downloads_dir: Option<String>,
}

fn default_theme() -> String {
    "light".to_string()
}

/// The download manager's default connection count (0.32) —
/// `core::download::DEFAULT_CONNECTIONS`, as a literal so this
/// module does not depend on the download module.
fn default_download_connections() -> u32 {
    8
}

/// The downloads concurrency default (0.33).
fn default_downloads_max_concurrent() -> u32 {
    3
}

fn default_true() -> bool {
    true
}

impl Default for PersistState {
    fn default() -> Self {
        PersistState {
            version: SCHEMA_VERSION,
            theme: "light".to_string(),
            recents: Vec::new(),
            recents_tombstones: Vec::new(),
            window: None,
            shield_on: true,
            blocked_total: 0,
            recents_hidden: false,
            lite_on: false,
            theme_id: crate::core::themes::DEFAULT_PALETTE_ID.to_string(),
            theme_id_replaced: false,
            stats: crate::core::stats::Savings::default(),
            download_connections: default_download_connections(),
            downloads_max_concurrent: default_downloads_max_concurrent(),
            downloads_speed_limit_kbps: 0,
            legacy_downloads_dir: None,
        }
    }
}

impl PersistState {
    /// Syntactically sanitize a state value that came from disk
    /// (or anywhere else untrusted): the theme must be one of
    /// the two known values, recents are capped, deduped, and
    /// stripped of anything that is not a plausible *local*
    /// path string, and the window rectangle must pass its
    /// geometry validation. This deliberately performs **no
    /// filesystem access** — existence is re-checked by the
    /// caller, and only after this lexical pass has rejected
    /// UNC/device-namespace strings (resolving one of those
    /// could itself contact a hostile SMB server).
    pub fn sanitized(mut self) -> Self {
        self.version = SCHEMA_VERSION;
        if self.theme != "light" && self.theme != "dark" {
            self.theme = "light".to_string();
        }
        // Palette (v27): the empty migration sentinel passes
        // through untouched (the app resolves it, so it can log
        // the migration); an unknown non-empty id falls back to
        // the default palette rather than an unstyled shell.
        if !self.theme_id.is_empty() && !crate::core::themes::is_known_palette(&self.theme_id) {
            self.theme_id = crate::core::themes::DEFAULT_PALETTE_ID.to_string();
            // A3-M3: remember that a rewrite happened (the app
            // logs it at startup; see the field's doc).
            self.theme_id_replaced = true;
        }
        let mut seen = std::collections::HashSet::new();
        self.recents.retain(|r| {
            r.len() <= 4096
                && !r.chars().any(|c: char| c.is_control())
                && crate::core::addr::is_safe_local_path(std::path::Path::new(r))
                && seen.insert(r.clone())
        });
        self.recents.truncate(MAX_RECENTS);
        // Recents tombstones (ROUND 3 ST-1): same lexical
        // gate as the recents themselves (a tombstone for a
        // string that could never be a recent is dead
        // weight), then the shared prune: dedupe keeping
        // the newest removal per path, cap at the newest
        // MAX_RECENTS_TOMBSTONES. Recents are NOT filtered
        // against tombstones here — which copies a
        // tombstone may kill is a merge-time question that
        // needs the baseline (see merge_state_for_save_at).
        self.recents_tombstones.retain(|t| {
            t.path.len() <= 4096
                && !t.path.chars().any(|c: char| c.is_control())
                && crate::core::addr::is_safe_local_path(std::path::Path::new(&t.path))
        });
        prune_recents_tombstones(&mut self.recents_tombstones);
        self.window = self.window.and_then(WindowRect::validated);
        // The savings book (0.30): totals are capped at what
        // their own sample counts can support, engine figures
        // at the plausibility ceiling — see core::stats.
        self.stats = self.stats.sanitized();
        // Download connections (0.32): clamp into the core
        // range — 0 is the "unset" shape and becomes the
        // default 8; anything above the 32 ceiling clamps
        // down to it (core::download::MIN/MAX_CONNECTIONS).
        self.download_connections = match self.download_connections {
            0 => default_download_connections(),
            n if n > 32 => 32,
            n => n,
        };
        // Downloads settings (0.33): 0 is the "unset" shape
        // for the concurrency cap and becomes the default 3;
        // anything else clamps into 1..=5. The speed limit
        // is 0 = off, capped at 1_000_000 KiB/s.
        self.downloads_max_concurrent = match self.downloads_max_concurrent {
            0 => default_downloads_max_concurrent(),
            n => n.clamp(1, 5),
        };
        self.downloads_speed_limit_kbps = self.downloads_speed_limit_kbps.min(1_000_000);
        // Legacy downloads folder (0.41.0 WS-D, F-A1):
        // kept only when it is a plausible local path
        // string — same lexical gate as recents (no
        // filesystem access here; existence is the
        // resolver's question, answered per task file).
        self.legacy_downloads_dir = self.legacy_downloads_dir.take().filter(|dir| {
            !dir.is_empty()
                && dir.len() <= 4096
                && !dir.chars().any(|c: char| c.is_control())
                && crate::core::addr::is_safe_local_path(std::path::Path::new(dir))
        });
        self
    }
}

/// Merge two diverged copies of the state for a save
/// (REMASTER 04-F1): the nav store has merged on save
/// since 0.41.1, but state.json was whole-file
/// last-writer-wins — with Move to New Window spawning a
/// second process by design, the later saver rewound the
/// earlier process's whole session (theme, recents, and
/// the lifetime stats book going BACKWARDS). The merge
/// is field-shaped, because the fields have different
/// natures:
///
/// - The lifetime stats book and `blocked_total` are
///   counters merged by DELTA (ROUND 3 ST-3/ST-6,
///   replacing the pre-round-3 max merge): every counter
///   merges as `baseline + (ours − baseline) +
///   (disk − baseline)`, computed in i128 and clamped to
///   `0..=u64::MAX`, so it saturates and never goes
///   below 0. Consequences: concurrent increments from
///   two processes SUM instead of maxing (the old max
///   silently dropped the smaller side's increments);
///   a counter never rewinds UNLESS a side explicitly
///   reset it — the only way `ours < baseline` arises is
///   Reset Stats zeroing the book, and with
///   `disk == baseline` the delta merge then yields
///   exactly the reset value, so a reset finally reaches
///   disk (the old max merge resurrected the pre-reset
///   totals on the reset's own save). There is no longer
///   a "counters can never decrease" guarantee: a
///   decrease IS a reset, by either side, and it
///   propagates by the same delta arithmetic.
/// - `legacy_downloads_dir` is set-once: a value already
///   on disk wins; ours fills it only when disk has none.
/// - Recents merge under a tombstone discipline
///   mirroring the nav store's (ROUND 3 ST-1, replacing
///   the pre-round-3 pure union, which resurrected every
///   removal on its own save): candidates are
///   `ours ∪ (disk entries not in baseline)` — ours
///   first, then the peer's additions in disk order —
///   minus `(baseline entries not in ours)`, this
///   process's removals (baseline subtraction). Removals
///   by either side also ride persisted
///   [`RecentsTombstone`]s: the merged tombstone set is
///   the union of ours' and disk's (max `removed_at_ms`
///   per path), plus a fresh tombstone stamped `now_ms`
///   for every baseline removal this save performs.
///   Recents entries carry no timestamp, so a tombstone
///   cannot be compared against an entry's own time the
///   way nav compares `added_at`/`last_visited`; the
///   filter therefore keys on WHERE a candidate copy
///   comes from: a tombstoned candidate is dropped
///   UNLESS it is a fresh addition by this process (in
///   `ours` but not in `baseline` — this process (re)opened
///   it after loading its baseline, which postdates any
///   removal either side had recorded when this process
///   loaded or saved last). A fresh addition also CLEARS
///   its tombstone from the merged set (nav's
///   drop-on-recheck discipline). The ambiguous case — a
///   path in both `baseline` and `ours` that a peer has
///   since tombstoned: this process may merely be
///   carrying it, or may have re-opened it in place
///   (a re-open of a listed path only moves it to the
///   front) — resolves to the DELETION: the copy is
///   dropped. That is the safe direction for a
///   privacy-adjacent list, and it matches nav's
///   same-instant tie-break (deletion wins).
/// - Every other scalar (theme, palette, window rect,
///   the toggles, the download settings) follows the
///   baseline rule: if ours differs from `baseline`
///   (the state this process loaded at startup), THIS
///   process changed it and ours wins; otherwise disk
///   wins, because any difference there is the other
///   process's change. When both sides changed the same
///   field, ours (the saver) wins — the same tie-break
///   the baseline rule gives.
///
/// Pure: facts in (including the clock, as `now_ms`),
/// merged value out. The caller re-reads the disk state
/// through the checked loader, merges, saves the result,
/// and adopts it as both its in-memory state and its new
/// baseline.
pub fn merge_state_for_save_at(
    baseline: &PersistState,
    disk: &PersistState,
    ours: &PersistState,
    now_ms: u64,
) -> PersistState {
    fn pick<T: PartialEq + Clone>(baseline: &T, disk: &T, ours: &T) -> T {
        if ours != baseline {
            ours.clone()
        } else {
            disk.clone()
        }
    }
    /// Delta merge for one counter (ROUND 3 ST-3/ST-6):
    /// `baseline + (ours − baseline) + (disk − baseline)`
    /// in i128, clamped into the u64 range — saturating,
    /// never below 0.
    fn delta(baseline: u64, disk: u64, ours: u64) -> u64 {
        let merged = baseline as i128
            + (ours as i128 - baseline as i128)
            + (disk as i128 - baseline as i128);
        merged.clamp(0, u64::MAX as i128) as u64
    }
    fn delta_engine(
        baseline: &crate::core::stats::EngineStats,
        disk: &crate::core::stats::EngineStats,
        ours: &crate::core::stats::EngineStats,
    ) -> crate::core::stats::EngineStats {
        crate::core::stats::EngineStats {
            blocked: delta(baseline.blocked, disk.blocked, ours.blocked),
            est_bytes: delta(baseline.est_bytes, disk.est_bytes, ours.est_bytes),
            est_duration_ms: delta(
                baseline.est_duration_ms,
                disk.est_duration_ms,
                ours.est_duration_ms,
            ),
            pruned_events: delta(
                baseline.pruned_events,
                disk.pruned_events,
                ours.pruned_events,
            ),
            pruned_bytes: delta(baseline.pruned_bytes, disk.pruned_bytes, ours.pruned_bytes),
        }
    }
    let mut out = ours.clone();
    // Lifetime book: delta merge (see the doc comment) —
    // increments from both processes sum, and an explicit
    // reset (ours below baseline) propagates instead of
    // being undone by the disk copy.
    out.stats.shield = delta_engine(
        &baseline.stats.shield,
        &disk.stats.shield,
        &ours.stats.shield,
    );
    out.stats.lite = delta_engine(&baseline.stats.lite, &disk.stats.lite, &ours.stats.lite);
    for (slot, ((baseline_l, disk_l), ours_l)) in out.stats.ledger.iter_mut().zip(
        baseline
            .stats
            .ledger
            .iter()
            .zip(disk.stats.ledger.iter())
            .zip(ours.stats.ledger.iter()),
    ) {
        slot.total_bytes = delta(
            baseline_l.total_bytes,
            disk_l.total_bytes,
            ours_l.total_bytes,
        );
        slot.byte_samples = delta(
            baseline_l.byte_samples,
            disk_l.byte_samples,
            ours_l.byte_samples,
        );
        slot.total_duration_ms = delta(
            baseline_l.total_duration_ms,
            disk_l.total_duration_ms,
            ours_l.total_duration_ms,
        );
        slot.duration_samples = delta(
            baseline_l.duration_samples,
            disk_l.duration_samples,
            ours_l.duration_samples,
        );
    }
    out.blocked_total = delta(
        baseline.blocked_total,
        disk.blocked_total,
        ours.blocked_total,
    );
    // Set-once: disk's recorded legacy folder survives a
    // saver whose snapshot predates it.
    out.legacy_downloads_dir = disk
        .legacy_downloads_dir
        .clone()
        .or_else(|| ours.legacy_downloads_dir.clone());
    // Recents (ROUND 3 ST-1): tombstone discipline, see
    // the doc comment. Merged tombstones first: union of
    // both sides, then a fresh stamp for every removal
    // this save performs (baseline entries ours dropped).
    let mut tombstones = ours.recents_tombstones.clone();
    tombstones.extend(disk.recents_tombstones.iter().cloned());
    for r in &baseline.recents {
        if !ours.recents.contains(r) {
            tombstones.push(RecentsTombstone {
                path: r.clone(),
                removed_at_ms: now_ms,
            });
        }
    }
    prune_recents_tombstones(&mut tombstones);
    let tombstoned: std::collections::HashSet<&str> =
        tombstones.iter().map(|t| t.path.as_str()).collect();
    // Candidates: ours first (this process's newest
    // activity leads), then the peer's additions — disk
    // entries that are not in our baseline — in disk
    // order. Baseline entries missing from ours never
    // enter the candidate set at all (baseline
    // subtraction), which is what makes a single-process
    // clear/remove stick on its own save.
    let mut candidates: Vec<String> = ours.recents.clone();
    for r in &disk.recents {
        if !baseline.recents.contains(r) && !candidates.contains(r) {
            candidates.push(r.clone());
        }
    }
    // Tombstone filter: a tombstoned candidate survives
    // only as a fresh addition by THIS process (present
    // in ours, absent from baseline); such an addition
    // also clears its tombstone below. Every other
    // tombstoned copy — carried in ours since baseline,
    // or arriving from disk — is a stale copy of a
    // removed entry and drops.
    let mut recents: Vec<String> = Vec::with_capacity(candidates.len());
    for r in candidates {
        let fresh_ours = ours.recents.contains(&r) && !baseline.recents.contains(&r);
        if tombstoned.contains(r.as_str()) && !fresh_ours {
            continue;
        }
        recents.push(r);
    }
    recents.truncate(MAX_RECENTS);
    out.recents = recents;
    // Fresh additions supersede their tombstones (nav's
    // drop-on-recheck): a path this process (re)opened
    // after its baseline must not stay marked removed,
    // or a later stale copy filter would be working from
    // a deletion the live list contradicts.
    tombstones.retain(|t| !(ours.recents.contains(&t.path) && !baseline.recents.contains(&t.path)));
    out.recents_tombstones = tombstones;
    // Scalars: the baseline rule.
    out.theme = pick(&baseline.theme, &disk.theme, &ours.theme);
    out.theme_id = pick(&baseline.theme_id, &disk.theme_id, &ours.theme_id);
    out.window = pick(&baseline.window, &disk.window, &ours.window);
    out.shield_on = pick(&baseline.shield_on, &disk.shield_on, &ours.shield_on);
    out.lite_on = pick(&baseline.lite_on, &disk.lite_on, &ours.lite_on);
    out.recents_hidden = pick(
        &baseline.recents_hidden,
        &disk.recents_hidden,
        &ours.recents_hidden,
    );
    out.download_connections = pick(
        &baseline.download_connections,
        &disk.download_connections,
        &ours.download_connections,
    );
    out.downloads_max_concurrent = pick(
        &baseline.downloads_max_concurrent,
        &disk.downloads_max_concurrent,
        &ours.downloads_max_concurrent,
    );
    out.downloads_speed_limit_kbps = pick(
        &baseline.downloads_speed_limit_kbps,
        &disk.downloads_speed_limit_kbps,
        &ours.downloads_speed_limit_kbps,
    );
    out.sanitized()
}

/// [`merge_state_for_save_at`] with the removal stamp
/// taken from the system clock (ms since the Unix epoch;
/// 0 if the clock is somehow before the epoch). This is
/// the signature the app has always called — the
/// timestamped form exists so the merge itself stays
/// pure and host-testable with an injected clock.
/// CALL-SITE IMPACT: none. `src/app.rs`'s one call
/// (`save_state`) keeps compiling and behaving as
/// before, except its recents removals are now stamped
/// with the wall-clock save time.
pub fn merge_state_for_save(
    baseline: &PersistState,
    disk: &PersistState,
    ours: &PersistState,
) -> PersistState {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    merge_state_for_save_at(baseline, disk, ours, now_ms)
}

/// The pre-v27 per-user Pico data directory (`%APPDATA%\Pico`
/// on Windows — the ROAMING appdata — `$HOME/.config/Pico`
/// elsewhere). Since 0.41.0 this is only a MIGRATION SOURCE
/// (the v27 fallback home), never a live location.
pub fn appdata_pico_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("Pico");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config").join("Pico");
    }
    PathBuf::from("Pico")
}

/// The legacy beside-exe data directory (`<exe dir>/data`,
/// the v27–0.40 home). 0.41.0 reads it ONLY as the migration
/// source; nothing writes there anymore.
pub fn legacy_exe_data_dir(exe_dir: &Path) -> PathBuf {
    exe_dir.join("data")
}

/// The legacy beside-exe DOWNLOADS folder candidate
/// (0.41.0 Workstream D, F-A1): `<exe dir>\Downloads`,
/// where downloads finished (and `.part` files were
/// left) under ≤0.40.3. It becomes the persisted
/// `PersistState::legacy_downloads_dir` only when it
/// actually IS a directory and differs from the new
/// default downloads folder — a folder equal to the
/// current one needs no fallback, and a missing one
/// must never be recorded (a fresh install's field
/// stays unset). The directory test is injected so the
/// decision is pure and host-testable.
pub fn legacy_downloads_candidate_with(
    exe_dir: &Path,
    current_downloads: &Path,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let candidate = exe_dir.join("Downloads");
    if candidate == current_downloads {
        return None;
    }
    if !is_dir(&candidate) {
        return None;
    }
    Some(candidate)
}

/// [`legacy_downloads_candidate_with`] against the real
/// filesystem.
pub fn legacy_downloads_candidate(exe_dir: &Path, current_downloads: &Path) -> Option<PathBuf> {
    legacy_downloads_candidate_with(exe_dir, current_downloads, |p| p.is_dir())
}

/// The Windows known folder for `folder_id`, via
/// SHGetKnownFolderPath (0.41.0). Windows-only: on every
/// other host this is `None` and the env chain decides —
/// which is also what makes the resolver host-testable (the
/// known-folder VALUE is just one more injected fact there).
#[cfg(windows)]
fn known_folder(folder_id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(folder_id, 0, std::ptr::null_mut(), &mut raw) };
    if hr < 0 || raw.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *raw.add(len) != 0 {
            len += 1;
        }
    }
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });
    unsafe {
        windows_sys::Win32::System::Com::CoTaskMemFree(raw as *const std::ffi::c_void);
    }
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

/// The FOLDERID_LocalAppData known folder (Windows only;
/// `None` elsewhere or on failure).
#[cfg(windows)]
pub fn known_local_app_data() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData)
}

/// The FOLDERID_Downloads known folder (Windows only;
/// `None` elsewhere or on failure).
#[cfg(windows)]
pub fn known_downloads_dir() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Downloads)
}

#[cfg(not(windows))]
pub fn known_local_app_data() -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
pub fn known_downloads_dir() -> Option<PathBuf> {
    None
}

/// Does a path STRING have an absolute shape, on either
/// platform's terms ? POSIX
/// (`/…`), Windows drive (`C:\…` / `C:/…`), and UNC
/// (`\\…`) forms all count. A pure string test, so the
/// resolver chain behaves identically on the test host.
fn looks_absolute(s: &str) -> bool {
    if s.starts_with('/') || s.starts_with("\\\\") {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// The extended-length (`\\?\`) form of a Windows path
/// string, when one is needed
/// Pico ships with NO embedded manifest (the gate law), so
/// the classic 260-char Win32 limit applies to plain paths
/// — and the new home's prefix is longer than the old
/// beside-exe one, so a deep profile file that fit under
/// `<exe>\data\…` can cross the limit under
/// `%LOCALAPPDATA%\Pico\…` and fail its migration copy on
/// EVERY start. Paths longer than
/// [`EXTENDED_PATH_MIN_CHARS`] are rewritten to the
/// verbatim form, which has no such limit. Returns `None`
/// for short paths, already-verbatim paths, and shapes
/// that are not Windows-absolute. Pure string work, so it
/// is unit-tested on any host.
pub fn verbatim_form(path_str: &str) -> Option<String> {
    if path_str.len() <= EXTENDED_PATH_MIN_CHARS || path_str.starts_with("\\\\?\\") {
        return None;
    }
    if let Some(rest) = path_str.strip_prefix("\\\\") {
        // UNC \\server\share\... → \\?\UNC\server\share\...
        return Some(format!("\\\\?\\UNC\\{}", rest.replace('/', "\\")));
    }
    let b = path_str.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return Some(format!("\\\\?\\{}", path_str.replace('/', "\\")));
    }
    None
}

/// Path-length threshold above which migration file
/// operations use the extended-length form (see
/// [`verbatim_form`]): comfortably below the 260-char
/// classic limit, leaving room for the child names a
/// migration joins onto the root.
pub const EXTENDED_PATH_MIN_CHARS: usize = 240;

/// The pure Pico-home resolver (0.41.0). Facts in, decision
/// out — no I/O, so the whole chain is unit-tested:
///
/// 1. The Windows known folder FOLDERID_LocalAppData (the
///    shell injects its value; `None` off Windows or on
///    failure) → `<local>\Pico`.
/// 2. The `LOCALAPPDATA` env value → `<local>\Pico`.
/// 3. The `APPDATA` (Roaming) env value, with a trailing
///    `Roaming` component swapped for `Local` (the standard
///    profile layout) → `<local>\Pico`; a Roaming value with
///    no such component is used as-is (still per-user
///    AppData, still never beside the exe).
/// 4. `HOME` → `<home>/.local/share/Pico` (the non-Windows /
///    test fallback shape).
/// 5. Nothing known → the relative `Pico` (the current
///    directory): degraded, but never beside the exe by
///    design and never a world-writable substitute.
pub fn resolve_pico_home<'a>(
    known_local: Option<&'a Path>,
    env_local: Option<&'a Path>,
    env_roaming: Option<&'a Path>,
    home: Option<&'a Path>,
) -> (PathBuf, &'static str) {
    // a candidate must be
    // non-empty AND absolute-shaped. A relative or
    // whitespace-only env value would make the home depend
    // on the process working directory (data "vanishes"
    // between launch methods); it now falls through to the
    // next candidate instead. The absoluteness test is a
    // string check so Windows-shaped values (`C:\…`, `\\…`)
    // count as absolute on every host — the resolver's
    // unit tests feed Windows paths on non-Windows hosts.
    let usable = |p: Option<&'a Path>| -> Option<&'a Path> {
        p.filter(|p| {
            let s = p.to_string_lossy();
            !s.trim().is_empty() && looks_absolute(&s)
        })
    };
    if let Some(local) = usable(known_local) {
        return (local.join("Pico"), "known folder FOLDERID_LocalAppData");
    }
    if let Some(local) = usable(env_local) {
        return (local.join("Pico"), "LOCALAPPDATA env");
    }
    if let Some(roaming) = usable(env_roaming) {
        // the Roaming→Local swap
        // compares case-insensitively — `…\AppData\roaming`
        // is the same folder as `…\AppData\Roaming`, and an
        // exact-case miss used to leave the home INSIDE the
        // Roaming tree (silently un-relocating Pico, with
        // the log still claiming "APPDATA-derived Local").
        let local = match roaming.file_name() {
            Some(name) if name.to_string_lossy().eq_ignore_ascii_case("Roaming") => roaming
                .parent()
                .map(|p| p.join("Local"))
                .unwrap_or_else(|| roaming.to_path_buf()),
            _ => roaming.to_path_buf(),
        };
        return (local.join("Pico"), "APPDATA-derived Local");
    }
    if let Some(home) = usable(home) {
        return (
            home.join(".local").join("share").join("Pico"),
            "home fallback",
        );
    }
    (PathBuf::from("Pico"), "last-resort relative Pico")
}

/// Where Pico's runtime data lives this run, and why
/// (0.41.0). Resolved ONCE by [`resolve_data_dir`] over the
/// injected facts, then cached by [`data_dir_choice`]; the
/// reason string is what the startup log prints after
/// `data: appdata …`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDirChoice {
    pub dir: PathBuf,
    pub reason: String,
}

/// The pure chooser (see [`resolve_pico_home`] for the
/// chain). Kept under the historical name: every path in
/// the app derives from this one answer.
pub fn resolve_data_dir<'a>(
    known_local: Option<&'a Path>,
    env_local: Option<&'a Path>,
    env_roaming: Option<&'a Path>,
    home: Option<&'a Path>,
) -> DataDirChoice {
    let (dir, why) = resolve_pico_home(known_local, env_local, env_roaming, home);
    DataDirChoice {
        dir,
        reason: why.to_string(),
    }
}

/// The user's Downloads folder from injected facts
/// (0.41.0): the FOLDERID_Downloads known folder when the
/// shell could read it, else `%USERPROFILE%\Downloads`.
/// Pure; the runtime wrapper is [`user_downloads_dir`].
pub fn downloads_dir_from(
    known_downloads: Option<&Path>,
    user_profile: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(d) = known_downloads.filter(|p| !p.as_os_str().is_empty()) {
        return Some(d.to_path_buf());
    }
    user_profile
        .filter(|p| !p.as_os_str().is_empty())
        .map(|home| home.join("Downloads"))
}

/// Runtime form of [`downloads_dir_from`]: known folder
/// first (Windows), then the USERPROFILE env value.
pub fn user_downloads_dir() -> Option<PathBuf> {
    let profile = std::env::var("USERPROFILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    downloads_dir_from(known_downloads_dir().as_deref(), profile.as_deref())
}

/// The process's executable directory, or the current
/// directory if even that is unknowable. 0.41.0 uses it ONLY
/// to find the legacy migration sources beside the exe.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

static DATA_DIR: std::sync::OnceLock<DataDirChoice> = std::sync::OnceLock::new();

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// The chosen data directory + reason, resolved on first use
/// and cached for the process lifetime — every path in the
/// app derives from this one answer, so the state, the log
/// and the profile can never split across two locations
/// mid-run.
pub fn data_dir_choice() -> &'static DataDirChoice {
    DATA_DIR.get_or_init(|| {
        resolve_data_dir(
            known_local_app_data().as_deref(),
            env_path("LOCALAPPDATA").as_deref(),
            env_path("APPDATA").as_deref(),
            env_path("HOME").as_deref(),
        )
    })
}
/// Pico's data directory for this run (see [`data_dir_choice`]).
pub fn pico_dir() -> PathBuf {
    data_dir_choice().dir.clone()
}

pub fn state_path() -> PathBuf {
    pico_dir().join("state.json")
}

/// The WebView2 user-data directory: `<data dir>/WebView2`.
/// This folder IS the browser profile — cookies, storage, and
/// any signed-in session live here — so its path is
/// load-bearing: derived here exactly once from the resolved
/// data dir and pinned by tests (re-pinned
/// V22-16, moved by V27-C, moved again by 0.41.0 to
/// `%LOCALAPPDATA%\Pico\WebView2` — the MIGRATION below is
/// what carries an existing profile across the move, and
/// nothing in Pico ever deletes it). (The state sanitizer above cannot
/// touch it either — it operates on the in-memory
/// `PersistState` value.)
pub fn webview_data_dir() -> PathBuf {
    pico_dir().join("WebView2")
}

/// The Roaming appdata install's WebView2 profile folder
/// (a migration SOURCE; never a context folder).
pub fn appdata_webview_dir() -> PathBuf {
    appdata_pico_dir().join("WebView2")
}

/// The migration cluster's read-only clearing helper is
/// shared with [`save_to`] below (it was one private helper
/// when both lived in this module).
pub(crate) use super::migrate::clear_readonly;
/// The legacy-home migration cluster lives in
/// [`super::migrate`]; every public name it carried is
/// re-exported here so existing `core::state::…` paths
/// (the shell, the portable-data suite) keep resolving.
pub use super::migrate::{
    classify_destination, migrate_beside_exe_webview, migrate_legacy_home, perform_migration,
    plan_migration, verify_migration_copy, DestState, LegacyMigrationOutcome, MigrationDetail,
    MigrationPlan, MigrationReport, MIGRATION_PENDING_NAME, WEBVIEW_MIGRATION_DONE_NAME,
    WEBVIEW_MIGRATION_PENDING_NAME,
};

/// Outcome of loading state, distinguishing "no file yet" from
/// "file existed but was unusable" (the latter is worth a log
/// line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Boxed (0.30): the savings book grew `PersistState` past
    /// clippy's large-variant threshold; the value is produced
    /// once at startup, so the indirection costs nothing.
    Loaded(Box<PersistState>),
    Missing,
    Corrupt(String),
}

/// Largest state file we will even read (the real thing is
/// < 4 KiB).
pub const MAX_STATE_BYTES: u64 = 1024 * 1024;

/// Move an unusable state file aside (revamp 09, G3):
/// the nav store has quarantined its corrupt file to
/// `nav.json.corrupt` at load since 0.41.1,
/// so the session's first save cannot silently overwrite
/// the only copy of the user's record; state.json never
/// got the same fix — a same-startup save (the pre-v27
/// palette migration save, a routine save, the exit save)
/// destroyed the corrupt bytes, the only record of the
/// user's settings, recents and lifetime savings book.
/// The corrupt file now moves to `state.json.corrupt` at
/// load, before any save can happen; a previous
/// quarantine is replaced (the newest corruption is the
/// interesting one). Best-effort: a failed rename leaves
/// the file where it was and changes nothing else.
fn quarantine_corrupt(path: &Path) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_string());
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

pub fn load_from_checked(path: &Path) -> LoadOutcome {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_STATE_BYTES => {
            // this was the one failure branch
            // that did not attempt temp recovery — every other
            // branch (missing, unreadable, unparseable) treats
            // a complete temp sibling as the newest intent
            // (the A5-L2/L3 rationale below), and an oversized
            // main file does not change that.
            if let Some(recovered) = recover_from_temp(path) {
                return LoadOutcome::Loaded(Box::new(recovered));
            }
            // Revamp 09 (G3): quarantine at parity with
            // nav.json — the oversized bytes are preserved
            // before any save can overwrite them.
            quarantine_corrupt(path);
            return LoadOutcome::Corrupt(format!(
                "state file implausibly large ({} bytes)",
                meta.len()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // the main file is missing but
            // a save may have died between temp-write and
            // rename. A temp sibling that parses COMPLETELY is
            // the newest intent — recover from it. A torn temp
            // never parses, so this cannot resurrect a partial
            // write.
            if let Some(recovered) = recover_from_temp(path) {
                return LoadOutcome::Loaded(Box::new(recovered));
            }
            return LoadOutcome::Missing;
        }
        Err(e) => {
            // a non-NotFound failure
            // (a sharing violation, a transient lock) gets the
            // same temp-recovery attempt — the temp may be the
            // newest complete intent while the main file is
            // merely unreadable right now.
            if let Some(recovered) = recover_from_temp(path) {
                return LoadOutcome::Loaded(Box::new(recovered));
            }
            return LoadOutcome::Corrupt(format!("unreadable: {e}"));
        }
    }
    // temps are cleaned only AFTER the main
    // file parses — through v28 the cleanup ran first, so a
    // corrupt main file destroyed its own recovery source
    // before the parse that needed it. A corrupt main now
    // falls back to the same temp recovery the missing case
    // uses: a complete temp is the newest intent either way.
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<PersistState>(&text) {
            Ok(state) => {
                // A good main file makes every temp sibling
                // stale: clean them up best-effort so they
                // cannot accumulate (or be mistaken for a
                // recovery source after a later loss).
                clean_stale_temps(path);
                LoadOutcome::Loaded(Box::new(state.sanitized()))
            }
            Err(e) => {
                // Revamp 09 (G3): quarantine the corrupt
                // main BEFORE the temp-recovery verdict —
                // exactly nav.json's order (its loader
                // quarantines in `load_main`, then promotes
                // a complete temp over the gap). Whether or
                // not a temp rescues this startup, the
                // corrupt bytes are preserved as
                // `state.json.corrupt` and no same-startup
                // save can destroy the evidence.
                quarantine_corrupt(path);
                match recover_from_temp(path) {
                    Some(recovered) => LoadOutcome::Loaded(Box::new(recovered)),
                    None => LoadOutcome::Corrupt(format!("invalid JSON: {e}")),
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match recover_from_temp(path) {
            Some(recovered) => LoadOutcome::Loaded(Box::new(recovered)),
            None => LoadOutcome::Missing,
        },
        // a non-NotFound READ failure
        // (sharing violation and friends) also attempts temp
        // recovery before declaring the state corrupt.
        Err(e) => match recover_from_temp(path) {
            Some(recovered) => LoadOutcome::Loaded(Box::new(recovered)),
            None => LoadOutcome::Corrupt(format!("unreadable: {e}")),
        },
    }
}

/// Sibling temp files of a state path (`state.json.<pid>.tmp`,
/// plus the pre-v28 fixed `state.json.tmp` spelling).
fn temp_siblings(path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let name = name.to_string_lossy();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let en = entry.file_name();
            let en = en.to_string_lossy();
            if en.starts_with(name.as_ref()) && en.ends_with(".tmp") {
                out.push(entry.path());
            }
        }
    }
    out
}

pub(crate) fn recover_from_temp(path: &Path) -> Option<PersistState> {
    // newest first. Through v28 the first
    // parseable temp in read_dir order won — with temps from
    // several crashed runs that could resurrect the OLDEST
    // intent (stale recents, a dead theme) over the newest.
    let mut temps = temp_siblings(path);
    temps.sort_by_key(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    for tmp in temps.into_iter().rev() {
        // check the temp's metadata
        // length against MAX_STATE_BYTES BEFORE reading it —
        // the main path has always gated on metadata; the
        // recovery path read the whole file into memory first
        // and only then compared lengths, so an oversized temp
        // cost exactly the allocation the cap exists to stop.
        match std::fs::metadata(&tmp) {
            Ok(meta) if meta.len() > MAX_STATE_BYTES => continue,
            Ok(_) => {}
            Err(_) => continue,
        }
        if let Ok(text) = std::fs::read_to_string(&tmp) {
            if let Ok(state) = serde_json::from_str::<PersistState>(&text) {
                return Some(state.sanitized());
            }
        }
    }
    None
}

fn clean_stale_temps(path: &Path) {
    for tmp in temp_siblings(path) {
        // never delete a FRESH temp. Temp
        // names are per-process, and Pico has no
        // single-instance guard: a second live instance's
        // in-flight save temp (written, not yet renamed) is
        // indistinguishable from a crash leftover by name —
        // but not by age. A save completes in milliseconds;
        // anything under a minute old is treated as live and
        // left alone. Crash leftovers age past the guard and
        // are reaped on a later start.
        let fresh = std::fs::metadata(&tmp)
            .and_then(|m| m.modified())
            .map(|t| {
                t.elapsed()
                    .map(|age| age < std::time::Duration::from_secs(60))
                    .unwrap_or(true)
            })
            .unwrap_or(false);
        if !fresh {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

/// Write state as JSON (via a temp file + rename, so a crash
/// mid-write cannot corrupt the previous state).
///
/// the temp name is per-process
/// (`state.json.<pid>.tmp`) — the old fixed name was shared by
/// every Pico process, and with no single-instance guard two
/// first-run instances could tear each other's writes — and
/// the temp is fsynced before the rename, so the rename never
/// publishes bytes the disk has not taken.
pub fn save_to(path: &Path, state: &PersistState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_string());
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    // `save_to` was the one writer the 0.34.1
    // retry-poisoning fix missed — on Windows the rename
    // fails with access denied when the destination is
    // read-only, and this writer runs at every state change,
    // so one read-only state.json (e.g. born that way from a
    // migration copy) would fail every save until a human
    // cleared the attribute by hand.
    clear_readonly(path);
    // Revamp 09 (G1+G2): the replace is durable
    // (MOVEFILE_WRITE_THROUGH on Windows) and retried
    // against the AV-scanner race, via the shared helper
    // every writer now uses. On failure the complete temp
    // is left in place (this writer never removed it) —
    // the loader promotes it as the newest intent.
    crate::core::persist::durable_replace(&tmp, path)
}

pub fn save(state: &PersistState) -> std::io::Result<()> {
    save_to(&state_path(), state)
}

/// Add a path to the front of the recents list (deduped,
/// capped). Unsafe path strings (UNC/device namespaces,
/// control characters, absurd lengths) are refused rather
/// than persisted.
pub fn push_recent(state: &mut PersistState, path: &str) {
    if path.len() > 4096
        || path.chars().any(|c: char| c.is_control())
        || !crate::core::addr::is_safe_local_path(Path::new(path))
    {
        return;
    }
    state.recents.retain(|r| r != path);
    state.recents.insert(0, path.to_string());
    state.recents.truncate(MAX_RECENTS);
    // A (re)open supersedes a recorded removal of the
    // same path (ROUND 3 ST-1, mirroring nav's
    // drop_tombstone on a fresh action): the tombstone
    // was necessarily recorded before this open — it is
    // either this process's own earlier removal or one
    // loaded from disk — so it no longer describes the
    // user's intent for this path.
    state.recents_tombstones.retain(|t| t.path != path);
}

// ---------------------------------------------------------------------------
// recovery + copy-depth pins.
// (The broader state suite lives in tests/history_state.rs;
// these live inline because they pin this file's recovery
// internals.)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod audit_031_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pico-031-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
        dir
    }

    const VALID: &str = r#"{"version":3,"theme":"dark","recents":[]}"#;

    #[test]
    fn temp_recovery_attempted_on_non_notfound_read_failure() {
        // A directory standing at the state path makes the
        // main READ fail with a non-NotFound error (IsADirectory
        // on unix, AccessDenied on Windows) while metadata
        // succeeds — the exact A5-L3 shape. A complete temp
        // sibling must still be recovered.
        let dir = scratch("nonnotfound");
        let path = dir.join("state.json");
        std::fs::create_dir_all(&path).unwrap_or_else(|e| panic!("mkdir state: {e}"));
        std::fs::write(dir.join("state.json.4242.tmp"), VALID)
            .unwrap_or_else(|e| panic!("write temp: {e}"));
        match load_from_checked(&path) {
            LoadOutcome::Loaded(s) => assert_eq!(s.theme, "dark"),
            other => panic!("expected temp recovery, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revamp_corrupt_state_is_quarantined_before_any_save() {
        // Revamp 09 (G3), parity with nav.json: a corrupt
        // main file moves to `state.json.corrupt` at load,
        // so a same-startup save writes a FRESH state.json
        // and can never destroy the corrupt bytes — the
        // only record of the user's settings and savings
        // book.
        let dir = scratch("quarantine");
        let path = dir.join("state.json");
        std::fs::write(&path, "{not json at all").unwrap();
        match load_from_checked(&path) {
            LoadOutcome::Corrupt(why) => assert!(why.contains("invalid JSON")),
            other => panic!("expected Corrupt, got {other:?}"),
        }
        assert!(!path.exists(), "the corrupt main moved aside at load");
        assert_eq!(
            std::fs::read_to_string(dir.join("state.json.corrupt")).unwrap(),
            "{not json at all",
            "the corrupt bytes are preserved verbatim"
        );
        // The same-startup save now lands on a fresh path
        // and the evidence survives it.
        save_to(&path, &PersistState::default()).unwrap();
        assert!(path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("state.json.corrupt")).unwrap(),
            "{not json at all"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revamp_corrupt_state_with_a_complete_temp_quarantines_and_recovers() {
        // The nav loader's order: quarantine the corrupt
        // main, then promote the complete temp over the
        // gap — the recovery still wins the startup.
        let dir = scratch("quarantine-temp");
        let path = dir.join("state.json");
        std::fs::write(&path, "{torn").unwrap();
        std::fs::write(dir.join("state.json.4242.tmp"), VALID).unwrap();
        match load_from_checked(&path) {
            LoadOutcome::Loaded(s) => assert_eq!(s.theme, "dark"),
            other => panic!("expected temp recovery, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("state.json.corrupt")).unwrap(),
            "{torn",
            "the corrupt main was quarantined even though a temp rescued the load"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_temp_is_not_recovered() {
        // A5-L2: the temp's metadata length is gated BEFORE
        // the read — a temp padded past MAX_STATE_BYTES (with
        // JSON that would otherwise parse: valid value +
        // trailing whitespace) is never recovered.
        let dir = scratch("oversized");
        let path = dir.join("state.json");
        let mut big = VALID.to_string();
        big.push_str(&" ".repeat((MAX_STATE_BYTES as usize) + 16));
        std::fs::write(dir.join("state.json.4242.tmp"), big)
            .unwrap_or_else(|e| panic!("write temp: {e}"));
        assert_eq!(load_from_checked(&path), LoadOutcome::Missing);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// REMASTER 04-F1 / 04-F7: the two-process state merge and
// the read-only destination classification.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod remaster_merge_tests {
    use super::*;

    fn base() -> PersistState {
        PersistState::default()
    }

    // CHANGED in ROUND 3 (ST-3/ST-6): this test was
    // `merge_counters_never_decrease` and pinned the old
    // MAX merge (900 won over 120). The delta merge
    // replaces it: from a zero baseline both sides'
    // increments SUM. The no-rewind property now lives in
    // `merge_stats_no_rewind_without_a_reset` below, in
    // its new form: no rewind unless a side reset.
    #[test]
    fn merge_counters_delta_sums_both_sides_from_zero_baseline() {
        let baseline = base();
        let mut disk = base();
        disk.stats.shield.blocked = 900;
        disk.stats.shield.est_bytes = 5_000;
        disk.stats.lite.pruned_events = 7;
        disk.stats.ledger[0].byte_samples = 40;
        disk.stats.ledger[0].total_bytes = 4_000;
        disk.blocked_total = 900;
        let mut ours = base();
        ours.stats.shield.blocked = 120;
        ours.stats.shield.est_bytes = 9_999;
        ours.stats.ledger[0].byte_samples = 10;
        ours.blocked_total = 120;
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(
            merged.stats.shield.blocked, 1_020,
            "delta from a zero baseline: 900 + 120 sum"
        );
        assert_eq!(merged.stats.shield.est_bytes, 14_999, "5_000 + 9_999 sum");
        assert_eq!(merged.stats.lite.pruned_events, 7);
        assert_eq!(merged.stats.ledger[0].byte_samples, 50, "40 + 10 sum");
        assert_eq!(merged.stats.ledger[0].total_bytes, 4_000);
        assert_eq!(merged.blocked_total, 1_020, "the mirror delta-merges too");
    }

    #[test]
    fn merge_legacy_dir_survives_a_predating_saver() {
        let baseline = base();
        let mut disk = base();
        disk.legacy_downloads_dir = Some("C:\\PicoOld\\Downloads".to_string());
        let ours = base(); // snapshot predates the field being set
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(
            merged.legacy_downloads_dir.as_deref(),
            Some("C:\\PicoOld\\Downloads"),
            "set-once: disk's value survives"
        );
        // And ours fills the field when disk never set it.
        let mut ours2 = base();
        ours2.legacy_downloads_dir = Some("C:\\PicoOld\\Downloads".to_string());
        let merged2 = merge_state_for_save(&baseline, &base(), &ours2);
        assert_eq!(
            merged2.legacy_downloads_dir.as_deref(),
            Some("C:\\PicoOld\\Downloads")
        );
    }

    #[test]
    fn merge_recents_union_ours_first_capped() {
        let baseline = base();
        let mut disk = base();
        disk.recents = vec![
            "/tmp/disk-new".to_string(),
            "/tmp/shared".to_string(),
            "/tmp/disk-old".to_string(),
        ];
        let mut ours = base();
        ours.recents = vec!["/tmp/ours-new".to_string(), "/tmp/shared".to_string()];
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(
            merged.recents,
            vec![
                "/tmp/ours-new".to_string(),
                "/tmp/shared".to_string(),
                "/tmp/disk-new".to_string(),
                "/tmp/disk-old".to_string(),
            ],
            "union, deduped, ours' newest first"
        );
    }

    #[test]
    fn merge_theme_changed_only_on_disk_survives() {
        let baseline = base(); // theme "light"
        let mut disk = base();
        disk.theme = "dark".to_string();
        let ours = base(); // we never touched the theme
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(merged.theme, "dark", "the other process's change is kept");
    }

    #[test]
    fn merge_theme_we_changed_wins() {
        let baseline = base();
        let mut disk = base();
        disk.theme = "dark".to_string();
        let mut ours = base();
        ours.theme = "dark".to_string();
        // Both changed to the same value — trivially ours.
        assert_eq!(merge_state_for_save(&baseline, &disk, &ours).theme, "dark");
        // We changed it, disk did not: ours wins.
        let disk2 = base();
        assert_eq!(
            merge_state_for_save(&baseline, &disk2, &ours).theme,
            "dark",
            "our change is not rewound by an unchanged disk"
        );
        // Palette follows the same baseline rule.
        let mut disk3 = base();
        disk3.theme_id = "royal".to_string();
        let ours3 = base();
        assert_eq!(
            merge_state_for_save(&baseline, &disk3, &ours3).theme_id,
            "royal",
            "a palette changed only on disk survives our save"
        );
    }

    // -----------------------------------------------------------------
    // ROUND 3 ST-1: recents tombstone discipline.
    // -----------------------------------------------------------------

    const NOW: u64 = 1_700_000_000_000;

    fn with_recents(paths: &[&str]) -> PersistState {
        let mut s = base();
        s.recents = paths.iter().map(|p| p.to_string()).collect();
        s
    }

    #[test]
    fn merge_recents_clear_persists() {
        // F2's exact shape: disk still lists L, the user
        // cleared (ours = []), the removal save itself must
        // write [] — and a second save must keep it [].
        let baseline = with_recents(&["/tmp/a", "/tmp/b"]);
        let disk = baseline.clone();
        let ours = with_recents(&[]);
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert!(merged.recents.is_empty(), "the clear reaches disk");
        assert_eq!(
            merged.recents_tombstones.len(),
            2,
            "both removals ride tombstones"
        );
        assert!(merged
            .recents_tombstones
            .iter()
            .all(|t| t.removed_at_ms == NOW));
        // The merged value becomes the new baseline/disk;
        // the next save of the unchanged state stays empty.
        let again = merge_state_for_save_at(&merged, &merged, &merged, NOW + 1);
        assert!(again.recents.is_empty(), "the clear stays cleared");
    }

    #[test]
    fn merge_recents_single_removal_persists() {
        let baseline = with_recents(&["/tmp/a", "/tmp/b", "/tmp/c"]);
        let disk = baseline.clone();
        let ours = with_recents(&["/tmp/a", "/tmp/c"]);
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(merged.recents, vec!["/tmp/a", "/tmp/c"]);
        assert_eq!(merged.recents_tombstones.len(), 1);
        assert_eq!(merged.recents_tombstones[0].path, "/tmp/b");
        assert_eq!(merged.recents_tombstones[0].removed_at_ms, NOW);
    }

    #[test]
    fn merge_recents_peer_addition_survives_our_save() {
        // We changed nothing; the peer added /tmp/peer
        // after our baseline. It is a disk entry outside
        // the baseline, so it joins after ours.
        let baseline = with_recents(&["/tmp/a"]);
        let disk = with_recents(&["/tmp/peer", "/tmp/a"]);
        let ours = baseline.clone();
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(merged.recents, vec!["/tmp/a", "/tmp/peer"]);
        assert!(merged.recents_tombstones.is_empty());
    }

    #[test]
    fn merge_recents_peer_tombstone_filters_our_stale_copy() {
        // Process A removed /tmp/x and saved: disk has the
        // tombstone and no /tmp/x. We are stale process B:
        // /tmp/x is in our baseline AND still in our list.
        // The tombstone must filter our carried copy.
        let baseline = with_recents(&["/tmp/x", "/tmp/a"]);
        let mut disk = with_recents(&["/tmp/a"]);
        disk.recents_tombstones = vec![RecentsTombstone {
            path: "/tmp/x".to_string(),
            removed_at_ms: NOW - 1_000,
        }];
        let ours = baseline.clone();
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(merged.recents, vec!["/tmp/a"], "the stale copy is filtered");
        assert_eq!(
            merged.recents_tombstones.len(),
            1,
            "the peer's tombstone is carried forward"
        );
        assert_eq!(merged.recents_tombstones[0].removed_at_ms, NOW - 1_000);
    }

    #[test]
    fn merge_recents_reopened_after_removal_survives() {
        // The removing process later re-opens the path:
        // its baseline (the post-removal merged state) has
        // the tombstone and no entry; the re-open is a
        // fresh addition (in ours, not in baseline) and
        // push_recent has already dropped the tombstone
        // from ours. It must survive the disk copy's
        // still-persisted tombstone, and clear it.
        let mut baseline = with_recents(&["/tmp/a"]);
        baseline.recents_tombstones = vec![RecentsTombstone {
            path: "/tmp/x".to_string(),
            removed_at_ms: NOW - 1_000,
        }];
        let disk = baseline.clone();
        let mut ours = with_recents(&["/tmp/a"]);
        push_recent(&mut ours, "/tmp/x");
        assert_eq!(ours.recents[0], "/tmp/x");
        assert!(
            ours.recents_tombstones.is_empty(),
            "push_recent drops the superseded tombstone"
        );
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(
            merged.recents,
            vec!["/tmp/x", "/tmp/a"],
            "the re-opened entry survives"
        );
        assert!(
            merged.recents_tombstones.is_empty(),
            "the fresh addition clears the merged tombstone"
        );
    }

    // -----------------------------------------------------------------
    // ROUND 3 ST-3/ST-6: stats delta merge.
    // -----------------------------------------------------------------

    #[test]
    fn merge_stats_reset_persists() {
        // F3's exact shape: the book stood at the baseline
        // values on disk too; Reset Stats zeroed ours.
        // The delta merge must write the zero book.
        let mut baseline = base();
        baseline.stats.shield.blocked = 500;
        baseline.stats.shield.est_bytes = 8_000;
        baseline.stats.lite.pruned_events = 3;
        baseline.stats.ledger[0].total_bytes = 2_000;
        baseline.blocked_total = 500;
        let disk = baseline.clone();
        let ours = base(); // the zeroed book after Reset Stats
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(merged.stats.shield.blocked, 0, "the reset reaches disk");
        assert_eq!(merged.stats.shield.est_bytes, 0);
        assert_eq!(merged.stats.lite.pruned_events, 0);
        assert_eq!(merged.stats.ledger[0].total_bytes, 0);
        assert_eq!(merged.blocked_total, 0, "the mirror resets too");
    }

    #[test]
    fn merge_stats_concurrent_increments_sum() {
        // F4: base 100; A reached 150, B (the disk side)
        // reached 130. The increments sum: 100 + 50 + 30.
        let mut baseline = base();
        baseline.stats.shield.blocked = 100;
        baseline.blocked_total = 100;
        let mut disk = baseline.clone();
        disk.stats.shield.blocked = 130;
        disk.blocked_total = 130;
        let mut ours = baseline.clone();
        ours.stats.shield.blocked = 150;
        ours.blocked_total = 150;
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(merged.stats.shield.blocked, 180, "increments sum, not max");
        assert_eq!(merged.blocked_total, 180);
    }

    #[test]
    fn merge_stats_no_rewind_without_a_reset() {
        // Neither side reset: ours merely lagged (it saw
        // fewer events than the peer wrote). The delta is
        // baseline + 0 + (disk − baseline) = disk: the
        // counter does not rewind.
        let mut baseline = base();
        baseline.stats.shield.blocked = 100;
        baseline.blocked_total = 100;
        let mut disk = baseline.clone();
        disk.stats.shield.blocked = 160;
        disk.blocked_total = 160;
        let ours = baseline.clone(); // unchanged, NOT a reset
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(
            merged.stats.shield.blocked, 160,
            "no rewind without a reset"
        );
        assert_eq!(merged.blocked_total, 160);
        // Saturating floor: a reset on BOTH sides against
        // a nonzero baseline clamps at 0, never negative.
        let zero = base();
        let merged2 = merge_state_for_save(&baseline, &zero, &zero);
        assert_eq!(merged2.stats.shield.blocked, 0, "double reset clamps at 0");
    }
}
