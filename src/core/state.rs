//! Persisted app state: theme + recent files + window geometry
//! + the Shield's flag and lifetime counter.
//!
//! NOTHING is written beside the exe ever again: no `data\`, no
//! log, no `Downloads` folder. The home is resolved ONCE by
//! [`resolve_data_dir`] over injected facts (the Windows
//! known-folder value for FOLDERID_LocalAppData first, then the
//! `LOCALAPPDATA` environment variable, then an APPDATA-derived
//! Local path, then a home-based path) and cached; the pure
//! resolver is host-tested with the values injected, exactly
//! like the patterns before it. See [`migrate_legacy_home`].
//! Downloaded FILES are not state: they land in the user's
//! Windows Downloads folder
//! (`core::download::resolve_downloads_dir`).
//!
//! Unknown *newer* versions are also loaded best-effort (serde
//! ignores unknown fields) because every field is independently
//! sanitized before use. A corrupt file never breaks startup:
//! [`load_from_checked`] reports the failure so the app can log
//! it, and the caller proceeds with defaults — the file itself
//! is left on disk untouched for inspection.
//!
//! Its serde default is `false` — Lite is opt-in, so files from
//! every earlier version load with it off.
//!
//! Unknown non-empty ids sanitize to the default.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MAX_RECENTS: usize = 10;
pub const SCHEMA_VERSION: u32 = 3;

pub const MAX_RECENTS_TOMBSTONES: usize = 256;

/// One recents deletion tombstone. `path` stores the
/// SHA-256 hex digest of the removed path, never the
/// path itself: a tombstone outlives the entry it
/// deletes, and the merge only compares paths for
/// equality, which the digest preserves. A legacy
/// plaintext path (written before tombstones hashed)
/// hashes during sanitization, so an old file migrates
/// on load and its removals keep suppressing their
/// entries.
///
/// Tombstones are what make a recents removal survive
/// [`merge_state_for_save`]: the merge has a union component,
/// so without them a second process holding the pre-removal
/// snapshot resurrects every removed/cleared entry on its next
/// save — the exact failure the nav store's `Tombstone` exists
/// to prevent (see `navstore.rs`). Recents entries themselves
/// are plain path strings and carry NO timestamp, so the
/// tombstone cannot be compared against an entry's own time the
/// way nav compares `added_at`/`last_visited`; the merge
/// instead uses baseline membership to decide which copies a
/// tombstone may filter (documented on
/// [`merge_state_for_save_at`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentsTombstone {
    pub path: String,
    pub removed_at_ms: u64,
}

/// The stored form of a recents-tombstone path: the
/// SHA-256 hex digest of the path string.
fn recents_tombstone_hash(path: &str) -> String {
    crate::core::sha256::sha256_hex(path.as_bytes())
}

/// Is this stored tombstone path already a digest (64
/// lowercase hex chars)? A real path a recents entry
/// carries — a drive path, a home-relative path — never
/// has that shape in practice, and a bare 64-hex name
/// hashes to a different digest than itself, so the
/// shape alone tells a current tombstone from a legacy
/// plaintext one.
fn is_recents_tombstone_hash(stored: &str) -> bool {
    stored.len() == 64
        && stored
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Normalize one stored tombstone path to its digest:
/// a current digest passes through, a legacy plaintext
/// path hashes in place.
fn normalized_recents_tombstone_path(stored: &str) -> String {
    if is_recents_tombstone_hash(stored) {
        stored.to_string()
    } else {
        recents_tombstone_hash(stored)
    }
}

/// Normalize a recents-tombstone list in place,
/// mirroring nav's `prune_tombstones`: legacy
/// plaintext paths hash, dedupe by path keeping the
/// max `removed_at_ms`, sort by (`removed_at_ms`,
/// path) so two runs agree, and cap at
/// [`MAX_RECENTS_TOMBSTONES`] pruning the oldest. The
/// work is bounded before it starts: a list longer
/// than a sane multiple of the cap truncates to its
/// last entries first (a well-formed list sorts
/// ascending, so the tail is the newest removals —
/// the ones the cap keeps anyway), and dedupe runs
/// through a hash map, so a crafted file cannot hang
/// startup in a quadratic scan. For any list within
/// the bound the output is exact: same dedupe, same
/// order, same cap.
fn prune_recents_tombstones(tombstones: &mut Vec<RecentsTombstone>) {
    const PRUNE_INPUT_CAP: usize = MAX_RECENTS_TOMBSTONES * 8;
    if tombstones.len() > PRUNE_INPUT_CAP {
        let excess = tombstones.len() - PRUNE_INPUT_CAP;
        tombstones.drain(..excess);
    }
    let mut by_path: std::collections::HashMap<String, u64> =
        std::collections::HashMap::with_capacity(tombstones.len());
    for t in tombstones.drain(..) {
        let path = normalized_recents_tombstone_path(&t.path);
        let slot = by_path.entry(path).or_insert(t.removed_at_ms);
        *slot = (*slot).max(t.removed_at_ms);
    }
    let mut deduped: Vec<RecentsTombstone> = by_path
        .into_iter()
        .map(|(path, removed_at_ms)| RecentsTombstone {
            path,
            removed_at_ms,
        })
        .collect();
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
        // The coordinate check runs in i64.
        self.w >= MIN_WINDOW_W
            && self.h >= MIN_WINDOW_H
            && self.w <= MAX_SIZE
            && self.h <= MAX_SIZE
            && i64::from(self.x).abs() <= i64::from(MAX_COORD)
            && i64::from(self.y).abs() <= i64::from(MAX_COORD)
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
    /// Schema version of this value.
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
    #[serde(default)]
    pub recents_tombstones: Vec<RecentsTombstone>,
    /// Last window geometry, when known.
    #[serde(default)]
    pub window: Option<WindowRect>,
    /// Defaults ON for files written before the Shield existed,
    /// matching the feature's shipped default.
    #[serde(default = "default_true")]
    pub shield_on: bool,
    /// A count, not a history: no hosts or URLs are ever
    /// persisted.
    #[serde(default)]
    pub blocked_total: u64,
    #[serde(default)]
    pub recents_hidden: bool,
    /// Lite Mode: block images/fonts/media on public pages.
    #[serde(default)]
    pub lite_on: bool,
    /// The light/dark MODE stays in `theme`.
    #[serde(default)]
    pub theme_id: String,
    /// Set by `sanitized()` when it had to replace an unknown
    /// non-empty palette id with the default.
    #[serde(skip)]
    pub theme_id_replaced: bool,
    /// The savings book's LIFETIME half: per-engine blocked
    /// counts, estimated bytes/time credited, the Shield's
    /// exact pruned-payload figures, and the
    /// response-size/duration calibration ledger those
    /// estimates are computed from. Counts and totals only — no
    /// hosts, no URLs, ever (the `blocked_total` rule).
    #[serde(default)]
    pub stats: crate::core::stats::Savings,
    /// The download manager's global default connection count:
    /// the count every newly added task starts with.
    #[serde(default = "default_download_connections")]
    pub download_connections: u32,
    /// How many downloads may run at once: the manager's
    /// concurrency cap, user-settable from the downloads page.
    #[serde(default = "default_downloads_max_concurrent")]
    pub downloads_max_concurrent: u32,
    /// The global download speed limit in KiB/s; 0 = off.
    #[serde(default)]
    pub downloads_speed_limit_kbps: u64,
    /// Task file resolution
    /// (`core::download::resolve_task_file`) falls back to it
    /// when a task's file is not in the current downloads
    /// folder — the files themselves are never moved or copied
    /// and task records are never rewritten.
    #[serde(default)]
    pub legacy_downloads_dir: Option<String>,
    /// Per-origin zoom: (origin, permille) — 1000 = 100%.
    /// Integer permille keeps the state Eq and the file
    /// stable; 1000 entries are never stored.
    #[serde(default)]
    pub zoom_by_origin: Vec<(String, u32)>,
    /// Origins where the user turned the Shield off.
    #[serde(default)]
    pub shield_exempt_origins: Vec<String>,
    /// Origins where the user turned Lite off.
    #[serde(default)]
    pub lite_exempt_origins: Vec<String>,
    /// Remembered permission answers: (origin, kind,
    /// allowed). Kinds are the closed label set
    /// (microphone/camera/location/notifications/clipboard).
    #[serde(default)]
    pub permission_answers: Vec<(String, String, bool)>,
    /// Auto-update: check for a newer release in the
    /// background. Defaults ON for files written before
    /// auto-update existed, matching the shipped default;
    /// a check never installs anything — installing is
    /// always the user's click.
    #[serde(default = "default_true")]
    pub update_auto_check: bool,
    /// The release version the user dismissed (or that was
    /// rolled back and blocked): that version is not
    /// offered again. Empty = nothing dismissed. A bare
    /// version string, never a URL.
    #[serde(default)]
    pub update_dismissed_version: String,
    /// When the last update check ran (ms since the Unix
    /// epoch; 0 = never), so checks keep their schedule
    /// across restarts instead of firing on every launch.
    #[serde(default)]
    pub update_last_check_ms: u64,
}

fn default_theme() -> String {
    "light".to_string()
}

/// The download manager's default connection count —
/// `core::download::DEFAULT_CONNECTIONS`, as a literal so this
/// module does not depend on the download module.
fn default_download_connections() -> u32 {
    8
}

/// The downloads concurrency default.
fn default_downloads_max_concurrent() -> u32 {
    3
}

/// The closed set of permission labels Pico prompts for.
/// Persisted answers naming anything else are dropped on
/// load ([`PersistState::sanitized`]).
pub const PERMISSION_LABELS: [&str; 6] = [
    "microphone",
    "camera",
    "location",
    "notifications",
    "clipboard",
    "downloads",
];

/// What to do with one permission request from a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny,
    Prompt(&'static str),
}

/// The label for a WebView2 permission kind, or `None`
/// for kinds Pico never grants.
pub fn permission_label(kind: i32) -> Option<&'static str> {
    // COREWEBVIEW2_PERMISSION_KIND values (vendored bindings).
    match kind {
        1 => Some("microphone"),
        2 => Some("camera"),
        3 => Some("location"),
        4 => Some("notifications"),
        6 => Some("clipboard"),
        7 => Some("downloads"),
        _ => None,
    }
}

