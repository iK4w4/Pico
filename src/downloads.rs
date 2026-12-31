//! The download manager: owns every download task and
//! the threads that move its bytes.
//!
//! Shape: [`DownloadManager`] is a cheap `Clone` handle over
//! shared state (the app keeps one; worker threads hold clones).
//! All task state lives behind one `Mutex`; no lock is ever held
//! across a network read or a sleep, so the UI thread's calls
//! (`views`, `pause`, …) never wait on the network.
//!
//! CONNECTION-COUNT RULE (the implemented semantics): a task's
//! connection count may be changed at any time. For a queued
//! task it is the plan used at start. For a running or paused
//! task it re-splits only the not-yet-started byte ranges
//! (`Planner::replan_pending`); in-flight segments are never
//! resized except by stealing. If every remaining byte is
//! already in flight, the new count takes effect at the next
//! steal/resume.
//!
//! Zero `unwrap`/`expect`/`panic!` in this module: mutex
//! poisoning recovers the guard (the `StatsBook::lock`
//! pattern), and every failure becomes a task error or a
//! logged line.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use pico_core::core::download::{
    atomic_replace_text, classify_failure, cookie_header, dedupe_file_name, delete_task_file,
    eta_seconds, eta_text, failure_hint, file_name_from_url, is_downloadable_url, load_tasks,
    name_key, name_taken_in_dirs, parse_retry_after_ms, percent, plan_segments_capped,
    read_small_text, redacted_rejected_uri, refresh_decision, refresh_validators_unverified,
    reload_task_record, resolve_task_file, resolve_task_part_file, resume_decision,
    retry_policy_with_retry_after, sanitize_cookies, sanitize_file_name, save_lock_token,
    save_task, speed_text, straggler_abort, strip_url_userinfo, strong_etag, url_host, Claim,
    CookiePair, FailureClass, GenerationGate, Planner, RefreshDecision, ResumeDecision,
    RetryPolicy, SaveLock, Segment, SpeedMeter, TaskRecordReload, TaskState, TaskStatus,
    TokenBucket, AUTO_RETRY_BACKOFF_MS, AUTO_RETRY_MAX, DEFAULT_CONNECTIONS, MAX_ACTIVE_TASKS,
    MAX_CONNECTIONS, MIN_CONNECTIONS, STRAGGLER_WINDOW_MS, TASK_FILE_VERSION,
};
use pico_core::core::sha256::{sha256_hex, Sha256};
use pico_core::core::stats::humanize_bytes;
use tao::event_loop::EventLoopProxy;

use crate::winhttp::{self, FetchError};

/// The "downloads changed" notification: called (with no
/// arguments) on every visible state change. The app builds it
/// from its `EventLoopProxy` — see [`DownloadManager::new`].
pub type NotifyFn = Arc<dyn Fn() + Send + Sync>;

/// Segment fetch attempts before the task fails.
const MAX_ATTEMPTS: u32 = 3;
/// First retry backoff; each later retry doubles it
/// (500 ms × 2^n), slept in 100 ms slices so pause/cancel stay
/// responsive throughout.
const RETRY_BASE_MS: u64 = 500;
const RETRY_SLICE_MS: u64 = 100;
/// Supervisor progress-tick cadence; also the SpeedMeter
/// sampling cadence. Progress notifications are throttled
/// to this same 250 ms per task.
const TICK_MS: u64 = 250;
const MID_PHASE_PERSIST_MS: u64 = 5_000;
/// Sink sentinel: a ranged response body ran past the end of
/// its segment — the signature of a 200 answer to a ranged
/// request (the server sent the whole file). The worker maps
/// it to the supervisor's restart-as-single-stream path.
const RANGE_OVERFLOW: &str = "pico-range-overflow";
/// Sink sentinel: the segment was STOLEN from mid-flight and shrunk — this worker's
/// remaining range now belongs to the thief.
const SEGMENT_SHRUNK: &str = "pico-segment-shrunk";
/// Sink sentinel: the worker's run
/// generation went stale mid-flight — a pause/cancel (or a
/// newer run) retired this run at the manager, which already
/// holds the task's final word. The worker stops writing at
/// once and retires quietly: the bytes it wrote past the
/// manager's snapshot are simply not in the persisted map
/// and are re-fetched on resume.
const STALE_RUN: &str = "pico-stale-run";
/// Sink sentinel: the shared speed-limit bucket made this
/// worker wait, and while it waited its run went stale (or the
/// control stopped).
const THROTTLE_STOP: &str = "pico-throttle-stop";
/// Sink error: the straggler watchdog fired — this segment
/// crawled at under a quarter of its fair share of the task
/// rate for a full window.
const STRAGGLER_ERROR: &str = "segment crawled below its fair share — connection restarted";
/// Orphan `.part` sweep grace: a `.part`
/// whose task record is gone is deleted at startup only
/// when it has sat untouched this long, so a second Pico
/// process starting alongside (or a record being rewritten
/// this instant) is never swept mid-flight. Age is never
/// ownership on its own: the sweep only reaps names in the
/// persisted orphan registry (see `sweep_orphan_parts`), so
/// another program's partial — or a user file that merely
/// ends in `.part` — is never deleted for being old.
const ORPHAN_PART_GRACE_MS: u64 = 24 * 60 * 60 * 1000;
/// The orphan registry file in the task state dir: one
/// `.part` file name per line under a version header,
/// recorded when Pico creates the part and pruned when the
/// task finalizes, cancels, or is deleted. It is the sweep's
/// only proof that a `.part` is Pico's to reap.
const ORPHAN_REGISTRY_FILE: &str = "orphan-registry.txt";
const ORPHAN_REGISTRY_HEADER: &str = "pico-orphan-registry-v1";
/// Registry sanity caps: a registry past either bound is
/// corrupt, and a corrupt registry reaps nothing.
const ORPHAN_REGISTRY_MAX_BYTES: u64 = 1024 * 1024;
const ORPHAN_REGISTRY_MAX_ENTRIES: usize = 10_000;
/// Unfinished tasks (queued, downloading, paused, failed —
/// everything holding or awaiting disk) cap at 100; total
/// records at 1,000.
const MAX_UNFINISHED_TASKS: usize = 100;
const MAX_TASK_RECORDS: usize = 1000;
/// Unknown-total growth guard: the sink
/// re-checks the volume's free space every 32 MiB and fails
/// the task before the reserve is eaten. When the free-space
/// figure itself is unavailable the guard checks every
/// 4 MiB instead: unknown free space is a reason to look
/// more often, not less. Known-total downloads keep the
/// same reserve margin past their own remaining bytes, on
/// top of the remaining bytes other running tasks still
/// have to write.
const DISK_CHECK_EVERY: u64 = 32 * 1024 * 1024;
const DISK_CHECK_EVERY_UNKNOWN_FREE: u64 = 4 * 1024 * 1024;
const DISK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
/// Cross-process task ownership (claim files in the task
/// state dir): a claim whose heartbeat is older than this
/// is treated as a dead owner's leftover and may be
/// reaped; the owning manager heartbeats every
/// [`CLAIM_HEARTBEAT_MS`], so a live owner never goes
/// stale. Bounded and short: a crashed process's tasks
/// become claimable seconds after it dies, not hours.
const CLAIM_STALE_MS: u64 = 10_000;
const CLAIM_HEARTBEAT_MS: u64 = 1_000;
/// A claim heartbeat further than this ahead of now is
/// stale, not fresh: a clock rollback or a crafted claim
/// must not make a task foreign forever. The allowance
/// absorbs ordinary clock skew between the heartbeat write
/// and the reader.
const CLAIM_CLOCK_SKEW_MS: u64 = 60_000;
/// Longest task URL the manager accepts. The persisted
/// record must stay under the loader's 1 MiB file cap or
/// it quarantines itself on the next launch; 64 KiB is far
/// past any real signed link and far under that cap.
const MAX_TASK_URL_CHARS: usize = 65_536;

use pico_core::core::now_ms;

/// Lock with poison recovery (a panicked worker must not wedge
/// the manager for the rest of the session).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn clamp_connections(n: u32) -> u32 {
    n.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS)
}

/// Sanitize a caller-supplied referer: userinfo
/// stripped, http/https only, at most 2048 chars — anything
/// else becomes `None`. Mirrors the core sanitizer's rule
/// for the persisted field, applied at the manager's door.
fn sanitize_referer(referer: Option<String>) -> Option<String> {
    let raw = referer?;
    let stripped = strip_url_userinfo(&raw);
    if stripped.chars().count() > 2048 || !is_downloadable_url(&stripped) {
        return None;
    }
    Some(stripped)
}

/// The per-task stop signal workers poll at chunk boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Run,
    Pause,
    Cancel,
}

/// Terminal facts the workers report back to their supervisor.
#[derive(Default)]
struct WorkerReport {
    /// A segment exhausted its retries (short message).
    failed: Option<String>,
    /// A ranged request was answered 200 / with an oversized
    /// body, or a segment response carried a validator that
    /// contradicts the task's: the file changed or ranges died.
    range_died: bool,
    /// The longest `Retry-After` any segment response in
    /// this phase carried on a 429/503,
    /// parsed to milliseconds: the task-level retry ladder
    /// floors its delay at this value.
    retry_after_ms: Option<u64>,
}

impl WorkerReport {
    fn is_terminal(&self) -> bool {
        self.failed.is_some() || self.range_died
    }
}

/// Everything one worker thread needs, shared immutably.
struct WorkerCtx {
    url: String,
    cookies: Arc<Vec<CookiePair>>,
    /// The page that handed Pico this download, sent
    /// as the `Referer` header on every segment request.
    referer: Option<String>,
    /// The manager-wide speed-limit bucket: every
    /// worker of every task draws from this one bucket.
    bucket: Arc<Mutex<TokenBucket>>,
    /// If-Range validator (etag preferred, else Last-Modified).
    validator: Option<String>,
    /// Which header `validator` came from — segment responses
    /// are cross-checked against the SAME header:
    /// a response validator that contradicts
    /// the task's means the file changed mid-download.
    validator_is_etag: bool,
    part_path: PathBuf,
    /// Single-stream mode: one segment, plain GET, no Range.
    single: bool,
    total: Option<u64>,
    /// This run's generation token,
    /// minted by `schedule` from the task's gate.
    gen_token: u64,
    live_gen: Arc<AtomicU64>,
}

struct TaskRuntime {
    state: TaskState,
    control: Control,
    speed: SpeedMeter,
    /// The supervisor's live view of progress (its planner's
    /// count, mirrored at tick time); authoritative for
    /// Downloading tasks, whose on-disk state lags by design.
    live_downloaded: u64,
    /// The running task's planner, shared with its workers;
    /// registered so `pause_all_and_persist` can snapshot true
    /// progress synchronously at shutdown.
    live_planner: Option<Arc<Mutex<Planner>>>,
    /// A connection-count change waiting for the supervisor's
    /// next tick (`Planner::replan_pending`).
    replan_request: Option<u32>,
    supervisor: Option<JoinHandle<()>>,
    gate: GenerationGate,
    /// Mirror of the gate's current generation, readable
    /// lock-free by worker sinks on the chunk path.
    live_gen: Arc<AtomicU64>,
    /// Auto-retry deadline: wall-clock ms at which a
    /// Failed task with a pending auto-retry becomes Queued
    /// again; 0 = no retry pending.
    retry_not_before: u64,
    /// The pending auto-retry is a from-zero restart (the
    /// `RestartOnce` policy), not a resume.
    retry_restart: bool,
    /// A `refresh_link` probe is in flight for this task.
    refreshing: bool,
    /// A restart / auto-retry / refresh window parked this
    /// task as Paused only to keep it non-schedulable while
    /// the `.part` removal + persist finish outside the
    /// lock, and intends to flip it back to Queued. A user
    /// pause (or shutdown) in that window clears the flag,
    /// so the flip cannot override the pause: the Paused
    /// status alone cannot tell a window park from a real
    /// user park.
    pending_queue: bool,
    /// Cross-process ownership: true when another live
    /// process holds this task's claim. A foreign task is
    /// visible (views/snapshot) but every mutating verb and
    /// every persist for it is a no-op in this process.
    foreign: bool,
    /// Downloaded count the `.part` was last fsynced at:
    /// progress persists sync first, but only when progress
    /// advanced past this watermark, so the cadence stays
    /// one sync per persisted advance.
    synced_downloaded: u64,
}

struct Inner {
    tasks: HashMap<u64, TaskRuntime>,
    /// Task ids in arrival order (oldest first).
    order: Vec<u64>,
    next_id: u64,
    default_connections: u32,
    version: u64,
    downloads_dir: PathBuf,
    legacy_downloads_dir: Option<PathBuf>,
    state_dir: PathBuf,
    /// How many tasks may Download at once: the
    /// app-configured replacement for the core's
    /// `MAX_ACTIVE_TASKS` constant, which now only supplies
    /// the fallback when the configured value is 0.
    max_concurrent: u32,
    /// Mirror of the shared bucket's configured limit, for
    /// the getter: `None` = off (a configured 0).
    speed_limit_kbps: Option<u64>,
}

struct Shared {
    inner: Mutex<Inner>,
    notify: NotifyFn,
    /// This process's ownership token (pid + a per-process
    /// nonce), written into every claim file this manager
    /// holds. Unique per process, so a claim carrying it is
    /// unambiguously ours.
    process_token: String,
    /// The one speed-limit bucket every worker draws from.
    /// Rate is bytes/sec (kbps × 1024); 0 = off.
    bucket: Arc<Mutex<TokenBucket>>,
    /// Set at the top of `pause_all_and_persist`: the claim
    /// heartbeat checks it before every claim write, so a
    /// beat that lands during (or after) the shutdown
    /// release can never rewrite or recreate a claim this
    /// process just handed back.
    shutting_down: AtomicBool,
}

/// What the chrome renders for one task (built by `views()`).
#[derive(Debug, Clone)]
pub struct DownloadView {
    pub id: u64,
    pub name: String,
    pub host: String,
    pub status: TaskStatus,
    pub total: Option<u64>,
    pub downloaded: u64,
    pub percent: Option<f64>,
    pub size_text: String,
    pub detail_text: String,
    pub connections: u32,
    pub error: Option<String>,
    /// The task's (userinfo-stripped) URL.
    pub url: String,
    pub added_ms: u64,
    /// Hex SHA-256 of the finished file, once computed.
    pub sha256: Option<String>,
    /// Plain-language hint for a finally-failed task.
    pub hint: Option<String>,
    /// "Retrying in {n} · attempt {k} of 3" (or the
    /// "Restarting in …" form) while an auto-retry is
    /// pending; replaces `detail_text` for such rows.
    pub retry_text: Option<String>,
    /// An auto-retry is pending for this Failed task.
    pub retry_pending: bool,
    /// A `refresh_link` probe is in flight.
    pub refreshing: bool,
    /// Live transfer rate in bytes/sec: `Some` only
    /// while Downloading with a finite, positive meter rate
    /// — the popover's aggregate speed sums these itself.
    pub speed_bps: Option<u64>,
    /// Seconds left at the current rate: the same
    /// `eta_seconds` value the Downloading `detail_text`
    /// renders; `None` for every other status.
    pub eta_secs: Option<u64>,
    /// The task is owned by another live process: visible
    /// read-only; pause/resume/cancel/retry/refresh/clear
    /// are no-ops for it in this process.
    pub foreign: bool,
}

/// The download manager handle. Clone is cheap (one `Arc`).
#[derive(Clone)]
pub struct DownloadManager {
    shared: Arc<Shared>,
}

impl DownloadManager {
    /// Build the manager and load persisted tasks from
    /// `state_dir` (the core's `load_tasks`: Downloading on
    /// disk comes back Paused — nothing auto-resumes at boot).
    ///
    /// `notify` is the "downloads changed" callback. It is a
    /// closure rather than an `EventLoopProxy<UserEvent>`
    /// because `UserEvent` is a private enum of `app.rs`:
    /// sibling modules cannot name it (the other bin modules,
    /// `dpi`/`log`, are standalone and never reference app
    /// types). The closure keeps the manager decoupled from the
    /// event enum entirely — the app wraps its proxy in one
    /// line, or uses [`DownloadManager::new_with_proxy`].
    pub fn new(
        notify: NotifyFn,
        downloads_dir: PathBuf,
        state_dir: PathBuf,
        default_connections: u32,
        max_concurrent: u32,
        speed_limit_kbps: u64,
    ) -> Self {
        let _ = std::fs::create_dir_all(&downloads_dir);
        let _ = std::fs::create_dir_all(&state_dir);
        let loaded = load_tasks(&state_dir);
        // The record cap was enforced on `add`
        // only — a state dir planted with more than
        // MAX_TASK_RECORDS task files loaded every one. Keep
        // the newest records, unfinished ahead of history.
        let loaded = if loaded.len() > MAX_TASK_RECORDS {
            let mut loaded = loaded;
            loaded.sort_by(|a, b| {
                let history =
                    |s: &TaskState| matches!(s.status, TaskStatus::Complete | TaskStatus::Failed);
                history(a)
                    .cmp(&history(b))
                    .then(b.added_ms.cmp(&a.added_ms))
            });
            loaded.truncate(MAX_TASK_RECORDS);
            loaded
        } else {
            loaded
        };
        let process_token = save_lock_token();
        let mut tasks: HashMap<u64, TaskRuntime> = HashMap::new();
        let mut order: Vec<u64> = Vec::new();
        let mut max_id: u64 = 0;
        // Owned Failed tasks whose persisted retry
        // deadline is re-armed once the Shared exists.
        let mut pending_retries: Vec<(u64, u32, u64)> = Vec::new();
        for mut state in loaded {
            max_id = max_id.max(state.id);
            order.push(state.id);
            // Claim each loaded task. A task whose claim
            // is held fresh by another live process is
            // FOREIGN: loaded for visibility, never mutated
            // or persisted from here. A non-terminal task
            // also needs its name reservation; losing that
            // race makes it foreign too (its `.part` is not
            // ours to write).
            let mut foreign = !try_claim(
                &state_dir,
                &claim_path(&state_dir, state.id),
                &process_token,
                state.id,
                &state.file_name,
            );
            if !foreign
                && !matches!(state.status, TaskStatus::Complete)
                && !try_claim(
                    &state_dir,
                    &name_claim_path(&state_dir, &state.file_name),
                    &process_token,
                    state.id,
                    &state.file_name,
                )
            {
                release_claim(&claim_path(&state_dir, state.id), &process_token, state.id);
                foreign = true;
            }
            if !foreign {
                // A Paused-at-100% task whose final file
                // is already on disk at full length finished
                // during a previous shutdown's finalize tail.
                if promote_if_final_present(&mut state, &downloads_dir, None) {
                    let _ = save_task(&state_dir, &state);
                    // Terminal now: the final file itself
                    // reserves the name.
                    release_claim(
                        &name_claim_path(&state_dir, &state.file_name),
                        &process_token,
                        state.id,
                    );
                    crate::log::info(&format!(
                        "download reconciled complete on load: task {}",
                        state.id
                    ));
                }
                // The persisted retry deadline is
                // mirrored into the runtime and its timer
                // re-armed just after the insert below, via
                // the same helper the heartbeat's re-claim
                // path uses.
            }
            let retry_not_before = if foreign { 0 } else { state.retry_not_before };
            let retry_restart = if foreign { false } else { state.retry_restart };
            let live_downloaded = state.downloaded();
            let task_id = state.id;
            tasks.insert(
                task_id,
                TaskRuntime {
                    state,
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate: GenerationGate::new(),
                    live_gen: Arc::new(AtomicU64::new(0)),
                    retry_not_before,
                    retry_restart,
                    refreshing: false,
                    foreign,
                    // The loaded record already claims these
                    // bytes; re-persisting the same claim
                    // needs no fresh fsync. Only progress
                    // past this watermark must sync first.
                    synced_downloaded: live_downloaded,
                    pending_queue: false,
                },
            );
            if !foreign {
                if let Some(rt) = tasks.get_mut(&task_id) {
                    if let Some(pending) = restore_persisted_retry(rt) {
                        pending_retries.push(pending);
                    }
                }
            }
        }
        // Id allocation also accounts for ids that exist
        // only on disk (foreign claims, task files the
        // loader quarantined or capped away).
        max_id = max_id.max(scan_disk_max_id(&state_dir));
        let live_keys: std::collections::HashSet<String> = tasks
            .values()
            .map(|rt| name_key(&rt.state.file_name))
            .collect();
        sweep_orphan_parts(
            &state_dir,
            std::slice::from_ref(&downloads_dir),
            &live_keys,
            now_ms(),
            false,
        );
        // A configured max_concurrent of 0 falls back
        // to the core constant; anything else clamps to the
        // settings range 1..=5. A speed limit of 0 is off.
        let max_concurrent = if max_concurrent == 0 {
            u32::try_from(MAX_ACTIVE_TASKS).unwrap_or(3)
        } else {
            max_concurrent.clamp(1, 5)
        };
        let bucket = Arc::new(Mutex::new(TokenBucket::new(
            speed_limit_kbps.saturating_mul(1024),
            now_ms(),
        )));
        let manager = Self {
            shared: Arc::new(Shared {
                process_token,
                inner: Mutex::new(Inner {
                    tasks,
                    order,
                    next_id: max_id.saturating_add(1).max(1),
                    default_connections: if default_connections == 0 {
                        DEFAULT_CONNECTIONS
                    } else {
                        clamp_connections(default_connections)
                    },
                    version: 0,
                    downloads_dir,
                    legacy_downloads_dir: None,
                    state_dir,
                    max_concurrent,
                    speed_limit_kbps: if speed_limit_kbps == 0 {
                        None
                    } else {
                        Some(speed_limit_kbps)
                    },
                }),
                notify,
                bucket,
                shutting_down: AtomicBool::new(false),
            }),
        };
        spawn_claim_heartbeat(&manager.shared);
        // Re-arm the retry timers collected above.
        for (id, attempt, deadline) in pending_retries {
            spawn_retry_timer(manager.shared.clone(), id, attempt, deadline);
        }
        manager
    }

    /// The `EventLoopProxy` form of [`DownloadManager::new`]:
    /// generic over the event type so this module never names
    /// `app::UserEvent` (a private type — see `new`). The app
    /// calls it as `new_with_proxy(proxy.clone(),
    /// || UserEvent::DownloadsChanged, dir, state_dir, n)`.
    pub fn new_with_proxy<E, F>(
        proxy: EventLoopProxy<E>,
        make_event: F,
        downloads_dir: PathBuf,
        state_dir: PathBuf,
        default_connections: u32,
        max_concurrent: u32,
        speed_limit_kbps: u64,
    ) -> Self
    where
        E: Send + 'static,
        F: Fn() -> E + Send + Sync + 'static,
    {
        let notify: NotifyFn = Arc::new(move || {
            let _ = proxy.send_event(make_event());
        });
        Self::new(
            notify,
            downloads_dir,
            state_dir,
            default_connections,
            max_concurrent,
            speed_limit_kbps,
        )
    }

    /// Add a task. The final name is chosen NOW (suggested →
    /// URL-derived → "download", sanitized, deduped against the
    /// target folder AND the other tasks' names) and locked;
    /// the probe's Content-Disposition name may replace it only
    /// before the task first starts (see the supervisor).
    /// `connections == 0` means "the current default". Returns
    /// the task id, or `None` for a non-http(s) URL.
    pub fn add(
        &self,
        url: &str,
        suggested_name: Option<&str>,
        cookies: Vec<CookiePair>,
        connections: u32,
        referer: Option<String>,
    ) -> Option<u64> {
        if !is_downloadable_url(url) || url.chars().count() > MAX_TASK_URL_CHARS {
            crate::log::info("download refused: not an http(s) URL");
            return None;
        }
        let url = strip_url_userinfo(url);
        let url = url.as_str();
        let cookies = sanitize_cookies(cookies);
        // The referer is sanitized at the door, like
        // the URL and the cookies (never logged, either).
        let referer = sanitize_referer(referer);
        let raw_name = match suggested_name {
            Some(s) if !s.trim().is_empty() => sanitize_file_name(s),
            _ => file_name_from_url(url),
        };
        let host = url_host(url).unwrap_or_else(|| "unknown host".to_string());
        // Task-count caps — a page
        // looping download triggers must not be able to pile
        // up unbounded records, state files and queued work.
        // (Checked again after the claims below, in case a
        // racing add landed meanwhile.)
        let (downloads_dir, legacy_dir, state_dir, next_id_hint, taken_name_keys, connections) = {
            let inner = lock(&self.shared.inner);
            if inner.order.len() >= MAX_TASK_RECORDS {
                crate::log::info("download refused: task record cap reached");
                return None;
            }
            let unfinished = inner
                .tasks
                .values()
                .filter(|t| t.state.status != TaskStatus::Complete)
                .count();
            if unfinished >= MAX_UNFINISHED_TASKS {
                crate::log::info("download refused: too many unfinished tasks");
                return None;
            }
            let connections = if connections == 0 {
                inner.default_connections
            } else {
                clamp_connections(connections)
            };
            (
                inner.downloads_dir.clone(),
                inner.legacy_downloads_dir.clone(),
                inner.state_dir.clone(),
                inner.next_id,
                inner
                    .tasks
                    .values()
                    .map(|t| name_key(&t.state.file_name))
                    .collect::<std::collections::HashSet<String>>(),
                connections,
            )
        };
        // Claim the id and reserve the target name
        // BEFORE anything is persisted, against the disk,
        // this manager's tasks, and other processes' fresh
        // name reservations.
        let foreign_names = foreign_reserved_names(&state_dir, &self.shared.process_token);
        let Some((id, name)) = claim_new_task_identity(
            &state_dir,
            &self.shared.process_token,
            next_id_hint,
            &raw_name,
            |candidate| {
                name_taken_in_dirs(&downloads_dir, legacy_dir.as_deref(), candidate)
                    || taken_name_keys.contains(&name_key(candidate))
                    || foreign_names.contains(&name_key(candidate))
            },
        ) else {
            crate::log::info("download refused: too many files with this name");
            return None;
        };
        let mut inner = lock(&self.shared.inner);
        if inner.order.len() >= MAX_TASK_RECORDS
            || inner
                .tasks
                .values()
                .filter(|t| t.state.status != TaskStatus::Complete)
                .count()
                >= MAX_UNFINISHED_TASKS
        {
            drop(inner);
            release_task_claims(&self.shared, id, &name);
            crate::log::info("download refused: task cap reached");
            return None;
        }
        inner.next_id = inner.next_id.max(id.saturating_add(1)).max(1);
        let state = TaskState {
            version: TASK_FILE_VERSION,
            id,
            url: url.to_string(),
            file_name: name,
            total: None,
            etag: None,
            last_modified: None,
            connections,
            status: TaskStatus::Queued,
            added_ms: now_ms(),
            segments: Vec::new(),
            cookies,
            error: None,
            referer,
            sha256: None,
            auto_retries: 0,
            retry_not_before: 0,
            retry_restart: false,
            error_hint: None,
            progress_epoch: 0,
        };
        inner.tasks.insert(
            id,
            TaskRuntime {
                live_downloaded: 0,
                state: state.clone(),
                control: Control::Run,
                speed: SpeedMeter::new(),
                live_planner: None,
                replan_request: None,
                supervisor: None,
                gate: GenerationGate::new(),
                live_gen: Arc::new(AtomicU64::new(0)),
                retry_not_before: 0,
                retry_restart: false,
                refreshing: false,
                foreign: false,
                synced_downloaded: 0,
                pending_queue: false,
            },
        );
        inner.order.push(id);
        drop(inner);
        persist_task(&self.shared, &state);
        crate::log::info(&format!("download added: {host}"));
        bump_and_notify(&self.shared);
        schedule(&self.shared);
        Some(id)
    }

    /// Mirrors `add`'s bookkeeping — userinfo stripped, name
    /// from the suggestion (sanitized) or the URL, deduped
    /// against the folder and the other tasks, BOTH task caps —
    /// but the task is born Failed with the triage reason as
    /// its error, carries no cookies and no segments, and is
    /// NEVER scheduled. It deliberately does NOT gate on
    /// `is_downloadable_url`: a `blob:` URL is exactly the kind
    /// of record this exists for. Returns `None` only when a
    /// cap refuses the record.
    pub fn add_failed(&self, url: &str, suggested_name: Option<&str>, reason: &str) -> Option<u64> {
        let url = strip_url_userinfo(url);
        let url = url.as_str();
        // A rejected URI is never fetched, so only its
        // scheme+host may persist (see
        // `redacted_rejected_uri`): a `data:` payload or a
        // signed token must not sit in the task file, and
        // the record must reload as itself instead of being
        // quarantined for a non-downloadable URL. The name
        // and host below still derive from the original.
        // Mirror `add`'s cap: an overlong downloadable
        // URL persisted intact can exceed the task-file
        // loader cap and quarantine the record. (A
        // non-downloadable URI stores only its redacted
        // scheme+host, however long the original was.)
        if is_downloadable_url(url) && url.chars().count() > MAX_TASK_URL_CHARS {
            crate::log::info("download rejected record refused: URL too long");
            return None;
        }
        let stored_url = if is_downloadable_url(url) {
            url.to_string()
        } else {
            redacted_rejected_uri(url)
        };
        let raw_name = match suggested_name {
            Some(s) if !s.trim().is_empty() => sanitize_file_name(s),
            _ => file_name_from_url(url),
        };
        let host = url_host(url).unwrap_or_else(|| "unknown host".to_string());
        let (downloads_dir, legacy_dir, state_dir, next_id_hint, taken_name_keys, connections) = {
            let inner = lock(&self.shared.inner);
            if inner.order.len() >= MAX_TASK_RECORDS {
                crate::log::info("download rejected record refused: task record cap reached");
                return None;
            }
            let unfinished = inner
                .tasks
                .values()
                .filter(|t| t.state.status != TaskStatus::Complete)
                .count();
            if unfinished >= MAX_UNFINISHED_TASKS {
                crate::log::info("download rejected record refused: too many unfinished tasks");
                return None;
            }
            (
                inner.downloads_dir.clone(),
                inner.legacy_downloads_dir.clone(),
                inner.state_dir.clone(),
                inner.next_id,
                inner
                    .tasks
                    .values()
                    .map(|t| name_key(&t.state.file_name))
                    .collect::<std::collections::HashSet<String>>(),
                inner.default_connections,
            )
        };
        // Same claim-before-persist as `add`.
        let foreign_names = foreign_reserved_names(&state_dir, &self.shared.process_token);
        let Some((id, name)) = claim_new_task_identity(
            &state_dir,
            &self.shared.process_token,
            next_id_hint,
            &raw_name,
            |candidate| {
                name_taken_in_dirs(&downloads_dir, legacy_dir.as_deref(), candidate)
                    || taken_name_keys.contains(&name_key(candidate))
                    || foreign_names.contains(&name_key(candidate))
            },
        ) else {
            crate::log::info("download rejected record refused: too many files with this name");
            return None;
        };
        let mut inner = lock(&self.shared.inner);
        if inner.order.len() >= MAX_TASK_RECORDS
            || inner
                .tasks
                .values()
                .filter(|t| t.state.status != TaskStatus::Complete)
                .count()
                >= MAX_UNFINISHED_TASKS
        {
            drop(inner);
            release_task_claims(&self.shared, id, &name);
            crate::log::info("download rejected record refused: task cap reached");
            return None;
        }
        inner.next_id = inner.next_id.max(id.saturating_add(1)).max(1);
        let state = TaskState {
            version: TASK_FILE_VERSION,
            id,
            url: stored_url,
            file_name: name,
            total: None,
            etag: None,
            last_modified: None,
            connections,
            status: TaskStatus::Failed,
            added_ms: now_ms(),
            segments: Vec::new(),
            cookies: Vec::new(),
            error: Some(reason.chars().take(300).collect()),
            referer: None,
            sha256: None,
            auto_retries: 0,
            retry_not_before: 0,
            retry_restart: false,
            error_hint: None,
            progress_epoch: 0,
        };
        inner.tasks.insert(
            id,
            TaskRuntime {
                live_downloaded: 0,
                state: state.clone(),
                control: Control::Run,
                speed: SpeedMeter::new(),
                live_planner: None,
                replan_request: None,
                supervisor: None,
                gate: GenerationGate::new(),
                live_gen: Arc::new(AtomicU64::new(0)),
                retry_not_before: 0,
                retry_restart: false,
                refreshing: false,
                foreign: false,
                synced_downloaded: 0,
                pending_queue: false,
            },
        );
        inner.order.push(id);
        drop(inner);
        persist_task(&self.shared, &state);
        crate::log::info(&format!("download rejected: {host}"));
        bump_and_notify(&self.shared);
        Some(id)
    }

    /// The locked final file name of one task:
    /// the app's "download started" toast speaks the name
    /// the manager actually deduped and locked at `add`
    /// time, never a second derivation of its own.
    pub fn name_of(&self, id: u64) -> Option<String> {
        let inner = lock(&self.shared.inner);
        inner.tasks.get(&id).map(|t| t.state.file_name.clone())
    }

    /// Pause a task. A queued task parks immediately; a running
    /// task parks HERE, in the manager, in this call the run's
    /// generation is invalidated (its supervisor's remaining
    /// writes are gated out and its workers' sink refuses
    /// further bytes), the live planner is folded into the
    /// state, and the Paused snapshot is persisted before
    /// `pause` returns. Unconfirmed in-flight bytes are simply
    /// not in the folded map and are re-fetched on resume: that
    /// is the intended semantics (progress only ever claims
    /// written, confirmed bytes).
    pub fn pause(&self, id: u64) {
        let mut park_now: Option<TaskState> = None;
        {
            let mut inner = lock(&self.shared.inner);
            // A foreign task is read-only in this process,
            // checked in the same lock hold that mutates:
            // the heartbeat can flip ownership between a
            // separate check and the mutation.
            if let Some(rt) = inner.tasks.get_mut(&id).filter(|rt| !rt.foreign) {
                if rt.pending_queue && matches!(rt.state.status, TaskStatus::Paused) {
                    // A restart / retry / refresh window
                    // parked the task Paused only while it
                    // finishes outside the lock and means to
                    // flip it Queued. This pause is the
                    // user's word over that flip: clear the
                    // flag the flip requires and park for
                    // real.
                    rt.pending_queue = false;
                    rt.control = Control::Pause;
                    park_now = Some(rt.state.clone());
                } else {
                    // Any other pause also retires a stale
                    // window flag, so it can never flip a
                    // later Paused park back to Queued.
                    rt.pending_queue = false;
                    match rt.state.status {
                        TaskStatus::Queued => {
                            rt.state.status = TaskStatus::Paused;
                            park_now = Some(rt.state.clone());
                        }
                        TaskStatus::Downloading => {
                            rt.gate.invalidate();
                            rt.live_gen.store(rt.gate.current(), Ordering::SeqCst);
                            rt.control = Control::Pause;
                            if let Some(planner) = rt.live_planner.take() {
                                lock(&planner).sync_into(&mut rt.state);
                            }
                            rt.state.status = TaskStatus::Paused;
                            rt.live_downloaded = rt.state.downloaded();
                            park_now = Some(rt.state.clone());
                        }
                        // A Failed task with a pending
                        // auto-retry can be paused too — the retry
                        // is cancelled and the row shows as Paused,
                        // not Failed (its error is cleared with the
                        // retry). A Failed task WITHOUT a pending
                        // retry keeps the existing no-op.
                        TaskStatus::Failed if rt.retry_not_before != 0 => {
                            set_runtime_retry(rt, 0, false);
                            rt.state.status = TaskStatus::Paused;
                            rt.state.error = None;
                            rt.state.error_hint = None;
                            park_now = Some(rt.state.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(state) = park_now {
            // The persisted Paused map claims these bytes:
            // the `.part` is durable before the record is.
            let (downloads_dir, legacy_dir) = downloads_dirs(&self.shared);
            let part = part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);
            sync_part_before_persist(&self.shared, id, &state, &part);
            persist_task(&self.shared, &state);
            log_host(&self.shared, id, "download paused");
            bump_and_notify(&self.shared);
            schedule(&self.shared);
        }
    }

    /// Resume a Paused or Failed task (it re-enters the queue;
    /// the scheduler starts it when a slot frees).
    pub fn resume(&self, id: u64) {
        let mut queued: Option<TaskState> = None;
        let mut reconciled: Option<TaskState> = None;
        {
            let mut inner = lock(&self.shared.inner);
            let downloads_dir = inner.downloads_dir.clone();
            let legacy_dir = inner.legacy_downloads_dir.clone();
            // Foreign = read-only here, checked in the
            // mutation's own lock hold (see `pause`).
            if let Some(rt) = inner.tasks.get_mut(&id).filter(|rt| !rt.foreign) {
                // A Paused-at-100% task whose final file
                // is already complete on disk is Complete,
                // not resumable work — promote it instead of
                // re-downloading under a deduped name.
                if matches!(rt.state.status, TaskStatus::Paused)
                    && promote_if_final_present(
                        &mut rt.state,
                        &downloads_dir,
                        legacy_dir.as_deref(),
                    )
                {
                    set_runtime_retry(rt, 0, false);
                    rt.pending_queue = false;
                    rt.live_downloaded = rt.state.downloaded();
                    reconciled = Some(rt.state.clone());
                } else if matches!(rt.state.status, TaskStatus::Paused | TaskStatus::Failed)
                    && is_downloadable_url(&rt.state.url)
                {
                    // A rejected record (redacted non-http(s)
                    // URI) is Failed for display only: queueing
                    // it would fetch the redacted form, fail as
                    // "unsupported URL", and overwrite the real
                    // rejection reason. Refresh link is its way back.
                    rt.state.status = TaskStatus::Queued;
                    rt.state.error = None;
                    // A manual resume is a fresh start
                    // for the auto-retry machinery — full
                    // retry budget again, no pending timer,
                    // no stale hint.
                    rt.state.error_hint = None;
                    rt.state.auto_retries = 0;
                    set_runtime_retry(rt, 0, false);
                    rt.pending_queue = false;
                    rt.control = Control::Run;
                    queued = Some(rt.state.clone());
                }
            }
        }
        if let Some(state) = reconciled {
            // Terminal: the final file reserves the name now.
            release_claim(
                &name_claim_path(
                    &lock(&self.shared.inner).state_dir.clone(),
                    &state.file_name,
                ),
                &self.shared.process_token,
                id,
            );
            persist_task(&self.shared, &state);
            log_host(&self.shared, id, "download reconciled complete on resume");
            bump_and_notify(&self.shared);
            schedule(&self.shared);
            return;
        }
        if let Some(state) = queued {
            persist_task(&self.shared, &state);
            log_host(&self.shared, id, "download resumed");
            bump_and_notify(&self.shared);
            schedule(&self.shared);
        }
    }

    /// Restart a task from zero: only Queued / Paused /
    /// Failed tasks — a Downloading or Complete task is a
    /// no-op. The segment map and every validator are cleared
    /// under the lock, the `.part` is removed outside it, and
    /// the fresh state is persisted before scheduling.
    pub fn restart(&self, id: u64) {
        let mut work: Option<(TaskState, PathBuf)> = None;
        {
            let mut inner = lock(&self.shared.inner);
            let downloads_dir = inner.downloads_dir.clone();
            let legacy_dir = inner.legacy_downloads_dir.clone();
            // Foreign = read-only here, checked in the
            // mutation's own lock hold (see `pause`): the
            // `.part` removal below must never run against
            // a task whose ownership just flipped away.
            if let Some(rt) = inner.tasks.get_mut(&id).filter(|rt| !rt.foreign) {
                if matches!(
                    rt.state.status,
                    TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Failed
                ) && is_downloadable_url(&rt.state.url)
                {
                    let part = part_path_resolved(
                        &downloads_dir,
                        legacy_dir.as_deref(),
                        &rt.state.file_name,
                    );
                    rt.state.segments.clear();
                    rt.state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                    rt.synced_downloaded = 0;
                    rt.state.total = None;
                    rt.state.etag = None;
                    rt.state.last_modified = None;
                    rt.state.sha256 = None;
                    // Non-schedulable until the old .part
                    // is removed and the reset persisted:
                    // Queued here let a concurrent
                    // schedule() start the new run, whose
                    // part the removal below then deleted.
                    rt.state.status = TaskStatus::Paused;
                    rt.state.error = None;
                    rt.state.error_hint = None;
                    rt.state.auto_retries = 0;
                    set_runtime_retry(rt, 0, false);
                    rt.live_downloaded = 0;
                    rt.synced_downloaded = 0;
                    rt.live_planner = None;
                    rt.pending_queue = true;
                    rt.control = Control::Run;
                    work = Some((rt.state.clone(), part));
                }
            }
        }
        if let Some((state, part)) = work {
            let state_dir = lock(&self.shared.inner).state_dir.clone();
            remove_part_file(&state_dir, &part);
            persist_task(&self.shared, &state);
            // Flip to Queued only if the window flag
            // survived: a user pause (or shutdown) in the
            // window cleared it and must not be overridden.
            flip_pending_queue(&self.shared, id, state.progress_epoch);
            log_host(&self.shared, id, "download restarted");
            bump_and_notify(&self.shared);
            schedule(&self.shared);
        }
    }

    /// Rebind a task to a fresh URL: only Failed /
    /// Paused / Queued tasks (a Downloading or Complete task
    /// is a no-op), and only one refresh per task at a time.
    /// The probe runs on a spawned thread (no lock is held
    /// across it); the core's `refresh_decision` decides
    /// resume-vs-restart from the saved state and the probe
    /// facts. The file NAME never changes here — the
    /// disposition rename only happens pre-first-start inside
    /// `run_task`.
    pub fn refresh_link(&self, id: u64, new_url: &str) {
        if !is_downloadable_url(new_url) || new_url.chars().count() > MAX_TASK_URL_CHARS {
            crate::log::info("download refresh refused: not an http(s) URL");
            return;
        }
        let new_url = strip_url_userinfo(new_url);
        let mut start: Option<(TaskState, Vec<CookiePair>)> = None;
        {
            let mut inner = lock(&self.shared.inner);
            // Foreign = read-only here, checked in the
            // mutation's own lock hold (see `pause`).
            if let Some(rt) = inner.tasks.get_mut(&id).filter(|rt| !rt.foreign) {
                if rt.refreshing {
                    return;
                }
                if matches!(
                    rt.state.status,
                    TaskStatus::Failed | TaskStatus::Paused | TaskStatus::Queued
                ) {
                    rt.refreshing = true;
                    let cookies = rt.state.cookies.clone();
                    start = Some((rt.state.clone(), cookies));
                }
            }
        }
        let Some((snapshot, cookies)) = start else {
            return;
        };
        bump_and_notify(&self.shared);
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            refresh_link_thread(shared, id, snapshot, cookies, new_url);
        });
    }

    /// Delete a task AND its file: a Downloading task
    /// is a no-op. Complete: the finished file is removed,
    /// then the record + state file (mirroring `cancel`'s
    /// bookkeeping). Failed / Paused / Queued: the `.part`
    /// is removed with the record.
    pub fn delete_file(&self, id: u64) {
        enum After {
            Nothing,
            RemoveNow {
                file: PathBuf,
                // A `.part` removal also drops its orphan
                // registry entry; a finished file's removal
                // must not (its name may end in `.part`
                // itself).
                is_part: bool,
                host: String,
                name: String,
            },
        }
        let after = {
            let mut inner = lock(&self.shared.inner);
            let downloads_dir = inner.downloads_dir.clone();
            let legacy_dir = inner.legacy_downloads_dir.clone();
            // Foreign = read-only here, checked in the
            // same lock hold that removes the record (see
            // `pause`): the file deletion below must never
            // run against a task whose ownership just
            // flipped to another process.
            match inner.tasks.get(&id) {
                Some(rt) if rt.foreign => After::Nothing,
                Some(rt) => {
                    if matches!(rt.state.status, TaskStatus::Downloading) {
                        After::Nothing
                    } else {
                        let host =
                            url_host(&rt.state.url).unwrap_or_else(|| "unknown host".to_string());
                        let is_part = !matches!(rt.state.status, TaskStatus::Complete);
                        let file = if matches!(rt.state.status, TaskStatus::Complete) {
                            resolve_task_file(
                                &downloads_dir,
                                legacy_dir.as_deref(),
                                &rt.state.file_name,
                            )
                        } else {
                            part_path_resolved(
                                &downloads_dir,
                                legacy_dir.as_deref(),
                                &rt.state.file_name,
                            )
                        };
                        let name = rt.state.file_name.clone();
                        inner.tasks.remove(&id);
                        inner.order.retain(|t| *t != id);
                        After::RemoveNow {
                            file,
                            is_part,
                            host,
                            name,
                        }
                    }
                }
                None => After::Nothing,
            }
        };
        if let After::RemoveNow {
            file,
            is_part,
            host,
            name,
        } = after
        {
            let state_dir = lock(&self.shared.inner).state_dir.clone();
            if is_part {
                remove_part_file(&state_dir, &file);
            } else {
                let _ = std::fs::remove_file(file);
            }
            delete_task_file(&state_dir, id);
            release_task_claims(&self.shared, id, &name);
            crate::log::info(&format!("download deleted: {host}"));
            bump_and_notify(&self.shared);
            schedule(&self.shared);
        }
    }

    /// Remove every Complete record + its state file.
    /// The finished FILES stay on disk.
    pub fn clear_completed(&self) {
        let ids: Vec<u64> = {
            let mut inner = lock(&self.shared.inner);
            let ids: Vec<u64> = inner
                .tasks
                .values()
                .filter(|t| !t.foreign && matches!(t.state.status, TaskStatus::Complete))
                .map(|t| t.state.id)
                .collect();
            for id in &ids {
                inner.tasks.remove(id);
            }
            inner.order.retain(|t| !ids.contains(t));
            ids
        };
        if ids.is_empty() {
            return;
        }
        let state_dir = lock(&self.shared.inner).state_dir.clone();
        for id in &ids {
            delete_task_file(&state_dir, *id);
            release_claim(
                &claim_path(&state_dir, *id),
                &self.shared.process_token,
                *id,
            );
        }
        crate::log::info(&format!("downloads cleared completed: {}", ids.len()));
        bump_and_notify(&self.shared);
    }

    /// Remove every Complete / Failed / Paused / Queued
    /// record + state file: the `.part` files of the
    /// unfinished ones are deleted, finished files stay, and
    /// Downloading tasks are untouched.
    pub fn clear_all(&self) {
        let (ids, parts, names): (Vec<u64>, Vec<PathBuf>, Vec<String>) = {
            let mut inner = lock(&self.shared.inner);
            let downloads_dir = inner.downloads_dir.clone();
            let legacy_dir = inner.legacy_downloads_dir.clone();
            let mut ids: Vec<u64> = Vec::new();
            let mut parts: Vec<PathBuf> = Vec::new();
            let mut names: Vec<String> = Vec::new();
            for rt in inner.tasks.values() {
                if rt.foreign {
                    continue;
                }
                match rt.state.status {
                    TaskStatus::Downloading => {}
                    TaskStatus::Complete => {
                        ids.push(rt.state.id);
                        names.push(rt.state.file_name.clone());
                    }
                    TaskStatus::Failed | TaskStatus::Paused | TaskStatus::Queued => {
                        ids.push(rt.state.id);
                        names.push(rt.state.file_name.clone());
                        parts.push(part_path_resolved(
                            &downloads_dir,
                            legacy_dir.as_deref(),
                            &rt.state.file_name,
                        ));
                    }
                }
            }
            for id in &ids {
                inner.tasks.remove(id);
            }
            inner.order.retain(|t| !ids.contains(t));
            (ids, parts, names)
        };
        if ids.is_empty() {
            return;
        }
        let state_dir = lock(&self.shared.inner).state_dir.clone();
        for part in &parts {
            remove_part_file(&state_dir, part);
        }
        for (id, name) in ids.iter().zip(names.iter()) {
            delete_task_file(&state_dir, *id);
            release_task_claims(&self.shared, *id, name);
        }
        crate::log::info(&format!("downloads cleared: {}", ids.len()));
        bump_and_notify(&self.shared);
    }

    /// The finished file's path for a Complete task;
    /// `None` for every other status (and unknown ids).
    pub fn completed_path(&self, id: u64) -> Option<PathBuf> {
        let inner = lock(&self.shared.inner);
        let rt = inner.tasks.get(&id)?;
        if matches!(rt.state.status, TaskStatus::Complete) {
            Some(resolve_task_file(
                &inner.downloads_dir,
                inner.legacy_downloads_dir.as_deref(),
                &rt.state.file_name,
            ))
        } else {
            None
        }
    }

    /// Set how many tasks may Download at once,
    /// clamped to 1..=5, then schedule — raising the cap may
    /// start queued work at once.
    pub fn set_max_concurrent(&self, n: u32) {
        let n = n.clamp(1, 5);
        let changed = {
            let mut inner = lock(&self.shared.inner);
            let changed = inner.max_concurrent != n;
            inner.max_concurrent = n;
            changed
        };
        if changed {
            bump_and_notify(&self.shared);
        }
        schedule(&self.shared);
    }

    /// The current concurrent-download cap.
    #[allow(dead_code)]
    pub fn max_concurrent(&self) -> u32 {
        lock(&self.shared.inner).max_concurrent
    }

    /// Set the manager-wide speed limit: `None` (or a
    /// kbps of 0 at construction) is off. The bucket's rate
    /// is bytes/sec (kbps × 1024).
    pub fn set_speed_limit(&self, kbps: Option<u64>) {
        // Some(0) is off, spelled None like construction.
        let kbps = kbps.filter(|k| *k > 0);
        let changed = {
            let mut inner = lock(&self.shared.inner);
            let changed = inner.speed_limit_kbps != kbps;
            inner.speed_limit_kbps = kbps;
            changed
        };
        {
            let mut bucket = lock(&self.shared.bucket);
            bucket.set_rate(kbps.map_or(0, |k| k.saturating_mul(1024)), now_ms());
        }
        if changed {
            bump_and_notify(&self.shared);
        }
    }

    /// The current speed limit in kbps; `None` = off.
    #[allow(dead_code)]
    pub fn speed_limit_kbps(&self) -> Option<u64> {
        lock(&self.shared.inner).speed_limit_kbps
    }

    /// Cancel a task. Complete: only the record is removed — the finished file stays.
    pub fn cancel(&self, id: u64) {
        enum After {
            Nothing,
            RemoveNow {
                part: Option<PathBuf>,
                host: String,
                name: String,
            },
        }
        let after = {
            let mut inner = lock(&self.shared.inner);
            let downloads_dir = inner.downloads_dir.clone();
            let legacy_dir = inner.legacy_downloads_dir.clone();
            // Foreign = read-only here, checked in the
            // same lock hold that removes the record (see
            // `pause`): the `.part`/record deletion below
            // must never run against a task whose ownership
            // just flipped to another process.
            match inner.tasks.get_mut(&id) {
                Some(rt) if rt.foreign => After::Nothing,
                Some(rt) => {
                    // A running task is cancelled HERE, in the
                    // manager, in this lock hold — its
                    // generation is invalidated (the retiring
                    // supervisor is gated out, its workers' sink
                    // refuses further writes) and the record is
                    // removed at once, instead of waiting for
                    // the supervisor to notice. Deleting the
                    // `.part` below succeeds even while a stale
                    // worker still holds it open (std opens with
                    // FILE_SHARE_DELETE on Windows), and the
                    // sink gate refuses its further writes
                    // anyway.
                    if matches!(rt.state.status, TaskStatus::Downloading) {
                        rt.gate.invalidate();
                        rt.live_gen.store(rt.gate.current(), Ordering::SeqCst);
                        rt.control = Control::Cancel;
                    }
                    let host =
                        url_host(&rt.state.url).unwrap_or_else(|| "unknown host".to_string());
                    let part = if matches!(rt.state.status, TaskStatus::Complete) {
                        None
                    } else {
                        Some(part_path_resolved(
                            &downloads_dir,
                            legacy_dir.as_deref(),
                            &rt.state.file_name,
                        ))
                    };
                    let name = rt.state.file_name.clone();
                    inner.tasks.remove(&id);
                    inner.order.retain(|t| *t != id);
                    After::RemoveNow { part, host, name }
                }
                None => After::Nothing,
            }
        };
        if let After::RemoveNow { part, host, name } = after {
            let state_dir = lock(&self.shared.inner).state_dir.clone();
            if let Some(part) = part {
                remove_part_file(&state_dir, &part);
            }
            delete_task_file(&state_dir, id);
            release_task_claims(&self.shared, id, &name);
            crate::log::info(&format!("download cancelled: {host}"));
            bump_and_notify(&self.shared);
            schedule(&self.shared);
        }
    }

    /// Change a task's connection count (the rule is in the
    /// module doc): queued → the plan at start; running → the
    /// supervisor re-plans the not-yet-started ranges at its
    /// next tick; paused/failed → the plan at resume.
    pub fn set_connections(&self, id: u64, n: u32) {
        let n = clamp_connections(n);
        let mut persist: Option<TaskState> = None;
        {
            let mut inner = lock(&self.shared.inner);
            // Foreign = read-only here, checked in the
            // mutation's own lock hold (see `pause`).
            if let Some(rt) = inner.tasks.get_mut(&id).filter(|rt| !rt.foreign) {
                if rt.state.connections != n {
                    rt.state.connections = n;
                    if matches!(rt.state.status, TaskStatus::Downloading) {
                        rt.replan_request = Some(n);
                        // No persist here: rt.state is the
                        // phase-start snapshot, and persisting
                        // it would regress the mid-phase
                        // progress record. The supervisor's
                        // next snapshot carries the new count
                        // (preserve_live_connections).
                    } else {
                        persist = Some(rt.state.clone());
                    }
                }
            }
        }
        if let Some(state) = persist {
            persist_task(&self.shared, &state);
            bump_and_notify(&self.shared);
        }
    }

    /// Change the default connection count for FUTURE tasks
    /// (the app persists it in its own state; the manager only
    /// mirrors it so `add` can use it).
    pub fn set_default_connections(&self, n: u32) {
        let n = if n == 0 {
            DEFAULT_CONNECTIONS
        } else {
            clamp_connections(n)
        };
        let mut inner = lock(&self.shared.inner);
        if inner.default_connections != n {
            inner.default_connections = n;
            drop(inner);
            bump_and_notify(&self.shared);
        }
    }

    /// Render data for every task, newest first.
    pub fn views(&self) -> Vec<DownloadView> {
        let now = now_ms();
        let inner = lock(&self.shared.inner);
        let mut out: Vec<DownloadView> = Vec::with_capacity(inner.order.len());
        for id in inner.order.iter().rev() {
            let Some(rt) = inner.tasks.get(id) else {
                continue;
            };
            let st = &rt.state;
            let downloaded = if matches!(st.status, TaskStatus::Downloading) {
                rt.live_downloaded
            } else {
                st.downloaded()
            };
            let total = st.total;
            let rate = if matches!(st.status, TaskStatus::Downloading) {
                rt.speed.rate(now)
            } else {
                0.0
            };
            let dl_text = humanize_bytes(downloaded);
            let size_text = match total {
                Some(t) => humanize_bytes(t),
                None => "Unknown size".to_string(),
            };
            // A Failed task with a pending auto-retry
            // carries the countdown in `retry_text` (seconds
            // remaining, ceil, min 1) — its own slot;
            // `detail_text` below always
            // stays the byte-progress detail.
            // The deadline source is the runtime
            // mirror for owned tasks; for a FOREIGN task the
            // persisted record is the only source (its owner
            // keeps it current), so its row still shows the
            // owner's pending retry read-only.
            let (retry_deadline, retry_restart_flag) = if rt.foreign {
                (st.retry_not_before, st.retry_restart)
            } else {
                (rt.retry_not_before, rt.retry_restart)
            };
            let retry_pending = matches!(st.status, TaskStatus::Failed) && retry_deadline != 0;
            let retry_text = if retry_pending {
                let remaining_ms = retry_deadline.saturating_sub(now);
                let secs = remaining_ms.saturating_add(999) / 1000;
                let secs = secs.max(1);
                if retry_restart_flag {
                    Some(format!(
                        "Restarting in {secs} · attempt {} of {AUTO_RETRY_MAX}",
                        st.auto_retries
                    ))
                } else {
                    Some(format!(
                        "Retrying in {secs} · attempt {} of {AUTO_RETRY_MAX}",
                        st.auto_retries
                    ))
                }
            } else {
                None
            };
            // The ETA is computed ONCE for a Downloading
            // task and used for both the detail text and the
            // exposed `eta_secs` field; every other status
            // exposes `None`.
            let eta_secs = if matches!(st.status, TaskStatus::Downloading) {
                eta_seconds(total, downloaded, rate)
            } else {
                None
            };
            let speed_bps =
                if matches!(st.status, TaskStatus::Downloading) && rate.is_finite() && rate > 0.0 {
                    Some(rate.round() as u64)
                } else {
                    None
                };
            let detail_text = match st.status {
                TaskStatus::Downloading => {
                    let speed = speed_text(rate);
                    match (total, eta_secs) {
                        (Some(_), Some(eta)) => format!(
                            "{dl_text} of {size_text} · {speed} · {} left",
                            eta_text(Some(eta))
                        ),
                        (Some(_), None) => format!("{dl_text} of {size_text} · {speed}"),
                        (None, _) => format!("{dl_text} · {speed}"),
                    }
                }
                TaskStatus::Queued => match total {
                    Some(_) if downloaded > 0 => {
                        format!("{dl_text} of {size_text} · Queued")
                    }
                    _ => format!("{size_text} · Queued"),
                },
                TaskStatus::Paused => match total {
                    Some(_) => format!("{dl_text} of {size_text} · Paused"),
                    None => format!("{dl_text} · Paused"),
                },
                TaskStatus::Complete => humanize_bytes(total.unwrap_or(downloaded)),
                TaskStatus::Failed => match total {
                    Some(_) => format!("{dl_text} of {size_text} · Failed"),
                    None => format!("{dl_text} · Failed"),
                },
            };
            // The renderers own the presentation now: the page
            // shows detail + the countdown as separate lines;
            // the popover's single detail slot prefers the
            // countdown.
            out.push(DownloadView {
                id: st.id,
                name: st.file_name.clone(),
                host: url_host(&st.url).unwrap_or_default(),
                status: st.status,
                total,
                downloaded,
                percent: percent(downloaded, total),
                size_text,
                detail_text,
                connections: st.connections,
                error: st.error.clone(),
                url: st.url.clone(),
                added_ms: st.added_ms,
                sha256: st.sha256.clone(),
                hint: st.error_hint.clone(),
                retry_text,
                retry_pending,
                refreshing: rt.refreshing,
                speed_bps,
                eta_secs,
                foreign: rt.foreign,
            });
        }
        out
    }

    /// How many tasks are Downloading right now.
    pub fn active_count(&self) -> usize {
        let inner = lock(&self.shared.inner);
        inner
            .tasks
            .values()
            .filter(|t| matches!(t.state.status, TaskStatus::Downloading))
            .count()
    }

    /// Change counter: bumps on every visible change, in step
    /// with the notifier (the app's snapshot signature folds it).
    pub fn version(&self) -> u64 {
        lock(&self.shared.inner).version
    }

    pub fn downloads_dir(&self) -> PathBuf {
        lock(&self.shared.inner).downloads_dir.clone()
    }

    /// An empty path, or one equal to the current downloads
    /// folder, is stored as `None` (no fallback needed). New
    /// downloads never land there; only lookups for EXISTING
    /// task files use it.
    pub fn set_legacy_downloads_dir(&self, dir: Option<PathBuf>) {
        let sweep = {
            let mut inner = lock(&self.shared.inner);
            inner.legacy_downloads_dir =
                dir.filter(|p| !p.as_os_str().is_empty() && *p != inner.downloads_dir);
            inner.legacy_downloads_dir.clone().map(|legacy| {
                let live_keys: std::collections::HashSet<String> = inner
                    .tasks
                    .values()
                    .map(|rt| name_key(&rt.state.file_name))
                    .collect();
                (
                    inner.state_dir.clone(),
                    vec![inner.downloads_dir.clone(), legacy],
                    live_keys,
                )
            })
        };
        // The sweep does disk IO (and takes the registry
        // lock): it runs after the manager lock is dropped.
        if let Some((state_dir, dirs, live_keys)) = sweep {
            sweep_orphan_parts(&state_dir, &dirs, &live_keys, now_ms(), true);
        }
    }

    pub fn legacy_downloads_dir(&self) -> Option<PathBuf> {
        lock(&self.shared.inner).legacy_downloads_dir.clone()
    }

    /// Shutdown path (the app's WinClose arm calls this before
    /// teardown): set every running task's control to Pause and
    /// SYNCHRONOUSLY persist every task's state, snapshotting
    /// running tasks from their live planners. The supervisor
    /// threads are not joined — the process is leaving — but
    /// the disk state is exact, because progress only ever
    /// advances after bytes are written.
    pub fn pause_all_and_persist(&self) {
        // First, before any snapshot or release: the claim
        // heartbeat must not write another claim from here
        // on. The flushes below can take over a second, and
        // a beat landing after the release would recreate
        // the claims — a quick reopen would then see its
        // own downloads as foreign until they went stale.
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        let mut owned_claims: Vec<(u64, String)> = Vec::new();
        let snapshots: Vec<TaskState> = {
            let mut inner = lock(&self.shared.inner);
            let mut out = Vec::with_capacity(inner.tasks.len());
            for rt in inner.tasks.values_mut() {
                // A foreign task is not ours to park or
                // persist — its owner handles its shutdown.
                if rt.foreign {
                    continue;
                }
                owned_claims.push((rt.state.id, rt.state.file_name.clone()));
                if rt.pending_queue {
                    // A window park must not flip back to
                    // Queued after the shutdown snapshot:
                    // clear its flag and park the control.
                    // (The flip also refuses while
                    // `shutting_down` is set.)
                    rt.pending_queue = false;
                    rt.control = Control::Pause;
                }
                if matches!(rt.state.status, TaskStatus::Downloading) {
                    rt.control = Control::Pause;
                    // Invalidate the run
                    // generation too, so a dying supervisor
                    // cannot persist over the snapshots taken
                    // here (its state writes are gated on the
                    // token this retires).
                    rt.gate.invalidate();
                    rt.live_gen.store(rt.gate.current(), Ordering::SeqCst);
                }
                let mut state = rt.state.clone();
                if let Some(planner) = &rt.live_planner {
                    lock(planner).sync_into(&mut state);
                }
                // The parked status must
                // not depend on a live planner existing — a
                // task still in its probe window persisted as
                // Downloading (the next launch's loader parks
                // it anyway, but the disk state should be exact
                // at shutdown, not eventually).
                if matches!(state.status, TaskStatus::Downloading) {
                    state.status = TaskStatus::Paused;
                }
                out.push(state);
            }
            out
        };
        let (downloads_dir, legacy_dir) = downloads_dirs(&self.shared);
        for state in &snapshots {
            // Each unfinished task's `.part` is fsynced
            // before its snapshot persists, so a power loss
            // at shutdown cannot leave a record claiming
            // bytes that became zeros.
            if !matches!(state.status, TaskStatus::Complete) {
                let part =
                    part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);
                sync_part_before_persist(&self.shared, state.id, state, &part);
            }
            persist_task(&self.shared, state);
        }
        // A crash cannot do this — that is what the stale
        // horizon is for — but a clean shutdown can and must.
        for (id, name) in &owned_claims {
            release_task_claims(&self.shared, *id, name);
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn downloads_dirs(shared: &Arc<Shared>) -> (PathBuf, Option<PathBuf>) {
    let inner = lock(&shared.inner);
    (
        inner.downloads_dir.clone(),
        inner.legacy_downloads_dir.clone(),
    )
}

fn part_path_resolved(downloads_dir: &Path, legacy_dir: Option<&Path>, file_name: &str) -> PathBuf {
    resolve_task_part_file(downloads_dir, legacy_dir, file_name)
}

fn bump_and_notify(shared: &Arc<Shared>) {
    {
        let mut inner = lock(&shared.inner);
        inner.version = inner.version.wrapping_add(1);
    }
    (shared.notify)();
}

/// Fsync a `.part` file's data: the
/// ordering law behind `save_task`'s own fsync — bytes on
/// disk must be durable before any persisted record that
/// claims them. Best-effort with a log line: a sync error
/// is news, but it must not wedge the manager.
fn sync_part_file(part: &Path) -> bool {
    // The handle must carry WRITE access: on Windows
    // `sync_all` is FlushFileBuffers, which refuses a
    // read-only handle every time (the migration copy
    // learned this first) — a read-only open here meant
    // the .part was never actually synced on Windows,
    // while Linux tests passed because fsync accepts a
    // read-only fd there.
    match std::fs::OpenOptions::new().write(true).open(part) {
        Ok(f) => match f.sync_all() {
            Ok(()) => true,
            Err(e) => {
                crate::log::error(&format!("download part fsync failed: {e}"));
                false
            }
        },
        Err(e) => {
            crate::log::error(&format!("download part fsync open failed: {e}"));
            false
        }
    }
}

/// Fsync the `.part` before a progress persist, but only
/// when progress advanced past the last sync's watermark:
/// the persisted segment map must never claim bytes a power
/// loss can take back, and the cadence stays one sync per
/// persisted advance instead of one per tick. This is the
/// fast path only — `persist_task` itself re-checks the
/// watermark and caps the persisted progress when a sync
/// fails, so no caller can claim unsynced bytes by
/// forgetting (or failing) this call.
fn sync_part_before_persist(shared: &Arc<Shared>, id: u64, state: &TaskState, part: &Path) {
    let downloaded = state.downloaded();
    if downloaded == 0 {
        return;
    }
    let advanced = {
        let inner = lock(&shared.inner);
        inner.tasks.get(&id).is_some_and(|rt| {
            // A snapshot from before a progress reset
            // syncs nothing and raises no watermark: the
            // bytes it claims were discarded with the old
            // `.part`.
            rt.state.progress_epoch == state.progress_epoch && rt.synced_downloaded < downloaded
        })
    };
    if !advanced || !part.exists() {
        return;
    }
    if !sync_part_file(part) {
        // The watermark must not advance past bytes that
        // are not durable: the next persist retries the
        // sync instead of claiming them forever.
        return;
    }
    let mut inner = lock(&shared.inner);
    if let Some(rt) = inner.tasks.get_mut(&id) {
        // The reset may have landed during the fsync:
        // raising the watermark now would vouch for the
        // fresh run's unsynced bytes.
        if rt.state.progress_epoch == state.progress_epoch {
            rt.synced_downloaded = rt.synced_downloaded.max(downloaded);
        }
    }
}

/// The log-safe shape of a file name: its extension class
/// (`.bin`) or `no extension`. Log lines carry this plus a
/// size or a task id, never the name itself — a downloaded
/// file's name can be a token or a sensitive document title.
fn extension_class(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.chars().count() <= 10
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            format!(".{}", ext.to_ascii_lowercase())
        }
        _ => "no extension".to_string(),
    }
}

fn orphan_registry_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ORPHAN_REGISTRY_FILE)
}

/// One registry entry is one plain `.part` file name: no
/// path separators, no controls, a non-empty stem. Anything
/// else in the file makes the whole registry corrupt.
fn orphan_registry_entry_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && name
            .strip_suffix(".part")
            .is_some_and(|stem| !stem.is_empty())
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

/// Load the orphan registry: the `.part` names Pico proves
/// it created. `None` is absent OR corrupt — the sweep
/// treats both the same way and deletes nothing, because
/// without the registry there is no ownership proof.
fn load_orphan_registry(state_dir: &Path) -> Option<std::collections::HashSet<String>> {
    let path = orphan_registry_path(state_dir);
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > ORPHAN_REGISTRY_MAX_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let mut lines = text.lines();
    if lines.next() != Some(ORPHAN_REGISTRY_HEADER) {
        return None;
    }
    let mut out = std::collections::HashSet::new();
    for line in lines {
        if !orphan_registry_entry_is_valid(line) {
            return None;
        }
        out.insert(line.to_string());
        if out.len() > ORPHAN_REGISTRY_MAX_ENTRIES {
            return None;
        }
    }
    Some(out)
}

/// Persist the registry atomically (temp sibling, fsync,
/// durable replace), entries sorted for a stable file.
fn write_orphan_registry(state_dir: &Path, entries: &std::collections::HashSet<String>) {
    static REGISTRY_SEQ: AtomicU64 = AtomicU64::new(0);
    let mut names: Vec<&String> = entries.iter().collect();
    names.sort();
    let mut text = String::from(ORPHAN_REGISTRY_HEADER);
    text.push('\n');
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    let seq = REGISTRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = state_dir.join(format!(
        "{ORPHAN_REGISTRY_FILE}.tmp-{}-{seq}",
        std::process::id()
    ));
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        });
    if written.is_err()
        || pico_core::core::persist::durable_replace(&tmp, &orphan_registry_path(state_dir))
            .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        crate::log::error("download orphan registry save failed");
    }
}