/// Decide one permission request. `remembered` is the
/// user's stored answer for this origin + kind, if any.
///
/// Clipboard-read (kind 6) is permission to read the
/// system clipboard WITHOUT a user gesture — the opposite
/// of a paste the user performs — so it asks first like
/// the other sensitive kinds, remembered per origin. It
/// is the one kind that still prompts with no origin (a
/// local file page): that answer can only be remembered
/// for the session, since there is no origin to persist
/// it under. Multiple automatic downloads (kind 7) ask
/// too: one click must not silently become a folder of
/// files, but a site the user trusts can be remembered.
/// Unknown kinds and origin-less requests for every
/// other kind are denied.
pub fn permission_decision(
    kind: i32,
    origin: &str,
    remembered: Option<bool>,
) -> PermissionDecision {
    let Some(label) = permission_label(kind) else {
        return PermissionDecision::Deny;
    };
    if origin.is_empty() && label != "clipboard" {
        return PermissionDecision::Deny;
    }
    match remembered {
        Some(true) => PermissionDecision::Allow,
        Some(false) => PermissionDecision::Deny,
        None => PermissionDecision::Prompt(label),
    }
}

fn default_true() -> bool {
    true
}

impl Default for PersistState {
    fn default() -> Self {
        Self {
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
            zoom_by_origin: Vec::new(),
            shield_exempt_origins: Vec::new(),
            lite_exempt_origins: Vec::new(),
            permission_answers: Vec::new(),
            update_auto_check: true,
            update_dismissed_version: String::new(),
            update_last_check_ms: 0,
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
        if self.theme != "light" && self.theme != "dark" && self.theme != "system" {
            self.theme = "light".to_string();
        }
        // Per-site settings: origins must be plain
        // http/https origins, lists capped and deduped.
        //
        // The slash check runs on the text AFTER the scheme
        // prefix, and the two prefixes are different lengths
        // (`http://` = 7 bytes, `https://` = 8). Slicing at a
        // single fixed offset panicked on the shorter scheme
        // (`"http://"` has no byte 8) and split a multi-byte
        // character on `"http://é"` — a hand-edited or corrupt
        // state file could abort the process at startup (the
        // release profile is `panic = "abort"`). Strip the
        // prefix instead of indexing past it.
        fn sane_origin(o: &str) -> bool {
            let after_scheme = o
                .strip_prefix("http://")
                .or_else(|| o.strip_prefix("https://"));
            let Some(after_scheme) = after_scheme else {
                return false;
            };
            o.len() <= 512
                && !o.chars().any(|c| c.is_control() || c.is_whitespace())
                && !after_scheme.contains('/')
        }
        // Re-key a stored origin onto the canonical spelling
        // (`core::addr::origin_key`): default ports drop, the
        // host lowercases. A 0.43/0.44 state file may hold
        // `https://example.com:443` beside `https://example.com`
        // — before this, those were two keys and a per-site
        // setting could silently not apply. Normalizing on load
        // folds them into one entry (the first wins) so existing
        // data keeps working after the key change.
        fn canonical_origin(o: &str) -> Option<String> {
            if !sane_origin(o) {
                return None;
            }
            crate::core::addr::origin_key(o)
        }
        let mut seen_zoom = std::collections::HashSet::new();
        self.zoom_by_origin = self
            .zoom_by_origin
            .into_iter()
            .filter_map(|(o, permille)| {
                let o = canonical_origin(&o)?;
                ((250..=5000).contains(&permille)
                    && permille != 1000
                    && seen_zoom.insert(o.clone()))
                .then_some((o, permille))
            })
            .collect();
        self.zoom_by_origin.truncate(512);
        for list in [
            &mut self.shield_exempt_origins,
            &mut self.lite_exempt_origins,
        ] {
            let mut seen = std::collections::HashSet::new();
            *list = list
                .iter()
                .filter_map(|o| canonical_origin(o))
                .filter(|o| seen.insert(o.clone()))
                .collect();
            list.truncate(512);
        }
        let mut seen_perm = std::collections::HashSet::new();
        self.permission_answers = self
            .permission_answers
            .into_iter()
            .filter_map(|(o, kind, allow)| {
                let o = canonical_origin(&o)?;
                (PERMISSION_LABELS.contains(&kind.as_str())
                    && seen_perm.insert((o.clone(), kind.clone())))
                .then_some((o, kind, allow))
            })
            .collect();
        self.permission_answers.truncate(512);
        // Palette: the empty migration sentinel passes
        // through untouched (the app resolves it, so it can log
        // the migration); an unknown non-empty id falls back to
        // the default palette rather than an unstyled shell.
        if !self.theme_id.is_empty() && !crate::core::themes::is_known_palette(&self.theme_id) {
            self.theme_id = crate::core::themes::DEFAULT_PALETTE_ID.to_string();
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
        // Recents are NOT filtered against tombstones here —
        // which copies a tombstone may kill is a merge-time
        // question that needs the baseline (see
        // merge_state_for_save_at).
        // A digest-shaped tombstone is current and
        // stays; a legacy plaintext path must pass the
        // same safety gate a recents entry passes, and
        // the prune below hashes it — the plaintext
        // never survives sanitization.
        self.recents_tombstones.retain(|t| {
            is_recents_tombstone_hash(&t.path)
                || (t.path.len() <= 4096
                    && !t.path.chars().any(|c: char| c.is_control())
                    && crate::core::addr::is_safe_local_path(std::path::Path::new(&t.path)))
        });
        prune_recents_tombstones(&mut self.recents_tombstones);
        self.window = self.window.and_then(WindowRect::validated);
        // The savings book: totals are capped at what
        // their own sample counts can support, engine figures
        // at the plausibility ceiling — see core::stats.
        self.stats = self.stats.sanitized();
        // Download connections: clamp into the core
        // range — 0 is the "unset" shape and becomes the
        // default 8; anything above the 32 ceiling clamps
        // down to it (core::download::MIN/MAX_CONNECTIONS).
        self.download_connections = match self.download_connections {
            0 => default_download_connections(),
            n if n > 32 => 32,
            n => n,
        };
        // Downloads settings: 0 is the "unset" shape
        // for the concurrency cap and becomes the default 3;
        // anything else clamps into 1..=5. The speed limit
        // is 0 = off, capped at 1_000_000 KiB/s.
        self.downloads_max_concurrent = match self.downloads_max_concurrent {
            0 => default_downloads_max_concurrent(),
            n => n.clamp(1, 5),
        };
        self.downloads_speed_limit_kbps = self.downloads_speed_limit_kbps.min(1_000_000);
        self.legacy_downloads_dir = self.legacy_downloads_dir.take().filter(|dir| {
            !dir.is_empty()
                && dir.len() <= 4096
                && !dir.chars().any(|c: char| c.is_control())
                && crate::core::addr::is_safe_local_path(std::path::Path::new(dir))
        });
        // The dismissed update version is a bare version
        // string; anything longer than a version could
        // ever be (or carrying whitespace/control, which
        // no version does) is corrupt and clears rather
        // than suppressing a real release forever.
        if self.update_dismissed_version.chars().count() > 64
            || self
                .update_dismissed_version
                .chars()
                .any(|c: char| c.is_control() || c.is_whitespace())
        {
            self.update_dismissed_version.clear();
        }
        self
    }
}

/// Merge two diverged copies of the state for a save:
/// the nav store has merged on save, but state.json was
/// whole-file last-writer-wins — with Move to New Window
/// spawning a second process by design, the later saver
/// rewound the earlier process's whole session (theme,
/// recents, and the lifetime stats book going
/// BACKWARDS). The merge is field-shaped, because the
/// fields have different natures:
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
    fn delta(baseline: u64, disk: u64, ours: u64) -> u64 {
        let merged = i128::from(baseline)
            + (i128::from(ours) - i128::from(baseline))
            + (i128::from(disk) - i128::from(baseline));
        merged.clamp(0, i128::from(u64::MAX)) as u64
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
    out.legacy_downloads_dir = disk
        .legacy_downloads_dir
        .clone()
        .or_else(|| ours.legacy_downloads_dir.clone());
    // Merged tombstones first: union of both sides, then a
    // fresh stamp for every removal this save performs
    // (baseline entries ours dropped).
    let mut tombstones = ours.recents_tombstones.clone();
    tombstones.extend(disk.recents_tombstones.iter().cloned());
    for r in &baseline.recents {
        if !ours.recents.contains(r) {
            tombstones.push(RecentsTombstone {
                path: recents_tombstone_hash(r),
                removed_at_ms: now_ms,
            });
        }
    }
    // The prune hashes any legacy plaintext record
    // from either side, so every comparison below runs
    // on digests.
    prune_recents_tombstones(&mut tombstones);
    let tombstoned: std::collections::HashSet<&str> =
        tombstones.iter().map(|t| t.path.as_str()).collect();
    // The disk side's OWN tombstones: a peer that re-added
    // a path after our baseline saved it WITHOUT its
    // tombstone (its fresh-addition rule cleared it), so
    // disk-entry + no-disk-tombstone + absent-from-baseline
    // is a peer-fresh addition, not a stale copy.
    let disk_tombstoned: std::collections::HashSet<String> = disk
        .recents_tombstones
        .iter()
        .map(|t| normalized_recents_tombstone_path(&t.path))
        .collect();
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
    // only as a fresh addition — by THIS process (present
    // in ours, absent from baseline) or by the peer
    // (present on disk, absent from baseline, and the
    // disk side carries no tombstone for it; see
    // `disk_tombstoned`). Such an addition also clears
    // its tombstone below. Every other tombstoned copy
    // is a stale copy of a removed entry and drops.
    // Without the peer arm, our unchanged save reimposed
    // the baseline tombstone and deleted the peer's
    // re-added recent.
    let mut recents: Vec<String> = Vec::with_capacity(candidates.len());
    for r in candidates {
        let hash = recents_tombstone_hash(&r);
        let fresh_ours = ours.recents.contains(&r) && !baseline.recents.contains(&r);
        let fresh_peer = disk.recents.contains(&r)
            && !baseline.recents.contains(&r)
            && !disk_tombstoned.contains(&hash);
        if tombstoned.contains(hash.as_str()) && !fresh_ours && !fresh_peer {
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
    let fresh_hashes: std::collections::HashSet<String> = ours
        .recents
        .iter()
        .filter(|r| !baseline.recents.contains(r))
        .map(|r| recents_tombstone_hash(r))
        .chain(
            disk.recents
                .iter()
                .filter(|r| !baseline.recents.contains(r))
                .map(|r| recents_tombstone_hash(r))
                .filter(|h| !disk_tombstoned.contains(h)),
        )
        .collect();
    tombstones.retain(|t| !fresh_hashes.contains(&t.path));
    // Clear-all (ours empty, baseline non-empty) also
    // removes peer additions made since the baseline:
    // they have no tombstone, so the fresh-peer arm
    // above re-added entries the user just cleared.
    // Stamp them after the fresh-addition retain, which
    // would otherwise clear their tombstones again.
    if ours.recents.is_empty() && !baseline.recents.is_empty() {
        out.recents = Vec::new();
        for r in &disk.recents {
            tombstones.push(RecentsTombstone {
                path: recents_tombstone_hash(r),
                removed_at_ms: now_ms,
            });
        }
        prune_recents_tombstones(&mut tombstones);
    }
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
    // Auto-update scalars follow the same baseline rule
    // as `shield_on`: a second process that never touched
    // them cannot revert the first process's toggle, its
    // dismissed/blocked version, or its last-check stamp.
    out.update_auto_check = pick(
        &baseline.update_auto_check,
        &disk.update_auto_check,
        &ours.update_auto_check,
    );
    out.update_dismissed_version = pick(
        &baseline.update_dismissed_version,
        &disk.update_dismissed_version,
        &ours.update_dismissed_version,
    );
    // A monotonic stamp merges by max, not the baseline
    // rule: both processes checking since baseline must
    // not rewind to the earlier stamp and re-trigger.
    out.update_last_check_ms = disk.update_last_check_ms.max(ours.update_last_check_ms);
    // Per-site settings merge per key under the same
    // baseline rule, applied to each entry instead of the
    // whole list: an entry we left exactly as the baseline
    // had it (present with the same value, or absent) takes
    // the disk side, so a peer's grant, exemption, zoom
    // change, or REMOVAL of any of those survives our
    // unrelated save instead of being overwritten or
    // resurrected by our stale copy. An entry we changed
    // (added, altered, or removed) keeps our side. Two
    // processes changing DIFFERENT origins therefore both
    // keep their changes; the same origin changed on both
    // sides resolves to ours, the process saving now.
    fn merge_keyed<'a, T: PartialEq + Clone, K: Eq + std::hash::Hash>(
        baseline: &'a [T],
        disk: &'a [T],
        ours: &'a [T],
        key: impl Fn(&'a T) -> K,
    ) -> Vec<T> {
        // Indexed by borrowed key: the linear form cloned
        // the origin string for every element scanned and
        // cost ~40 ms a save with all four lists at cap.
        // First occurrence wins, exactly as `find` did.
        let mut baseline_by_key: std::collections::HashMap<K, &T> =
            std::collections::HashMap::with_capacity(baseline.len());
        for entry in baseline {
            baseline_by_key.entry(key(entry)).or_insert(entry);
        }
        let mut disk_by_key: std::collections::HashMap<K, &T> =
            std::collections::HashMap::with_capacity(disk.len());
        for entry in disk {
            disk_by_key.entry(key(entry)).or_insert(entry);
        }
        let mut merged: Vec<T> = Vec::new();
        let mut seen: std::collections::HashSet<K> = std::collections::HashSet::new();
        for entry in ours {
            let k = key(entry);
            if !seen.insert(k) {
                continue;
            }
            let k = key(entry);
            if baseline_by_key.get(&k) == Some(&entry) {
                // Untouched by us: the disk side decides —
                // its entry if it still has one, absence if
                // the peer removed it.
                if let Some(disk_entry) = disk_by_key.get(&k) {
                    merged.push((*disk_entry).clone());
                }
            } else {
                merged.push(entry.clone());
            }
        }
        for entry in disk {
            let k = key(entry);
            if !seen.insert(k) {
                continue;
            }
            // Absent from ours. It joins only when it was
            // absent from the baseline too (the peer added
            // it and we never touched that key); a baseline
            // entry missing from ours is our removal and
            // stays removed.
            if !baseline_by_key.contains_key(&key(entry)) {
                merged.push(entry.clone());
            }
        }
        merged
    }
    out.zoom_by_origin = merge_keyed(
        &baseline.zoom_by_origin,
        &disk.zoom_by_origin,
        &ours.zoom_by_origin,
        |(origin, _)| origin.as_str(),
    );
    out.shield_exempt_origins = merge_keyed(
        &baseline.shield_exempt_origins,
        &disk.shield_exempt_origins,
        &ours.shield_exempt_origins,
        |origin| origin.as_str(),
    );
    out.lite_exempt_origins = merge_keyed(
        &baseline.lite_exempt_origins,
        &disk.lite_exempt_origins,
        &ours.lite_exempt_origins,
        |origin| origin.as_str(),
    );
    out.permission_answers = merge_keyed(
        &baseline.permission_answers,
        &disk.permission_answers,
        &ours.permission_answers,
        |(origin, kind, _)| (origin.as_str(), kind.as_str()),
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
        .map_or(0, |d| d.as_millis() as u64);
    merge_state_for_save_at(baseline, disk, ours, now_ms)
}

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

pub fn legacy_exe_data_dir(exe_dir: &Path) -> PathBuf {
    exe_dir.join("data")
}

/// It becomes the persisted
/// `PersistState::legacy_downloads_dir` only when it actually
/// IS a directory and differs from the new default downloads
/// folder — a folder equal to the current one needs no
/// fallback, and a missing one must never be recorded (a fresh
/// install's field stays unset). The directory test is injected
/// so the decision is pure and host-testable.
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
    legacy_downloads_candidate_with(exe_dir, current_downloads, std::path::Path::is_dir)
}

/// The Windows known folder for `folder_id`, via
/// SHGetKnownFolderPath. Windows-only: on every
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

/// Paths longer than [`EXTENDED_PATH_MIN_CHARS`] are rewritten
/// to the verbatim form, which has no such limit. Returns
/// `None` for short paths, already-verbatim paths, and shapes
/// that are not Windows-absolute. Pure string work, so it is
/// unit-tested on any host.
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

/// The pure Pico-home resolver. Facts in, decision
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
    // A candidate must be non-empty AND absolute-shaped. A
    // relative or whitespace-only env value would make the
    // home depend on the process working directory (data
    // "vanishes" between launch methods); it now falls
    // through to the next candidate instead. The
    // absoluteness test is a string check so Windows-shaped
    // values (`C:\…`, `\\…`) count as absolute on every
    // host — the resolver's unit tests feed Windows paths
    // on non-Windows hosts.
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
        let local = match roaming.file_name() {
            Some(name) if name.to_string_lossy().eq_ignore_ascii_case("Roaming") => roaming
                .parent()
                .map_or_else(|| roaming.to_path_buf(), |p| p.join("Local")),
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

/// Where Pico's runtime data lives this run, and why.
/// Resolved ONCE by [`resolve_data_dir`] over the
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

/// The user's Downloads folder from injected facts:
/// the FOLDERID_Downloads known folder when the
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

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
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

/// The WebView2 user-data directory: `<data dir>/WebView2`. (The state
/// sanitizer above cannot touch it either — it operates on the
/// in-memory `PersistState` value.)
pub fn webview_data_dir() -> PathBuf {
    pico_dir().join("WebView2")
}

/// The migration cluster's read-only clearing helper is
/// shared with [`save_to`] below (it was one private helper
/// when both lived in this module).
pub(crate) use super::migrate::clear_readonly;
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
    /// Boxed: the savings book grew `PersistState` past
    /// clippy's large-variant threshold; the value is produced
    /// once at startup, so the indirection costs nothing.
    Loaded(Box<PersistState>),
    Missing,
    Corrupt(String),
}

/// Largest state file we will even read (the real thing is
/// < 4 KiB).
pub const MAX_STATE_BYTES: u64 = 1024 * 1024;

/// Read a state-shaped file with the byte cap enforced
/// DURING the read: the metadata gates are snapshots, and
/// a file that grows or is swapped between gate and read
/// must not land in memory whole. Over-cap and non-UTF-8
/// read as `InvalidData`.
pub(crate) fn read_state_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "state file implausibly large",
        ));
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The corrupt file now moves to `state.json.corrupt` at load,
/// before any save can happen; a previous quarantine is
/// replaced (the newest corruption is the interesting one).
/// Best-effort: a failed rename leaves the file where it was
/// and changes nothing else.
fn quarantine_corrupt(path: &Path) {
    let name = path.file_name().map_or_else(
        || "state.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let target = path.with_file_name(format!("{name}.corrupt"));
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::rename(path, &target);
}

/// Re-read `path` and load it if it now parses as a
/// valid state different from `seen` (when a previous
/// read is known): a peer may have replaced the file
/// since the check that condemned it, and a valid
/// replacement loads instead of being quarantined as
/// the corrupt evidence. The capped read means an
/// oversized replacement simply fails here and the
/// caller quarantines as before.
fn valid_replacement(path: &Path, seen: Option<&str>) -> Option<PersistState> {
    let text = read_state_text(path).ok()?;
    if seen.is_some_and(|seen| seen == text) {
        return None;
    }
    serde_json::from_str::<PersistState>(&text)
        .ok()
        .map(|state| state.sanitized())
}

pub fn load_from_checked(path: &Path) -> LoadOutcome {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_STATE_BYTES => {
            // Same replacement parity as the corrupt
            // branch below: the oversized snapshot may
            // already be gone, replaced by a peer's valid
            // state — load that instead of quarantining
            // the good file as oversized evidence.
            if let Some(state) = valid_replacement(path, None) {
                clean_stale_temps(path);
                return LoadOutcome::Loaded(Box::new(state));
            }
            if let Some(recovered) = recover_from_temp(path) {
                return LoadOutcome::Loaded(Box::new(recovered));
            }
            quarantine_corrupt(path);
            return LoadOutcome::Corrupt(format!(
                "state file implausibly large ({} bytes)",
                meta.len()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The main file is missing but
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
            // A non-NotFound failure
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
    // A corrupt main now falls back to the same temp recovery
    // the missing case uses: a complete temp is the newest
    // intent either way.
    match read_state_text(path) {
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
                // Whether or not a temp rescues this startup,
                // the corrupt bytes are preserved as
                // `state.json.corrupt` and no same-startup
                // save can destroy the evidence. But a peer
                // may have replaced the file with a valid
                // state since the parse: a changed, valid
                // replacement loads instead of being
                // renamed away as the corrupt evidence.
                if let Some(state) = valid_replacement(path, Some(&text)) {
                    clean_stale_temps(path);
                    return LoadOutcome::Loaded(Box::new(state));
                }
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
        // A non-NotFound READ failure
        // (sharing violation and friends) also attempts temp
        // recovery before declaring the state corrupt.
        Err(e) => match recover_from_temp(path) {
            Some(recovered) => LoadOutcome::Loaded(Box::new(recovered)),
            None => LoadOutcome::Corrupt(format!("unreadable: {e}")),
        },
    }
}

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
            // Digits-only pid segment (`<name>.<pid>.tmp`
            // is the only shape a save writes).
            let pid_segment = en
                .strip_prefix(name.as_ref())
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix(".tmp"));
            if pid_segment
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
            {
                out.push(entry.path());
            }
        }
    }
    out
}

pub(crate) fn recover_from_temp(path: &Path) -> Option<PersistState> {
    let mut temps = temp_siblings(path);
    temps.sort_by_key(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    for tmp in temps.into_iter().rev() {
        // Check the temp's metadata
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
        if let Ok(text) = read_state_text(&tmp) {
            if let Ok(state) = serde_json::from_str::<PersistState>(&text) {
                return Some(state.sanitized());
            }
        }
    }
    None
}

fn clean_stale_temps(path: &Path) {
    for tmp in temp_siblings(path) {
        // Never delete a FRESH temp. Temp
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
            .is_ok_and(|t| {
                t.elapsed()
                    .map_or(true, |age| age < std::time::Duration::from_secs(60))
            });
        if !fresh {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

/// Write state as JSON (via a temp file + rename, so a crash
/// mid-write cannot corrupt the previous state).
pub fn save_to(path: &Path, state: &PersistState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map_or_else(
        || "state.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let mut text = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    // Never write a state the loader would quarantine as
    // implausibly large. The per-list caps do not bound
    // the total (four 512-entry origin lists at the origin
    // length cap pretty-print past 1 MiB), and refusing
    // every save would silently freeze settings at the
    // last good file. Evict optional per-site entries
    // from the tail instead — zoom/exemptions first,
    // permission answers last — until it fits.
    if text.len() as u64 > MAX_STATE_BYTES {
        let mut trimmed = state.clone();
        while text.len() as u64 > MAX_STATE_BYTES {
            let before = trimmed.zoom_by_origin.len()
                + trimmed.shield_exempt_origins.len()
                + trimmed.lite_exempt_origins.len()
                + trimmed.permission_answers.len();
            if before == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "serialized state exceeds the loader byte cap",
                ));
            }
            // Halve each optional list (tail eviction).
            let z = trimmed.zoom_by_origin.len() / 2;
            trimmed.zoom_by_origin.truncate(z);
            let s = trimmed.shield_exempt_origins.len() / 2;
            trimmed.shield_exempt_origins.truncate(s);
            let l = trimmed.lite_exempt_origins.len() / 2;
            trimmed.lite_exempt_origins.truncate(l);
            if z + s + l == 0 {
                let p = trimmed.permission_answers.len() / 2;
                trimmed.permission_answers.truncate(p);
            }
            text = serde_json::to_string_pretty(&trimmed)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        }
    }
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    clear_readonly(path);
    // On failure the complete temp is left in place (this
    // writer never removed it) — the loader promotes it as the
    // newest intent.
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
    let hash = recents_tombstone_hash(path);
    state
        .recents_tombstones
        .retain(|t| t.path != hash && t.path != path);
}

// ---------------------------------------------------------------------------
// recovery + copy-depth pins.
// (The broader state suite lives in tests/history_state.rs;
// these live inline because they pin this file's recovery
// internals.)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod recovery_and_merge_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pico-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
        dir
    }

    const VALID: &str = r#"{"version":3,"theme":"dark","recents":[]}"#;

    #[test]
    fn clipboard_read_asks_first_and_remembers_per_origin() {
        // Kind 6 is clipboard-read without a user gesture:
        // it must never be allowed silently.
        assert_eq!(
            permission_decision(6, "https://clip.example", None),
            PermissionDecision::Prompt("clipboard")
        );
        assert_eq!(
            permission_decision(6, "https://clip.example", Some(true)),
            PermissionDecision::Allow
        );
        assert_eq!(
            permission_decision(6, "https://clip.example", Some(false)),
            PermissionDecision::Deny
        );
        // A local file page has no origin: clipboard still
        // prompts (session-only answer), other kinds deny
        // even with a remembered grant, and unknown kinds
        // always deny.
        assert_eq!(
            permission_decision(6, "", None),
            PermissionDecision::Prompt("clipboard")
        );
        assert_eq!(
            permission_decision(2, "", Some(true)),
            PermissionDecision::Deny
        );
        assert_eq!(
            permission_decision(99, "https://clip.example", Some(true)),
            PermissionDecision::Deny
        );
        // Every prompted label is in the persisted closed set.
        // Kind 7 (multiple automatic downloads) asks first
        // and remembers per origin; with no origin it denies
        // even with a remembered grant.
        assert_eq!(
            permission_decision(7, "https://dl.example", None),
            PermissionDecision::Prompt("downloads")
        );
        assert_eq!(
            permission_decision(7, "https://dl.example", Some(true)),
            PermissionDecision::Allow
        );
        assert_eq!(
            permission_decision(7, "", Some(true)),
            PermissionDecision::Deny
        );
        for kind in [1, 2, 3, 4, 6, 7] {
            let label = permission_label(kind).expect("known kind");
            assert!(PERMISSION_LABELS.contains(&label));
        }
        // A persisted clipboard answer survives sanitizing;
        // an unknown kind does not.
        let s = PersistState {
            permission_answers: vec![
                (
                    "https://clip.example".to_string(),
                    "clipboard".to_string(),
                    true,
                ),
                (
                    "https://clip.example".to_string(),
                    "sensors".to_string(),
                    true,
                ),
            ],
            ..PersistState::default()
        };
        assert_eq!(
            s.sanitized().permission_answers,
            vec![(
                "https://clip.example".to_string(),
                "clipboard".to_string(),
                true
            )]
        );
    }

    #[test]
    fn temp_recovery_attempted_on_non_notfound_read_failure() {
        // A complete temp sibling must still be recovered.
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
    fn corrupt_state_is_quarantined_before_any_save() {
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
    fn corrupt_state_with_a_complete_temp_quarantines_and_recovers() {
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
// The two-process state merge and the read-only destination
// classification.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod remaster_merge_tests {
    use super::*;

    fn base() -> PersistState {
        PersistState::default()
    }

    #[test]
    fn save_to_evicts_optional_lists_instead_of_refusing() {
        // Four near-cap origin lists pretty-print past
        // the loader cap; save must trim, not refuse.
        let mut state = base();
        let origin = |i: usize| format!("https://{}.example", "a".repeat(480) + &i.to_string());
        state.zoom_by_origin = (0..512).map(|i| (origin(i), 1500)).collect();
        state.shield_exempt_origins = (0..512).map(origin).collect();
        state.lite_exempt_origins = (0..512).map(origin).collect();
        state.permission_answers = (0..512)
            .map(|i| (origin(i), "camera".to_string(), true))
            .collect();
        let dir = std::env::temp_dir().join(format!("pico-state-budget-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        save_to(&path, &state).expect("trimmed save succeeds");
        let len = std::fs::metadata(&path).expect("saved").len();
        assert!(len <= MAX_STATE_BYTES, "saved {len} bytes");
        match load_from_checked(&path) {
            LoadOutcome::Loaded(_) => {}
            _ => panic!("trimmed state loads"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The delta merge replaces it: from a zero baseline both
    // sides' increments SUM.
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
        let ours = base();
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
    fn merge_update_last_check_never_rewinds() {
        // Both processes checked since baseline; the peer's
        // stamp is newer. Ours winning by the baseline rule
        // would rewind the stamp and re-trigger a check.
        let mut baseline = base();
        baseline.update_last_check_ms = 100;
        let mut disk = base();
        disk.update_last_check_ms = 500;
        let mut ours = base();
        ours.update_last_check_ms = 300;
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(merged.update_last_check_ms, 500);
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

    #[test]
    fn merge_per_site_disk_only_changes_survive_our_unrelated_save() {
        // The peer changed every per-site list after our
        // baseline; we changed only the theme. Our save
        // must carry the peer's per-site settings, not
        // overwrite them with our stale copies.
        let baseline = base();
        let mut disk = base();
        disk.zoom_by_origin = vec![("https://zoom.example".to_string(), 1500)];
        disk.shield_exempt_origins = vec!["https://shield.example".to_string()];
        disk.lite_exempt_origins = vec!["https://lite.example".to_string()];
        disk.permission_answers = vec![(
            "https://cam.example".to_string(),
            "camera".to_string(),
            true,
        )];
        let mut ours = base();
        ours.theme = "dark".to_string();
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(merged.theme, "dark", "our change still lands");
        assert_eq!(merged.zoom_by_origin, disk.zoom_by_origin);
        assert_eq!(merged.shield_exempt_origins, disk.shield_exempt_origins);
        assert_eq!(merged.lite_exempt_origins, disk.lite_exempt_origins);
        assert_eq!(merged.permission_answers, disk.permission_answers);
    }

    #[test]
    fn merge_per_site_removal_on_disk_is_not_resurrected() {
        // Baseline and our stale copy still hold a camera
        // grant, a Shield exemption, a Lite exemption, and
        // a zoom entry; the peer removed all four and
        // saved. Our unrelated save must not bring any of
        // them back.
        let mut baseline = base();
        baseline.zoom_by_origin = vec![("https://zoom.example".to_string(), 1500)];
        baseline.shield_exempt_origins = vec!["https://shield.example".to_string()];
        baseline.lite_exempt_origins = vec!["https://lite.example".to_string()];
        baseline.permission_answers = vec![(
            "https://cam.example".to_string(),
            "camera".to_string(),
            true,
        )];
        let disk = base(); // the peer removed everything
        let mut ours = baseline.clone();
        ours.theme = "dark".to_string();
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert!(merged.zoom_by_origin.is_empty(), "zoom removal stands");
        assert!(
            merged.shield_exempt_origins.is_empty(),
            "Shield exemption removal stands"
        );
        assert!(
            merged.lite_exempt_origins.is_empty(),
            "Lite exemption removal stands"
        );
        assert!(
            merged.permission_answers.is_empty(),
            "the removed camera grant stays removed"
        );
    }

    #[test]
    fn merge_per_site_our_removal_and_peer_addition_both_stand() {
        // We removed one origin's grant; the peer added a
        // different origin's. Both edits survive. The same
        // origin changed on both sides resolves to ours.
        let mut baseline = base();
        baseline.permission_answers = vec![
            ("https://a.example".to_string(), "camera".to_string(), true),
            ("https://b.example".to_string(), "camera".to_string(), true),
        ];
        baseline.zoom_by_origin = vec![("https://z.example".to_string(), 1250)];
        let mut disk = baseline.clone();
        disk.permission_answers.push((
            "https://peer.example".to_string(),
            "microphone".to_string(),
            true,
        ));
        disk.zoom_by_origin = vec![("https://z.example".to_string(), 2000)];
        let mut ours = baseline.clone();
        ours.permission_answers
            .retain(|(o, _, _)| o != "https://a.example");
        ours.zoom_by_origin = vec![("https://z.example".to_string(), 1500)];
        let merged = merge_state_for_save(&baseline, &disk, &ours);
        assert_eq!(
            merged.permission_answers,
            vec![
                ("https://b.example".to_string(), "camera".to_string(), true),
                (
                    "https://peer.example".to_string(),
                    "microphone".to_string(),
                    true
                ),
            ],
            "our removal stands and the peer's addition joins"
        );
        assert_eq!(
            merged.zoom_by_origin,
            vec![("https://z.example".to_string(), 1500)],
            "same origin changed on both sides: the saving process wins"
        );
    }

    const NOW: u64 = 1_700_000_000_000;

    fn with_recents(paths: &[&str]) -> PersistState {
        let mut s = base();
        s.recents = paths.iter().map(std::string::ToString::to_string).collect();
        s
    }

    #[test]
    fn merge_recents_clear_persists() {
        // Disk still lists the entries, the user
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
        let again = merge_state_for_save_at(&merged, &merged, &merged, NOW + 1);
        assert!(again.recents.is_empty(), "the clear stays cleared");
    }

    #[test]
    fn merge_recents_clear_all_drops_peer_addition() {
        // User cleared all; a peer entry added since the
        // baseline has no tombstone and must not rejoin.
        let baseline = with_recents(&["/tmp/a"]);
        let disk = with_recents(&["/tmp/peer", "/tmp/a"]);
        let ours = with_recents(&[]);
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert!(merged.recents.is_empty(), "clear-all clears peer too");
        assert_eq!(merged.recents_tombstones.len(), 2);
    }

    #[test]
    fn merge_recents_single_removal_persists() {
        let baseline = with_recents(&["/tmp/a", "/tmp/b", "/tmp/c"]);
        let disk = baseline.clone();
        let ours = with_recents(&["/tmp/a", "/tmp/c"]);
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(merged.recents, vec!["/tmp/a", "/tmp/c"]);
        assert_eq!(merged.recents_tombstones.len(), 1);
        assert_eq!(
            merged.recents_tombstones[0].path,
            recents_tombstone_hash("/tmp/b"),
            "the tombstone stores the path's digest, never the path"
        );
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

    #[test]
    fn recents_tombstones_store_no_plaintext_path() {
        let baseline = with_recents(&["C:\\Users\\someone\\secret-report.pdf", "/tmp/a"]);
        let disk = baseline.clone();
        let ours = with_recents(&["/tmp/a"]);
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(merged.recents_tombstones.len(), 1);
        assert!(is_recents_tombstone_hash(
            &merged.recents_tombstones[0].path
        ));
        let json = serde_json::to_string(&merged).unwrap();
        assert!(
            !json.contains("secret-report"),
            "no plaintext path survives removal: {json}"
        );
    }

    #[test]
    fn legacy_plaintext_recents_tombstone_migrates_and_suppresses() {
        // A pre-hashing file's tombstone carries the
        // path itself. Sanitization hashes it, and the
        // merge still filters a stale copy of the entry.
        let mut disk = with_recents(&["/tmp/a"]);
        disk.recents_tombstones = vec![RecentsTombstone {
            path: "/tmp/gone".to_string(),
            removed_at_ms: NOW - 1_000,
        }];
        let disk = disk.sanitized();
        assert_eq!(disk.recents_tombstones.len(), 1);
        assert!(
            is_recents_tombstone_hash(&disk.recents_tombstones[0].path),
            "the plaintext path hashed during sanitization"
        );
        let json = serde_json::to_string(&disk).unwrap();
        assert!(
            !json.contains("/tmp/gone"),
            "no plaintext after migration: {json}"
        );
        let baseline = with_recents(&["/tmp/gone", "/tmp/a"]);
        let ours = baseline.clone();
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, NOW);
        assert_eq!(
            merged.recents,
            vec!["/tmp/a"],
            "the migrated tombstone filters the stale copy"
        );
    }

    #[test]
    fn prune_recents_tombstones_bounds_a_crafted_oversized_list() {
        // 50k distinct tombstones, ascending: the prune
        // completes (hash-map dedupe, bounded input)
        // and caps exactly — the newest
        // MAX_RECENTS_TOMBSTONES survive.
        let mut tombstones: Vec<RecentsTombstone> = (0..50_000u64)
            .map(|i| RecentsTombstone {
                path: recents_tombstone_hash(&format!("/tmp/d{i}")),
                removed_at_ms: i,
            })
            .collect();
        prune_recents_tombstones(&mut tombstones);
        assert_eq!(tombstones.len(), MAX_RECENTS_TOMBSTONES);
        assert_eq!(
            tombstones.first().map(|t| t.removed_at_ms),
            Some(50_000 - MAX_RECENTS_TOMBSTONES as u64)
        );
        assert_eq!(tombstones.last().map(|t| t.removed_at_ms), Some(49_999));
        // Duplicates within the bound dedupe to the max
        // stamp, exact semantics.
        let mut dupes = vec![
            RecentsTombstone {
                path: recents_tombstone_hash("/tmp/a"),
                removed_at_ms: 10,
            },
            RecentsTombstone {
                path: recents_tombstone_hash("/tmp/b"),
                removed_at_ms: 20,
            },
            RecentsTombstone {
                path: recents_tombstone_hash("/tmp/a"),
                removed_at_ms: 30,
            },
        ];
        prune_recents_tombstones(&mut dupes);
        assert_eq!(dupes.len(), 2);
        assert_eq!(dupes[0].removed_at_ms, 20);
        assert_eq!(dupes[1].removed_at_ms, 30);
    }

    #[test]
    fn merge_stats_reset_persists() {
        // The book stood at the baseline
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
        // Base 100; A reached 150, B (the disk side)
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
        let ours = baseline.clone();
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

    #[test]
    fn bare_scheme_origins_do_not_panic_the_sanitizer() {
        // `sane_origin` used to slice `&o[8..]` after checking
        // `starts_with("http://")` — but `http://` is 7 bytes,
        // so the bare scheme panicked (`start byte index 8 is
        // out of bounds`), and `http://é` panicked on a
        // non-char-boundary. A corrupt or hand-edited state
        // file could therefore abort Pico at startup (release
        // is `panic = "abort"`). Every list that runs through
        // `sane_origin` must survive these inputs.
        let s = PersistState {
            shield_exempt_origins: vec![
                "http://".to_string(),
                "https://".to_string(),
                "http://é".to_string(),
                "https://example.com".to_string(),
                "http://a".to_string(),
            ],
            lite_exempt_origins: vec![
                "http://".to_string(),
                "https://".to_string(),
                "http://é".to_string(),
                "https://example.com".to_string(),
                "http://a".to_string(),
            ],
            zoom_by_origin: vec![
                ("http://".to_string(), 1500),
                ("http://é".to_string(), 1500),
                ("https://example.com".to_string(), 1500),
            ],
            permission_answers: vec![
                ("http://".to_string(), "camera".to_string(), true),
                (
                    "https://example.com".to_string(),
                    "camera".to_string(),
                    true,
                ),
            ],
            ..PersistState::default()
        };
        let out = s.sanitized();
        assert_eq!(
            out.shield_exempt_origins,
            vec!["http://é", "https://example.com", "http://a"]
        );
        assert_eq!(
            out.lite_exempt_origins,
            vec!["http://é", "https://example.com", "http://a"]
        );
        assert_eq!(
            out.zoom_by_origin,
            vec![
                ("http://é".to_string(), 1500),
                ("https://example.com".to_string(), 1500)
            ]
        );
        assert_eq!(
            out.permission_answers,
            vec![(
                "https://example.com".to_string(),
                "camera".to_string(),
                true
            )]
        );
    }

    #[test]
    fn stored_origins_rekey_onto_the_canonical_spelling() {
        // A 0.43/0.44 state file can hold `https://example.com:443`
        // beside `https://example.com` — two keys for one origin
        // before the canonical key existed. Sanitizing folds them
        // into one entry so existing per-site data keeps working.
        let s = PersistState {
            zoom_by_origin: vec![
                ("https://example.com:443".to_string(), 1500),
                ("https://example.com".to_string(), 1250),
            ],
            shield_exempt_origins: vec![
                "https://example.com:443".to_string(),
                "https://example.com".to_string(),
            ],
            lite_exempt_origins: vec!["http://example.com:80".to_string()],
            permission_answers: vec![
                (
                    "https://example.com:443".to_string(),
                    "microphone".to_string(),
                    true,
                ),
                (
                    "https://example.com".to_string(),
                    "microphone".to_string(),
                    false,
                ),
            ],
            ..PersistState::default()
        };
        let out = s.sanitized();
        assert_eq!(out.zoom_by_origin.len(), 1, "two spellings, one key");
        assert_eq!(out.zoom_by_origin[0].0, "https://example.com");
        // Collision winner is deterministic: first entry
        // wins. Real files store these lists sorted, and
        // `https://example.com` sorts before the `:443`
        // spelling, so the plain spelling's value is the
        // one that survives a real upgrade.
        assert_eq!(out.zoom_by_origin[0].1, 1500, "first entry wins");
        assert_eq!(out.shield_exempt_origins, vec!["https://example.com"]);
        assert_eq!(out.lite_exempt_origins, vec!["http://example.com"]);
        assert_eq!(out.permission_answers.len(), 1);
        assert_eq!(out.permission_answers[0].0, "https://example.com");
        assert!(out.permission_answers[0].2, "first entry wins");
        // A non-default port is part of the origin and stays.
        let s2 = PersistState {
            shield_exempt_origins: vec!["https://example.com:8443".to_string()],
            ..PersistState::default()
        };
        assert_eq!(
            s2.sanitized().shield_exempt_origins,
            vec!["https://example.com:8443"]
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn peer_fresh_recent_readd_survives_our_save() {
        let path = "C:/docs/a.txt".to_string();
        let baseline = PersistState {
            recents_tombstones: vec![RecentsTombstone {
                path: recents_tombstone_hash(&path),
                removed_at_ms: 100,
            }],
            ..PersistState::default()
        };
        // Peer re-added it and saved without the tombstone.
        let disk = PersistState {
            recents: vec![path.clone()],
            ..PersistState::default()
        };
        // We changed nothing since baseline.
        let ours = baseline.clone();
        let merged = merge_state_for_save_at(&baseline, &disk, &ours, 200);
        assert_eq!(merged.recents, vec![path]);
        assert!(merged.recents_tombstones.is_empty());
    }

    #[test]
    fn valid_replacement_loads_only_a_changed_parseable_state() {
        let dir = std::env::temp_dir().join(format!("pico-state-repl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        // The peer's valid replacement loads.
        std::fs::write(&path, "{\"version\":3,\"theme\":\"dark\",\"recents\":[]}").unwrap();
        assert!(valid_replacement(&path, Some("{torn")).is_some());
        assert!(valid_replacement(&path, None).is_some());
        // The very bytes already condemned do not.
        let seen = std::fs::read_to_string(&path).unwrap();
        assert!(valid_replacement(&path, Some(&seen)).is_none());
        // A still-oversized file fails the capped read:
        // the oversized branch then quarantines as before.
        std::fs::write(&path, " ".repeat((MAX_STATE_BYTES as usize) + 16)).unwrap();
        assert!(valid_replacement(&path, None).is_none());
        match load_from_checked(&path) {
            LoadOutcome::Corrupt(_) => {}
            other => panic!("oversized state must stay corrupt, got {other:?}"),
        }
        assert!(
            dir.join("state.json.corrupt").exists(),
            "the oversized file was quarantined"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refuses_state_over_loader_cap() {
        let state = PersistState {
            recents: (0..400)
                .map(|i| format!("C:/{}/{i}.txt", "x".repeat(3000)))
                .collect(),
            ..PersistState::default()
        };
        let dir = std::env::temp_dir().join(format!("pico-state-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, "{\"keep\":true}").unwrap();
        assert!(save_to(&path, &state).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"keep\":true}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