/// Record a `.part` name Pico is about to create. The
/// registry lock serializes the read-modify-write across
/// processes; when it cannot be held the update proceeds
/// anyway — a lost entry only means that orphan is never
/// reaped, never that a foreign file is deleted. A corrupt
/// registry is replaced with a fresh one holding just the
/// new entry: the forgotten entries' parts simply survive.
fn register_orphan_part(state_dir: &Path, part_name: &str) {
    if !orphan_registry_entry_is_valid(part_name) {
        return;
    }
    let _lock = SaveLock::acquire_named(state_dir, "orphan-registry.lock");
    let mut entries = load_orphan_registry(state_dir).unwrap_or_default();
    if entries.iter().any(|e| name_key(e) == name_key(part_name)) {
        return;
    }
    entries.insert(part_name.to_string());
    write_orphan_registry(state_dir, &entries);
}

/// Drop a `.part` name from the registry when its task
/// finalizes, cancels, or is deleted. An absent or corrupt
/// registry is left exactly as it is.
fn unregister_orphan_part(state_dir: &Path, part_name: &str) {
    let _lock = SaveLock::acquire_named(state_dir, "orphan-registry.lock");
    let Some(mut entries) = load_orphan_registry(state_dir) else {
        return;
    };
    let before = entries.len();
    entries.retain(|e| name_key(e) != name_key(part_name));
    if entries.len() != before {
        write_orphan_registry(state_dir, &entries);
    }
}

/// Remove a task's `.part` and its registry entry together:
/// every path that deletes a part goes through here, so the
/// registry never vouches for a file Pico already removed.
fn remove_part_file(state_dir: &Path, part: &Path) {
    match std::fs::remove_file(part) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Removal failed (locked by another process): keep
        // the registry entry, or the leftover part becomes
        // permanently untracked and unsweepable.
        Err(_) => return,
    }
    if let Some(name) = part.file_name().and_then(|n| n.to_str()) {
        unregister_orphan_part(state_dir, name);
    }
}

/// Reap orphaned `.part` files Pico can prove it created.
/// The downloads folder is the user's general folder, so age
/// alone is never ownership: only names in the persisted
/// orphan registry are candidates, only past the 24-hour
/// grace, and only when no live task — this manager's, a
/// task record still on disk, or a fresh name reservation
/// from another process — holds the name. An absent or
/// corrupt registry deletes nothing. Entries whose file is
/// gone from every swept folder are pruned only when
/// `prune_gone` says `dirs` is every folder a part can
/// live in: the startup sweep knows only the downloads
/// folder (the legacy folder is set after construction),
/// and pruning there would forget a legacy orphan before
/// its folder is ever swept.
fn sweep_orphan_parts(
    state_dir: &Path,
    dirs: &[PathBuf],
    live_keys: &std::collections::HashSet<String>,
    now: u64,
    prune_gone: bool,
) {
    if dirs.is_empty() {
        return;
    }
    let _lock = SaveLock::acquire_named(state_dir, "orphan-registry.lock");
    let Some(entries) = load_orphan_registry(state_dir) else {
        return;
    };
    let mut live: std::collections::HashSet<String> = live_keys.clone();
    for task in load_tasks(state_dir) {
        live.insert(name_key(&task.file_name));
    }
    // An empty token matches no claim, so this returns every
    // fresh reservation: a name another live process holds
    // is never swept from under it.
    live.extend(foreign_reserved_names(state_dir, ""));
    let mut kept = std::collections::HashSet::new();
    let mut changed = false;
    for entry in &entries {
        let stem = entry.strip_suffix(".part").unwrap_or(entry);
        if !live.contains(&name_key(stem)) {
            for dir in dirs {
                let path = dir.join(entry);
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(now, |d| d.as_millis() as u64);
                if now.saturating_sub(mtime_ms) < ORPHAN_PART_GRACE_MS {
                    continue;
                }
                let size = meta.len();
                if std::fs::remove_file(&path).is_ok() {
                    crate::log::info(&format!(
                        "download orphan .part reaped: {size} bytes ({})",
                        extension_class(stem)
                    ));
                }
            }
        }
        if !prune_gone || dirs.iter().any(|dir| dir.join(entry).exists()) {
            kept.insert(entry.clone());
        } else {
            changed = true;
        }
    }
    if changed {
        write_orphan_registry(state_dir, &kept);
    }
}

// ---------------------------------------------------------------------------
// Cross-process ownership claims
//
// Two Pico processes share one task state dir and one
// downloads folder (there is no single-instance mutex, by
// design). Ownership is therefore claimed per task on
// disk: `<id>.claim` in the state dir names the owning
// process (pid + nonce token) and is heartbeat-refreshed
// by the owner for its manager's whole lifetime, so a
// live owner never goes stale and a dead owner's claims
// become reapable after CLAIM_STALE_MS. A second,
// name-keyed claim (`name-<sha256(name)>.nclaim`) reserves
// the target file name for every non-terminal task, so two
// processes can never pick the same `.part`. A task whose
// claim is held fresh by another process loads as FOREIGN:
// visible in views, but no verb mutates it and no persist
// writes it from this process.
// ---------------------------------------------------------------------------

fn claim_path(state_dir: &Path, id: u64) -> PathBuf {
    state_dir.join(format!("{id}.claim"))
}

fn name_claim_path(state_dir: &Path, name: &str) -> PathBuf {
    // The hash folds case: `File.bin` and `file.bin` are one
    // name on the downloads filesystem, so they share one
    // reservation file.
    state_dir.join(format!(
        "name-{}.nclaim",
        sha256_hex(name_key(name).as_bytes())
    ))
}

#[derive(Debug, Clone)]
struct ClaimInfo {
    token: String,
    heartbeat_ms: u64,
    id: u64,
    name: String,
}

fn claim_content(token: &str, heartbeat_ms: u64, id: u64, name: &str) -> String {
    format!("{token}\n{heartbeat_ms}\n{id}\n{name}\n")
}

fn parse_claim(text: &str) -> Option<ClaimInfo> {
    let mut lines = text.lines();
    let token = lines.next()?.trim().to_string();
    if token.is_empty() {
        return None;
    }
    let heartbeat_ms: u64 = lines.next()?.trim().parse().ok()?;
    let id: u64 = lines
        .next()
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0);
    let name = lines.next().unwrap_or("").to_string();
    Some(ClaimInfo {
        token,
        heartbeat_ms,
        id,
        name,
    })
}

fn read_claim(path: &Path) -> Option<ClaimInfo> {
    // Bounded: a claim is four short lines; a planted huge
    // claim file must not OOM every heartbeat beat.
    read_small_text(path).and_then(|t| parse_claim(&t))
}

/// Is a heartbeat stale at `now`: older than the stale
/// horizon, or implausibly far in the future. A heartbeat
/// ahead of now by more than the skew allowance is a clock
/// rollback or a crafted claim — without this arm it would
/// saturate the age at zero and never go stale.
fn heartbeat_stale(heartbeat_ms: u64, now: u64) -> bool {
    heartbeat_ms > now.saturating_add(CLAIM_CLOCK_SKEW_MS)
        || now.saturating_sub(heartbeat_ms) > CLAIM_STALE_MS
}

/// Is the claim at `path` reapable: stale heartbeat, or an
/// unparseable file whose mtime is older than the stale
/// horizon (a torn write from a live process has a fresh
/// mtime and is never reaped). A future mtime past the skew
/// allowance is stale for the same reason a future
/// heartbeat is.
fn claim_file_stale(path: &Path, now: u64) -> bool {
    match read_claim(path) {
        Some(info) => heartbeat_stale(info.heartbeat_ms, now),
        None => std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|d| heartbeat_stale(d.as_millis() as u64, now)),
    }
}

fn write_claim_new(path: &Path, content: &str) -> bool {
    use std::io::Write;
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut f) => f.write_all(content.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// Try to claim `path` for `token`. Atomic: the claim file
/// is created with `create_new`; an existing FRESH claim
/// owned by another token refuses; an existing STALE claim
/// is reaped under the state dir's SaveLock (which
/// serializes the check-remove-create window across
/// processes) and then claimed.
fn try_claim(state_dir: &Path, path: &Path, token: &str, id: u64, name: &str) -> bool {
    let now = now_ms();
    if write_claim_new(path, &claim_content(token, now, id, name)) {
        return true;
    }
    match read_claim(path) {
        Some(info) if info.token == token && (info.id == id || info.id == 0) => {
            // Already ours, for THIS task (a re-claim after a
            // partial setup): refresh the heartbeat in place.
            // The claim format already carries the task id,
            // so no format change is needed: a peer on an
            // older build reads the same four lines and
            // refuses on token mismatch exactly as before.
            let _ = std::fs::write(path, claim_content(token, now, id, name));
            true
        }
        Some(info) if info.token == token && !heartbeat_stale(info.heartbeat_ms, now) => {
            // Our process holds this claim for a DIFFERENT
            // task — the same-process same-name race: two
            // concurrent adds both saw the name free, and
            // the token alone would let both succeed and
            // share one `.part`. Refuse; the caller dedupes
            // to the next candidate name. A STALE same-token
            // claim is not a live sibling: it is a leftover
            // (cancelled task, heartbeat race) and falls
            // through to the guarded stale-reap below
            // instead of blocking the name forever.
            false
        }
        Some(info) if !heartbeat_stale(info.heartbeat_ms, now) => false,
        _ => {
            if !claim_file_stale(path, now) {
                return false;
            }
            // The stale claim we judged, remembered so the
            // removal below can prove it is deleting THAT
            // claim and not a successor's fresh one.
            let judged = read_claim(path);
            let lock_guard = SaveLock::acquire(state_dir);
            // The save lock's fallback can hand back an
            // UNHELD guard (it proceeded unlocked rather
            // than lose a save). Reaping under no lock is
            // not safe: another process may be in the same
            // remove/create window, and an unconditional
            // remove could delete the fresh claim it just
            // created while both processes believe they own
            // the task. Unheld means treat the claim as
            // owned elsewhere and walk away.
            if !lock_guard.is_held() {
                return false;
            }
            if !claim_file_stale(path, now_ms()) {
                return false;
            }
            // Token-checked removal: re-read the claim
            // under the lock and remove it only while it
            // still matches the stale claim that was judged
            // (same token and heartbeat). If a successor
            // already re-claimed it, their claim stands and
            // this attempt simply fails.
            match (read_claim(path), &judged) {
                (Some(current), Some(stale_judged))
                    if current.token != stale_judged.token
                        || current.heartbeat_ms != stale_judged.heartbeat_ms =>
                {
                    // Not the claim that was judged stale:
                    // a successor owns it now.
                    return false;
                }
                (Some(current), _) => {
                    // The judged claim itself (or, when the
                    // judged file was unparseable, a claim
                    // the staleness re-check above just
                    // verified as stale again).
                    crate::log::info(&format!(
                        "download claim reaped: stale claim for task {} replaced",
                        current.id
                    ));
                    let _ = std::fs::remove_file(path);
                }
                (None, _) => {
                    // The judged claim vanished (or is an
                    // unparseable leftover the staleness
                    // check aged out): clear the path for
                    // the claim below.
                    let _ = std::fs::remove_file(path);
                }
            }
            write_claim_new(path, &claim_content(token, now_ms(), id, name))
        }
    }
}

/// Release the claim at `path` only while it is still
/// THIS task's claim: token match alone is not enough in
/// a process holding claims for many tasks — releasing
/// one task must never remove a sibling task's name
/// reservation. A legacy claim with no recorded id (0)
/// releases on token alone.
fn release_claim(path: &Path, token: &str, id: u64) {
    if let Some(info) = read_claim(path) {
        if info.token == token && (info.id == id || info.id == 0) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn release_task_claims(shared: &Arc<Shared>, id: u64, name: &str) {
    let state_dir = lock(&shared.inner).state_dir.clone();
    release_claim(&claim_path(&state_dir, id), &shared.process_token, id);
    release_claim(
        &name_claim_path(&state_dir, name),
        &shared.process_token,
        id,
    );
}

/// Largest task id visible on disk (task files and claim
/// files), so id allocation accounts for foreign and
/// not-yet-loaded tasks as well as in-memory ones.
fn scan_disk_max_id(state_dir: &Path) -> u64 {
    let mut max_id = 0u64;
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let stem = name
                .strip_suffix(".json")
                .or_else(|| name.strip_suffix(".claim"));
            if let Some(stem) = stem {
                if let Ok(id) = stem.parse::<u64>() {
                    max_id = max_id.max(id);
                }
            }
        }
    }
    max_id
}

/// Folded name keys reserved by FRESH name claims from
/// other processes (our own claims are excluded by token).
/// Callers compare `name_key(candidate)` against the set:
/// a reservation for `File.bin` also reserves `file.bin`.
fn foreign_reserved_names(state_dir: &Path, our_token: &str) -> std::collections::HashSet<String> {
    let now = now_ms();
    let mut out = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_name_claim = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("name-") && n.ends_with(".nclaim"));
            if !is_name_claim {
                continue;
            }
            if let Some(info) = read_claim(&path) {
                if info.token != our_token
                    && !heartbeat_stale(info.heartbeat_ms, now)
                    && !info.name.is_empty()
                {
                    out.insert(name_key(&info.name));
                }
            }
        }
    }
    out
}

/// One claim-heartbeat job snapshot row: task id, file
/// name, status. (A named alias so the heartbeat's snapshot
/// type stays simple enough for clippy's type-complexity
/// budget.)
type ClaimJob = (u64, String, TaskStatus);

/// The claim heartbeat: while the manager lives, refresh
/// every owned task's claim (and name reservation) so a
/// live owner never goes stale. Holds only a `Weak<Shared>`,
/// so the thread exits when the manager is dropped; it
/// also exits once shutdown begins, because from that
/// point no claim may be written again (see
/// `Shared::shutting_down`). If a claim file now carries
/// another token, the claim was stale-broken and
/// re-claimed: the task is marked foreign rather than
/// fought over.
fn spawn_claim_heartbeat(shared: &Arc<Shared>) {
    let weak = Arc::downgrade(shared);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(CLAIM_HEARTBEAT_MS));
        let Some(shared) = weak.upgrade() else {
            return;
        };
        if shared.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        claim_heartbeat_beat(&shared);
    });
}

/// One heartbeat pass: refresh owned claims, mark tasks
/// whose claim another process took as foreign, and
/// re-claim foreign tasks whose owner is gone. Split out
/// of the thread loop so tests can drive a beat directly
/// (in particular, a beat after the shutdown release).
fn claim_heartbeat_beat(shared: &Arc<Shared>) {
    if shared.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let (state_dir, jobs, foreign_jobs): (PathBuf, Vec<ClaimJob>, Vec<ClaimJob>) = {
        let inner = lock(&shared.inner);
        let snapshot = |want_foreign: bool| {
            inner
                .tasks
                .values()
                .filter(|rt| rt.foreign == want_foreign)
                .map(|rt| (rt.state.id, rt.state.file_name.clone(), rt.state.status))
                .collect::<Vec<ClaimJob>>()
        };
        (inner.state_dir.clone(), snapshot(false), snapshot(true))
    };
    // Owned Complete records are heartbeated too (their id
    // claim only; the name reservation was released at
    // finalize). Excluding them let the claim go stale
    // while this process still owned the record, so a
    // second window reclaimed it and both processes could
    // delete or persist the same record. The refresh is
    // throttled below so a long history is not rewritten
    // every second.
    let mut lost_any = false;
    for (id, name, status) in &jobs {
        // (path, is_name_claim): the two claim kinds are
        // re-verified differently when a claim file has
        // gone missing (see the None arm).
        let mut paths = vec![(claim_path(&state_dir, *id), false)];
        if !matches!(status, TaskStatus::Complete) {
            paths.push((name_claim_path(&state_dir, name), true));
        }
        for (path, is_name_claim) in paths {
            // Shutdown may have begun after the snapshot:
            // no claim write of any kind from here on, or
            // the shutdown release is undone.
            if shared.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            match read_claim(&path) {
                Some(info)
                    if info.token == shared.process_token && info.id != *id && info.id != 0 =>
                {
                    // Our process holds this claim for a
                    // sibling task (the name reservation was
                    // taken over inside this process): never
                    // overwrite its heartbeat or id from this
                    // task's job, and do not mark this task
                    // foreign — no other process owns it.
                }
                Some(info) if info.token == shared.process_token => {
                    // A Complete record's claim only needs
                    // to stay inside the stale horizon:
                    // rewrite it once it is half-way there
                    // (or implausibly far in the future,
                    // which peers already judge stale), not
                    // on every beat.
                    let now = now_ms();
                    let due = !matches!(status, TaskStatus::Complete)
                        || info.heartbeat_ms > now.saturating_add(CLAIM_CLOCK_SKEW_MS)
                        || now.saturating_sub(info.heartbeat_ms) > CLAIM_STALE_MS / 2;
                    // Re-verify the task still exists and
                    // owns this claim before writing: the
                    // snapshot is a second old, and a cancel
                    // in between released the claim on
                    // purpose — fs::write would resurrect
                    // it, and a same-token/different-id name
                    // claim then blocks dedupe. (The None
                    // arm below already re-verifies.)
                    let still_ours = {
                        let inner = lock(&shared.inner);
                        inner.tasks.get(id).is_some_and(|rt| {
                            !rt.foreign
                                && (!is_name_claim
                                    || (rt.state.file_name == *name
                                        && !matches!(rt.state.status, TaskStatus::Complete)))
                        })
                    };
                    if due && still_ours {
                        let _ = std::fs::write(
                            &path,
                            claim_content(&shared.process_token, now, *id, name),
                        );
                    }
                }
                Some(_) => {
                    // The claim now carries another
                    // process's token: ownership is lost.
                    // Flipping the flag alone would leave
                    // this process's supervisor writing
                    // the shared `.part`, so the flip
                    // also stops the run (control +
                    // generation gate) — the task is
                    // parked here, not merely labelled.
                    if mark_task_foreign(shared, *id) {
                        lost_any = true;
                    }
                }
                None => {
                    // A missing claim is recreated only when
                    // the task this snapshot was taken from is
                    // still there to own it: the snapshot is a
                    // second old, and in that second the task
                    // may have been cancelled, cleared, or
                    // completed (its claims released on
                    // purpose). An id claim needs the task to
                    // still exist; a name claim additionally
                    // needs the task to still hold that name
                    // and to not be Complete.
                    let current_name: Option<String> = {
                        let inner = lock(&shared.inner);
                        match inner.tasks.get(id) {
                            Some(rt) if !rt.foreign => {
                                if is_name_claim {
                                    if rt.state.file_name == *name
                                        && !matches!(rt.state.status, TaskStatus::Complete)
                                    {
                                        Some(rt.state.file_name.clone())
                                    } else {
                                        None
                                    }
                                } else {
                                    Some(rt.state.file_name.clone())
                                }
                            }
                            _ => None,
                        }
                    };
                    if let Some(current_name) = current_name {
                        if shared.shutting_down.load(Ordering::SeqCst) {
                            return;
                        }
                        let content =
                            claim_content(&shared.process_token, now_ms(), *id, &current_name);
                        if path.exists() {
                            // The claim file exists but did
                            // not parse (this arm is the
                            // `read_claim` None arm): a torn
                            // write left it empty/garbled,
                            // and `create_new` would fail
                            // against it on every beat
                            // forever, so the claim silently
                            // went stale while this process
                            // still owned the task. Repair
                            // it by atomic replace with our
                            // token — only here, where the
                            // runtime just re-verified that
                            // WE are the owner (a foreign
                            // task's torn claim is never
                            // touched). The SaveLock
                            // serializes against a peer's
                            // stale-reap window, the re-read
                            // under it proves the file is
                            // still unparseable, and the
                            // mtime age guard leaves a
                            // peer's just-created claim (its
                            // create/write gap is
                            // microseconds) for the next
                            // beat to judge parsed.
                            let torn_and_settled = std::fs::metadata(&path)
                                .and_then(|m| m.modified())
                                .is_ok_and(|mtime| {
                                    mtime.elapsed().is_ok_and(|age| {
                                        age.as_millis() as u64 > CLAIM_HEARTBEAT_MS
                                    })
                                });
                            if torn_and_settled {
                                let guard = SaveLock::acquire(&state_dir);
                                if guard.is_held()
                                    && path.exists()
                                    && read_claim(&path).is_none()
                                    && !shared.shutting_down.load(Ordering::SeqCst)
                                {
                                    atomic_replace_text(&path, &content);
                                }
                            }
                        } else {
                            write_claim_new(&path, &content);
                        }
                    }
                }
            }
        }
    }
    // Re-claim: a task that loaded (or flipped) foreign
    // is not foreign forever. When its owner's claim
    // file has gone missing or stale — the owner exited
    // without releasing, or crashed — this process
    // tries to claim it, and on success the task
    // becomes owned again with its persisted retry
    // state restored exactly as load restores it.
    let mut reclaimed_any = false;
    let mut retry_rearms: Vec<(u64, u32, u64)> = Vec::new();
    for (id, _stale_name, _stale_status) in &foreign_jobs {
        if shared.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let id_path = claim_path(&state_dir, *id);
        let claimable = |path: &Path| -> bool {
            // Missing, or present but stale: worth a
            // try_claim attempt. A fresh claim (ours or
            // a peer's) is not.
            !path.exists() || claim_file_stale(path, now_ms())
        };
        if !claimable(&id_path) {
            continue;
        }
        // Reload the record from disk BEFORE reclaiming:
        // the in-memory snapshot is whatever this process
        // loaded, and the owner may have renamed the task,
        // refreshed its URL/cookies, advanced its
        // segments, finished it — or deleted it outright.
        // Reclaiming from the stale snapshot resurrects
        // all of that. Gone means drop the runtime entry
        // (no resurrection, no claim); unreadable means
        // no evidence, so stay foreign and retry next
        // beat rather than claim a guess.
        let disk = match reload_task_record(&state_dir, *id) {
            TaskRecordReload::Gone => {
                let dropped = {
                    let mut inner = lock(&shared.inner);
                    let dropped = matches!(
                        inner.tasks.get(id),
                        Some(rt) if rt.foreign
                    );
                    if dropped {
                        inner.tasks.remove(id);
                        inner.order.retain(|task_id| task_id != id);
                    }
                    dropped
                };
                if dropped {
                    crate::log::info(&format!(
                        "download ownership: foreign task {id} was deleted by its owner; dropping the stale entry"
                    ));
                    reclaimed_any = true;
                }
                continue;
            }
            TaskRecordReload::Unreadable => continue,
            TaskRecordReload::Present(task) => *task,
        };
        // Adopt the on-disk fields before claiming, so
        // the claims (and everything after) name the
        // task as it is, not as it was. Still foreign
        // until the claims land, so the retry mirror
        // stays cleared exactly as at load.
        let (name, status) = {
            let mut inner = lock(&shared.inner);
            match inner.tasks.get_mut(id) {
                Some(rt) if rt.foreign => {
                    rt.live_downloaded = disk.downloaded();
                    // The adopted record already claims
                    // these bytes (see load).
                    rt.synced_downloaded = disk.downloaded();
                    // A new progress epoch: no snapshot
                    // from the foreign era may persist over
                    // the adopted record.
                    let mut disk = disk;
                    disk.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                    rt.state = disk;
                    rt.retry_not_before = 0;
                    rt.retry_restart = false;
                    (rt.state.file_name.clone(), rt.state.status)
                }
                // Vanished or un-foreigned meanwhile:
                // nothing here to claim.
                _ => continue,
            }
        };
        // The owner may have revived (fresh heartbeat)
        // while the record was being reloaded.
        if !claimable(&id_path) {
            continue;
        }
        if !try_claim(&state_dir, &id_path, &shared.process_token, *id, &name) {
            continue;
        }
        let needs_name = !matches!(status, TaskStatus::Complete);
        if needs_name
            && !try_claim(
                &state_dir,
                &name_claim_path(&state_dir, &name),
                &shared.process_token,
                *id,
                &name,
            )
        {
            // The name is held elsewhere: hand the id
            // claim back and stay foreign.
            release_claim(&id_path, &shared.process_token, *id);
            continue;
        }
        let rearmed = {
            let mut inner = lock(&shared.inner);
            match inner.tasks.get_mut(id) {
                Some(rt) if rt.foreign => {
                    rt.foreign = false;
                    restore_persisted_retry(rt)
                }
                _ => None,
            }
        };
        // If the task vanished or was un-foreigned by
        // someone else meanwhile, the claims just taken
        // belong to no live task here: hand them back.
        let still_foreign_or_gone = {
            let inner = lock(&shared.inner);
            inner.tasks.get(id).is_none_or(|rt| rt.foreign)
        };
        if still_foreign_or_gone {
            release_task_claims(shared, *id, &name);
            continue;
        }
        crate::log::info(&format!(
            "download ownership re-claimed: task {id} is owned by this process again"
        ));
        reclaimed_any = true;
        if let Some(pending) = rearmed {
            retry_rearms.push(pending);
        }
    }
    for (id, attempt, deadline) in retry_rearms {
        spawn_retry_timer(shared.clone(), id, attempt, deadline);
    }
    if lost_any || reclaimed_any {
        // The notify callback is supplied from outside
        // this module: a panicking one must not kill
        // this thread, because a dead heartbeat means
        // claims silently go stale and ownership is
        // lost without this process ever learning of
        // it. Catch the unwind, log it, keep beating.
        let notified = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            bump_and_notify(shared);
        }));
        if notified.is_err() {
            crate::log::error("download claim heartbeat: notify callback panicked (ignored)");
        }
    }
}

/// Claim a fresh task identity for `add`/`add_failed`:
/// first the id (scanning on-disk ids so a foreign task's
/// id is never re-minted; a lost claim race bumps the id),
/// then the target name (deduped against `exists`, then
/// reserved atomically; a lost reservation race moves to
/// the next deduped candidate). Claims land BEFORE the
/// task is persisted, so a peer starting in the same
/// instant sees both the id and the name as taken. On
/// failure the id claim is released and `None` returned.
fn claim_new_task_identity(
    state_dir: &Path,
    token: &str,
    next_id_hint: u64,
    raw_name: &str,
    exists: impl Fn(&str) -> bool,
) -> Option<(u64, String)> {
    let mut id = next_id_hint
        .max(scan_disk_max_id(state_dir).saturating_add(1))
        .max(1);
    let mut claimed_id: Option<u64> = None;
    for _ in 0..10_000 {
        if try_claim(state_dir, &claim_path(state_dir, id), token, id, "") {
            claimed_id = Some(id);
            break;
        }
        id = id.saturating_add(1).max(1);
    }
    let id = claimed_id?;
    let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut candidate = raw_name.to_string();
    for _ in 0..10_000 {
        candidate = dedupe_file_name(&candidate, |c| {
            attempted.contains(&name_key(c)) || exists(c)
        });
        // Dedupe exhaustion returns a still-taken name;
        // claiming it would reserve a name whose file or
        // `.part` already exists (and preallocation would
        // truncate that `.part`). Refuse instead, like the
        // finalize claim path does.
        if attempted.contains(&name_key(&candidate)) || exists(&candidate) {
            break;
        }
        if try_claim(
            state_dir,
            &name_claim_path(state_dir, &candidate),
            token,
            id,
            &candidate,
        ) {
            return Some((id, candidate));
        }
        attempted.insert(name_key(&candidate));
    }
    release_claim(&claim_path(state_dir, id), token, id);
    None
}

/// Reconciliation: a Paused task whose progress map is
/// full and whose FINAL file already exists at exactly the
/// total length was, in truth, completed — its supervisor
/// renamed the `.part` away but died (shutdown in the
/// finalize tail) before persisting Complete. Recognize it
/// instead of re-downloading the whole file under a
/// deduped name. Length alone is weak evidence, though:
/// promotion requires the `.part` to be ABSENT (the rename
/// really happened), or an expected SHA-256 the final file
/// matches. When both files exist without a hash to judge
/// by, the same-length final file may be an outside file,
/// and the task stays Paused for finalize/dedupe to sort
/// out honestly. A hash mismatch never promotes.
fn promote_if_final_present(
    state: &mut TaskState,
    downloads_dir: &Path,
    legacy_dir: Option<&Path>,
) -> bool {
    if !matches!(state.status, TaskStatus::Paused) {
        return false;
    }
    let Some(total) = state.total else {
        return false;
    };
    if state.downloaded() != total {
        return false;
    }
    let final_path = resolve_task_file(downloads_dir, legacy_dir, &state.file_name);
    let Ok(meta) = std::fs::metadata(&final_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != total {
        return false;
    }
    let part_path = resolve_task_part_file(downloads_dir, legacy_dir, &state.file_name);
    if part_path.exists() && state.sha256.is_none() {
        return false;
    }
    if let Some(expected) = state.sha256.clone() {
        if sha256_of_file(&final_path).as_deref() != Some(expected.as_str()) {
            return false;
        }
    }
    state.status = TaskStatus::Complete;
    state.error = None;
    state.error_hint = None;
    state.auto_retries = 0;
    state.retry_not_before = 0;
    state.retry_restart = false;
    // Same rule as finalize: a completed task's session
    // cookies are never used again and stop being
    // persisted here, whichever path completed it.
    state.cookies.clear();
    true
}

/// Set/clear a task's pending auto-retry in BOTH the
/// runtime mirror and the persisted state: the two must
/// never drift, or a restart would either lose a pending
/// retry or resurrect a cancelled one.
fn set_runtime_retry(rt: &mut TaskRuntime, deadline: u64, restart: bool) {
    rt.retry_not_before = deadline;
    rt.retry_restart = restart;
    rt.state.retry_not_before = deadline;
    rt.state.retry_restart = restart;
}

/// Stop a task's live run because this process lost
/// ownership of it: the flag alone is not enough, because
/// the supervisor and its workers key off the control and
/// the generation gate, never the flag — so an ownership
/// loss retires the run exactly the way a pause does
/// (control to Pause, gate invalidated, live generation
/// re-mirrored), and from that moment the stale run can
/// neither write the shared `.part` nor rename it. The
/// caller logs it as an ownership loss, not a user pause.
fn stop_run_for_ownership_loss(rt: &mut TaskRuntime) {
    rt.foreign = true;
    rt.control = Control::Pause;
    rt.gate.invalidate();
    rt.live_gen.store(rt.gate.current(), Ordering::SeqCst);
}

/// Mark a task foreign and stop its run (see
/// `stop_run_for_ownership_loss`). Returns true when this
/// call made the flip, so the caller logs and notifies
/// once.
fn mark_task_foreign(shared: &Arc<Shared>, id: u64) -> bool {
    let flipped = {
        let mut inner = lock(&shared.inner);
        match inner.tasks.get_mut(&id) {
            Some(rt) if !rt.foreign => {
                stop_run_for_ownership_loss(rt);
                true
            }
            _ => false,
        }
    };
    if flipped {
        crate::log::info(&format!(
            "download ownership lost: task {id} is now owned by another process; its run here was stopped"
        ));
    }
    flipped
}

/// Is the task currently marked foreign in this process?
fn task_is_foreign(shared: &Arc<Shared>, id: u64) -> bool {
    let inner = lock(&shared.inner);
    inner.tasks.get(&id).is_some_and(|rt| rt.foreign)
}

/// Re-arm a task's runtime retry state from its persisted
/// record once this process owns it: the persisted
/// deadline and restart flag are restored into the
/// runtime mirror, and when the task is Failed with a
/// deadline pending, the (id, attempts, deadline) triple
/// the caller must hand to `spawn_retry_timer` is
/// returned. Shared by load and by the heartbeat's
/// re-claim of a task that had loaded foreign, so both
/// paths restore a pending retry in exactly the same way.
fn restore_persisted_retry(rt: &mut TaskRuntime) -> Option<(u64, u32, u64)> {
    rt.retry_not_before = rt.state.retry_not_before;
    rt.retry_restart = rt.state.retry_restart;
    if matches!(rt.state.status, TaskStatus::Failed) && rt.retry_not_before != 0 {
        Some((rt.state.id, rt.state.auto_retries, rt.retry_not_before))
    } else {
        None
    }
}

/// Clear a snapshot's segment progress for persisting
/// when the `.part` fsync failed. The sync watermark is a
/// single total, but progress is per-segment: capping the
/// total in segment order could claim bytes in an early
/// segment that were never synced while discarding synced
/// bytes in a later one — exactly the zero-filled splice
/// the fsync law exists to prevent. Claiming nothing is
/// the only safe cap; the runtime state keeps its full
/// progress and the next successful sync re-persists it.
fn clear_state_progress(state: &mut TaskState) {
    for segment in &mut state.segments {
        segment.done = 0;
    }
}

/// Persist one task snapshot. Three gates, in order:
///
/// 1. EXISTENCE + OWNERSHIP + EPOCH: an absent task (deleted,
///    cancelled, cleared, dropped by reclaim) must not be
///    resurrected by a stale snapshot, and a foreign task's
///    record is never written from this process. The final
///    check runs under the same lock hold as the write
///    itself, so a delete/foreign flip either lands before
///    the check (no write) or after the write (its own
///    file removal / ownership then wins) — never between
///    check and write.
/// 2. DURABILITY: a non-Complete snapshot claiming more
///    bytes than the fsync watermark syncs the `.part`
///    first (outside the lock). If that sync fails, the
///    persisted copy claims no progress at all — the
///    record never claims bytes a power loss can take
///    back. Status changes still persist; only the
///    progress claim shrinks. Complete snapshots skip
///    this: finalize already synced and renamed the file.
/// 3. The write (`save_task`, itself fsynced + atomic).
fn persist_task(shared: &Arc<Shared>, state: &TaskState) {
    // Phase 1: existence/ownership + what a sync would need.
    let (downloads_dir, legacy_dir, synced) = {
        let inner = lock(&shared.inner);
        match inner.tasks.get(&state.id) {
            // A snapshot from before a progress reset
            // (restart / rebind / supervisor restart
            // decision) claims bytes the reset discarded:
            // it persists nothing, however it arrives.
            Some(rt) if !rt.foreign && rt.state.progress_epoch == state.progress_epoch => (
                inner.downloads_dir.clone(),
                inner.legacy_downloads_dir.clone(),
                rt.synced_downloaded,
            ),
            _ => return,
        }
    };
    let downloaded = state.downloaded();
    let mut durable = matches!(state.status, TaskStatus::Complete) || downloaded <= synced;
    if !durable {
        let part = part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);
        if sync_part_file(&part) {
            durable = true;
            let mut inner = lock(&shared.inner);
            if let Some(rt) = inner.tasks.get_mut(&state.id) {
                if !rt.foreign && rt.state.progress_epoch == state.progress_epoch {
                    rt.synced_downloaded = rt.synced_downloaded.max(downloaded);
                }
            }
        }
    }
    // Phase 2: recheck under the lock held through the
    // write (gate 1). Holding the manager lock across one
    // small file save is the price of the ordering; every
    // caller already paid the save itself.
    let result = {
        let inner = lock(&shared.inner);
        match inner.tasks.get(&state.id) {
            Some(rt) if !rt.foreign && rt.state.progress_epoch == state.progress_epoch => {
                let capped;
                let to_save = if durable {
                    state
                } else {
                    capped = {
                        let mut copy = state.clone();
                        clear_state_progress(&mut copy);
                        copy
                    };
                    &capped
                };
                Some(save_task(&inner.state_dir, to_save))
            }
            _ => None,
        }
    };
    if let Some(Err(e)) = result {
        crate::log::error(&format!(
            "download state save failed (task {}): {e}",
            state.id
        ));
    }
}

fn task_host(shared: &Arc<Shared>, id: u64) -> String {
    let inner = lock(&shared.inner);
    inner
        .tasks
        .get(&id)
        .and_then(|rt| url_host(&rt.state.url))
        .unwrap_or_else(|| "unknown host".to_string())
}

fn log_host(shared: &Arc<Shared>, id: u64, what: &str) {
    let host = task_host(shared, id);
    crate::log::info(&format!("{what}: {host}"));
}

fn control_of(shared: &Arc<Shared>, id: u64) -> Control {
    let inner = lock(&shared.inner);
    inner
        .tasks
        .get(&id)
        .map_or(Control::Cancel, |rt| rt.control)
}

/// Is `tok` still the task's live run generation? A supervisor checks this before every
/// shared-state write: once the manager has retired the run
/// (pause/cancel/shutdown invalidated the gate) or a newer
/// run has begun, the answer is false and the stale
/// supervisor must touch nothing — the manager's snapshot,
/// or the newer run, owns the task now. A vanished task is
/// never current.
fn run_current(shared: &Arc<Shared>, id: u64, tok: u64) -> bool {
    let inner = lock(&shared.inner);
    inner.tasks.get(&id).is_some_and(|rt| rt.gate.accepts(tok))
}

/// Called after every mutation and at every supervisor exit.
/// Finish a restart / auto-retry / refresh window: flip
/// its Paused park back to Queued and persist the Queued
/// record (the window persisted Paused, so without this a
/// crash in the flip's wake leaves the task parked with
/// no sign it meant to run). The flip requires the
/// window's `pending_queue` flag to have survived — a
/// user pause or shutdown in the window clears it — and
/// refuses once shutdown has begun. A newer window (a
/// different progress epoch) owns the flag now, so an
/// epoch mismatch touches nothing. Returns the persisted
/// Queued state, or `None` when the flip did not land.
fn flip_pending_queue(shared: &Arc<Shared>, id: u64, epoch: u64) -> Option<TaskState> {
    let queued = {
        let mut inner = lock(&shared.inner);
        match inner.tasks.get_mut(&id) {
            Some(rt) if rt.state.progress_epoch == epoch => {
                let was_pending = rt.pending_queue;
                rt.pending_queue = false;
                if was_pending
                    && !rt.foreign
                    && rt.control == Control::Run
                    && matches!(rt.state.status, TaskStatus::Paused)
                    && !shared.shutting_down.load(Ordering::SeqCst)
                {
                    rt.state.status = TaskStatus::Queued;
                    Some(rt.state.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    if let Some(state) = &queued {
        persist_task(shared, state);
    }
    queued
}

/// Journal the actual final name into the surviving
/// record after the finalize rename (see
/// `finalize_complete`). The `.part` is gone — renamed —
/// and its bytes were fsynced before the rename, so the
/// sync watermark rises to the downloaded count inside
/// the same lock hold: without that, `persist_task`
/// would try to fsync the vanished `.part`, fail, and
/// cap the journaled record's progress to nothing. A
/// foreign task is not ours to mutate: its name (and
/// watermark) stand, and nothing is journaled.
fn journal_final_name(
    shared: &Arc<Shared>,
    id: u64,
    final_name: &str,
    downloaded: u64,
) -> Option<TaskState> {
    let mut inner = lock(&shared.inner);
    match inner.tasks.get_mut(&id) {
        Some(rt) if !rt.foreign => {
            rt.synced_downloaded = rt
                .synced_downloaded
                .max(downloaded)
                .max(rt.state.downloaded());
            rt.state.file_name = final_name.to_string();
            Some(rt.state.clone())
        }
        _ => None,
    }
}

/// The supervisor's in-lock gate recheck before it writes
/// its starting state: `apply` runs only while this run
/// is still current and owned. When the recheck fails —
/// a pause/cancel retired the run, ownership flipped, or
/// the task vanished in the lock gap — the bare return
/// this replaces stranded the scheduler: the slot this
/// run held freed with nothing re-running `schedule`, so
/// Queued tasks behind it never started. The flag is set
/// inside the lock, the lock drops, and only then does
/// `schedule` run (never inside the lock). Returns true
/// when the caller may proceed.
fn gate_recheck_apply(
    shared: &Arc<Shared>,
    id: u64,
    tok: u64,
    state: &mut TaskState,
    apply: impl FnOnce(&mut TaskRuntime, &mut TaskState),
) -> bool {
    let mut stranded = false;
    {
        let mut inner = lock(&shared.inner);
        match inner.tasks.get_mut(&id) {
            Some(rt) if rt.gate.accepts(tok) && !rt.foreign => {
                apply(rt, state);
            }
            _ => stranded = true,
        }
    }
    if stranded {
        schedule(shared);
        return false;
    }
    true
}

fn schedule(shared: &Arc<Shared>) {
    loop {
        let mut to_spawn: Vec<(u64, u64)> = Vec::new();
        {
            let mut inner = lock(&shared.inner);
            // Only OWNED Downloading tasks consume this
            // process's slots: a foreign task is downloading
            // in its owner's process, against ITS limit —
            // counting it here would starve owned Queued
            // tasks behind work this process does not run.
            let active = inner
                .tasks
                .values()
                .filter(|t| !t.foreign && matches!(t.state.status, TaskStatus::Downloading))
                .count();
            let mut slots = (inner.max_concurrent as usize).saturating_sub(active);
            if slots == 0 {
                return;
            }
            for id in inner.order.clone() {
                if slots == 0 {
                    break;
                }
                if let Some(rt) = inner.tasks.get_mut(&id) {
                    if !rt.foreign && matches!(rt.state.status, TaskStatus::Queued) {
                        rt.state.status = TaskStatus::Downloading;
                        rt.state.error = None;
                        rt.pending_queue = false;
                        rt.control = Control::Run;
                        rt.speed.reset();
                        rt.live_downloaded = rt.state.downloaded();
                        // Mint this run's generation token
                        // under the lock and mirror it for the
                        // workers' lock-free sink check; the
                        // supervisor carries the token for its
                        // whole life.
                        let tok = rt.gate.begin();
                        rt.live_gen.store(tok, Ordering::SeqCst);
                        to_spawn.push((id, tok));
                        slots -= 1;
                    }
                }
            }
            if !to_spawn.is_empty() {
                inner.version = inner.version.wrapping_add(1);
            }
        }
        if to_spawn.is_empty() {
            return;
        }
        (shared.notify)();
        for (id, tok) in to_spawn {
            let snapshot = {
                let inner = lock(&shared.inner);
                inner.tasks.get(&id).map(|rt| rt.state.clone())
            };
            if let Some(state) = snapshot {
                persist_task(shared, &state);
            }
            let sh = shared.clone();
            let handle = std::thread::spawn(move || run_task(sh, id, tok));
            let mut inner = lock(&shared.inner);
            match inner.tasks.get_mut(&id) {
                Some(rt) => {
                    rt.supervisor = Some(handle);
                }
                None => {
                    // The task was cancelled while its thread
                    // spawned; the thread sees the missing task
                    // and exits immediately. Detach it.
                    drop(handle);
                }
            }
        }
    }
}

/// Set a task Failed (used for failures before a planner
/// exists, and by the supervisor's finalization): status +
/// error persisted, `.part` KEPT for resume, event emitted,
/// scheduler re-run.
/// Fields the user can change through the manager WHILE a
/// supervisor works from its own snapshot (today: the
/// connection count) must survive the supervisor's state
/// overwrites (a count changed
/// mid-download was silently reverted at the phase boundary
/// when the supervisor's stale snapshot was written back).
fn preserve_live_connections(shared: &Arc<Shared>, id: u64, state: &mut TaskState) {
    let inner = lock(&shared.inner);
    if let Some(rt) = inner.tasks.get(&id) {
        state.connections = rt.state.connections;
    }
}

/// Fail a task — unless a Pause/Cancel landed first, in
/// which case the user's stop wins (a
/// cancel arriving during the probe was silently discarded
/// when the probe then errored, resurrecting the task as
/// Failed with its `.part` kept).
fn fail_or_wind_down(shared: &Arc<Shared>, id: u64, state: TaskState, error: String, tok: u64) {
    if control_of(shared, id) != Control::Run {
        wind_down_stopped(shared, id, &state, None, tok);
    } else {
        fail_task(shared, id, state, error, tok);
    }
}

/// Free bytes available on the volume holding `dir`
/// (GetDiskFreeSpaceExW's caller-available figure).
#[cfg(windows)]
fn free_disk_bytes(dir: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut free: u64 = 0;
    // SAFETY: the path buffer is NUL-terminated and outlives
    // the call; the out-pointer is a live local.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(free)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn free_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// Does `free` cover this task's remaining `need` plus the
/// reserve margin, after the bytes other running tasks
/// still have to write are spoken for? A task with nothing
/// left to write needs no space and always passes.
fn disk_space_sufficient(free: u64, need: u64, reserved_by_others: u64) -> bool {
    need == 0 || need.saturating_add(DISK_RESERVE_BYTES) <= free.saturating_sub(reserved_by_others)
}

/// Remaining bytes other Downloading tasks still have to
/// write, for the preallocate disk check. A task still in
/// its probe (no bytes yet) reserves nothing here: two
/// tasks probing at once would otherwise each count the
/// other's whole file and both fail, when the first to
/// start writing is the one the second must account for.
/// Once a task has bytes, its remainder is spoken for.
fn reserved_bytes_by_others(shared: &Arc<Shared>, id: u64) -> u64 {
    let inner = lock(&shared.inner);
    inner
        .tasks
        .values()
        .filter(|rt| rt.state.id != id && matches!(rt.state.status, TaskStatus::Downloading))
        .filter_map(|rt| {
            let total = rt.state.total?;
            let downloaded = rt.live_downloaded.max(rt.state.downloaded());
            if downloaded == 0 {
                None
            } else {
                Some(total.saturating_sub(downloaded))
            }
        })
        .fold(0u64, u64::saturating_add)
}

/// The byte ranges the resume spot-check samples, as
/// inclusive `(start, end)` pairs: the head of the FIRST
/// downloaded segment range and the tail of the LAST one,
/// each at most 4 KiB. Multi-connection progress is not a
/// contiguous prefix, so the samples come from the actual
/// segment map — sampling at `downloaded - probe_len`
/// could land in a gap and restart an honest partial.
fn spot_check_ranges(segments: &[Segment]) -> Vec<(u64, u64)> {
    const PROBE_LEN: u64 = 4096;
    let downloaded: Vec<&Segment> = segments.iter().filter(|s| s.done > 0).collect();
    let (Some(first), Some(last)) = (downloaded.first(), downloaded.last()) else {
        return Vec::new();
    };
    let head_len = first.done.min(PROBE_LEN);
    let head = (first.start, first.start.saturating_add(head_len) - 1);
    let tail_len = last.done.min(PROBE_LEN);
    let tail_end = last.start.saturating_add(last.done);
    let tail = (tail_end - tail_len, tail_end - 1);
    if head == tail {
        vec![head]
    } else {
        vec![head, tail]
    }
}

/// Validator-free resume spot-check
/// when a task resumes with progress but NEITHER side
/// produced a validator to compare, total-size equality is
/// the only identity check HTTP offers — and a same-size
/// replacement would splice silently. Before trusting the
/// partial file, re-fetch the edges of its downloaded
/// segment ranges (≤ 4 KiB each, see `spot_check_ranges`)
/// and compare them against the `.part` on disk. Any
/// mismatch, short read or transport failure answers "do
/// not trust" and the caller restarts the task from zero.
/// (A change confined to the un-sampled middle remains
/// undetectable — that is precisely what validators exist
/// for; this bounds the silent case.)
fn resume_spot_check(shared: &Arc<Shared>, id: u64, state: &TaskState, part: &Path) -> bool {
    use std::io::Read;
    let downloaded = state.downloaded();
    if downloaded == 0 {
        return true;
    }
    let cookies = state.cookies.clone();
    let cookie_for = |u: &str| cookie_header(&cookies, u);
    let stop = || control_of(shared, id) != Control::Run;
    let fetch_chunk = |start: u64, end_incl: u64| -> Option<Vec<u8>> {
        let mut buf: Vec<u8> = Vec::new();
        let mut sink = |bytes: &[u8]| -> Result<(), String> {
            buf.extend_from_slice(bytes);
            Ok(())
        };
        match winhttp::fetch_range(
            &state.url,
            Some((start, end_incl)),
            None,
            state.total,
            &cookie_for,
            state.referer.as_deref(),
            &stop,
            &mut sink,
        ) {
            Ok(out) if out.status == 206 => Some(buf),
            _ => None,
        }
    };
    let read_disk = |start: u64, len: u64| -> Option<Vec<u8>> {
        let mut f = std::fs::File::open(part).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; usize::try_from(len).ok()?];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let ranges = spot_check_ranges(&state.segments);
    if ranges.is_empty() {
        return false;
    }
    for (start, end_incl) in ranges {
        let len = end_incl - start + 1;
        let (Some(wire), Some(disk)) = (fetch_chunk(start, end_incl), read_disk(start, len)) else {
            return false;
        };
        if wire.len() as u64 != len || wire != disk {
            return false;
        }
    }
    true
}

fn fail_task(shared: &Arc<Shared>, id: u64, state: TaskState, error: String, tok: u64) {
    fail_task_with_class(shared, id, state, error, None, None, tok);
}

/// Fail a task, with the auto-retry policy applied
/// first. `class_override` lets a call site that already
/// knows the honest class force it (the supervisor's
/// post-restart range death is `Other`, not `RangeLost` —
/// it already spent its one restart in-run).
///
/// Policy (the core's `retry_policy` over `classify_failure`):
/// a retryable class parks the task as Failed with a
/// `retry_not_before` deadline and a timer thread that
/// promotes it back to Queued when the deadline passes;
/// `FailNow` falls through to the original failure body,
/// plus the class's plain-language hint.
#[allow(clippy::too_many_arguments)]
fn fail_task_with_class(
    shared: &Arc<Shared>,
    id: u64,
    state: TaskState,
    error: String,
    class_override: Option<FailureClass>,
    retry_after_ms: Option<u64>,
    tok: u64,
) {
    // A stale run fails nothing — the
    // manager (or a newer run) owns the task now.
    if !run_current(shared, id, tok) {
        return;
    }
    let host = url_host(&state.url).unwrap_or_else(|| "unknown host".to_string());
    let mut state = state;
    preserve_live_connections(shared, id, &mut state);
    // The Failed record keeps the progress map for resume:
    // the `.part` bytes it claims are durable before either
    // persist below.
    {
        let (downloads_dir, legacy_dir) = downloads_dirs(shared);
        let part = part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);
        sync_part_before_persist(shared, id, &state, &part);
    }
    // The sync above is slow: a restart that landed
    // inside it reset the task, and this failure snapshot
    // belongs to the discarded run. (A mere pause does
    // not bump the epoch — the failure still finalizes
    // over it, as the fold-back comment documents.)
    {
        let inner = lock(&shared.inner);
        match inner.tasks.get(&id) {
            Some(rt) if rt.state.progress_epoch == state.progress_epoch => {}
            _ => return,
        }
    }
    let class = class_override.unwrap_or_else(|| classify_failure(&error));
    let policy = retry_policy_with_retry_after(class, state.auto_retries, retry_after_ms);
    match policy {
        RetryPolicy::Retry { .. } | RetryPolicy::RestartOnce => {
            let restart = matches!(policy, RetryPolicy::RestartOnce);
            let after_ms = match policy {
                RetryPolicy::Retry { after_ms } => after_ms,
                // RestartOnce uses the first backoff step.
                _ => AUTO_RETRY_BACKOFF_MS[0],
            };
            state.auto_retries = state.auto_retries.saturating_add(1);
            let attempt = state.auto_retries;
            state.error = Some(error.clone());
            state.error_hint = None;
            state.status = TaskStatus::Failed;
            let retry_not_before = now_ms().saturating_add(after_ms);
            // The deadline and restart flag are part of
            // the persisted record, set here on the state
            // itself (and mirrored into the runtime below),
            // so a restart re-arms this exact retry.
            state.retry_not_before = retry_not_before;
            state.retry_restart = restart;
            {
                let mut inner = lock(&shared.inner);
                if let Some(rt) = inner.tasks.get_mut(&id) {
                    rt.state = state.clone();
                    rt.live_planner = None;
                    rt.live_downloaded = state.downloaded();
                    rt.supervisor = None;
                    rt.retry_not_before = retry_not_before;
                    rt.retry_restart = restart;
                }
            }
            persist_task(shared, &state);
            crate::log::info(&format!(
                "download failed: {host}: {error} (class {}, auto-retry attempt {attempt} of {AUTO_RETRY_MAX} in {after_ms} ms)",
                class.label()
            ));
            bump_and_notify(shared);
            schedule(shared);
            spawn_retry_timer(shared.clone(), id, attempt, retry_not_before);
            return;
        }
        RetryPolicy::FailNow => {}
    }
    state.status = TaskStatus::Failed;
    state.error = Some(error.clone());
    state.error_hint = failure_hint(class).map(std::string::ToString::to_string);
    // FailNow: no retry is pending — clear any deadline a
    // previous failure left on the record.
    state.retry_not_before = 0;
    state.retry_restart = false;
    {
        let mut inner = lock(&shared.inner);
        if let Some(rt) = inner.tasks.get_mut(&id) {
            rt.state = state.clone();
            rt.live_planner = None;
            rt.live_downloaded = state.downloaded();
            rt.supervisor = None;
            rt.retry_not_before = 0;
            rt.retry_restart = false;
        }
    }
    persist_task(shared, &state);
    crate::log::info(&format!("download failed: {host}: {error}"));
    bump_and_notify(shared);
    schedule(shared);
}

/// The auto-retry timer: sleeps until the deadline in
/// ≤ 250 ms slices — waking early when the task vanishes —
/// then promotes the task. No lock is held across a sleep;
/// `promote_retry` re-validates everything under the lock,
/// so a pause / resume / cancel that landed meanwhile wins.
fn spawn_retry_timer(shared: Arc<Shared>, id: u64, expected_auto_retries: u32, deadline_ms: u64) {
    std::thread::spawn(move || {
        loop {
            let now = now_ms();
            if now >= deadline_ms {
                break;
            }
            {
                let inner = lock(&shared.inner);
                if !inner.tasks.contains_key(&id) {
                    // Woken early: the task is gone, so
                    // there is nothing to promote.
                    return;
                }
            }
            let step = deadline_ms.saturating_sub(now).min(250);
            std::thread::sleep(Duration::from_millis(step));
        }
        promote_retry(&shared, id, expected_auto_retries);
    });
}

/// Promote a Failed task whose auto-retry deadline passed
/// back to Queued. Every condition is re-checked
/// under the lock — task exists, still Failed, a retry is
/// still pending, and the retry generation still matches
/// `expected` — and any mismatch is a quiet no-op: a pause,
/// a manual resume, or a newer failure owns the task now.
/// A restart-retry clears the segment map and validators
/// under the lock and removes the `.part` outside it.
fn promote_retry(shared: &Arc<Shared>, id: u64, expected: u32) {
    let mut work: Option<(TaskState, Option<PathBuf>)> = None;
    {
        let mut inner = lock(&shared.inner);
        let downloads_dir = inner.downloads_dir.clone();
        let legacy_dir = inner.legacy_downloads_dir.clone();
        if let Some(rt) = inner.tasks.get_mut(&id) {
            if !rt.foreign
                && matches!(rt.state.status, TaskStatus::Failed)
                && rt.retry_not_before != 0
                && rt.state.auto_retries == expected
            {
                let part = if rt.retry_restart {
                    let part = part_path_resolved(
                        &downloads_dir,
                        legacy_dir.as_deref(),
                        &rt.state.file_name,
                    );
                    rt.state.segments.clear();
                    rt.state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                    rt.synced_downloaded = 0;
                    rt.state.total = None;
                    rt.state.etag = None;
                    rt.state.last_modified = None;
                    Some(part)
                } else {
                    None
                };
                // Non-schedulable until part removal +
                // persist finish (see restart).
                rt.state.status = TaskStatus::Paused;
                rt.state.error = None;
                set_runtime_retry(rt, 0, false);
                rt.live_downloaded = rt.state.downloaded();
                rt.pending_queue = true;
                rt.control = Control::Run;
                work = Some((rt.state.clone(), part));
            }
        }
    }
    let Some((state, part)) = work else {
        return;
    };
    if let Some(part) = part {
        let state_dir = lock(&shared.inner).state_dir.clone();
        remove_part_file(&state_dir, &part);
    }
    persist_task(shared, &state);
    flip_pending_queue(shared, id, state.progress_epoch);
    log_host(shared, id, "download auto-retry queued");
    bump_and_notify(shared);
    schedule(shared);
}

/// The `refresh_link` worker thread: probe the new
/// URL (no lock held), then apply the outcome under the
/// lock. The probe's stop predicate is the task-vanished
/// check — a removed task stops the probe and makes every
/// completion below a no-op. The file name never changes.
fn refresh_link_thread(
    shared: Arc<Shared>,
    id: u64,
    snapshot: TaskState,
    cookies: Vec<CookiePair>,
    new_url: String,
) {
    let cookie_for = |u: &str| cookie_header(&cookies, u);
    let stop_shared = shared.clone();
    let stop = move || {
        let inner = lock(&stop_shared.inner);
        !inner.tasks.contains_key(&id)
    };
    let probe = match winhttp::probe(&new_url, &cookie_for, snapshot.referer.as_deref(), &stop) {
        Ok(p) => p,
        Err(FetchError::Stopped) => {
            // The task vanished mid-probe (or is going): just
            // clear the flag if it somehow still exists.
            let mut inner = lock(&shared.inner);
            if let Some(rt) = inner.tasks.get_mut(&id) {
                rt.refreshing = false;
            }
            return;
        }
        Err(FetchError::Failed(e)) => {
            refresh_link_failed(&shared, id, &snapshot, &e);
            return;
        }
    };
    if !(200..400).contains(&probe.facts.status) {
        refresh_link_failed(
            &shared,
            id,
            &snapshot,
            &format!("HTTP {}", probe.facts.status),
        );
        return;
    }
    let decision = refresh_decision(&snapshot, &probe.facts);
    let mut work: Option<(TaskState, Option<PathBuf>)> = None;
    let mut dropped = false;
    {
        let mut inner = lock(&shared.inner);
        let downloads_dir = inner.downloads_dir.clone();
        let legacy_dir = inner.legacy_downloads_dir.clone();
        if let Some(rt) = inner.tasks.get_mut(&id) {
            // Revalidate before applying. The apply now only
            // lands when the task is still exactly the one the
            // probe was taken from (same refresh in flight,
            // same URL, same status); otherwise the outcome is
            // dropped and the current owner keeps the task.
            // Ownership is re-checked here too: the probe
            // takes seconds, and a task that went foreign
            // mid-probe belongs to its new owner — the outcome
            // is dropped ENTIRELY (no segment-map clear, no
            // `.part` removal, no state change, no persist),
            // because the restart arm below deletes the
            // `.part` the new owner is writing.
            if rt.foreign
                || !rt.refreshing
                || rt.state.url != snapshot.url
                || rt.state.status != snapshot.status
            {
                rt.refreshing = false;
                dropped = true;
            } else {
                rt.state.url = new_url;
                rt.state.total = probe.facts.total;
                // A validator the new URL states but the
                // old file never proved says nothing about
                // the partial bytes on disk: keeping it would
                // let the next resume waive its spot-check
                // against a possibly different same-size
                // file. Clear both validators on such a
                // rebind; the resume spot-check then runs,
                // and the supervisor adopts the probe's
                // validators only after it passes. A restart
                // rebind keeps them: there are no partial
                // bytes left to splice.
                if matches!(decision, RefreshDecision::RebindResume)
                    && refresh_validators_unverified(&snapshot, &probe.facts)
                {
                    rt.state.etag = None;
                    rt.state.last_modified = None;
                } else {
                    rt.state.etag = probe.facts.etag.clone();
                    rt.state.last_modified = probe.facts.last_modified;
                }
                let part = if matches!(decision, RefreshDecision::RebindRestart) {
                    rt.state.segments.clear();
                    rt.state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                    rt.synced_downloaded = 0;
                    Some(part_path_resolved(
                        &downloads_dir,
                        legacy_dir.as_deref(),
                        &rt.state.file_name,
                    ))
                } else {
                    None
                };
                // Non-schedulable until part removal +
                // persist finish (see restart).
                rt.state.status = TaskStatus::Paused;
                rt.state.error = None;
                rt.state.error_hint = None;
                rt.state.auto_retries = 0;
                rt.state.sha256 = None;
                set_runtime_retry(rt, 0, false);
                rt.refreshing = false;
                rt.live_downloaded = rt.state.downloaded();
                rt.pending_queue = true;
                rt.control = Control::Run;
                work = Some((rt.state.clone(), part));
            }
        }
    }
    if dropped {
        log_host(&shared, id, "download link refresh dropped (task changed)");
        bump_and_notify(&shared);
        return;
    }
    let Some((state, part)) = work else {
        return;
    };
    if let Some(part) = part {
        let state_dir = lock(&shared.inner).state_dir.clone();
        remove_part_file(&state_dir, &part);
    }
    persist_task(&shared, &state);
    flip_pending_queue(&shared, id, state.progress_epoch);
    log_host(&shared, id, "download link refreshed");
    bump_and_notify(&shared);
    schedule(&shared);
}

/// A `refresh_link` probe failed: the task keeps its
/// URL and its status, gains the honest error, and the
/// refreshing flag clears — persisted + notified.
fn refresh_link_failed(shared: &Arc<Shared>, id: u64, snapshot: &TaskState, reason: &str) {
    let mut failed: Option<TaskState> = None;
    {
        let mut inner = lock(&shared.inner);
        if let Some(rt) = inner.tasks.get_mut(&id) {
            // Same revalidation as the success
            // apply — a failure is only painted onto the task
            // the probe was taken from; the in-flight flag is
            // always released (it is this probe's own). A
            // task that went foreign mid-probe is not ours
            // to paint an error onto either: the outcome is
            // dropped, nothing is persisted.
            let still_ours = !rt.foreign
                && rt.refreshing
                && rt.state.url == snapshot.url
                && rt.state.status == snapshot.status;
            rt.refreshing = false;
            if still_ours {
                rt.state.error = Some(format!("refresh failed: {reason}"));
                failed = Some(rt.state.clone());
            }
        }
    }
    if let Some(state) = failed {
        persist_task(shared, &state);
        log_host(shared, id, "download link refresh failed");
        bump_and_notify(shared);
    }
}

// ---------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------

/// One task's supervisor thread: probe → resume decision →
/// plan/preallocate → workers → finalize (complete / pause /
/// cancel / fail / restart-as-single-stream, at most once).
fn run_task(shared: Arc<Shared>, id: u64, tok: u64) {
    let snapshot = {
        let inner = lock(&shared.inner);
        inner.tasks.get(&id).map(|rt| rt.state.clone())
    };
    let Some(mut state) = snapshot else {
        return;
    };
    if control_of(&shared, id) != Control::Run {
        wind_down_stopped(&shared, id, &state, None, tok);
        return;
    }
    let cookies = state.cookies.clone();
    let cookie_for = |u: &str| cookie_header(&cookies, u);
    // The probe honors pause/cancel between hops.
    let probe_stop = || control_of(&shared, id) != Control::Run;

    // ---- Probe. ----
    let probe = match winhttp::probe(
        &state.url,
        &cookie_for,
        state.referer.as_deref(),
        &probe_stop,
    ) {
        Ok(p) => p,
        Err(FetchError::Stopped) => {
            wind_down_stopped(&shared, id, &state, None, tok);
            return;
        }
        Err(FetchError::Failed(e)) => {
            // A stop that landed during the probe wins over
            // the failure.
            fail_or_wind_down(&shared, id, state, e, tok);
            return;
        }
    };
    if control_of(&shared, id) != Control::Run {
        wind_down_stopped(&shared, id, &state, None, tok);
        return;
    }
    if !(200..400).contains(&probe.facts.status) {
        fail_or_wind_down(
            &shared,
            id,
            state,
            format!("HTTP {}", probe.facts.status),
            tok,
        );
        return;
    }

    // ---- Filename: the disposition name replaces the locked
    // name ONLY when the task has never started. ----
    let (downloads_dir, legacy_dir) = downloads_dirs(&shared);
    let part = part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);
    if state.downloaded() == 0 && !part.exists() {
        if let Some(raw) = &probe.disposition_name {
            let candidate = sanitize_file_name(raw);
            // A case variant of the locked name is the same
            // name: renaming to it would claim and then
            // release the one folded reservation.
            if name_key(&candidate) != name_key(&state.file_name) {
                // The dedupe consults the same three
                // sources `add` consults: the folders, this
                // manager's task names, and other processes'
                // fresh name reservations on disk. A peer
                // that started (or renamed) after this
                // process loaded is invisible to the first
                // two — its on-disk reservation is the only
                // sign it holds the name.
                let state_dir = lock(&shared.inner).state_dir.clone();
                let foreign_names = foreign_reserved_names(&state_dir, &shared.process_token);
                let renamed = {
                    let inner = lock(&shared.inner);
                    let renamed = dedupe_file_name(&candidate, |cand| {
                        name_taken_in_dirs(
                            &downloads_dir,
                            inner.legacy_downloads_dir.as_deref(),
                            cand,
                        ) || foreign_names.contains(&name_key(cand))
                            || inner.tasks.values().any(|t| {
                                t.state.id != id && name_key(&t.state.file_name) == name_key(cand)
                            })
                    });
                    // Dedupe exhaustion returns a
                    // still-taken name — keep the current name
                    // rather than claim a colliding one.
                    if name_taken_in_dirs(
                        &downloads_dir,
                        inner.legacy_downloads_dir.as_deref(),
                        &renamed,
                    ) || foreign_names.contains(&name_key(&renamed))
                        || inner.tasks.values().any(|t| {
                            t.state.id != id && name_key(&t.state.file_name) == name_key(&renamed)
                        })
                    {
                        state.file_name.clone()
                    } else {
                        renamed
                    }
                };
                if renamed != state.file_name {
                    // A failed claim means another process
                    // owns that name: this task is treated as
                    // foreign — its run is stopped — and the
                    // rename is never applied, so it never
                    // proceeds under an unreserved name.
                    if !try_claim(
                        &state_dir,
                        &name_claim_path(&state_dir, &renamed),
                        &shared.process_token,
                        id,
                        &renamed,
                    ) {
                        mark_task_foreign(&shared, id);
                        bump_and_notify(&shared);
                        return;
                    }
                    release_claim(
                        &name_claim_path(&state_dir, &state.file_name),
                        &shared.process_token,
                        id,
                    );
                    // The claim landed: now the rename is
                    // written into the task's shared state,
                    // so the locked name a peer can see taken
                    // is always the name this task will write.
                    {
                        let mut inner = lock(&shared.inner);
                        if let Some(rt) = inner.tasks.get_mut(&id) {
                            rt.state.file_name = renamed.clone();
                        }
                    }
                    state.file_name = renamed;
                }
            }
        }
    }
    let part = part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name);

    // ---- Resume decision + plan. ----
    let mut decision = resume_decision(&state, &probe.facts);
    let probed_total = probe.facts.total;
    // A resume with progress but no
    // validator shared by both sides rests on total-size
    // equality alone. Spot-check the partial file's edges
    // against the wire before trusting it; a mismatch is a
    // restart, never a splice.
    if matches!(decision, ResumeDecision::Resume) && state.downloaded() > 0 {
        let validators_shared = (state.etag.as_deref().and_then(strong_etag).is_some()
            && probe.facts.etag.as_deref().and_then(strong_etag).is_some())
            || (state.last_modified.is_some() && probe.facts.last_modified.is_some());
        if !validators_shared && !resume_spot_check(&shared, id, &state, &part) {
            if control_of(&shared, id) != Control::Run {
                wind_down_stopped(&shared, id, &state, None, tok);
                return;
            }
            crate::log::info(&format!(
                "download resume spot-check failed, restarting: {}",
                url_host(&state.url).unwrap_or_else(|| "unknown host".to_string())
            ));
            decision = ResumeDecision::Restart;
        }
    }
    // the.part's actual length was never
    // checked on the Resume path. A part truncated (or
    // extended) on disk between pause and resume was
    // `set_len`'d back to the total below and its segment map
    // trusted — splicing zeros into the finished file when a
    // shared validator had already waived the spot check
    // above. A length that differs from the probed total is a
    // restart, never a splice. (A MISSING part is the
    // preallocate step's own case: it replans the map there.)
    if matches!(decision, ResumeDecision::Resume) && state.downloaded() > 0 {
        if let Some(total) = probed_total {
            let part_len = std::fs::metadata(&part).map(|m| m.len()).ok();
            if part_len.is_some_and(|len| len != total) {
                if control_of(&shared, id) != Control::Run {
                    wind_down_stopped(&shared, id, &state, None, tok);
                    return;
                }
                crate::log::info(&format!(
                    "download resume part length mismatch, restarting: {}",
                    url_host(&state.url).unwrap_or_else(|| "unknown host".to_string())
                ));
                decision = ResumeDecision::Restart;
            }
        }
    }
    if matches!(decision, ResumeDecision::Restart) {
        let state_dir = lock(&shared.inner).state_dir.clone();
        remove_part_file(&state_dir, &part);
        state.segments = Vec::new();
    }
    // Validators and total track the probe: on Resume they
    // matched by the decision's own rules; on Fresh/Restart
    // they ARE the file's identity from now on.
    state.total = probed_total;
    state.etag = probe.facts.etag.clone();
    state.last_modified = probe.facts.last_modified.clone();
    let single = !probe.facts.accept_ranges || probed_total.is_none();
    if single {
        // Single-stream by construction: a rangeless or
        // unknown-total transfer starts at zero (the core's
        // resume rules have already forced Restart whenever
        // prior progress existed in these shapes).
        state.segments = vec![Segment {
            start: 0,
            end: probed_total.unwrap_or(0),
            done: 0,
        }];
    } else if !matches!(decision, ResumeDecision::Resume) {
        state.segments = plan_segments_capped(
            probed_total.unwrap_or(0),
            clamp_connections(state.connections),
        );
    }
    if matches!(decision, ResumeDecision::Resume) && !single {
        let mut planner = Planner::from_task(&state);
        planner.replan_pending(clamp_connections(state.connections));
        planner.sync_into(&mut state);
    }

    // ---- Preallocate / verify the .part file. ----
    // The part name enters the orphan registry BEFORE the
    // file is created: the registry is the sweep's proof
    // that this `.part` is Pico's, and registering first
    // means a crash in the create window leaves at most a
    // registry entry with no file, which the sweep prunes.
    {
        let state_dir = lock(&shared.inner).state_dir.clone();
        register_orphan_part(&state_dir, &format!("{}.part", state.file_name));
    }
    if let Some(total) = probed_total {
        if let Some(free) = free_disk_bytes(part.parent().unwrap_or(&downloads_dir)) {
            // The bytes still to write are the honest need:
            // a pre-sized `.part` may be sparse, so its
            // length reserves nothing. The check keeps the
            // reserve margin past this task's need and
            // accounts for the remaining bytes other running
            // tasks still have to write, so concurrent tasks
            // cannot each pass against the same free bytes.
            let need = total.saturating_sub(state.downloaded());
            let reserved = reserved_bytes_by_others(&shared, id);
            if !disk_space_sufficient(free, need, reserved) {
                fail_or_wind_down(
                    &shared,
                    id,
                    state,
                    format!(
                        "not enough disk space: the file needs {} more, {} free",
                        humanize_bytes(need),
                        humanize_bytes(free)
                    ),
                    tok,
                );
                return;
            }
        }
        if matches!(decision, ResumeDecision::Resume) && !part.exists() {
            state.segments = plan_segments_capped(total, clamp_connections(state.connections));
        }
        let sized = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part)
            .and_then(|f| f.set_len(total));
        if let Err(e) = sized {
            fail_or_wind_down(&shared, id, state, format!("cannot prepare file: {e}"), tok);
            return;
        }
    } else {
        // Unknown total: a fresh single stream truncates any
        // stale .part (its bytes are unclaimable by rule).
        let created = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part);
        if let Err(e) = created {
            fail_or_wind_down(&shared, id, state, format!("cannot prepare file: {e}"), tok);
            return;
        }
    }
    // A pause/cancel that landed during
    // the probe or preallocation owns the task now — this
    // run writes nothing more, not even its starting state.
    if !run_current(&shared, id, tok) {
        return;
    }
    preserve_live_connections(&shared, id, &mut state);
    // run_current cannot cover the wait for this lock: a
    // pause retiring the run in the gap must not be
    // overwritten with Downloading, and the persist below
    // must not run either. A failed recheck re-runs the
    // scheduler instead of stranding it (see
    // `gate_recheck_apply`).
    let proceed = gate_recheck_apply(&shared, id, tok, &mut state, |rt, state| {
        // A restart decision zeroed the map: bump the
        // progress epoch so a snapshot from before the
        // reset cannot persist over this state, and the
        // sync watermark follows it down, or the next
        // progress persist would skip its fsync. The
        // local state adopts the new epoch before its
        // own persist below.
        if state.downloaded() < rt.state.downloaded() {
            state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
        } else {
            state.progress_epoch = rt.state.progress_epoch;
        }
        rt.state = state.clone();
        rt.live_downloaded = state.downloaded();
        rt.synced_downloaded = rt.synced_downloaded.min(state.downloaded());
    });
    if !proceed {
        return;
    }
    persist_task(&shared, &state);
    log_host(&shared, id, "download started");

    // ---- Worker phases (the loop runs twice at most: the
    // restart-once-as-single-stream path re-enters it). ----
    let mut force_single = single;
    let mut restarted = false;
    loop {
        let phase = run_phase(&shared, id, &state, force_single, &part, tok);
        match phase {
            PhaseEnd::Finished(planned_state) => {
                state = planned_state;
                break;
            }
            PhaseEnd::Stopped(planned_state) => {
                wind_down_stopped(&shared, id, &planned_state, None, tok);
                return;
            }
            PhaseEnd::AlreadyFinalized => {
                return;
            }
            PhaseEnd::RangeDied(planned_state) => {
                state = planned_state;
                if restarted {
                    // This range death already spent
                    // its one in-run single-stream restart, so
                    // it must NOT classify as RangeLost (whose
                    // policy would grant another restart) —
                    // the class is forced to Other (FailNow).
                    fail_task_with_class(
                        &shared,
                        id,
                        state,
                        "server stopped honoring ranges".to_string(),
                        Some(FailureClass::Other),
                        None,
                        tok,
                    );
                    return;
                }
                if force_single {
                    fail_task(
                        &shared,
                        id,
                        state,
                        "server stopped honoring ranges".to_string(),
                        tok,
                    );
                    return;
                }
                // A pause/cancel that retired this run owns
                // the task now: truncating the `.part` or
                // overwriting the manager's Paused snapshot
                // with this zeroed Downloading one would lose
                // the progress and strand the task. The
                // generation is checked immediately before
                // the truncation and again before the
                // shared-state write and persist below.
                if !run_current(&shared, id, tok) {
                    return;
                }
                restarted = true;
                force_single = true;
                // Restart as ONE stream from zero: truncate the.
                // part, fresh 1-segment plan (total is known —
                // ranged mode implies it).
                let total = state.total.unwrap_or(0);
                {
                    let state_dir = lock(&shared.inner).state_dir.clone();
                    register_orphan_part(&state_dir, &format!("{}.part", state.file_name));
                }
                let truncated = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&part)
                    .and_then(|f| f.set_len(total));
                if let Err(e) = truncated {
                    fail_or_wind_down(&shared, id, state, format!("cannot prepare file: {e}"), tok);
                    return;
                }
                state.segments = vec![Segment {
                    start: 0,
                    end: total,
                    done: 0,
                }];
                if !run_current(&shared, id, tok) {
                    return;
                }
                preserve_live_connections(&shared, id, &mut state);
                // Same in-lock gate recheck as the start
                // write above: a failed recheck re-runs
                // the scheduler rather than stranding it.
                let proceed = gate_recheck_apply(&shared, id, tok, &mut state, |rt, state| {
                    // Truncated and zeroed: a new
                    // progress epoch (see the restart
                    // decision above).
                    state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                    rt.state = state.clone();
                    rt.live_downloaded = 0;
                    rt.synced_downloaded = 0;
                });
                if !proceed {
                    return;
                }
                persist_task(&shared, &state);
            }
        }
    }

    finalize_complete(&shared, id, state, &part, tok);
}

/// How one worker phase ended.
enum PhaseEnd {
    /// All workers exited with the control still at Run and no
    /// terminal report: the planner decides (complete or not).
    Finished(TaskState),
    /// Pause/Cancel was requested; the carried state is the
    /// one to persist (planner-synced — or a zeroed plan when
    /// a range death tainted the phase).
    Stopped(TaskState),
    /// A ranged request was answered as a whole-file 200.
    RangeDied(TaskState),
    /// A worker failure already finalized the task as Failed
    /// inside run_phase; the supervisor has nothing left to do.
    AlreadyFinalized,
}

/// Run one phase: build the planner from `state`, register it
/// live, spawn the workers, tick progress until they exit,
/// then fold the planner back into the returned state.
///
/// The worker POOL is dynamic: a connection-count change
/// mid-phase re-plans the pending ranges AND resizes the pool —
/// the tick spawns workers up to the new count, and surplus
/// workers retire at their next claim through retire tokens.
fn run_phase(
    shared: &Arc<Shared>,
    id: u64,
    state: &TaskState,
    single: bool,
    part: &Path,
    tok: u64,
) -> PhaseEnd {
    // An unknown-total single stream runs on an OPEN-ENDED
    // planner: its marker segment is claimable exactly once.
    // Every other shape uses the closed planner.
    let planner = Arc::new(Mutex::new(if single && state.total.is_none() {
        Planner::new_open_ended(state.segments.clone())
    } else {
        Planner::new(state.segments.clone())
    }));
    // Registering the live planner is a
    // shared-state write, and it is gated on this run still
    // being current — a task the manager retired (or one
    // that vanished) starts no phase at all. The workers'
    // generation view (token + the task's live_gen mirror)
    // is read from the same runtime in the same lock hold.
    let live_gen = {
        let mut inner = lock(&shared.inner);
        match inner.tasks.get_mut(&id) {
            Some(rt) if rt.gate.accepts(tok) => {
                rt.live_planner = Some(planner.clone());
                rt.live_downloaded = lock(&planner).downloaded();
                rt.live_gen.clone()
            }
            _ => return PhaseEnd::AlreadyFinalized,
        }
    };
    let report = Arc::new(Mutex::new(WorkerReport::default()));
    let ctx = Arc::new(WorkerCtx {
        url: state.url.clone(),
        cookies: Arc::new(state.cookies.clone()),
        referer: state.referer.clone(),
        bucket: shared.bucket.clone(),
        validator: state
            .etag
            .as_deref()
            .and_then(strong_etag)
            .map(str::to_string)
            .or_else(|| state.last_modified.clone()),
        validator_is_etag: state.etag.as_deref().and_then(strong_etag).is_some(),
        part_path: part.to_path_buf(),
        single,
        total: state.total,
        gen_token: tok,
        live_gen,
    });
    let worker_count = if single {
        1
    } else {
        clamp_connections(state.connections) as usize
    };
    let alive = Arc::new(AtomicUsize::new(0));
    let retire = Arc::new(AtomicUsize::new(0));
    let mut handles: Vec<JoinHandle<()>> = Vec::new();
    for _ in 0..worker_count {
        handles.push(spawn_worker(
            shared, id, &planner, &ctx, &report, &alive, &retire,
        ));
    }
    // Tick: sample speed, mirror live progress, apply pending
    // replans (and the pool resizes that ride them), throttle
    // notifications to one per TICK_MS.
    let mut last_notify = now_ms();
    // Mid-phase persistence bookkeeping — the last tick
    // time a progress snapshot was persisted for this run,
    // and the byte count it carried (a tick with no new
    // bytes writes nothing).
    let mut last_mid_persist = now_ms();
    let mut last_mid_downloaded = lock(&planner).downloaded();
    while alive.load(Ordering::SeqCst) > 0 {
        std::thread::sleep(Duration::from_millis(TICK_MS));
        let downloaded = lock(&planner).downloaded();
        // Bounded mid-phase persistence. At most once per
        // MID_PHASE_PERSIST_MS, snapshot the live planner
        // into the task state exactly the way
        // `pause_all_and_persist` does and persist it, so
        // an unclean exit resumes from seconds-old
        // progress instead of the phase-start map. The
        // generation gate is checked first: a stale run
        // persists nothing (the manager's snapshot or a
        // newer run is the final word).
        {
            let now = now_ms();
            if downloaded != last_mid_downloaded
                && now.saturating_sub(last_mid_persist) >= MID_PHASE_PERSIST_MS
                && run_current(shared, id, tok)
            {
                last_mid_persist = now;
                last_mid_downloaded = downloaded;
                let mut snapshot = state.clone();
                lock(&planner).sync_into(&mut snapshot);
                preserve_live_connections(shared, id, &mut snapshot);
                // Bytes durable before the record claiming
                // them: a power loss must not leave the
                // persisted map vouching for zero-filled
                // holes in the pre-sized `.part`.
                sync_part_before_persist(shared, id, &snapshot, part);
                persist_task(shared, &snapshot);
            }
        }
        let replan = {
            let mut inner = lock(&shared.inner);
            if let Some(rt) = inner.tasks.get_mut(&id) {
                rt.speed.record(now_ms(), downloaded);
                rt.live_downloaded = downloaded;
                rt.replan_request.take()
            } else {
                None
            }
        };
        if let Some(n) = replan {
            if !single {
                lock(&planner).replan_pending(n);
                let want = clamp_connections(n) as usize;
                let alive_now = alive.load(Ordering::SeqCst);
                if alive_now < want {
                    // Growing: cancel any pending retirements
                    // first, then spawn the difference.
                    retire.store(0, Ordering::SeqCst);
                    for _ in 0..(want - alive_now) {
                        handles.push(spawn_worker(
                            shared, id, &planner, &ctx, &report, &alive, &retire,
                        ));
                    }
                } else if alive_now > want {
                    retire.store(alive_now - want, Ordering::SeqCst);
                }
            }
        }
        let now = now_ms();
        if now.saturating_sub(last_notify) >= TICK_MS {
            last_notify = now;
            bump_and_notify(shared);
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
    // Fold the planner back into the task state. (Since the
    // transport's pre-body judgment, progress only ever
    // counts bytes of a validated response — there is no
    // untrusted-tail rewind left to apply.)
    let mut out = state.clone();
    lock(&planner).sync_into(&mut out);
    // The fold-back is gated too — when
    // this run went stale mid-phase, the manager's snapshot
    // (or a newer run) is the final word and this block must
    // not touch shared state at all.
    if !run_current(shared, id, tok) {
        return PhaseEnd::AlreadyFinalized;
    }
    preserve_live_connections(shared, id, &mut out);
    {
        let mut inner = lock(&shared.inner);
        if let Some(rt) = inner.tasks.get_mut(&id) {
            rt.live_planner = None;
            rt.live_downloaded = out.downloaded();
            rt.state = out.clone();
        }
    }
    let (report_failed, range_died, retry_after_ms) = {
        let r = lock(&report);
        (r.failed.clone(), r.range_died, r.retry_after_ms)
    };
    if let Some(error) = report_failed {
        // A worker failure finalizes as Failed regardless of a
        // racing pause: the error is the news the user needs,
        // and resume re-enters cleanly from the rewound state.
        fail_task_with_class(shared, id, out, error, None, retry_after_ms, tok);
        return PhaseEnd::AlreadyFinalized;
    }
    if range_died {
        if control_of(shared, id) == Control::Run {
            return PhaseEnd::RangeDied(out);
        }
        // Paused/cancelled while a 200-on-ranged was in flight:
        // other segments may hold shifted bytes from the
        // whole-file body, so NO progress from this phase is
        // trustworthy. Persist a zeroed fresh plan instead of
        // spliced progress (the .part is re-cut on resume).
        let mut zeroed = out.clone();
        if let Some(total) = zeroed.total {
            zeroed.segments = plan_segments_capped(total, clamp_connections(zeroed.connections));
        } else {
            zeroed.segments = vec![Segment {
                start: 0,
                end: 0,
                done: 0,
            }];
        }
        return PhaseEnd::Stopped(zeroed);
    }
    if control_of(shared, id) != Control::Run {
        return PhaseEnd::Stopped(out);
    }
    PhaseEnd::Finished(out)
}

/// Spawn one pool worker; `alive` is incremented before the
/// spawn and decremented by the wrapper when the worker
/// exits, so the supervisor's tick always sees the true
/// pool size.
#[allow(clippy::too_many_arguments)]
fn spawn_worker(
    shared: &Arc<Shared>,
    id: u64,
    planner: &Arc<Mutex<Planner>>,
    ctx: &Arc<WorkerCtx>,
    report: &Arc<Mutex<WorkerReport>>,
    alive: &Arc<AtomicUsize>,
    retire: &Arc<AtomicUsize>,
) -> JoinHandle<()> {
    alive.fetch_add(1, Ordering::SeqCst);
    let (sh, pl, rp, cx, al, rt) = (
        shared.clone(),
        planner.clone(),
        report.clone(),
        ctx.clone(),
        alive.clone(),
        retire.clone(),
    );
    std::thread::spawn(move || {
        worker_loop(sh, id, pl, cx, rp, rt);
        al.fetch_sub(1, Ordering::SeqCst);
    })
}

/// Pause/Cancel finalization from any supervisor point. Pause:
/// persist the (planner-synced when available) state as Paused.
/// Cancel: delete `.part` + state file and remove the record.
fn wind_down_stopped(
    shared: &Arc<Shared>,
    id: u64,
    state: &TaskState,
    planner: Option<&Arc<Mutex<Planner>>>,
    tok: u64,
) {
    // FIRST LINE, before anything is
    // read or written — a stale run winds down nothing. The
    // manager action that retired this run has already
    // persisted the task's final word (or removed it).
    if !run_current(shared, id, tok) {
        return;
    }
    let control = control_of(shared, id);
    let (downloads_dir, legacy_dir) = downloads_dirs(shared);
    let mut state = state.clone();
    if let Some(planner) = planner {
        lock(planner).sync_into(&mut state);
    }
    preserve_live_connections(shared, id, &mut state);
    match control {
        Control::Cancel => {
            // The record stays; the owner handles it.
            if task_is_foreign(shared, id) {
                crate::log::info(&format!(
                    "download cancel wind-down skipped for task {id}: owned by another process"
                ));
                return;
            }
            {
                let mut inner = lock(&shared.inner);
                inner.tasks.remove(&id);
                inner.order.retain(|t| *t != id);
            }
            let state_dir = lock(&shared.inner).state_dir.clone();
            remove_part_file(
                &state_dir,
                &part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name),
            );
            delete_task_file(&state_dir, id);
            release_task_claims(shared, id, &state.file_name);
            let host = url_host(&state.url).unwrap_or_else(|| "unknown host".to_string());
            crate::log::info(&format!("download cancelled: {host}"));
            bump_and_notify(shared);
            schedule(shared);
        }
        Control::Pause => {
            state.status = TaskStatus::Paused;
            {
                let mut inner = lock(&shared.inner);
                match inner.tasks.get_mut(&id) {
                    Some(rt) if rt.state.progress_epoch == state.progress_epoch => {
                        // A zeroed plan (range death under a
                        // pause) discards the phase's bytes:
                        // new epoch, watermark follows down,
                        // and the snapshot adopts the epoch
                        // before its persist below.
                        if state.downloaded() < rt.state.downloaded() {
                            state.progress_epoch = rt.state.progress_epoch.wrapping_add(1);
                            rt.synced_downloaded = rt.synced_downloaded.min(state.downloaded());
                        }
                        rt.state = state.clone();
                        rt.live_planner = None;
                        rt.live_downloaded = state.downloaded();
                        rt.supervisor = None;
                    }
                    // Reset under us: the newer run owns
                    // the task; write nothing.
                    _ => return,
                }
            }
            sync_part_before_persist(
                shared,
                id,
                &state,
                &part_path_resolved(&downloads_dir, legacy_dir.as_deref(), &state.file_name),
            );
            persist_task(shared, &state);
            log_host(shared, id, "download paused");
            bump_and_notify(shared);
            schedule(shared);
        }
        Control::Run => {
            // It is unreachable today (every Pause/Cancel
            // writer invalidates the generation gate in the
            // same lock hold, and the gate check above returns
            // for any run those writers retired), but the arm
            // now says so in the log and writes NOTHING,
            // instead of silently writing Paused.
            let host = url_host(&state.url).unwrap_or_else(|| "unknown host".to_string());
            crate::log::info(&format!(
                "download wind-down reached with control=Run (no status written): {host}"
            ));
        }
    }
}

/// Completion: the planner says every byte is in (the caller
/// has verified the counts). Rename `.part` to the final name
/// — re-deduped at rename time against the folder — then mark
/// Complete and persist. The finalize gate: this run still
/// owns the task and no pause/cancel has landed. Re-checked
/// after EVERY long stage of `finalize_complete`, not just at
/// entry — the tail (fsync, expected-hash verify, rename,
/// final hash) can take seconds on a large file, and a stop
/// that lands inside it must win over the Complete persist.
fn finalize_gate_alive(shared: &Arc<Shared>, id: u64, tok: u64) -> bool {
    // Ownership is part of the gate: a task that went
    // foreign mid-finalize must not fsync, rename or
    // persist anything — the `.part` and the final name
    // belong to the process that owns the task now.
    run_current(shared, id, tok)
        && control_of(shared, id) == Control::Run
        && !task_is_foreign(shared, id)
}

/// The `Zone.Identifier` alternate-data-stream content
/// that marks a downloaded file as coming from the
/// internet zone: `ZoneId=3`, plus the referrer and host
/// URLs when the task carries them. Only origin + path
/// are written: userinfo, the query and the fragment are
/// stripped here at the sink, so embedded credentials or
/// a signed URL's token never land in the stream (the
/// stream travels with the file wherever it is copied),
/// even if an upstream path ever stops stripping them.
/// A value with control characters (a CR/LF could forge
/// extra stream lines) is skipped whole, never sanitized
/// into a different URL.
fn zone_identifier_content(referer: Option<&str>, url: Option<&str>) -> String {
    let mut out = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    fn clean(value: Option<&str>) -> Option<String> {
        let value = value
            .filter(|v| !v.is_empty() && v.len() <= 8192 && !v.chars().any(char::is_control))?;
        let end = value.find(['?', '#']).unwrap_or(value.len());
        let stripped = strip_url_userinfo(&value[..end]);
        if stripped.is_empty() {
            None
        } else {
            Some(stripped)
        }
    }
    if let Some(referrer) = clean(referer) {
        out.push_str(&format!("ReferrerUrl={referrer}\r\n"));
    }
    if let Some(host) = clean(url) {
        out.push_str(&format!("HostUrl={host}\r\n"));
    }
    out
}

/// Stamp the finished file with its mark of the web, so
/// the operating system's zone checks apply when the user
/// opens it — Pico fetched the bytes itself, so nothing
/// else stamps the file. Best-effort: a failure is logged
/// (task id only) and never fails the download. The stream
/// is written after the finalize rename and before the
/// name claim is released.
#[cfg(windows)]
fn write_zone_identifier(path: &Path, id: u64, referer: Option<&str>, url: &str) {
    let mut ads = path.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    if let Err(e) = std::fs::write(&ads, zone_identifier_content(referer, Some(url))) {
        crate::log::error(&format!(
            "download mark-of-the-web write failed (task {id}): {e}"
        ));
    }
}

#[cfg(not(windows))]
fn write_zone_identifier(_path: &Path, _id: u64, referer: Option<&str>, url: &str) {
    // No alternate data streams off Windows; the content
    // builder still runs so it stays compiled and tested.
    let _ = zone_identifier_content(referer, Some(url));
}

/// Rename without replacing an existing destination: the
/// finalize rename must never overwrite a file that landed
/// at the target after the last existence check. Windows
/// moves write-through WITHOUT the replace flag, so an
/// existing destination fails with already-exists and the
/// caller dedupes to a fresh name. Transient opener races
/// retry through the shared replace-retry policy; the
/// already-exists answer is not transient and returns at
/// once.
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    pico_core::core::persist::replace_with_retry(|| rename_no_replace_once(from, to))
}

#[cfg(windows)]
fn rename_no_replace_once(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let from_w = wide(from);
    let to_w = wide(to);
    // SAFETY: both buffers are NUL-terminated wide strings
    // that outlive the call; the flag is the documented
    // write-through move without replace-existing, so an
    // existing destination is an error, never an overwrite.
    let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn rename_no_replace_once(from: &Path, to: &Path) -> std::io::Result<()> {
    // The host fallback guards with an existence check; the
    // Windows move above is the atomic no-replace form the
    // shipped build relies on.
    if to.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination exists",
        ));
    }
    std::fs::rename(from, to)
}

/// Take a name claim for a finalize target, deduping
/// against the final folder, other processes' fresh name
/// reservations, every sibling task's reserved name in
/// this manager, and every name already attempted (the
/// `skip` set carries folded keys). All comparisons fold
/// case. Returns the name actually claimed, or `None`
/// when no candidate could be claimed. For the task's
/// reserved name this is a refresh of the claim it
/// already holds; for a re-deduped name it is the
/// reservation the rename will rely on — without it,
/// another process could claim the same target during
/// the long fsync/hash stages and be overwritten by the
/// rename. The claim token is per-process, so without the
/// sibling check a re-deduped candidate could claim a
/// sibling task's name and steal it.
fn claim_final_name(
    shared: &Arc<Shared>,
    id: u64,
    start: &str,
    final_dir: &Path,
    skip: &std::collections::HashSet<String>,
) -> Option<String> {
    let (state_dir, sibling_keys) = {
        let inner = lock(&shared.inner);
        let sibling_keys: std::collections::HashSet<String> = inner
            .tasks
            .values()
            .filter(|rt| rt.state.id != id)
            .map(|rt| name_key(&rt.state.file_name))
            .collect();
        (inner.state_dir.clone(), sibling_keys)
    };
    let foreign_names = foreign_reserved_names(&state_dir, &shared.process_token);
    let taken = |cand: &str, attempted: &std::collections::HashSet<String>| {
        attempted.contains(&name_key(cand))
            || final_dir.join(cand).exists()
            || foreign_names.contains(&name_key(cand))
            || sibling_keys.contains(&name_key(cand))
    };
    let mut attempted: std::collections::HashSet<String> = skip.clone();
    let mut candidate = start.to_string();
    for _ in 0..10_000 {
        candidate = dedupe_file_name(&candidate, |cand| taken(cand, &attempted));
        if taken(&candidate, &attempted) {
            // Dedupe exhaustion: the last tried name is
            // still taken, so there is nothing to claim.
            return None;
        }
        if try_claim(
            &state_dir,
            &name_claim_path(&state_dir, &candidate),
            &shared.process_token,
            id,
            &candidate,
        ) {
            return Some(candidate);
        }
        attempted.insert(name_key(&candidate));
    }
    None
}

fn finalize_complete(shared: &Arc<Shared>, id: u64, mut state: TaskState, part: &Path, tok: u64) {
    // A stale run completes nothing —
    // the gate comes before even the control check below.
    if !run_current(shared, id, tok) {
        return;
    }
    // Ownership comes before every durable step below:
    // a task that went foreign must not be fsynced into a
    // rename or persisted from here — its `.part` is the
    // new owner's data now. (The gate re-checks between
    // the long stages include this same ownership check,
    // via `finalize_gate_alive`.)
    if task_is_foreign(shared, id) {
        crate::log::info(&format!(
            "download finalize skipped for task {id}: owned by another process"
        ));
        return;
    }
    if control_of(shared, id) != Control::Run {
        wind_down_stopped(shared, id, &state, None, tok);
        return;
    }
    preserve_live_connections(shared, id, &mut state);
    let downloaded = state.downloaded();
    if let Some(total) = state.total {
        if downloaded != total || !lock_planner_finished(&state) {
            fail_task(shared, id, state, "size mismatch".to_string(), tok);
            return;
        }
    }
    let downloads_dir = lock(&shared.inner).downloads_dir.clone();
    // For every ordinary task the .part is in the downloads
    // folder, so this directory IS `downloads_dir`.
    let final_dir = part
        .parent()
        .map_or_else(|| downloads_dir.clone(), std::path::Path::to_path_buf);
    // Re-dedupe at rename time against the folder: the locked
    // name was free at ADD time, but a same-named file may have
    // landed since (another task's completion is already
    // excluded by the tasks' own name dedupe; this covers
    // files that arrived from outside the manager). Our own
    // final file does not exist yet — only its `.part` does —
    // so a plain existence check is honest.
    let final_name = dedupe_file_name(&state.file_name, |cand| final_dir.join(cand).exists());
    let final_path = final_dir.join(&final_name);
    // `dedupe_file_name` returns its last tried
    // name when every candidate is taken (the ~100k-collision
    // exhaustion path) — renaming onto it would REPLACE a
    // different file. A still-existing candidate here can only
    // be that exhaustion case, so completion fails honestly
    // instead of overwriting.
    if final_path.exists() {
        fail_task(
            shared,
            id,
            state,
            "cannot move finished file: too many files with this name".to_string(),
            tok,
        );
        return;
    }
    // The final name must be CLAIMED before the long
    // stages below, not merely checked: in the re-deduped
    // case (an outside file took the reserved name during
    // the download) the new name was never reserved, so
    // during the fsync and the full-file hash another
    // process could claim it, start its own download of
    // it, and be overwritten by this rename. Claiming may
    // itself move the target to a fresher deduped name.
    // When no name can be claimed, completion fails
    // safely: the `.part` is kept and the task is left
    // Failed, where it can be retried — never overwritten
    // onto someone else's file.
    let state_dir = lock(&shared.inner).state_dir.clone();
    let final_name = match claim_final_name(
        shared,
        id,
        &final_name,
        &final_dir,
        &std::collections::HashSet::new(),
    ) {
        Some(claimed) => claimed,
        None => {
            fail_task(
                shared,
                id,
                state,
                "cannot move finished file: no free name could be reserved".to_string(),
                tok,
            );
            return;
        }
    };
    let final_path = final_dir.join(&final_name);
    // `save_task` already fsyncs the task JSON, so without
    // this the durable record could vouch for bytes a power
    // loss took back — and the `.part` is pre-sized to the
    // full length, so its length cannot reveal zero-filled
    // holes. The record of completion must never become
    // durable before the data it describes.
    // The `.part` on disk must be the file the segment map
    // describes: a truncated/extended part (or a directory
    // planted at its path) must not rename into a Complete
    // record claiming `downloaded` bytes.
    match std::fs::metadata(part) {
        Ok(meta) if meta.is_file() && meta.len() == downloaded => {}
        _ => {
            fail_task(shared, id, state, "size mismatch".to_string(), tok);
            return;
        }
    }
    if !sync_part_file(part) {
        fail_task(
            shared,
            id,
            state,
            "cannot finish download: the file could not be flushed to disk".to_string(),
            tok,
        );
        return;
    }
    // The fsync was a long stage — if a pause/cancel
    // landed during it, the manager's word stands and this
    // run persists nothing.
    if !finalize_gate_alive(shared, id, tok) {
        crate::log::info("download finalize aborted after sync: run retired");
        return;
    }
    let mut verified_sha256: Option<String> = None;
    if let Some(expected) = state.sha256.clone() {
        match sha256_of_file(part) {
            Some(actual) if actual == expected => verified_sha256 = Some(actual),
            _ => {
                fail_task(
                    shared,
                    id,
                    state,
                    "checksum mismatch — the downloaded file does not match its expected SHA-256"
                        .to_string(),
                    tok,
                );
                return;
            }
        }
    }
    // Re-check after the expected-hash verify (itself
    // a full-file read), and again immediately before the
    // rename — the last point where stopping is free.
    if !finalize_gate_alive(shared, id, tok) {
        crate::log::info("download finalize aborted before rename: run retired");
        return;
    }
    // The rename never replaces an existing destination:
    // a file that appeared at the target while the stages
    // above ran is not ours to overwrite. The move is
    // write-through on Windows, so a power loss in this
    // window cannot roll it back and leave a Complete
    // record naming a final file that does not exist. An
    // already-exists answer dedupes to a fresh claimed
    // name and retries, bounded; when no fresh name can be
    // claimed, completion fails safely with the `.part`
    // kept, exactly like the claim failure above. The fsync
    // of the `.part` above stays first: the record of
    // completion must never become durable before the data
    // it describes.
    let mut final_name = final_name;
    let mut final_path = final_path;
    let mut skip: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut rename_attempts = 0u32;
    loop {
        rename_attempts += 1;
        match rename_no_replace(part, &final_path) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && rename_attempts < 16 => {
                skip.insert(name_key(&final_name));
                match claim_final_name(shared, id, &final_name, &final_dir, &skip) {
                    Some(fresh) => {
                        if fresh != final_name && final_name != state.file_name {
                            release_claim(
                                &name_claim_path(&state_dir, &final_name),
                                &shared.process_token,
                                id,
                            );
                        }
                        final_name = fresh;
                        final_path = final_dir.join(&final_name);
                    }
                    None => {
                        fail_task(
                            shared,
                            id,
                            state,
                            "cannot move finished file: target appeared during finalize"
                                .to_string(),
                            tok,
                        );
                        return;
                    }
                }
            }
            Err(e) => {
                fail_task(
                    shared,
                    id,
                    state,
                    format!("cannot move finished file: {e}"),
                    tok,
                );
                return;
            }
        }
    }
    // The rename may have re-deduped the name: journal
    // the actual final name into the surviving record
    // NOW, before the zone-id/hash stages. A crash or
    // pause in those stages otherwise leaves the record
    // naming the original file, and recovery can neither
    // find the real finished file nor tell an unrelated
    // same-length file at the original name from it.
    // Only the name changes; a pause's status stands.
    let journaled_state = journal_final_name(shared, id, &final_name, downloaded);
    if let Some(journaled_state) = journaled_state {
        persist_task(shared, &journaled_state);
    }
    // The finished file carries its mark of the web from
    // here, stamped after the rename and before the name
    // claim is released below. The `.part` is gone, so its
    // orphan registry entry goes with it.
    write_zone_identifier(&final_path, id, state.referer.as_deref(), &state.url);
    unregister_orphan_part(&state_dir, &format!("{}.part", state.file_name));
    let reserved_name = state.file_name.clone();
    state.file_name = final_name;
    // SHA-256 of the finished file, streamed in 64 KiB chunks
    // AFTER the rename and BEFORE the persist below, so the
    // persisted Complete record already carries it. Any io
    // error leaves `sha256` as None and completion still
    // stands — the hash is a courtesy for the page's copy
    // button, never a completion gate.
    let computed_sha256 = verified_sha256.or_else(|| sha256_of_file(&final_path));
    // The final hash was the longest stage. If the gate
    // died during it, do NOT persist Complete: a cancel
    // already removed the record (the finished file stays
    // on disk, as a cancel of a Complete task leaves it),
    // and a pause already persisted Paused — whose record
    // the load/resume reconciliation will promote from
    // this very final file instead of re-downloading.
    if !finalize_gate_alive(shared, id, tok) {
        crate::log::info("download finalize aborted after final hash: run retired");
        return;
    }
    state.sha256 = computed_sha256;
    if state.sha256.is_none() {
        crate::log::error(&format!(
            "download sha256 failed (task {id}): finished file could not be hashed"
        ));
    }
    if state.total.is_none() {
        // Unknown-total stream: the downloaded count IS the
        // size from here on (the view's done line uses it too).
        state.total = Some(downloaded);
    }
    state.status = TaskStatus::Complete;
    state.error = None;
    state.error_hint = None;
    state.auto_retries = 0;
    // A completed task's session cookies are
    // never used again (refresh-link accepts only Failed /
    // Paused / Queued), so they stop being persisted here
    // instead of overstaying in the plaintext task file for
    // the record's whole lifetime.
    state.cookies.clear();
    let size = humanize_bytes(state.total.unwrap_or(downloaded));
    let name = state.file_name.clone();
    {
        let mut inner = lock(&shared.inner);
        if let Some(rt) = inner.tasks.get_mut(&id) {
            rt.state = state.clone();
            rt.live_planner = None;
            rt.live_downloaded = state.downloaded();
            rt.supervisor = None;
            rt.retry_not_before = 0;
            rt.retry_restart = false;
        }
    }
    persist_task(shared, &state);
    // Terminal — the final file itself reserves the
    // name from here; the task claim stays while loaded.
    {
        let state_dir = lock(&shared.inner).state_dir.clone();
        release_claim(
            &name_claim_path(&state_dir, &name),
            &shared.process_token,
            id,
        );
        release_claim(
            &name_claim_path(&state_dir, &reserved_name),
            &shared.process_token,
            id,
        );
    }
    crate::log::info(&format!(
        "download completed: task {id} ({size}, {})",
        extension_class(&name)
    ));
    bump_and_notify(shared);
    schedule(shared);
}

/// Stream a finished file through SHA-256 in 64 KiB chunks.
/// `None` on any io error — the caller logs it and
/// completion stands without a hash.
fn sha256_of_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize_hex())
}

/// Did the state's own segment map finish? (The supervisor's
/// completion gate alongside the byte count.)
fn lock_planner_finished(state: &TaskState) -> bool {
    Planner::from_task(state).all_finished()
}

// ---------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------

/// One worker thread: claim → fetch → report, until the
/// planner is exhausted, the control stops it, a terminal
/// report (failure / range death) stops everyone, or the
/// pool shrinks and this worker draws a retire token.
fn worker_loop(
    shared: Arc<Shared>,
    id: u64,
    planner: Arc<Mutex<Planner>>,
    ctx: Arc<WorkerCtx>,
    report: Arc<Mutex<WorkerReport>>,
    retire: Arc<AtomicUsize>,
) {
    let should_stop = |shared: &Arc<Shared>, report: &Arc<Mutex<WorkerReport>>| {
        control_of(shared, id) != Control::Run || lock(report).is_terminal()
    };
    loop {
        if should_stop(&shared, &report) {
            return;
        }
        // A stale run claims no new
        // work. (Without this, a worker whose fetch just went
        // stale in the instant a resume started a newer run —
        // control back at Run — would re-claim from its OLD
        // planner forever, each fetch dying at its own gate.)
        if ctx.live_gen.load(Ordering::SeqCst) != ctx.gen_token {
            return;
        }
        // Pool shrink: holding a retire token means the pool
        // is over the (lowered) connection count — exit so a
        // later claim doesn't over-subscribe the task.
        if retire
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                if v > 0 {
                    Some(v - 1)
                } else {
                    None
                }
            })
            .is_ok()
        {
            return;
        }
        let claim = lock(&planner).claim();
        let Some(claim) = claim else {
            return;
        };
        // Segments are addressed by their start offset, never
        // by vector position: a steal or replan can
        // rebuild the vector, but a start names one range
        // forever.
        let key = match claim {
            Claim::Fresh(start) => start,
            Claim::Steal { start, .. } => start,
        };
        let Some(seg) = lock(&planner).segment(key) else {
            return;
        };
        fetch_segment(&shared, id, &planner, &ctx, &report, key, seg);
        // fetch_segment returns after finishing the segment,
        // releasing it (stop), or recording a terminal report —
        // the loop head re-checks the stop conditions either way.
    }
}

/// Fetch one claimed segment, with the retry policy:
/// up to 3 attempts, backoff 500 ms × 2^n slept in 100 ms
/// slices (control honored throughout). Writes go through the
/// worker's OWN file handle, seek-per-chunk; `planner.progress`
/// is reported only after bytes are written.
fn fetch_segment(
    shared: &Arc<Shared>,
    id: u64,
    planner: &Arc<Mutex<Planner>>,
    ctx: &Arc<WorkerCtx>,
    report: &Arc<Mutex<WorkerReport>>,
    key: u64,
    seg: Segment,
) {
    let base_done = seg.done;
    // Where the next attempt starts, as a segment `done` value:
    // after a transport error the planner's count is honest
    // (real file bytes) and the attempt resumes there; after
    // an invalid-status answer the attempt restarts from the
    // claim's base (the transport's pre-body judgment means
    // no untrusted bytes were written, so this is a choice,
    // not a repair).
    let mut resume_from = base_done;
    let mut attempt: u32 = 0;
    // Assigned on every path that can break out of the retry
    // loop below (each failure branch sets it before breaking).
    let mut last_error: String;
    loop {
        if control_of(shared, id) != Control::Run
            || lock(report).is_terminal()
            || ctx.live_gen.load(Ordering::SeqCst) != ctx.gen_token
        {
            lock(planner).release(key);
            return;
        }
        attempt += 1;
        if attempt > 1 {
            let backoff = RETRY_BASE_MS.saturating_mul(1u64 << (attempt - 2).min(6));
            if !sleep_sliced(shared, id, report, backoff) {
                lock(planner).release(key);
                return;
            }
        }
        let cur = lock(planner).segment(key).unwrap_or(Segment {
            start: seg.start,
            end: seg.end,
            done: resume_from,
        });
        if !ctx.single && cur.is_finished() {
            return;
        }
        let start = cur.start.saturating_add(resume_from);
        let range = if ctx.single {
            None
        } else {
            Some((start, cur.end.saturating_sub(1)))
        };
        let if_range = if range.is_some() {
            ctx.validator.as_deref()
        } else {
            None
        };
        let cookies = ctx.cookies.clone();
        let cookie_for = move |u: &str| cookie_header(&cookies, u);
        let stop_shared = shared.clone();
        let stop_report = report.clone();
        let stop_gen = ctx.live_gen.clone();
        let stop_token = ctx.gen_token;
        let should_stop = move || {
            control_of(&stop_shared, id) != Control::Run
                || stop_gen.load(Ordering::SeqCst) != stop_token
                || lock(&stop_report).is_terminal()
        };
        // The worker's OWN handle to the .part file: write at
        // exact offsets, never append.
        let mut file = match OpenOptions::new().write(true).open(&ctx.part_path) {
            Ok(f) => f,
            Err(e) => {
                last_error = format!("cannot open file: {e}");
                if attempt >= MAX_ATTEMPTS {
                    break;
                }
                continue;
            }
        };
        // Sink write bound. Ranged: the segment's LIVE end
        // — if a thief stole the tail mid-flight, the
        // bytes past the new end are the thief's, and writing
        // them would splice two bodies into one range. A body
        // running past an UNshrunk end is a protocol violation
        // (RANGE_OVERFLOW). Single-stream: the known total, or
        // the disk guard for an unknown one.
        let cap: u64 = if range.is_some() {
            cur.end.saturating_sub(start)
        } else {
            match ctx.total {
                Some(t) => t.saturating_sub(start),
                None => u64::MAX,
            }
        };
        let mut written: u64 = 0;
        // The guard checks on the first chunk, then on its
        // cadence: an unknown free-space figure shortens
        // the cadence instead of disabling the guard.
        let mut disk_since_check: u64 = DISK_CHECK_EVERY;
        let mut disk_check_every: u64 = DISK_CHECK_EVERY;
        let disk_dir = ctx
            .part_path
            .parent()
            .map_or_default(std::path::Path::to_path_buf);
        let planner_sink = planner.clone();
        // Straggler watchdog state: the
        // open window's start (ms) and this segment's
        // planner count when it opened. Judged once per
        // STRAGGLER_WINDOW_MS of THIS attempt, in the sink.
        let mut straggler_window: Option<(u64, u64)> = None;
        let mut sink = |bytes: &[u8]| -> Result<(), String> {
            // The write gate is the sink's FIRST statement —
            // a stale run (or a stopped control) writes not
            // one more byte, even a chunk already in hand.
            if ctx.live_gen.load(Ordering::SeqCst) != ctx.gen_token
                || control_of(shared, id) != Control::Run
            {
                return Err(STALE_RUN.to_string());
            }
            // Draw this chunk's FULL length from the one
            // shared bucket BEFORE any byte is written (rate
            // counts pre-write bytes — that is the design).
            // Rate 0 = off. While waiting, the same stale/stop
            // gate as above is re-checked each slice; tripping
            // it retires the worker with THROTTLE_STOP, which
            // fetch_segment treats exactly like STALE_RUN. No
            // lock is held across the sleep. The drain
            // proceeds at once from a non-negative balance and
            // the overdraft is repaid (debt_wait_ms) before
            // the next chunk draws.
            {
                let len = bytes.len() as u64;
                loop {
                    if ctx.live_gen.load(Ordering::SeqCst) != ctx.gen_token
                        || control_of(shared, id) != Control::Run
                    {
                        return Err(THROTTLE_STOP.to_string());
                    }
                    let wait = {
                        let mut bucket = lock(&ctx.bucket);
                        if bucket.rate() == 0 {
                            break;
                        }
                        if bucket.drain(len, now_ms()) {
                            break;
                        }
                        bucket.debt_wait_ms(now_ms())
                    };
                    std::thread::sleep(Duration::from_millis(wait.min(50)));
                }
            }
            if range.is_some() {
                let live_end = lock(&planner_sink).segment(key).map_or(cur.end, |s| s.end);
                let allowed = live_end.saturating_sub(start).saturating_sub(written);
                if (bytes.len() as u64) > allowed {
                    if live_end < cur.end {
                        // Stolen from mid-flight: write the
                        // prefix that is still ours, then
                        // retire from this segment quietly.
                        if allowed > 0 {
                            let take = usize::try_from(allowed).unwrap_or(usize::MAX);
                            file.seek(SeekFrom::Start(start.saturating_add(written)))
                                .map_err(|e| format!("seek failed: {e}"))?;
                            file.write_all(&bytes[..take])
                                .map_err(|e| format!("write failed: {e}"))?;
                            written = written.saturating_add(allowed);
                            lock(&planner_sink).progress_at(
                                key,
                                resume_from.saturating_add(written),
                                now_ms(),
                            );
                        }
                        return Err(SEGMENT_SHRUNK.to_string());
                    }
                    return Err(RANGE_OVERFLOW.to_string());
                }
            } else if written.saturating_add(bytes.len() as u64) > cap {
                // Label the two overflow
                // shapes honestly.
                if ctx.single && ctx.total.is_some() {
                    return Err("server sent more bytes than its stated size".to_string());
                }
                return Err(RANGE_OVERFLOW.to_string());
            }
            file.seek(SeekFrom::Start(start.saturating_add(written)))
                .map_err(|e| format!("seek failed: {e}"))?;
            file.write_all(bytes)
                .map_err(|e| format!("write failed: {e}"))?;
            written = written.saturating_add(bytes.len() as u64);
            // Only now — bytes on disk — may progress advance.
            lock(&planner_sink).progress_at(key, resume_from.saturating_add(written), now_ms());
            // Straggler watchdog: once per
            // window, judge this segment's rate against its
            // fair share of the task's rate. A crawler is
            // aborted as an ordinary transport failure — the
            // retry below resumes from the honest count on a
            // fresh connection — instead of gating the whole
            // task's completion behind one bad path. Ranged
            // segments only: a single stream IS the task, so
            // its fair share is itself and the verdict can
            // never honestly fire.
            if range.is_some() {
                let now = now_ms();
                let seg_done = resume_from.saturating_add(written);
                match straggler_window {
                    None => straggler_window = Some((now, seg_done)),
                    Some((win_start, win_done)) => {
                        let elapsed = now.saturating_sub(win_start);
                        if elapsed >= STRAGGLER_WINDOW_MS {
                            let unfinished = lock(&planner_sink)
                                .segments()
                                .iter()
                                .filter(|s| !s.is_finished())
                                .count() as u64;
                            let task_rate = {
                                let inner = lock(&shared.inner);
                                inner.tasks.get(&id).map_or(0.0, |rt| rt.speed.rate(now))
                            };
                            if straggler_abort(
                                elapsed,
                                seg_done.saturating_sub(win_done),
                                task_rate,
                                unfinished,
                            ) {
                                return Err(STRAGGLER_ERROR.to_string());
                            }
                            straggler_window = Some((now, seg_done));
                        }
                    }
                }
            }
            // Unknown-total disk guard: the stream is
            // unbounded by design, so the volume is the bound.
            if ctx.total.is_none() {
                disk_since_check = disk_since_check.saturating_add(bytes.len() as u64);
                if disk_since_check >= disk_check_every {
                    disk_since_check = 0;
                    match free_disk_bytes(&disk_dir) {
                        Some(free) if free < DISK_RESERVE_BYTES => {
                            return Err("disk nearly full — download stopped".to_string());
                        }
                        Some(_) => disk_check_every = DISK_CHECK_EVERY,
                        None => disk_check_every = DISK_CHECK_EVERY_UNKNOWN_FREE,
                    }
                }
            }
            Ok(())
        };
        let outcome = winhttp::fetch_range(
            &ctx.url,
            range,
            if_range,
            ctx.total,
            &cookie_for,
            ctx.referer.as_deref(),
            &should_stop,
            &mut sink,
        );
        drop(sink);
        match outcome {
            Err(FetchError::Stopped) => {
                lock(planner).release(key);
                return;
            }
            Err(FetchError::Failed(e)) if e == STALE_RUN || e == THROTTLE_STOP => {
                lock(planner).release(key);
                return;
            }
            Err(FetchError::Failed(e)) if e == SEGMENT_SHRUNK => {
                // Our range was stolen; the remainder is the
                // thief's assignment.
                return;
            }
            Err(FetchError::Failed(e)) if e == RANGE_OVERFLOW => {
                set_range_died(report);
                lock(planner).release(key);
                return;
            }
            Err(FetchError::Failed(e)) => {
                last_error = e;
                // Single-stream: a mid-body failure cannot be
                // retried in place (a fresh GET restarts at
                // byte 0 and would splice); the task fails and
                // a later resume restarts the stream cleanly.
                if ctx.single && (resume_from > 0 || written > 0) {
                    break;
                }
                // Transport error: the bytes written are real
                // (a validated 206/200 body prefix); resume
                // from the planner's honest count.
                resume_from = lock(planner).segment(key).map_or(resume_from, |s| s.done);
                if attempt >= MAX_ATTEMPTS {
                    break;
                }
            }
            Ok(out) => {
                let status = out.status;
                if status == 429 || status == 503 {
                    if let Some(ms) = out
                        .header("Retry-After")
                        .and_then(|v| parse_retry_after_ms(v, now_ms()))
                    {
                        let mut r = lock(report);
                        r.retry_after_ms = Some(r.retry_after_ms.map_or(ms, |old| old.max(ms)));
                    }
                }
                // Validator cross-check: if the task
                // carries a validator and this segment's
                // response states a DIFFERENT one in the same
                // header, the file changed mid-download — the
                // bytes already on disk are another version's.
                // Treat exactly like a range death: restart as
                // a single stream from zero.
                if range.is_some() {
                    if let Some(want) = &ctx.validator {
                        let header_name = if ctx.validator_is_etag {
                            "ETag"
                        } else {
                            "Last-Modified"
                        };
                        if let Some(got) = out.header(header_name) {
                            if got.trim() != want.trim() {
                                set_range_died(report);
                                lock(planner).release(key);
                                return;
                            }
                        }
                    }
                }
                if range.is_some() && status == 200 {
                    // Whole-file answer to a ranged request:
                    // ranges died or the file changed. (The
                    // transport judged before streaming, so no
                    // bytes of it reached the disk — but OTHER
                    // segments may hold a different version's
                    // bytes; the supervisor restarts the task
                    // as a single stream.)
                    set_range_died(report);
                    lock(planner).release(key);
                    return;
                }
                if status == 416 {
                    if lock(planner).segment(key).is_some_and(|s| s.is_finished()) {
                        return; // already finished: ignore (brief)
                    }
                    set_failed(report, "HTTP 416".to_string());
                    lock(planner).release(key);
                    return;
                }
                if range.is_some() {
                    // 206 expected: validate Content-Range
                    // start (defense in depth — the transport
                    // already judged start, end AND total
                    // before a byte streamed).
                    let range_ok = status == 206
                        && out
                            .header("Content-Range")
                            .and_then(pico_core::core::download::parse_content_range)
                            .is_some_and(|(cs, _, _)| cs == start);
                    if !range_ok {
                        last_error = if status == 206 {
                            "range mismatch (HTTP 206)".to_string()
                        } else {
                            format!("HTTP {status}")
                        };
                        resume_from = base_done;
                        if attempt >= MAX_ATTEMPTS {
                            break;
                        }
                        continue;
                    }
                    if lock(planner).segment(key).is_some_and(|s| s.is_finished()) {
                        return;
                    }
                    // Short 206 body (clean EOF early): the
                    // bytes are real; continue from the count.
                    last_error = "short response (HTTP 206)".to_string();
                    resume_from = lock(planner).segment(key).map_or(resume_from, |s| s.done);
                    if attempt >= MAX_ATTEMPTS {
                        break;
                    }
                    continue;
                }
                // Single-stream (no Range sent): 200 is the
                // expected status; EOF defines the end.
                if status != 200 {
                    last_error = format!("HTTP {status}");
                    resume_from = base_done;
                    if written > 0 {
                        break; // cannot retry in place (above)
                    }
                    if attempt >= MAX_ATTEMPTS {
                        break;
                    }
                    continue;
                }
                if let Some(total) = ctx.total {
                    if written < total {
                        // Short whole-file body (the stream
                        // started at byte 0, so `written` is
                        // directly comparable to the total).
                        last_error = "short response (HTTP 200)".to_string();
                        if written > 0 {
                            // A partial single-stream body
                            // cannot be retried in place (a
                            // fresh GET restarts at byte 0
                            // and would splice); the task
                            // fails and a later resume
                            // restarts the stream cleanly —
                            // the transport-error arm's rule.
                            break;
                        }
                        resume_from = base_done;
                        if attempt >= MAX_ATTEMPTS {
                            break;
                        }
                        continue;
                    }
                }
                return; // segment done
            }
        }
    }
    // Attempts exhausted.
    set_failed(report, last_error);
    lock(planner).release(key);
}

fn set_range_died(report: &Arc<Mutex<WorkerReport>>) {
    lock(report).range_died = true;
}

fn set_failed(report: &Arc<Mutex<WorkerReport>>, error: String) {
    let mut r = lock(report);
    if r.failed.is_none() {
        r.failed = Some(error);
    }
}

/// Sleep `ms` in 100 ms slices, honoring the task control and
/// any terminal report. Returns false when stopped early.
fn sleep_sliced(shared: &Arc<Shared>, id: u64, report: &Arc<Mutex<WorkerReport>>, ms: u64) -> bool {
    let mut left = ms;
    while left > 0 {
        if control_of(shared, id) != Control::Run || lock(report).is_terminal() {
            return false;
        }
        let step = left.min(RETRY_SLICE_MS);
        std::thread::sleep(Duration::from_millis(step));
        left -= step;
    }
    control_of(shared, id) == Control::Run && !lock(report).is_terminal()
}

// This module is bin-crate only: tests/download_tests.rs links pico_core
// alone and cannot construct a DownloadManager, so the manager-level pins
// live here. No new deps — temp dirs are std::env::temp_dir plus a unique
// subdir per test, cleaned up after.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64 as TestCounter;

    static TEST_SEQ: TestCounter = TestCounter::new(0);

    /// (root, downloads_dir, state_dir) in a fresh unique
    /// temp subdir.
    fn test_dirs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("pico-dl-mgr-{}-{seq}-{tag}", std::process::id()));
        let downloads_dir = root.join("downloads");
        let state_dir = root.join("state");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&downloads_dir);
        let _ = std::fs::create_dir_all(&state_dir);
        (root, downloads_dir, state_dir)
    }

    fn test_manager(
        downloads_dir: PathBuf,
        state_dir: PathBuf,
        max_concurrent: u32,
    ) -> DownloadManager {
        let notify: NotifyFn = Arc::new(|| {});
        DownloadManager::new(notify, downloads_dir, state_dir, 8, max_concurrent, 0)
    }

    #[test]
    fn remove_part_failure_keeps_registry_entry() {
        let (root, downloads_dir, state_dir) = test_dirs("partkeep");
        register_orphan_part(&state_dir, "x.bin.part");
        // A directory at the part path makes remove_file
        // fail (not NotFound): the entry must survive.
        let part = downloads_dir.join("x.bin.part");
        std::fs::create_dir_all(&part).expect("part dir");
        remove_part_file(&state_dir, &part);
        let entries = load_orphan_registry(&state_dir).expect("registry");
        assert!(entries.iter().any(|e| e == "x.bin.part"));
        // Successful removal unregisters.
        std::fs::remove_dir_all(&part).expect("clear dir");
        std::fs::write(&part, b"bytes").expect("part file");
        remove_part_file(&state_dir, &part);
        let entries = load_orphan_registry(&state_dir).expect("registry");
        assert!(!entries.iter().any(|e| e == "x.bin.part"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn add_failed_refuses_overlong_downloadable_url() {
        let (root, downloads_dir, state_dir) = test_dirs("longurl");
        let mgr = test_manager(downloads_dir, state_dir, 1);
        let url = format!("https://example.com/{}", "a".repeat(MAX_TASK_URL_CHARS));
        assert!(mgr.add_failed(&url, None, "rejected").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn status_of(mgr: &DownloadManager, id: u64) -> TaskStatus {
        mgr.views()
            .into_iter()
            .find(|v| v.id == id)
            .unwrap_or_else(|| panic!("task {id} missing from views"))
            .status
    }

    fn error_of(mgr: &DownloadManager, id: u64) -> Option<String> {
        mgr.views()
            .into_iter()
            .find(|v| v.id == id)
            .and_then(|v| v.error)
    }

    fn bare_state(id: u64, name: &str, status: TaskStatus) -> TaskState {
        TaskState {
            version: TASK_FILE_VERSION,
            id,
            url: format!("https://example.com/{name}"),
            file_name: name.to_string(),
            total: Some(100),
            etag: None,
            last_modified: None,
            connections: 8,
            status,
            added_ms: id * 10,
            segments: vec![Segment {
                start: 0,
                end: 100,
                done: 0,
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
        }
    }

    /// It is currently unreachable as a cause (every
    /// Pause/Cancel writer invalidates the generation gate in
    /// the same lock hold, and wind_down returns early when the
    /// run is not current), so the test hands wind_down a
    /// CURRENT gate token directly, the shape the catch-all
    /// would have mishandled the moment any future writer
    /// forgot to invalidate. The runtime is inserted by hand
    /// (no supervisor thread exists for it), so nothing races
    /// the assertions.
    #[test]
    fn t4_wind_down_with_control_run_writes_no_status() {
        let (root, downloads_dir, state_dir) = test_dirs("t4");
        let mgr = test_manager(downloads_dir, state_dir, 3);
        let id = 42;
        let state = bare_state(id, "file.bin", TaskStatus::Downloading);
        let tok = {
            let mut inner = lock(&mgr.shared.inner);
            let mut gate = GenerationGate::new();
            let tok = gate.begin();
            inner.tasks.insert(
                id,
                TaskRuntime {
                    state: state.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 0,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate,
                    live_gen: Arc::new(AtomicU64::new(tok)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: false,
                    foreign: false,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id);
            tok
        };
        wind_down_stopped(&mgr.shared, id, &state, None, tok);
        assert_eq!(
            status_of(&mgr, id),
            TaskStatus::Downloading,
            "wind-down with control=Run must leave the status untouched (not Paused)"
        );
        // Positive control: control == Pause with the gate
        // NOT invalidated (the same current token) parks
        // the task as Paused through the same entry point.
        {
            let mut inner = lock(&mgr.shared.inner);
            inner.tasks.get_mut(&id).expect("task").control = Control::Pause;
        }
        wind_down_stopped(&mgr.shared, id, &state, None, tok);
        assert_eq!(
            status_of(&mgr, id),
            TaskStatus::Paused,
            "positive control: wind-down with control=Pause parks the task"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// (Bin-crate test: runs only on a Windows target with the
    /// `gui` feature.)
    #[test]
    fn fa1_completed_path_and_restart_use_the_legacy_fallback() {
        let (root, downloads_dir, state_dir) = test_dirs("fa1");
        let legacy_dir = root.join("legacy_downloads");
        std::fs::create_dir_all(&legacy_dir).expect("legacy dir");
        let done = bare_state(7, "done.bin", TaskStatus::Complete);
        save_task(&state_dir, &done).expect("save complete task");
        std::fs::write(legacy_dir.join("done.bin"), b"finished").expect("legacy file");
        let paused = bare_state(8, "half.bin", TaskStatus::Paused);
        save_task(&state_dir, &paused).expect("save paused task");
        std::fs::write(legacy_dir.join("half.bin.part"), b"half").expect("legacy part");

        let mgr = test_manager(downloads_dir.clone(), state_dir, 3);
        assert_eq!(
            mgr.completed_path(7),
            Some(downloads_dir.join("done.bin")),
            "no legacy set: current folder only"
        );
        mgr.set_legacy_downloads_dir(Some(legacy_dir.clone()));
        assert_eq!(mgr.legacy_downloads_dir(), Some(legacy_dir.clone()));
        assert_eq!(
            mgr.completed_path(7),
            Some(legacy_dir.join("done.bin")),
            "file only in legacy: the legacy path"
        );
        // The current folder wins when the file is in both.
        std::fs::write(downloads_dir.join("done.bin"), b"finished").expect("current file");
        assert_eq!(
            mgr.completed_path(7),
            Some(downloads_dir.join("done.bin")),
            "file in both: current wins"
        );
        std::fs::remove_file(downloads_dir.join("done.bin")).expect("remove current file");
        mgr.restart(8);
        assert!(
            !legacy_dir.join("half.bin.part").exists(),
            "restart must remove the legacy .part it resolved"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stalling HTTP endpoint: a loopback
    /// server that ANSWERs every request with the headers
    /// of a 10 MB file (200 + Content-Length, no
    /// Accept-Ranges → the probe completes and the plan is
    /// a single stream) and then never sends a single body
    /// byte. The transfer sits in receive, so a started
    /// task stays Downloading for every assertion instead
    /// of racing ahead to Failed the way an
    /// instantly-refused unroutable address does.
    /// (Merely holding the connection open unanswered is
    /// NOT enough — measured in the sandbox this suite is
    /// also run in: an egress proxy in front of the
    /// loopback resets unanswered WinHTTP probes within
    /// milliseconds; a raw socket stalls fine, the probe
    /// does not.) Returns the port and the answered
    /// sockets' keep-alive (dropping it closes them).
    fn stall_server() -> (u16, Arc<Mutex<Vec<std::net::TcpStream>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("stall listener");
        let port = listener.local_addr().expect("stall addr").port();
        let held: Arc<Mutex<Vec<std::net::TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let held2 = held.clone();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let held3 = held2.clone();
                std::thread::spawn(move || {
                    // Read the request headers, answer with
                    // the file's headers, then hold the
                    // socket open without a body.
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16384 {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let response = "HTTP/1.1 200 OK\r\nContent-Length: 10000000\r\nContent-Type: application/octet-stream\r\n\r\n";
                    if stream.write_all(response.as_bytes()).is_err() {
                        return;
                    }
                    lock(&held3).push(stream);
                    loop {
                        std::thread::sleep(Duration::from_secs(60));
                    }
                });
            }
        });
        (port, held)
    }

    /// A second manager over the same dirs sees
    /// the first manager's task as FOREIGN — visible, but
    /// resume/cancel/set_connections/persist from the
    /// second process are all no-ops.
    #[test]
    fn second_manager_sees_foreign_and_cannot_mutate() {
        let (root, downloads_dir, state_dir) = test_dirs("foreign");
        let seeded = bare_state(5, "shared.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let disk_before = std::fs::read_to_string(state_dir.join("5.json")).expect("read seed");

        let mgr1 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let mgr2 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let v1 = mgr1
            .views()
            .into_iter()
            .find(|v| v.id == 5)
            .expect("mgr1 view");
        let v2 = mgr2
            .views()
            .into_iter()
            .find(|v| v.id == 5)
            .expect("mgr2 view");
        assert!(!v1.foreign, "the claiming manager owns the task");
        assert!(v2.foreign, "the second manager sees the task as foreign");

        // Every verb from the foreign side is a no-op.
        mgr2.resume(5);
        assert_eq!(
            status_of(&mgr2, 5),
            TaskStatus::Paused,
            "foreign resume is a no-op"
        );
        mgr2.set_connections(5, 3);
        assert_eq!(
            mgr1.views()
                .into_iter()
                .find(|v| v.id == 5)
                .expect("view")
                .connections,
            8,
            "foreign set_connections is a no-op"
        );
        mgr2.cancel(5);
        assert!(
            mgr2.views().iter().any(|v| v.id == 5),
            "foreign cancel removes nothing"
        );
        assert!(
            mgr1.views().iter().any(|v| v.id == 5),
            "the owner still holds the task"
        );
        assert!(
            state_dir.join("5.json").exists(),
            "the state file survives a foreign cancel"
        );

        // Defense in depth: a direct persist of a foreign
        // snapshot writes nothing.
        let mut forged = seeded.clone();
        forged.error = Some("forged by a foreign process".to_string());
        persist_task(&mgr2.shared, &forged);
        let disk_after = std::fs::read_to_string(state_dir.join("5.json")).expect("read after");
        assert_eq!(
            disk_before, disk_after,
            "a foreign persist must not touch the record"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two managers mint different ids and
    /// reserve different target names for the same
    /// suggested file name.
    #[test]
    fn ids_and_names_differ_across_managers() {
        let (root, downloads_dir, state_dir) = test_dirs("idsnames");
        let mgr1 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let (port, _held) = stall_server();
        let url = format!("http://127.0.0.1:{port}/shared.bin");
        let id1 = mgr1
            .add(&url, Some("shared.bin"), Vec::new(), 0, None)
            .expect("first add");
        // The second process starts after the first has a
        // live, persisted, claimed task.
        let mgr2 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let id2 = mgr2
            .add(&url, Some("shared.bin"), Vec::new(), 0, None)
            .expect("second add");
        assert_ne!(id1, id2, "ids must never collide across processes");
        assert_eq!(mgr1.name_of(id1).as_deref(), Some("shared.bin"));
        assert_eq!(
            mgr2.name_of(id2).as_deref(),
            Some("shared (1).bin"),
            "the second process reserves a different target name"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A claim whose heartbeat is long past the
    /// stale horizon belongs to a dead owner and can be
    /// claimed by a new manager.
    #[test]
    fn stale_claim_can_be_claimed() {
        let (root, downloads_dir, state_dir) = test_dirs("stale");
        let seeded = bare_state(9, "stale.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let old = now_ms().saturating_sub(CLAIM_STALE_MS + 60_000);
        std::fs::write(
            claim_path(&state_dir, 9),
            claim_content("dead-token", old, 9, "stale.bin"),
        )
        .expect("plant stale task claim");
        std::fs::write(
            name_claim_path(&state_dir, "stale.bin"),
            claim_content("dead-token", old, 9, "stale.bin"),
        )
        .expect("plant stale name claim");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let view = mgr.views().into_iter().find(|v| v.id == 9).expect("view");
        assert!(
            !view.foreign,
            "a stale claim is reapable: the new manager owns the task"
        );
        let claim = read_claim(&claim_path(&state_dir, 9)).expect("claim rewritten");
        assert_ne!(
            claim.token, "dead-token",
            "the claim now carries the new owner's token"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pending auto-retry deadline persisted on
    /// the record survives a restart — the row keeps its
    /// retry text, and a past deadline re-arms promptly (the
    /// task leaves Failed without a manual resume),
    /// preserving the spent retry budget.
    #[test]
    fn retry_deadline_survives_restart() {
        let (root, downloads_dir, state_dir) = test_dirs("retryfuture");
        let mut seeded = bare_state(3, "retry.bin", TaskStatus::Failed);
        seeded.auto_retries = 1;
        seeded.retry_not_before = now_ms() + 60_000;
        seeded.retry_restart = false;
        seeded.error = Some("network dropped".to_string());
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let view = mgr.views().into_iter().find(|v| v.id == 3).expect("view");
        assert!(
            view.retry_pending,
            "the pending retry is still pending after restart"
        );
        assert!(
            view.retry_text
                .as_deref()
                .is_some_and(|t| t.contains("Retrying in")),
            "the row keeps its retry text after restart: {:?}",
            view.retry_text
        );
        assert_eq!(view.status, TaskStatus::Failed);
        let _ = std::fs::remove_dir_all(&root);

        // Past deadline: re-armed promptly on load.
        let (root, downloads_dir, state_dir) = test_dirs("retrypast");
        let (port, _held) = stall_server();
        let mut seeded = bare_state(4, "retrypast.bin", TaskStatus::Failed);
        seeded.url = format!("http://127.0.0.1:{port}/retrypast.bin");
        seeded.auto_retries = 2;
        seeded.retry_not_before = 1;
        seeded.error = Some("network dropped".to_string());
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir, state_dir, 3);
        let mut left_failed = false;
        for _ in 0..100 {
            if status_of(&mgr, 4) != TaskStatus::Failed {
                left_failed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            left_failed,
            "a past retry deadline retries promptly after restart"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A Paused-at-100% task whose final file
    /// already exists at full length is recognized as
    /// Complete on load; with an expected SHA-256 that does
    /// NOT match the final file, it is not promoted.
    #[test]
    fn final_present_reconciles_on_load() {
        let (root, downloads_dir, state_dir) = test_dirs("reconcile");
        let mut done = bare_state(11, "finished.bin", TaskStatus::Paused);
        done.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        save_task(&state_dir, &done).expect("seed done task");
        std::fs::write(downloads_dir.join("finished.bin"), vec![7u8; 100]).expect("final file");
        let mut bad = bare_state(12, "badhash.bin", TaskStatus::Paused);
        bad.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        bad.sha256 = Some(sha256_hex(b"not the file contents"));
        save_task(&state_dir, &bad).expect("seed bad-hash task");
        std::fs::write(downloads_dir.join("badhash.bin"), vec![7u8; 100]).expect("final file");
        let mgr = test_manager(downloads_dir, state_dir, 3);
        assert_eq!(
            status_of(&mgr, 11),
            TaskStatus::Complete,
            "a full final file on disk means the download did complete"
        );
        assert_eq!(
            status_of(&mgr, 12),
            TaskStatus::Paused,
            "an expected-hash mismatch must never promote"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same recognition on resume — a final
    /// file that lands after load promotes the task
    /// instead of re-downloading it under a deduped name.
    #[test]
    fn final_present_reconciles_on_resume() {
        let (root, downloads_dir, state_dir) = test_dirs("reconcileresume");
        let mut seeded = bare_state(13, "late.bin", TaskStatus::Paused);
        seeded.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir.clone(), state_dir, 3);
        assert_eq!(
            status_of(&mgr, 13),
            TaskStatus::Paused,
            "no final file yet: still Paused"
        );
        std::fs::write(downloads_dir.join("late.bin"), vec![3u8; 100]).expect("final lands");
        mgr.resume(13);
        assert_eq!(
            status_of(&mgr, 13),
            TaskStatus::Complete,
            "resume recognizes the completed final file instead of re-downloading"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The normal finalize path still completes
    /// (and releases the name reservation while keeping
    /// the task claim), and a finalize attempted with a
    /// retired generation persists nothing.
    #[test]
    fn finalize_gate_and_normal_path() {
        let (root, downloads_dir, state_dir) = test_dirs("finalize");
        let mgr = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let id = 21;
        let mut state = bare_state(id, "fin.bin", TaskStatus::Downloading);
        state.segments = vec![Segment {
            start: 0,
            end: 4,
            done: 4,
        }];
        state.total = Some(4);
        let part = downloads_dir.join("fin.bin.part");
        std::fs::write(&part, b"data").expect("part file");
        let tok = {
            let mut inner = lock(&mgr.shared.inner);
            let mut gate = GenerationGate::new();
            let tok = gate.begin();
            inner.tasks.insert(
                id,
                TaskRuntime {
                    state: state.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 4,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate,
                    live_gen: Arc::new(AtomicU64::new(tok)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: false,
                    foreign: false,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id);
            tok
        };
        // Claim the name as a live task would hold it.
        assert!(try_claim(
            &state_dir,
            &name_claim_path(&state_dir, "fin.bin"),
            &mgr.shared.process_token,
            id,
            "fin.bin"
        ));
        finalize_complete(&mgr.shared, id, state.clone(), &part, tok);
        assert_eq!(
            status_of(&mgr, id),
            TaskStatus::Complete,
            "the normal path completes"
        );
        assert!(
            downloads_dir.join("fin.bin").exists(),
            "the final file was renamed into place"
        );
        assert!(
            !name_claim_path(&state_dir, "fin.bin").exists(),
            "a terminal task releases its name reservation"
        );

        // Retired generation: finalize writes nothing.
        let id2 = 22;
        let mut state2 = bare_state(id2, "fin2.bin", TaskStatus::Downloading);
        state2.segments = vec![Segment {
            start: 0,
            end: 4,
            done: 4,
        }];
        state2.total = Some(4);
        let part2 = downloads_dir.join("fin2.bin.part");
        std::fs::write(&part2, b"data").expect("part file 2");
        let tok2 = {
            let mut inner = lock(&mgr.shared.inner);
            let mut gate = GenerationGate::new();
            let tok2 = gate.begin();
            gate.invalidate();
            inner.tasks.insert(
                id2,
                TaskRuntime {
                    state: state2.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 4,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate,
                    live_gen: Arc::new(AtomicU64::new(0)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: false,
                    foreign: false,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id2);
            tok2
        };
        finalize_complete(&mgr.shared, id2, state2, &part2, tok2);
        assert_eq!(
            status_of(&mgr, id2),
            TaskStatus::Downloading,
            "a retired run finalizes nothing"
        );
        assert!(part2.exists(), "the retired run did not rename the .part");
        assert!(
            !state_dir.join("22.json").exists(),
            "the retired run persisted nothing"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The URL is the stalling loopback endpoint (see
    /// `stall_server`): its body never arrives, so the
    /// supervisor cannot move the task on before the assertion
    /// reads it.
    #[test]
    fn t2_add_with_a_free_slot_is_downloading_immediately() {
        let (root, downloads_dir, state_dir) = test_dirs("t2");
        let mgr = test_manager(downloads_dir, state_dir, 3);
        let (port, _held) = stall_server();
        let id = mgr
            .add(
                &format!("http://127.0.0.1:{port}/file.bin"),
                None,
                Vec::new(),
                0,
                None,
            )
            .expect("add accepted");
        assert_eq!(
            status_of(&mgr, id),
            TaskStatus::Downloading,
            "a fresh task with a free slot is Downloading immediately after add() (error: {:?})",
            error_of(&mgr, id)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fresh URLs are the stalling loopback endpoint (see
    /// T2), so a started task stays Downloading for the
    /// assertions instead of racing ahead to Failed.
    #[test]
    fn t3_paused_restores_never_starve_fresh_tasks() {
        let (root, downloads_dir, state_dir) = test_dirs("t3");
        // Pre-seed the state dir with 5 Paused task files.
        for i in 1..=5u64 {
            let state = bare_state(i, &format!("seeded-{i}.bin"), TaskStatus::Paused);
            save_task(&state_dir, &state).expect("seed task");
        }
        let mgr = test_manager(downloads_dir, state_dir, 3);
        let (port, _held) = stall_server();
        let views = mgr.views();
        assert_eq!(views.len(), 5, "all five restores are present");
        assert!(
            views.iter().all(|v| v.status == TaskStatus::Paused),
            "all five restores are Paused: {:?}",
            views.iter().map(|v| v.status).collect::<Vec<_>>()
        );
        let mut fresh: Vec<u64> = Vec::new();
        for n in 1..=4u64 {
            let id = mgr
                .add(
                    &format!("http://127.0.0.1:{port}/fresh-{n}.bin"),
                    None,
                    Vec::new(),
                    0,
                    None,
                )
                .expect("add accepted");
            fresh.push(id);
            for (k, fid) in fresh.iter().enumerate() {
                let status = status_of(&mgr, *fid);
                assert_ne!(
                    status,
                    TaskStatus::Paused,
                    "fresh task {fid} must never be Paused"
                );
                if k < 3 {
                    assert_eq!(
                        status,
                        TaskStatus::Downloading,
                        "fresh task {fid} (start #{}) takes a free slot at once (error: {:?})",
                        k + 1,
                        error_of(&mgr, *fid)
                    );
                } else {
                    assert_eq!(
                        status,
                        TaskStatus::Queued,
                        "the fourth fresh task queues behind the three running ones"
                    );
                }
            }
        }
        // The restores were never scheduled or disturbed.
        for i in 1..=5u64 {
            assert_eq!(status_of(&mgr, i), TaskStatus::Paused);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ownership_loss_stops_the_run() {
        let (root, downloads_dir, state_dir) = test_dirs("ownloss");
        let mgr = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let id = 41;
        let mut state = bare_state(id, "lost.bin", TaskStatus::Downloading);
        state.segments = vec![Segment {
            start: 0,
            end: 4,
            done: 4,
        }];
        state.total = Some(4);
        let part = downloads_dir.join("lost.bin.part");
        std::fs::write(&part, b"data").expect("part file");
        let tok = {
            let mut inner = lock(&mgr.shared.inner);
            let mut gate = GenerationGate::new();
            let tok = gate.begin();
            inner.tasks.insert(
                id,
                TaskRuntime {
                    state: state.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 4,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate,
                    live_gen: Arc::new(AtomicU64::new(tok)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: false,
                    foreign: false,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id);
            tok
        };
        assert!(run_current(&mgr.shared, id, tok), "the run starts current");
        assert!(mark_task_foreign(&mgr.shared, id), "the flip lands");
        assert!(
            !run_current(&mgr.shared, id, tok),
            "ownership loss retires the run's generation"
        );
        assert_eq!(
            control_of(&mgr.shared, id),
            Control::Pause,
            "ownership loss parks the run's control"
        );
        let view = mgr.views().into_iter().find(|v| v.id == id).expect("view");
        assert!(view.foreign, "the task reads foreign after the flip");
        // The stopped run's finalize is a no-op: no
        // rename, no persist.
        finalize_complete(&mgr.shared, id, state, &part, tok);
        assert!(
            part.exists(),
            "a foreign task's .part is never renamed away"
        );
        assert!(
            !downloads_dir.join("lost.bin").exists(),
            "no final file was produced"
        );
        assert!(
            !state_dir.join("41.json").exists(),
            "nothing was persisted for the foreign task"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pause_all_releases_owned_claims() {
        let (root, downloads_dir, state_dir) = test_dirs("shutdownrelease");
        let seeded = bare_state(43, "bye.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        assert!(
            claim_path(&state_dir, 43).exists(),
            "the owner holds its task claim while running"
        );
        assert!(
            name_claim_path(&state_dir, "bye.bin").exists(),
            "the owner holds its name claim while running"
        );
        mgr.pause_all_and_persist();
        assert!(
            !claim_path(&state_dir, 43).exists(),
            "a graceful exit releases the task claim"
        );
        assert!(
            !name_claim_path(&state_dir, "bye.bin").exists(),
            "a graceful exit releases the name claim"
        );
        // A heartbeat beat landing after the release (the
        // exit flushes outlasted the beat interval) must
        // not rewrite or recreate either claim, or a quick
        // reopen would see its own download as foreign.
        claim_heartbeat_beat(&mgr.shared);
        assert!(
            !claim_path(&state_dir, 43).exists(),
            "a beat after shutdown does not recreate the task claim"
        );
        assert!(
            !name_claim_path(&state_dir, "bye.bin").exists(),
            "a beat after shutdown does not recreate the name claim"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn complete_record_claim_is_heartbeated_not_stealable() {
        let (root, downloads_dir, state_dir) = test_dirs("completeclaim");
        let seeded = bare_state(47, "done.bin", TaskStatus::Complete);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        // Age the owned Complete claim past the refresh
        // throttle but inside the stale horizon, then beat:
        // the heartbeat must refresh it, or it would go
        // stale while this process still owns the record
        // and a second window could reclaim it.
        let aged = now_ms().saturating_sub(CLAIM_STALE_MS / 2 + 1_000);
        std::fs::write(
            claim_path(&state_dir, 47),
            claim_content(&mgr.shared.process_token, aged, 47, "done.bin"),
        )
        .expect("age the claim");
        claim_heartbeat_beat(&mgr.shared);
        let claim = read_claim(&claim_path(&state_dir, 47)).expect("claim still present");
        assert_eq!(claim.token, mgr.shared.process_token);
        assert!(
            claim.heartbeat_ms > aged,
            "the beat refreshed the Complete record's claim"
        );
        // And a second manager therefore sees it foreign.
        let mgr2 = test_manager(downloads_dir, state_dir.clone(), 3);
        let view = mgr2.views().into_iter().find(|v| v.id == 47).expect("view");
        assert!(
            view.foreign,
            "a live owner's Complete record is not reclaimable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn foreign_task_reclaimed_after_owner_dies() {
        let (root, downloads_dir, state_dir) = test_dirs("reclaim");
        let seeded = bare_state(44, "again.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr1 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let mgr2 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let v2 = mgr2.views().into_iter().find(|v| v.id == 44).expect("view");
        assert!(v2.foreign, "the second manager starts out foreign");
        // The owner dies without releasing: its claims are
        // left behind carrying a long-stale heartbeat.
        let old = now_ms().saturating_sub(CLAIM_STALE_MS + 60_000);
        std::fs::write(
            claim_path(&state_dir, 44),
            claim_content("dead-token", old, 44, "again.bin"),
        )
        .expect("plant stale task claim");
        std::fs::write(
            name_claim_path(&state_dir, "again.bin"),
            claim_content("dead-token", old, 44, "again.bin"),
        )
        .expect("plant stale name claim");
        drop(mgr1);
        let mut reclaimed = false;
        for _ in 0..150 {
            let view = mgr2.views().into_iter().find(|v| v.id == 44).expect("view");
            if !view.foreign {
                reclaimed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            reclaimed,
            "the heartbeat re-claims a foreign task whose owner is gone"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn foreign_reclaim_adopts_the_on_disk_record() {
        let (root, downloads_dir, state_dir) = test_dirs("reclaim-adopt");
        let seeded = bare_state(44, "again.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr1 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let mgr2 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        assert!(
            mgr2.views()
                .into_iter()
                .find(|v| v.id == 44)
                .expect("view")
                .foreign,
            "the second manager starts out foreign"
        );
        drop(mgr1);
        // The owner renamed the task, refreshed its URL
        // and cookies, and advanced its segments before
        // dying; only the disk record knows.
        let mut updated = bare_state(44, "renamed.bin", TaskStatus::Paused);
        updated.url = "https://example.com/fresh.bin".to_string();
        updated.segments[0].done = 40;
        updated.cookies = vec![CookiePair {
            name: "session".to_string(),
            value: "fresh".to_string(),
            domain: "example.com".to_string(),
            host_only: false,
            secure: true,
            path: "/".to_string(),
            expires_unix_ms: None,
        }];
        save_task(&state_dir, &updated).expect("owner's last save");
        let old = now_ms().saturating_sub(CLAIM_STALE_MS + 60_000);
        std::fs::write(
            claim_path(&state_dir, 44),
            claim_content("dead-token", old, 44, "renamed.bin"),
        )
        .expect("plant stale task claim");
        std::fs::write(
            name_claim_path(&state_dir, "renamed.bin"),
            claim_content("dead-token", old, 44, "renamed.bin"),
        )
        .expect("plant stale name claim");
        claim_heartbeat_beat(&mgr2.shared);
        let view = mgr2.views().into_iter().find(|v| v.id == 44).expect("view");
        assert!(!view.foreign, "reclaimed");
        assert_eq!(view.name, "renamed.bin", "on-disk name adopted");
        assert_eq!(
            view.url, "https://example.com/fresh.bin",
            "on-disk URL adopted"
        );
        assert_eq!(view.downloaded, 40, "on-disk segments adopted");
        let inner = lock(&mgr2.shared.inner);
        let rt = inner.tasks.get(&44).expect("runtime");
        assert_eq!(rt.state.cookies.len(), 1, "on-disk cookies adopted");
        assert_eq!(rt.state.cookies[0].value, "fresh");
        drop(inner);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn foreign_reclaim_drops_a_deleted_record() {
        let (root, downloads_dir, state_dir) = test_dirs("reclaim-gone");
        let seeded = bare_state(44, "again.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr1 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let mgr2 = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        assert!(
            mgr2.views()
                .into_iter()
                .find(|v| v.id == 44)
                .expect("view")
                .foreign
        );
        drop(mgr1);
        // The owner deleted the task before dying: the
        // record is gone, its claims stale. Reclaim must
        // drop the entry, never resurrect the snapshot.
        std::fs::remove_file(state_dir.join("44.json")).expect("owner deleted record");
        let old = now_ms().saturating_sub(CLAIM_STALE_MS + 60_000);
        std::fs::write(
            claim_path(&state_dir, 44),
            claim_content("dead-token", old, 44, "again.bin"),
        )
        .expect("plant stale task claim");
        claim_heartbeat_beat(&mgr2.shared);
        assert!(
            mgr2.views().into_iter().all(|v| v.id != 44),
            "deleted foreign task is dropped, not resurrected"
        );
        assert!(
            !state_dir.join("44.json").exists(),
            "no record rewritten from the stale snapshot"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn torn_owned_claim_is_repaired_by_heartbeat() {
        let (root, downloads_dir, state_dir) = test_dirs("torn-claim");
        let seeded = bare_state(44, "again.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed task");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        // A torn write left both claims empty. create_new
        // can never succeed against them; the heartbeat
        // must repair by atomic replace.
        for path in [
            claim_path(&state_dir, 44),
            name_claim_path(&state_dir, "again.bin"),
        ] {
            std::fs::write(&path, "").expect("tear claim");
            let f = std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open torn claim");
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(5))
                .expect("age torn claim");
            drop(f);
        }
        claim_heartbeat_beat(&mgr.shared);
        for path in [
            claim_path(&state_dir, 44),
            name_claim_path(&state_dir, "again.bin"),
        ] {
            let claim = read_claim(&path).expect("claim repaired to a parseable record");
            assert_eq!(claim.token, mgr.shared.process_token);
            assert_eq!(claim.id, 44);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_rededuped_name_is_claimed_not_overwritten() {
        let (root, downloads_dir, state_dir) = test_dirs("finrededupe");
        let mgr = test_manager(downloads_dir.clone(), state_dir.clone(), 3);
        let id = 45;
        let mut state = bare_state(id, "fin3.bin", TaskStatus::Downloading);
        state.segments = vec![Segment {
            start: 0,
            end: 4,
            done: 4,
        }];
        state.total = Some(4);
        let part = downloads_dir.join("fin3.bin.part");
        std::fs::write(&part, b"data").expect("part file");
        // An outside file lands on the reserved name
        // while the download runs.
        std::fs::write(downloads_dir.join("fin3.bin"), b"not ours").expect("outside file");
        let tok = {
            let mut inner = lock(&mgr.shared.inner);
            let mut gate = GenerationGate::new();
            let tok = gate.begin();
            inner.tasks.insert(
                id,
                TaskRuntime {
                    state: state.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 4,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate,
                    live_gen: Arc::new(AtomicU64::new(tok)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: false,
                    foreign: false,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id);
            tok
        };
        assert!(try_claim(
            &state_dir,
            &name_claim_path(&state_dir, "fin3.bin"),
            &mgr.shared.process_token,
            id,
            "fin3.bin"
        ));
        finalize_complete(&mgr.shared, id, state, &part, tok);
        assert_eq!(status_of(&mgr, id), TaskStatus::Complete);
        assert_eq!(
            std::fs::read(downloads_dir.join("fin3.bin")).expect("outside file intact"),
            b"not ours",
            "the outside file was never overwritten"
        );
        assert_eq!(
            std::fs::read(downloads_dir.join("fin3 (1).bin")).expect("deduped final"),
            b"data",
            "the download landed under the claimed deduped name"
        );
        assert_eq!(mgr.name_of(id).as_deref(), Some("fin3 (1).bin"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refresh_outcome_dropped_for_foreign_task() {
        let (root, downloads_dir, state_dir) = test_dirs("refreshforeign");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let id = 46;
        let state = bare_state(id, "ref.bin", TaskStatus::Failed);
        {
            let mut inner = lock(&mgr.shared.inner);
            inner.tasks.insert(
                id,
                TaskRuntime {
                    state: state.clone(),
                    control: Control::Run,
                    speed: SpeedMeter::new(),
                    live_downloaded: 0,
                    live_planner: None,
                    replan_request: None,
                    supervisor: None,
                    gate: GenerationGate::new(),
                    live_gen: Arc::new(AtomicU64::new(0)),
                    retry_not_before: 0,
                    retry_restart: false,
                    refreshing: true,
                    foreign: true,
                    synced_downloaded: 0,
                    pending_queue: false,
                },
            );
            inner.order.push(id);
        }
        refresh_link_failed(&mgr.shared, id, &state, "HTTP 500");
        assert_eq!(
            error_of(&mgr, id),
            None,
            "a foreign task gains no error from a dropped refresh outcome"
        );
        assert!(
            !state_dir.join("46.json").exists(),
            "nothing was persisted for the foreign task"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_lock_reports_held() {
        let (root, _downloads_dir, state_dir) = test_dirs("lockheld");
        let guard = SaveLock::acquire(&state_dir);
        assert!(guard.is_held(), "an uncontended acquire holds the lock");
        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_old_part(path: &Path) {
        std::fs::write(path, b"partial").expect("part file");
        let f = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open part");
        f.set_modified(
            std::time::SystemTime::now() - Duration::from_millis(ORPHAN_PART_GRACE_MS + 3_600_000),
        )
        .expect("age part");
    }

    #[test]
    fn orphan_sweep_reaps_only_registered_old_parts() {
        let (root, downloads_dir, state_dir) = test_dirs("orphansweep");
        // A registered old orphan: Pico created it, its
        // record is gone, the grace passed — reaped.
        write_old_part(&downloads_dir.join("orphan.bin.part"));
        register_orphan_part(&state_dir, "orphan.bin.part");
        // An unregistered old .part: another program's
        // partial, or a user file — never touched.
        write_old_part(&downloads_dir.join("foreign.bin.part"));
        // A registered part a live task still holds.
        write_old_part(&downloads_dir.join("live.bin.part"));
        register_orphan_part(&state_dir, "live.bin.part");
        // A registered entry whose file is already gone:
        // pruned from the registry.
        register_orphan_part(&state_dir, "gone.bin.part");
        let live: std::collections::HashSet<String> = [name_key("live.bin")].into_iter().collect();
        sweep_orphan_parts(
            &state_dir,
            std::slice::from_ref(&downloads_dir),
            &live,
            now_ms(),
            true,
        );
        assert!(
            !downloads_dir.join("orphan.bin.part").exists(),
            "registered old orphan is reaped"
        );
        assert!(
            downloads_dir.join("foreign.bin.part").exists(),
            "unregistered .part survives however old it is"
        );
        assert!(
            downloads_dir.join("live.bin.part").exists(),
            "a live task's part is untouched"
        );
        let registry = load_orphan_registry(&state_dir).expect("registry readable");
        assert!(
            registry.contains("live.bin.part"),
            "the live entry stays registered"
        );
        assert!(
            !registry.contains("gone.bin.part"),
            "entries whose file is gone are pruned"
        );
        assert!(
            !registry.contains("orphan.bin.part"),
            "the reaped entry is pruned"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn orphan_sweep_without_a_trusted_registry_deletes_nothing() {
        // Absent registry.
        let (root, downloads_dir, state_dir) = test_dirs("orphanabsent");
        write_old_part(&downloads_dir.join("old.bin.part"));
        sweep_orphan_parts(
            &state_dir,
            std::slice::from_ref(&downloads_dir),
            &std::collections::HashSet::new(),
            now_ms(),
            true,
        );
        assert!(
            downloads_dir.join("old.bin.part").exists(),
            "no registry, no ownership proof, no deletion"
        );
        let _ = std::fs::remove_dir_all(&root);

        // Corrupt registry.
        let (root, downloads_dir, state_dir) = test_dirs("orphancorrupt");
        write_old_part(&downloads_dir.join("old.bin.part"));
        std::fs::write(
            orphan_registry_path(&state_dir),
            "not a registry\nold.bin.part\n",
        )
        .expect("plant corrupt registry");
        sweep_orphan_parts(
            &state_dir,
            std::slice::from_ref(&downloads_dir),
            &std::collections::HashSet::new(),
            now_ms(),
            true,
        );
        assert!(
            downloads_dir.join("old.bin.part").exists(),
            "a corrupt registry deletes nothing"
        );
        let _ = std::fs::remove_dir_all(&root);

        // Fresh registered part: inside the grace, kept.
        let (root, downloads_dir, state_dir) = test_dirs("orphanfresh");
        std::fs::write(downloads_dir.join("fresh.bin.part"), b"partial").expect("fresh part");
        register_orphan_part(&state_dir, "fresh.bin.part");
        sweep_orphan_parts(
            &state_dir,
            std::slice::from_ref(&downloads_dir),
            &std::collections::HashSet::new(),
            now_ms(),
            true,
        );
        assert!(
            downloads_dir.join("fresh.bin.part").exists(),
            "the 24-hour grace still protects a fresh part"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn zone_identifier_content_marks_the_internet_zone() {
        assert_eq!(
            zone_identifier_content(
                Some("https://example.com/page"),
                Some("https://cdn.example.com/file.exe")
            ),
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://cdn.example.com/file.exe\r\n"
        );
        assert_eq!(
            zone_identifier_content(None, None),
            "[ZoneTransfer]\r\nZoneId=3\r\n"
        );
        assert_eq!(
            zone_identifier_content(
                Some("https://example.com/\r\nZoneId=0"),
                Some("https://cdn.example.com/file.exe")
            ),
            "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://cdn.example.com/file.exe\r\n",
            "a control-bearing value is skipped whole, never forged into the stream"
        );
        assert_eq!(
            zone_identifier_content(
                Some("https://example.com/page?session=secret#frag"),
                Some("https://cdn.example.com/file.exe?sig=token123&exp=999")
            ),
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://cdn.example.com/file.exe\r\n",
            "query and fragment are stripped: a signed URL's token never enters the stream"
        );
        assert_eq!(
            zone_identifier_content(
                Some("https://user:hunter2@example.com/page"),
                Some("https://user:hunter2@cdn.example.com/file.exe")
            ),
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://cdn.example.com/file.exe\r\n",
            "embedded credentials are stripped at the sink: they never travel with the file"
        );
        assert_eq!(
            zone_identifier_content(None, Some("https://cdn.example.com/file.exe#part")),
            "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://cdn.example.com/file.exe\r\n",
            "a fragment alone is stripped too"
        );
    }

    #[test]
    fn add_dedupes_case_variant_names() {
        let (root, downloads_dir, state_dir) = test_dirs("caseadd");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let (port, _held) = stall_server();
        let url = format!("http://127.0.0.1:{port}/file.bin");
        let id1 = mgr
            .add(&url, Some("File.bin"), Vec::new(), 0, None)
            .expect("first add");
        let id2 = mgr
            .add(&url, Some("file.bin"), Vec::new(), 0, None)
            .expect("second add");
        assert_eq!(mgr.name_of(id1).as_deref(), Some("File.bin"));
        assert_eq!(
            mgr.name_of(id2).as_deref(),
            Some("file (1).bin"),
            "case variants collide: they are one name on disk"
        );
        assert_eq!(
            name_claim_path(&state_dir, "File.bin"),
            name_claim_path(&state_dir, "file.bin"),
            "case variants share one name reservation"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promote_requires_the_part_gone_or_a_matching_hash() {
        let (root, downloads_dir, _state_dir) = test_dirs("promote");
        let mut state = bare_state(31, "both.bin", TaskStatus::Paused);
        state.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        std::fs::write(downloads_dir.join("both.bin"), vec![7u8; 100]).expect("final");
        std::fs::write(downloads_dir.join("both.bin.part"), vec![7u8; 100]).expect("part");
        assert!(
            !promote_if_final_present(&mut state, &downloads_dir, None),
            "both files present without a hash: no promotion on length alone"
        );
        assert_eq!(state.status, TaskStatus::Paused);
        state.sha256 = Some(sha256_hex(&[7u8; 100]));
        assert!(
            promote_if_final_present(&mut state, &downloads_dir, None),
            "both files present with a matching hash: promotion is proven"
        );
        assert_eq!(state.status, TaskStatus::Complete);

        let mut gone = bare_state(32, "gone.bin", TaskStatus::Paused);
        gone.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        std::fs::write(downloads_dir.join("gone.bin"), vec![3u8; 100]).expect("final");
        assert!(
            promote_if_final_present(&mut gone, &downloads_dir, None),
            "part absent at full length: the rename really happened"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn future_heartbeat_counts_as_stale() {
        let now = 1_000_000_000u64;
        assert!(!heartbeat_stale(now, now), "a current heartbeat is fresh");
        assert!(
            !heartbeat_stale(now + CLAIM_CLOCK_SKEW_MS, now),
            "skew inside the allowance is fresh"
        );
        assert!(
            heartbeat_stale(now + CLAIM_CLOCK_SKEW_MS + 1, now),
            "a heartbeat implausibly ahead of now is stale"
        );
        assert!(
            heartbeat_stale(now - CLAIM_STALE_MS - 1, now),
            "an old heartbeat is stale"
        );
        let (root, _downloads_dir, state_dir) = test_dirs("futureclaim");
        let path = claim_path(&state_dir, 51);
        std::fs::write(
            &path,
            claim_content("crafted", now_ms() + 3_600_000, 51, "x.bin"),
        )
        .expect("plant future claim");
        assert!(
            claim_file_stale(&path, now_ms()),
            "a crafted future claim is reapable, not foreign forever"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn spot_check_samples_actual_segment_edges() {
        let segments = vec![
            Segment {
                start: 0,
                end: 100,
                done: 100,
            },
            Segment {
                start: 100,
                end: 200,
                done: 0,
            },
            Segment {
                start: 200,
                end: 300,
                done: 50,
            },
        ];
        assert_eq!(
            spot_check_ranges(&segments),
            vec![(0, 99), (200, 249)],
            "head of the first downloaded range, tail of the last — never the gap"
        );
        let large = vec![
            Segment {
                start: 0,
                end: 10_000,
                done: 10_000,
            },
            Segment {
                start: 20_000,
                end: 30_000,
                done: 10_000,
            },
        ];
        assert_eq!(
            spot_check_ranges(&large),
            vec![(0, 4095), (25_904, 29_999)],
            "samples cap at 4 KiB at the segment edges"
        );
        assert!(spot_check_ranges(&[]).is_empty());
    }

    #[test]
    fn claim_final_name_never_takes_a_sibling_name() {
        let (root, downloads_dir, state_dir) = test_dirs("siblingclaim");
        let seeded = bare_state(61, "sibling.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed sibling");
        let mgr = test_manager(downloads_dir.clone(), state_dir, 3);
        let claimed = claim_final_name(
            &mgr.shared,
            999,
            "sibling.bin",
            &downloads_dir,
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            claimed.as_deref(),
            Some("sibling (1).bin"),
            "a sibling task's reserved name is never claimed"
        );
        let claimed_case = claim_final_name(
            &mgr.shared,
            998,
            "SIBLING.BIN",
            &downloads_dir,
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            claimed_case.as_deref(),
            Some("SIBLING (1).BIN"),
            "the sibling check folds case"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_no_replace_never_overwrites() {
        let (root, downloads_dir, _state_dir) = test_dirs("renamenoreplace");
        let part = downloads_dir.join("file.bin.part");
        let dest = downloads_dir.join("file.bin");
        std::fs::write(&part, b"ours").expect("part");
        std::fs::write(&dest, b"theirs").expect("existing dest");
        let err = rename_no_replace(&part, &dest).expect_err("existing dest refuses");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&dest).expect("dest intact"),
            b"theirs",
            "the existing file was not overwritten"
        );
        assert!(part.exists(), "the part stays for the deduped retry");
        let free = downloads_dir.join("file (1).bin");
        rename_no_replace(&part, &free).expect("free dest renames");
        assert_eq!(std::fs::read(&free).expect("renamed"), b"ours");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_space_check_keeps_the_reserve_and_counts_others() {
        let need = 100 * 1024 * 1024;
        assert!(
            disk_space_sufficient(0, 0, u64::MAX),
            "nothing to write always passes"
        );
        assert!(
            disk_space_sufficient(need + DISK_RESERVE_BYTES, need, 0),
            "need plus reserve exactly fits"
        );
        assert!(
            !disk_space_sufficient(need + DISK_RESERVE_BYTES - 1, need, 0),
            "eating into the reserve refuses"
        );
        assert!(
            !disk_space_sufficient(need + DISK_RESERVE_BYTES, need, 1),
            "another task's remaining bytes are spoken for"
        );
    }

    fn insert_runtime(mgr: &DownloadManager, state: TaskState, foreign: bool) {
        let live_downloaded = state.downloaded();
        let id = state.id;
        let mut inner = lock(&mgr.shared.inner);
        inner.order.push(id);
        inner.tasks.insert(
            id,
            TaskRuntime {
                state,
                control: Control::Run,
                speed: SpeedMeter::new(),
                live_downloaded,
                live_planner: None,
                replan_request: None,
                supervisor: None,
                gate: GenerationGate::new(),
                live_gen: Arc::new(AtomicU64::new(0)),
                retry_not_before: 0,
                retry_restart: false,
                refreshing: false,
                foreign,
                synced_downloaded: live_downloaded,
                pending_queue: false,
            },
        );
    }

    #[test]
    fn persist_absent_or_deleted_task_does_not_resurrect() {
        let (root, downloads_dir, state_dir) = test_dirs("persistabsent");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        // Never existed in this manager.
        persist_task(
            &mgr.shared,
            &bare_state(77, "ghost.bin", TaskStatus::Paused),
        );
        assert!(
            !state_dir.join("77.json").exists(),
            "an absent task's snapshot must not create its record"
        );
        // Existed, then deleted: a stale snapshot landing
        // after the delete must not recreate the record.
        let seeded = bare_state(5, "gone.bin", TaskStatus::Paused);
        save_task(&state_dir, &seeded).expect("seed");
        let mgr = test_manager(root.join("downloads"), state_dir.clone(), 3);
        mgr.cancel(5);
        assert!(!state_dir.join("5.json").exists(), "cancel removed it");
        persist_task(&mgr.shared, &seeded);
        assert!(
            !state_dir.join("5.json").exists(),
            "a deleted task stays deleted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persist_after_part_sync_failure_caps_claimed_bytes() {
        let (root, downloads_dir, state_dir) = test_dirs("persistcap");
        let mut seeded = bare_state(6, "cap.bin", TaskStatus::Paused);
        seeded.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 50,
        }];
        save_task(&state_dir, &seeded).expect("seed");
        // The `.part` is a directory: opening it for write
        // (the fsync) fails on every platform.
        std::fs::create_dir_all(downloads_dir.join("cap.bin.part")).expect("part dir");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        // Nothing synced yet in this process.
        {
            let mut inner = lock(&mgr.shared.inner);
            inner.tasks.get_mut(&6).expect("task").synced_downloaded = 0;
        }
        persist_task(&mgr.shared, &seeded);
        match reload_task_record(&state_dir, 6) {
            TaskRecordReload::Present(task) => {
                assert_eq!(task.status, TaskStatus::Paused, "status still persists");
                assert_eq!(
                    task.downloaded(),
                    0,
                    "unsynced bytes are not claimed after a failed fsync"
                );
            }
            other => panic!("expected Present, got {other:?}"),
        }
        // The clear helper itself: no segment claims bytes
        // after a failed fsync, whatever the watermark was.
        let mut state = bare_state(7, "x.bin", TaskStatus::Paused);
        state.segments = vec![
            Segment {
                start: 0,
                end: 100,
                done: 80,
            },
            Segment {
                start: 100,
                end: 200,
                done: 60,
            },
        ];
        clear_state_progress(&mut state);
        assert_eq!(state.downloaded(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_snapshot_after_restart_cannot_claim_old_bytes() {
        // A snapshot taken before a restart (the pause /
        // progress persist whose fsync straddled the
        // restart click) must not land after it: the
        // restart deleted the `.part`, so the old segment
        // map claims bytes that no longer exist — the
        // zero-filled splice the fsync law exists to
        // prevent. Nor may it raise the sync watermark
        // over the fresh run's unsynced bytes.
        let (root, downloads_dir, state_dir) = test_dirs("stalepersist");
        let mut seeded = bare_state(9, "stale.bin", TaskStatus::Paused);
        seeded.url = "https://127.0.0.1:9/stale.bin".to_string();
        seeded.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 50,
        }];
        save_task(&state_dir, &seeded).expect("seed");
        std::fs::write(downloads_dir.join("stale.bin.part"), vec![7u8; 100]).expect("part");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let stale = seeded.clone();
        mgr.restart(9);
        persist_task(&mgr.shared, &stale);
        match reload_task_record(&state_dir, 9) {
            TaskRecordReload::Present(task) => {
                assert_eq!(
                    task.downloaded(),
                    0,
                    "stale snapshot must not resurrect pre-restart progress"
                );
            }
            other => panic!("expected Present, got {other:?}"),
        }
        let watermark = {
            let inner = lock(&mgr.shared.inner);
            inner
                .tasks
                .get(&9)
                .map(|rt| rt.synced_downloaded)
                .unwrap_or(u64::MAX)
        };
        assert_eq!(watermark, 0, "stale snapshot must not raise the watermark");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promote_to_complete_clears_cookies() {
        let (root, downloads_dir, _state_dir) = test_dirs("promotecookies");
        let mut state = bare_state(33, "done.bin", TaskStatus::Paused);
        state.segments = vec![Segment {
            start: 0,
            end: 100,
            done: 100,
        }];
        state.cookies = vec![CookiePair {
            name: "session".to_string(),
            value: "secret".to_string(),
            domain: "example.com".to_string(),
            host_only: true,
            secure: true,
            path: "/".to_string(),
            expires_unix_ms: None,
        }];
        std::fs::write(downloads_dir.join("done.bin"), vec![1u8; 100]).expect("final");
        assert!(promote_if_final_present(&mut state, &downloads_dir, None));
        assert_eq!(state.status, TaskStatus::Complete);
        assert!(
            state.cookies.is_empty(),
            "promotion clears cookies like finalize"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn foreign_downloading_does_not_consume_scheduler_slots() {
        let (root, downloads_dir, state_dir) = test_dirs("foreignslots");
        let mgr = test_manager(downloads_dir, state_dir, 1);
        let (port, _held) = stall_server();
        insert_runtime(
            &mgr,
            bare_state(1, "foreign.bin", TaskStatus::Downloading),
            true,
        );
        let mut queued = bare_state(2, "owned.bin", TaskStatus::Queued);
        queued.url = format!("http://127.0.0.1:{port}/owned.bin");
        insert_runtime(&mgr, queued, false);
        schedule(&mgr.shared);
        assert_eq!(
            status_of(&mgr, 2),
            TaskStatus::Downloading,
            "the owned Queued task takes the slot the foreign task does not consume"
        );
        mgr.pause(2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_record_persists_only_scheme_and_host_and_reloads() {
        let (root, downloads_dir, state_dir) = test_dirs("rejectedrecord");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let id = mgr
            .add_failed(
                "data:text/plain;base64,SECRETTOKEN",
                Some("x.bin"),
                "Pico can only download http/https links",
            )
            .expect("rejected record");
        let view = mgr.views().into_iter().find(|v| v.id == id).expect("view");
        assert_eq!(view.url, "data:");
        let text = std::fs::read_to_string(state_dir.join(format!("{id}.json"))).expect("record");
        assert!(!text.contains("SECRETTOKEN"), "no payload persisted");
        let loaded = load_tasks(&state_dir);
        assert_eq!(loaded.len(), 1, "own rejected record reloads");
        assert_eq!(loaded[0].status, TaskStatus::Failed);
        assert!(!state_dir.join(format!("{id}.json.corrupt")).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_refuses_a_short_part() {
        let (root, downloads_dir, state_dir) = test_dirs("finshort");
        let mgr = test_manager(downloads_dir.clone(), state_dir, 3);
        let mut state = bare_state(35, "short.bin", TaskStatus::Downloading);
        state.total = Some(4);
        state.segments = vec![Segment {
            start: 0,
            end: 4,
            done: 4,
        }];
        let part = downloads_dir.join("short.bin.part");
        std::fs::write(&part, b"da").expect("short part");
        insert_runtime(&mgr, state.clone(), false);
        let tok = {
            let mut inner = lock(&mgr.shared.inner);
            let rt = inner.tasks.get_mut(&35).expect("task");
            let tok = rt.gate.begin();
            rt.live_gen.store(tok, Ordering::SeqCst);
            tok
        };
        finalize_complete(&mgr.shared, 35, state, &part, tok);
        assert_ne!(status_of(&mgr, 35), TaskStatus::Complete);
        assert!(part.exists(), "short part is kept, not renamed");
        assert!(!downloads_dir.join("short.bin").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_record_resume_and_restart_are_noops() {
        let (root, downloads_dir, state_dir) = test_dirs("rejectedresume");
        let mgr = test_manager(downloads_dir, state_dir, 3);
        let id = mgr
            .add_failed("blob:https://example.com/x", Some("x.bin"), "reason kept")
            .expect("rejected record");
        mgr.resume(id);
        assert_eq!(status_of(&mgr, id), TaskStatus::Failed);
        assert_eq!(error_of(&mgr, id).as_deref(), Some("reason kept"));
        mgr.restart(id);
        assert_eq!(status_of(&mgr, id), TaskStatus::Failed);
        assert_eq!(error_of(&mgr, id).as_deref(), Some("reason kept"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promote_never_promotes_a_directory() {
        let (root, downloads_dir, _state_dir) = test_dirs("promotedir");
        let mut state = bare_state(34, "dir.bin", TaskStatus::Paused);
        state.total = Some(0);
        state.segments = vec![Segment {
            start: 0,
            end: 0,
            done: 0,
        }];
        std::fs::create_dir_all(downloads_dir.join("dir.bin")).expect("final dir");
        // A directory's metadata length is platform-defined;
        // force the length arm to pass where it is 0 and rely
        // on is_file everywhere else: either way no promotion.
        assert!(!promote_if_final_present(&mut state, &downloads_dir, None));
        assert_eq!(state.status, TaskStatus::Paused);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claim_new_identity_refuses_dedupe_exhaustion() {
        let (root, _downloads_dir, state_dir) = test_dirs("claimexhaust");
        // Every candidate taken: dedupe exhausts and returns a
        // taken name, which must not be claimed.
        let got = claim_new_task_identity(&state_dir, "tok", 1, "x.bin", |_| true);
        assert!(got.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_process_name_claim_is_per_task() {
        let (root, _downloads_dir, state_dir) = test_dirs("nameclaimpertask");
        let path = name_claim_path(&state_dir, "shared.bin");
        assert!(try_claim(&state_dir, &path, "tok", 1, "shared.bin"));
        assert!(
            !try_claim(&state_dir, &path, "tok", 2, "shared.bin"),
            "same process, different task: the name is taken"
        );
        assert!(
            try_claim(&state_dir, &path, "tok", 1, "shared.bin"),
            "same task re-claims its own reservation"
        );
        release_claim(&path, "tok", 2);
        assert!(path.exists(), "a sibling cannot release the claim");
        release_claim(&path, "tok", 1);
        assert!(!path.exists(), "the owning task releases it");

        // Concurrency shape: two threads in one process
        // claiming the same fresh name must land on
        // different names, never both on the raw name.
        let mut handles = Vec::new();
        for hint in [100u64, 200] {
            let dir = state_dir.clone();
            handles.push(std::thread::spawn(move || {
                claim_new_task_identity(&dir, "tok", hint, "race.bin", |_| false)
            }));
        }
        let mut names: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().expect("thread").expect("identity").1)
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["race (1).bin".to_string(), "race.bin".to_string()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Insert a hand-built runtime (no supervisor thread)
    /// and return its live gate token.
    fn insert_runtime_full(
        mgr: &DownloadManager,
        state: TaskState,
        foreign: bool,
        pending_queue: bool,
        synced_downloaded: u64,
    ) -> u64 {
        let mut inner = lock(&mgr.shared.inner);
        let mut gate = GenerationGate::new();
        let tok = gate.begin();
        let id = state.id;
        inner.tasks.insert(
            id,
            TaskRuntime {
                live_downloaded: state.downloaded(),
                state,
                control: Control::Run,
                speed: SpeedMeter::new(),
                live_planner: None,
                replan_request: None,
                supervisor: None,
                gate,
                live_gen: Arc::new(AtomicU64::new(tok)),
                retry_not_before: 0,
                retry_restart: false,
                refreshing: false,
                foreign,
                synced_downloaded,
                pending_queue,
            },
        );
        inner.order.push(id);
        tok
    }

    #[test]
    fn journal_final_name_raises_watermark_and_skips_foreign() {
        let (root, downloads_dir, state_dir) = test_dirs("journal");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);
        let mut state = bare_state(51, "fin.bin", TaskStatus::Downloading);
        state.segments[0].done = 100;
        insert_runtime_full(&mgr, state, false, false, 0);
        let journaled =
            journal_final_name(&mgr.shared, 51, "fin (1).bin", 100).expect("journaled state");
        assert_eq!(journaled.file_name, "fin (1).bin");
        {
            let inner = lock(&mgr.shared.inner);
            assert_eq!(
                inner.tasks[&51].synced_downloaded, 100,
                "the watermark rises to the renamed file's bytes"
            );
        }
        // The `.part` is gone (renamed): persisting the
        // journal must keep its progress, not cap it for
        // want of a syncable part.
        persist_task(&mgr.shared, &journaled);
        let loaded = load_tasks(&state_dir);
        let record = loaded.iter().find(|t| t.id == 51).expect("record");
        assert_eq!(record.file_name, "fin (1).bin");
        assert_eq!(record.downloaded(), 100, "journaled progress stands");

        // A foreign task's name and watermark are not ours
        // to mutate, and nothing is journaled for it.
        let mut foreign_state = bare_state(52, "theirs.bin", TaskStatus::Downloading);
        foreign_state.segments[0].done = 100;
        insert_runtime_full(&mgr, foreign_state, true, false, 0);
        assert!(journal_final_name(&mgr.shared, 52, "renamed.bin", 100).is_none());
        let inner = lock(&mgr.shared.inner);
        assert_eq!(inner.tasks[&52].state.file_name, "theirs.bin");
        assert_eq!(inner.tasks[&52].synced_downloaded, 0);
        drop(inner);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_queue_flip_yields_to_pause_and_shutdown() {
        let (root, downloads_dir, state_dir) = test_dirs("pendingq");
        let mgr = test_manager(downloads_dir, state_dir.clone(), 3);

        // The plain window flip lands and persists Queued.
        insert_runtime_full(
            &mgr,
            bare_state(61, "a.bin", TaskStatus::Paused),
            false,
            true,
            0,
        );
        let flipped = flip_pending_queue(&mgr.shared, 61, 0).expect("flip lands");
        assert_eq!(flipped.status, TaskStatus::Queued);
        assert_eq!(status_of(&mgr, 61), TaskStatus::Queued);
        let raw = std::fs::read_to_string(state_dir.join("61.json")).expect("persisted record");
        assert!(raw.contains("\"queued\""), "Queued is persisted: {raw}");

        // A user pause inside the window wins: the flag is
        // cleared, the control parks, and the later flip
        // is a no-op.
        insert_runtime_full(
            &mgr,
            bare_state(62, "b.bin", TaskStatus::Paused),
            false,
            true,
            0,
        );
        mgr.pause(62);
        assert_eq!(status_of(&mgr, 62), TaskStatus::Paused);
        assert_eq!(control_of(&mgr.shared, 62), Control::Pause);
        assert!(flip_pending_queue(&mgr.shared, 62, 0).is_none());
        assert_eq!(
            status_of(&mgr, 62),
            TaskStatus::Paused,
            "the flip must not override the user's pause"
        );

        // Shutdown begun: no flip, and the flag is spent.
        insert_runtime_full(
            &mgr,
            bare_state(63, "c.bin", TaskStatus::Paused),
            false,
            true,
            0,
        );
        mgr.shared.shutting_down.store(true, Ordering::SeqCst);
        assert!(flip_pending_queue(&mgr.shared, 63, 0).is_none());
        assert_eq!(status_of(&mgr, 63), TaskStatus::Paused);
        let inner = lock(&mgr.shared.inner);
        assert!(!inner.tasks[&61].pending_queue);
        assert!(!inner.tasks[&62].pending_queue);
        assert!(!inner.tasks[&63].pending_queue);
        drop(inner);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_recheck_failure_reschedules_queued_tasks() {
        let (root, downloads_dir, state_dir) = test_dirs("gaterecheck");
        let mgr = test_manager(downloads_dir, state_dir, 1);
        let (port, _held) = stall_server();
        // Task A held the only slot; its run was retired
        // (pause in the lock gap) before the recheck.
        let mut a = bare_state(71, "a.bin", TaskStatus::Paused);
        a.url = format!("http://127.0.0.1:{port}/a.bin");
        let tok = insert_runtime_full(&mgr, a.clone(), false, false, 0);
        {
            let mut inner = lock(&mgr.shared.inner);
            inner.tasks.get_mut(&71).expect("task A").gate.invalidate();
        }
        // Task B waits Queued behind it.
        let mut b = bare_state(72, "b.bin", TaskStatus::Queued);
        b.url = format!("http://127.0.0.1:{port}/b.bin");
        insert_runtime_full(&mgr, b, false, false, 0);

        let proceed = gate_recheck_apply(&mgr.shared, 71, tok, &mut a, |_, _| {
            panic!("a retired run applies nothing")
        });
        assert!(!proceed, "the retired run does not proceed");
        // Started means Downloading, or already Failed where the
        // transport is unavailable; stranded would stay Queued.
        let mut started = status_of(&mgr, 72);
        for _ in 0..100 {
            if started != TaskStatus::Queued {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            started = status_of(&mgr, 72);
        }
        assert!(
            matches!(started, TaskStatus::Downloading | TaskStatus::Failed),
            "the freed slot starts the queued task instead of stranding it: {started:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
