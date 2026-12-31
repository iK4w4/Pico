//! Downloads coordinator — the pure, host-testable
//! state machine that owns downloads coordination: capture
//! triage and tab fate, the cookie race, the notice
//! machine, and command dispatch.
//!
//! It owns NO I/O. The app feeds it events (a capture
//! started, cookies arrived, a navigation finished, the
//! backend changed, a command was dispatched) and executes
//! the [`DlEffect`]s it returns — log lines, snapshot
//! pushes, shell opens, tab fates. Every decision that can
//! be made without a window or a network lives here.
//!
//! A tab's fate is decided by [`decide_tab_fate`] when the
//! download is captured; at landing time the coordinator only
//! REVALIDATES plain facts the app supplies (is the tab alive,
//! is its navigation epoch still the capture epoch, is it the
//! only tab now) — it never re-derives history from a live tab
//! whose state the captured navigation itself may have
//! polluted.
//!
//! The coordinator talks to the download manager only
//! through [`DlBackend`]; the app implements that trait
//! over `src/downloads.rs`'s `DownloadManager` (Worker 2's
//! fold). Tests drive it through a fake backend and replay
//! the field stories end to end (`tests/dl_replay.rs`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::Serialize;

use crate::core::dlcmd::DlCommand;
use crate::core::download::{
    triage_download_uri, unwind_action, url_host, CookiePair, DownloadTriage, TaskStatus,
    UnwindAction, UnwindOrigin,
};
use crate::core::redact::redact_url;

// ---------------------------------------------------------------------------
// Backend: the coordinator's only view of the manager
// ---------------------------------------------------------------------------

/// The download manager, as the coordinator may use it.
/// Exactly the verbs the coordination layer needs — no
/// more. All methods take `&self`: the real manager is a
/// cheap clone handle over shared state (every
/// `DownloadManager` method is already `&self`).
pub trait DlBackend {
    /// Add a task; returns its id, or `None` when the
    /// manager refuses (non-http(s) URL, task caps).
    fn add(
        &self,
        url: &str,
        suggested: Option<&str>,
        cookies: Vec<CookiePair>,
        connections: u32,
        referer: Option<String>,
    ) -> Option<u64>;
    /// Record a refused capture as a visible Failed task;
    /// returns its id, or `None` when a cap refuses the
    /// record itself.
    fn add_failed(&self, url: &str, suggested: Option<&str>, reason: &str) -> Option<u64>;
    fn pause(&self, id: u64);
    fn resume(&self, id: u64);
    fn cancel(&self, id: u64);
    fn restart(&self, id: u64);
    fn refresh_link(&self, id: u64, url: &str);
    /// Remove a task's record from the list.
    ///
    /// MAPPING (flagged for integration): the manager
    /// has NO pure remove-record verb. The page's `remove`
    /// was served by `DownloadManager::cancel`, whose
    /// semantics are exactly the page's intent — a Complete
    /// task loses only its record (the finished file
    /// stays); an unfinished task loses its `.part` and its
    /// record. The app-side adapter therefore implements
    /// this verb as `cancel`, and `cancel` (the chrome
    /// verb) maps to the same manager method: the two
    /// coordinator verbs are aliases over ONE manager verb
    /// until the manager grows a distinct remove.
    fn remove(&self, id: u64);
    fn delete_file(&self, id: u64);
    fn clear_completed(&self);
    fn clear_all(&self);
    fn set_connections(&self, id: u64, n: u32);
    fn set_default_connections(&self, n: u32);
    fn set_max_concurrent(&self, n: u32);
    fn set_speed_limit(&self, kbps: Option<u64>);
    fn views(&self) -> Vec<DlTaskView>;
    fn version(&self) -> u64;
    fn active_count(&self) -> usize;
    /// How many tasks are Failed right now. (The manager
    /// computes this from its views; the trait carries it
    /// because the chrome badge arithmetic needs the total,
    /// while the coordinator tracks only the UNSEEN delta.)
    fn failed_count(&self) -> usize;
    fn name_of(&self, id: u64) -> Option<String>;
    /// The finished file's path for a Complete task;
    /// `None` for every other status and unknown ids.
    fn completed_path(&self, id: u64) -> Option<PathBuf>;
    fn downloads_dir(&self) -> PathBuf;
}

/// One task as the coordinator (and the snapshot) sees it:
/// a core-side mirror of `src/downloads.rs`'s
/// `DownloadView`, field for field. `status` is the core
/// [`TaskStatus`]; in the serialized snapshot it renders
/// through `TaskStatus::label()` — the page vocabulary
/// ("done", not "complete") the surfaces used.
#[derive(Debug, Clone, PartialEq)]
pub struct DlTaskView {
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
    pub url: String,
    pub added_ms: u64,
    pub sha256: Option<String>,
    pub hint: Option<String>,
    pub retry_text: Option<String>,
    pub retry_pending: bool,
    pub refreshing: bool,
    /// Live transfer rate in bytes/sec, mirrored
    /// field-for-field from the manager's `DownloadView`.
    pub speed_bps: Option<u64>,
    /// Seconds left at the current rate, mirrored
    /// field-for-field from the manager's `DownloadView`.
    pub eta_secs: Option<u64>,
    /// The task is owned by another live Pico process:
    /// shown read-only; every verb on it is refused by
    /// the manager and the row renders no action buttons.
    pub foreign: bool,
}

impl Serialize for DlTaskView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("DlTaskView", 21)?;
        s.serialize_field("id", &self.id)?;
        s.serialize_field("name", &self.name)?;
        s.serialize_field("host", &self.host)?;
        s.serialize_field("status", &self.status.label())?;
        s.serialize_field("total", &self.total)?;
        s.serialize_field("downloaded", &self.downloaded)?;
        s.serialize_field("percent", &self.percent)?;
        s.serialize_field("size_text", &self.size_text)?;
        s.serialize_field("detail_text", &self.detail_text)?;
        s.serialize_field("connections", &self.connections)?;
        s.serialize_field("error", &self.error)?;
        s.serialize_field("url", &self.url)?;
        s.serialize_field("added_ms", &self.added_ms)?;
        s.serialize_field("sha256", &self.sha256)?;
        s.serialize_field("hint", &self.hint)?;
        s.serialize_field("retry_text", &self.retry_text)?;
        s.serialize_field("retry_pending", &self.retry_pending)?;
        s.serialize_field("refreshing", &self.refreshing)?;
        s.serialize_field("speed_bps", &self.speed_bps)?;
        s.serialize_field("eta_secs", &self.eta_secs)?;
        s.serialize_field("foreign", &self.foreign)?;
        s.end()
    }
}

// ---------------------------------------------------------------------------
// Settings + snapshot (the ONE data shape, frozen field names)
// ---------------------------------------------------------------------------

/// The downloads settings the coordinator mirrors: it is
/// initialized with them (`Coordinator::new`), updates
/// them on the settings verbs, and hands them back in
/// [`DlEffect::PersistDownloadsSettings`] for the app to
/// persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DlSettings {
    pub default_connections: u32,
    pub max_concurrent: u32,
    /// Global speed limit in kbps; `None` = off.
    pub speed_limit_kbps: Option<u64>,
}

/// What kind of glance a [`Notice`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Started,
    Finished,
    Failed,
    Blocked,
}

impl NoticeKind {
    /// The wire/log spelling.
    pub fn label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }
}

/// The newest download notice (the toast): born `open`,
/// retired by expiry (seq-checked), a panel opening, or a
/// click. Absorbs app.rs's `dl_notice` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub seq: u64,
    pub kind: NoticeKind,
    pub name: String,
    pub reason: Option<String>,
    pub open: bool,
}

/// The start page's Downloads card model: a pure
/// reduction of the task views + the unseen-failed count
/// into the ONE glance the card renders. The field names
/// are FROZEN (serde snake_case, exactly as declared) —
/// the start page's JS reads exactly these:
/// `{"state":"empty"|"active"|"waiting"|"failed"|"finished",
/// "count":usize,"speed_bps":Option<u64>,"paused":usize,
/// "queued":usize,"newest_name":Option<String>,
/// "unseen":bool}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DlCardView {
    pub state: String,
    pub count: usize,
    pub speed_bps: Option<u64>,
    pub paused: usize,
    pub queued: usize,
    pub newest_name: Option<String>,
    pub unseen: bool,
}

impl DlCardView {
    /// The empty card: no tasks, nothing to say.
    pub fn empty() -> Self {
        Self {
            state: "empty".to_string(),
            count: 0,
            speed_bps: None,
            paused: 0,
            queued: 0,
            newest_name: None,
            unseen: false,
        }
    }
}

impl Default for DlCardView {
    fn default() -> Self {
        Self::empty()
    }
}

/// Reduce the task views to the card model. Pure:
/// the same inputs always give the same card. Precedence,
/// first match wins:
///
/// - no tasks → `empty`;
/// - `failed_unseen > 0` → `failed` (unseen): count is the
///   unseen count itself, newest_name the newest Failed
///   task's name — an unseen failure outranks everything,
///   including a running download;
/// - any Downloading → `active`: count is the number
///   Downloading, speed_bps the SUM of their rates (None
///   counts as 0 — the same inputs the chrome popover
///   header sums);
/// - else any Paused or Queued → `waiting`: count is
///   paused + queued;
/// - else any Complete → `finished`: newest_name the
///   newest Complete task's name;
/// - else (only seen-failed tasks remain) → `failed`
///   (seen): count is the total Failed, newest_name the
///   newest Failed name.
///
/// "Newest" always means max `added_ms`, never vec order.
/// The paused/queued fields are populated truthfully in
/// EVERY state; speed_bps is Some only in `active`;
/// newest_name is Some only in `failed`/`finished` (when a
/// task of that kind exists to name).
pub fn card_view(tasks: &[DlTaskView], failed_unseen: u32) -> DlCardView {
    let paused = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Paused)
        .count();
    let queued = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Queued)
        .count();
    if tasks.is_empty() {
        return DlCardView::empty();
    }
    let newest_name_of = |status: TaskStatus| -> Option<String> {
        tasks
            .iter()
            .filter(|t| t.status == status)
            .max_by_key(|t| t.added_ms)
            .map(|t| t.name.clone())
    };
    if failed_unseen > 0 {
        return DlCardView {
            state: "failed".to_string(),
            count: failed_unseen as usize,
            speed_bps: None,
            paused,
            queued,
            newest_name: newest_name_of(TaskStatus::Failed),
            unseen: true,
        };
    }
    let downloading: Vec<&DlTaskView> = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Downloading)
        .collect();
    if !downloading.is_empty() {
        let speed: u64 = downloading.iter().map(|t| t.speed_bps.unwrap_or(0)).sum();
        return DlCardView {
            state: "active".to_string(),
            count: downloading.len(),
            speed_bps: Some(speed),
            paused,
            queued,
            newest_name: None,
            unseen: false,
        };
    }
    if paused + queued > 0 {
        return DlCardView {
            state: "waiting".to_string(),
            count: paused + queued,
            speed_bps: None,
            paused,
            queued,
            newest_name: None,
            unseen: false,
        };
    }
    let complete = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Complete)
        .count();
    if complete > 0 {
        return DlCardView {
            state: "finished".to_string(),
            count: complete,
            speed_bps: None,
            paused,
            queued,
            newest_name: newest_name_of(TaskStatus::Complete),
            unseen: false,
        };
    }
    let failed = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Failed)
        .count();
    DlCardView {
        state: "failed".to_string(),
        count: failed,
        speed_bps: None,
        paused,
        queued,
        newest_name: newest_name_of(TaskStatus::Failed),
        unseen: false,
    }
}

/// The ONE downloads data shape: it replaces both the chrome
/// snapshot's `downloads`/`downloads_notice` fields and the
/// downloads page's init/push JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DlSnapshot {
    pub version: u64,
    pub tasks: Vec<DlTaskView>,
    pub active_count: usize,
    pub failed_unseen: u32,
    pub settings: DlSettings,
    pub notice: Option<Notice>,
    pub card: DlCardView,
}

// ---------------------------------------------------------------------------
// Effects: what the app executes on the coordinator's behalf
// ---------------------------------------------------------------------------

/// One effect the app executes. The coordinator returns
/// these; it performs none of them itself. Notices are NOT
/// an effect: a notice change is coordinator STATE, read
/// back through [`Coordinator::snapshot`], and announced
/// by the `PushChrome` effect that accompanies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlEffect {
    /// Write this exact line to pico.log at info level.
    /// The coordinator composes it (URLs host-only or
    /// redacted; cookie VALUES never appear, counts only).
    Log(String),
    /// Write this exact line to pico.log at error level.
    LogError(String),
    /// Execute a capture-time tab fate for `tab` (decided
    /// once at capture; revalidated at landing — see
    /// [`Coordinator::capture_started`]).
    ExecuteFate { tab: u64, fate: TabFate },
    /// Push a fresh [`DlSnapshot`] to the chrome.
    PushChrome,
    /// Push a fresh [`DlSnapshot`] to the downloads page.
    PushPage,
    /// Open (or focus) the downloads page tab.
    OpenDownloadsPage,
    /// Open the downloads popover panel.
    OpenPanel,
    /// Close the downloads popover panel.
    ClosePanel,
    /// Open this folder in the OS file explorer. Never a
    /// file, never a URL.
    ShellOpenFolder(PathBuf),
    /// Open this finished file (a Complete task's path,
    /// resolved by the backend). Only ever produced by an
    /// explicit `open-file` command — never automatically.
    ShellOpenFile(PathBuf),
    /// Persist these downloads settings (the app owns the
    /// state file; the coordinator owns the values).
    PersistDownloadsSettings(DlSettings),
}

// ---------------------------------------------------------------------------
// Capture: facts, origin, fate
// ---------------------------------------------------------------------------

/// How the capturing tab came to exist (mirrors
/// `core::download::UnwindOrigin`, named for this API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOrigin {
    /// A tab the SITE opened (new-window/popup adoption).
    Adopted,
    /// A tab the USER opened.
    User,
}

/// The capture-time facts a tab fate is decided from —
/// assembled by the app from its navigation guard /
/// tab state AT CAPTURE, never re-derived later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureFacts {
    /// The tab's live URL (the load-start adoption
    /// included).
    pub live_url: String,
    /// The URL the download was captured from.
    pub captured_url: String,
    /// The app assembles it from the tab's pending-navigation
    /// record plus the live and captured URLs. A capture that
    /// is not a navigation (a context-menu link) carries
    /// `vec![captured_url]` alone, so the page being read is
    /// never in it and its fate stays None.
    pub chain: Vec<String>,
    /// The history machine's current entry: the last page
    /// that actually committed.
    pub committed_url: Option<String>,
    /// The history entry before the current one.
    pub prev_url: Option<String>,
    pub origin: CaptureOrigin,
    /// Whether this is the window's only tab.
    pub only_tab: bool,
    /// A back/forward traversal is already in flight.
    pub traversal_pending: bool,
    /// The tab's navigation epoch (commit counter) at
    /// capture; the landing revalidation compares the
    /// app-supplied current epoch against this value.
    pub nav_epoch: u64,
}

/// What the shell should do with a tab whose navigation
/// was captured as a download — [`decide_tab_fate`]'s
/// vocabulary (the coordinator's renaming of
/// `core::download::UnwindAction`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabFate {
    /// Leave the tab alone.
    None,
    /// Reload the tab's last committed page.
    RestoreTo(String),
    /// Traverse back to the previous history entry.
    GoBack,
    /// The tab has no page of its own: convert it to the
    /// start page.
    ConvertToStart,
    /// The tab exists only to carry this download: close
    /// it through the ordinary tab-close path.
    CloseTab,
}

/// Decide a captured tab's fate — the decision matrix
/// in its chain form, delegated to the proven
/// `core::download::unwind_action` (its test matrix in
/// `tests/download_tests.rs` is the contract):
pub fn decide_tab_fate(f: &CaptureFacts) -> TabFate {
    let origin = match f.origin {
        CaptureOrigin::Adopted => UnwindOrigin::Adopted,
        CaptureOrigin::User => UnwindOrigin::User,
    };
    match unwind_action(
        &f.live_url,
        f.committed_url.as_deref(),
        f.prev_url.as_deref(),
        &f.captured_url,
        &f.chain,
        f.traversal_pending,
        origin,
        f.only_tab,
    ) {
        UnwindAction::None => TabFate::None,
        UnwindAction::Back => TabFate::GoBack,
        UnwindAction::NavigateTo(url) => TabFate::RestoreTo(url),
        UnwindAction::StartPage => TabFate::ConvertToStart,
        UnwindAction::CloseTab => TabFate::CloseTab,
    }
}

/// The plain landing-time facts the app supplies when a
/// capture's cookie race resolves: is the tab still
/// alive, what is its navigation epoch NOW, and is it the
/// window's only tab NOW. The coordinator compares these
/// against the capture record — it derives nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandingFacts {
    pub tab_alive: bool,
    pub nav_epoch: u64,
    pub only_tab: bool,
}

/// Which surface a dispatched command arrived from. (The
/// coordinator routes identically for every source today —
/// the gates live in the transports, see `core::dlcmd` —
/// but the source rides the call so the app's log line and
/// future surface rules have it.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DlSource {
    Chrome,
    Page,
    Start,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturePhase {
    AwaitingCookies,
    Landed,
}

#[derive(Debug, Clone)]
struct Capture {
    token: u64,
    tab: u64,
    epoch: u64,
    fate: TabFate,
    uri: String,
    chain: Vec<String>,
    suggested: String,
    referer: Option<String>,
    phase: CapturePhase,
    /// A navigation Finished for this capture was already
    /// swallowed while the cookie race was still open: the
    /// record must not swallow a second one (a reload is a
    /// different navigation).
    finish_seen: bool,
}

// ---------------------------------------------------------------------------
// The coordinator
// ---------------------------------------------------------------------------

/// The downloads coordinator. Owns the capture records,
/// the notice machine, the mirrored settings, and the
/// previous-views diff — nothing else. Generic over the
/// backend so tests drive it with a fake.
pub struct Coordinator<B: DlBackend> {
    backend: B,
    settings: DlSettings,
    captures: HashMap<u64, Capture>,
    next_token: u64,
    notice_seq: u64,
    notice: Option<Notice>,
    failed_unseen: u32,
    /// Ids behind `failed_unseen`: a bare counter went
    /// stale when an unseen failure was deleted/cleared
    /// (or resumed) before the page was visited — the card
    /// kept reporting a failure that no longer exists.
    /// The set is pruned against live views on every
    /// backend change and the counter re-derived from it.
    unseen_failed_ids: HashSet<u64>,
    prev_views: Vec<DlTaskView>,
    prev_version: u64,
    /// Seeded `true` by `Coordinator::new`: the
    /// restored set is snapshotted at construction, so the
    /// silent-startup branch is a formality — the field stays
    /// so the drain logic reads the same as the model it was
    /// proven against.
    started: bool,
    /// After startup, an id NOT in this set that appears
    /// already Complete/Failed was born and finished between
    /// two drains of the event loop — it counts as newly final,
    /// exactly like a witnessed transition. Ids are monotonic
    /// and never reused, so the set only ever grows within a
    /// session.
    seen_ids: HashSet<u64>,
}

impl<B: DlBackend> Coordinator<B> {
    pub fn new(backend: B, settings: DlSettings) -> Self {
        // The startup snapshot is seeded HERE, at construction —
        // not at the first `backend_changed`. The born-failed
        // design modeled a silent startup drain, but production's
        // first drain is the first DownloadsChanged EVENT, which
        // can already carry a runtime-born task that finished
        // before the event loop got to it; that task took the
        // silent `first` branch and was seeded as seen, losing
        // its notice permanently. The backend's tasks at
        // construction are exactly the restored set (the manager
        // loads before the coordinator exists), so seeding from
        // it makes the restored/runtime distinction exact.
        let prev_views = backend.views();
        let prev_version = backend.version();
        let seen_ids: HashSet<u64> = prev_views.iter().map(|v| v.id).collect();
        let settings = normalize_settings(settings);
        Self {
            backend,
            settings,
            captures: HashMap::new(),
            next_token: 1,
            notice_seq: 0,
            notice: None,
            failed_unseen: 0,
            unseen_failed_ids: HashSet::new(),
            prev_views,
            prev_version,
            started: true,
            seen_ids,
        }
    }

    /// The backend this coordinator drives (the app keeps
    /// its own handle too; this is for tests and folds
    /// that hold the coordinator as the only owner).
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// The mirrored settings (also in every snapshot).
    pub fn settings(&self) -> DlSettings {
        self.settings
    }

    /// A capture is mid-flight while its cookie race is still
    /// open (`AwaitingCookies`): the capture record — and the
    /// tab fate it carries — belongs to this process until it
    /// lands, so the tab-move-to-new-Pico decision
    /// (`core::tabcmd`) treats such a tab as not closable. A
    /// landed capture record (kept only so the captured
    /// navigation's Finished is swallowed) is NOT mid-flight.
    pub fn has_pending_capture(&self, tab: u64) -> bool {
        self.captures
            .values()
            .any(|c| c.tab == tab && c.phase == CapturePhase::AwaitingCookies)
    }

    /// Forget `tab`'s LANDED capture records (records are
    /// keyed by capture token; each record carries its
    /// tab). The shell calls this when a tab closes. An
    /// `AwaitingCookies` record is KEPT: its download was
    /// accepted and must still land when the cookie answer
    /// or timeout arrives — dropping it here silently
    /// lost the download; `land` revalidates the tab fate
    /// against the landing facts. Other tabs' records are
    /// untouched.
    pub fn forget_tab(&mut self, tab: u64) {
        self.captures.retain(|_, capture| {
            capture.tab != tab || capture.phase == CapturePhase::AwaitingCookies
        });
    }

    /// The current data shape, pulled fresh from the
    /// backend: `{version, tasks, active_count,
    /// failed_unseen, settings, notice, card}` — the card
    /// is reduced from the SAME views + unseen
    /// count this snapshot carries, so it can never
    /// disagree with them.
    pub fn snapshot(&self) -> DlSnapshot {
        let tasks = self.backend.views();
        let card = card_view(&tasks, self.failed_unseen);
        DlSnapshot {
            version: self.backend.version(),
            tasks,
            active_count: self.backend.active_count(),
            failed_unseen: self.failed_unseen,
            settings: self.settings,
            notice: self.notice.clone(),
            card,
        }
    }

    // -- capture flow ----------------------------------------------------

    /// A download capture started on `tab`. Runs the core
    /// triage (`core::download::triage_download_uri`) and
    /// decides the tab fate ONCE, from `facts`.
    ///
    /// REJECT: a non-empty uri is recorded via
    /// `backend.add_failed`, a Blocked notice is set, and
    /// the fate executes immediately (revalidated against
    /// the capture facts themselves, which are current by
    /// construction). The capture record is still stored
    /// (phase Landed) so the captured navigation's
    /// Finished is swallowed like an accepted capture's.
    ///
    /// When the app already knows cookies cannot apply
    /// (cross-site, per
    /// `core::download::cookie_capture_allowed`), it calls
    /// `cookies_arrived` immediately with an empty vec; the
    /// coordinator itself fetches nothing.
    ///
    /// Returns the capture token (minted here, from 1) —
    /// the app hands it back to the cookie answers — plus
    /// the effects to execute.
    pub fn capture_started(
        &mut self,
        tab: u64,
        uri: String,
        suggested: String,
        referer: Option<String>,
        facts: CaptureFacts,
    ) -> (u64, Vec<DlEffect>) {
        let token = self.next_token;
        self.next_token = self.next_token.saturating_add(1).max(1);
        // Landed records exist only to swallow one
        // navigation Finished; a context-menu capture's
        // finish may never match, so without a bound they
        // accumulate for the tab's whole lifetime. Keep the
        // newest 128; dropping an old one only loses its
        // swallow, never a task or a fate.
        loop {
            let landed: Vec<u64> = self
                .captures
                .values()
                .filter(|c| c.phase == CapturePhase::Landed)
                .map(|c| c.token)
                .collect();
            if landed.len() <= 128 {
                break;
            }
            match landed.iter().min() {
                Some(oldest) => {
                    self.captures.remove(oldest);
                }
                None => break,
            }
        }
        // The decision is NOT widened anywhere else: the live
        // URL is never added, so a non-navigation capture
        // (context menu, live = the page being read) still
        // refuses.
        let mut facts = facts;
        if !facts.chain.contains(&facts.captured_url) {
            facts.chain.push(facts.captured_url.clone());
        }
        let fate = decide_tab_fate(&facts);
        // The line names no URL (a RestoreTo fate is named by
        // kind alone).
        let fate_effect = DlEffect::Log(format!(
            "download capture {token}: fate decided {}",
            fate_name(&fate)
        ));
        match triage_download_uri(&uri) {
            DownloadTriage::Reject(reason) => {
                let mut effects = vec![
                    DlEffect::Log(format!(
                        "download rejected ({reason}): {}",
                        redact_url(&uri)
                    )),
                    fate_effect,
                ];
                if !uri.trim().is_empty() {
                    let suggested_opt = if suggested.is_empty() {
                        None
                    } else {
                        Some(suggested.as_str())
                    };
                    let id = self.backend.add_failed(&uri, suggested_opt, reason);
                    // This record is born
                    // Failed and already noticed (Blocked,
                    // below) — mark it seen so its first
                    // `backend_changed` sight is not counted
                    // as a second, newly-final failure.
                    if let Some(id) = id {
                        self.seen_ids.insert(id);
                    }
                    let name = id
                        .and_then(|id| self.backend.name_of(id))
                        .unwrap_or_else(|| suggested_or_host(&suggested, &uri));
                    self.set_notice(NoticeKind::Blocked, name, Some(reason.to_string()));
                    effects.push(DlEffect::PushChrome);
                    effects.push(DlEffect::PushPage);
                }
                // The record lives on for the finish
                // swallow even though the fate lands now.
                self.captures.insert(
                    token,
                    Capture {
                        token,
                        tab,
                        epoch: facts.nav_epoch,
                        fate,
                        uri,
                        chain: facts.chain.clone(),
                        suggested,
                        referer,
                        phase: CapturePhase::Landed,
                        finish_seen: false,
                    },
                );
                // Fate executes immediately: the facts are
                // the capture's own, so the landing facts
                // are (tab alive, same epoch, same only-tab).
                let landing = LandingFacts {
                    tab_alive: true,
                    nav_epoch: facts.nav_epoch,
                    only_tab: facts.only_tab,
                };
                let capture = self.captures.get(&token).cloned();
                if let Some(capture) = capture {
                    effects.extend(fate_step(&capture, &landing));
                }
                (token, effects)
            }
            DownloadTriage::Accept => {
                self.captures.insert(
                    token,
                    Capture {
                        token,
                        tab,
                        epoch: facts.nav_epoch,
                        fate,
                        uri,
                        chain: facts.chain.clone(),
                        suggested,
                        referer,
                        phase: CapturePhase::AwaitingCookies,
                        finish_seen: false,
                    },
                );
                (token, vec![fate_effect])
            }
        }
    }

    /// The cookie fetch answered. First arrival wins the
    /// race against [`Coordinator::cookies_timeout`]; the
    /// loser gets a single Log effect. The winner creates
    /// the task through the backend and lands the fate
    /// (revalidated against `facts`).
    pub fn cookies_arrived(
        &mut self,
        token: u64,
        cookies: Vec<CookiePair>,
        facts: LandingFacts,
    ) -> Vec<DlEffect> {
        self.land(token, cookies, facts)
    }

    /// The cookie fetch timed out: the task is created
    /// with no cookies. Same race discipline as
    /// [`Coordinator::cookies_arrived`].
    pub fn cookies_timeout(&mut self, token: u64, facts: LandingFacts) -> Vec<DlEffect> {
        self.land(token, Vec::new(), facts)
    }

    fn land(&mut self, token: u64, cookies: Vec<CookiePair>, facts: LandingFacts) -> Vec<DlEffect> {
        let Some(capture) = self.captures.get_mut(&token) else {
            // No record: the capture already landed AND its
            // record was consumed by the finish swallow, or
            // the token was never ours. Nothing to land.
            return Vec::new();
        };
        if capture.phase == CapturePhase::Landed {
            return vec![DlEffect::Log(format!(
                "download capture {token}: late cookie answer ignored"
            ))];
        }
        capture.phase = CapturePhase::Landed;
        let capture = capture.clone();
        let cookie_count = cookies.len();
        let host = url_host(&capture.uri).unwrap_or_else(|| "unknown host".to_string());
        let suggested_opt = if capture.suggested.is_empty() {
            None
        } else {
            Some(capture.suggested.as_str())
        };
        let mut effects = Vec::new();
        match self.backend.add(
            &capture.uri,
            suggested_opt,
            cookies,
            self.settings.default_connections,
            capture.referer.clone(),
        ) {
            Some(id) => {
                effects.push(DlEffect::Log(format!(
                    "download task created: {host} ({cookie_count} cookies)"
                )));
                let name = self
                    .backend
                    .name_of(id)
                    .unwrap_or_else(|| suggested_or_host(&capture.suggested, &capture.uri));
                self.set_notice(NoticeKind::Started, name, None);
                effects.push(DlEffect::PushChrome);
                effects.push(DlEffect::PushPage);
            }
            None => {
                effects.push(DlEffect::LogError(format!(
                    "download creation FAILED (manager refused): {host}"
                )));
                self.set_notice(
                    NoticeKind::Failed,
                    suggested_or_host(&capture.suggested, &capture.uri),
                    Some("Pico couldn't start this download".to_string()),
                );
                effects.push(DlEffect::PushChrome);
                effects.push(DlEffect::PushPage);
            }
        }
        effects.extend(fate_step(&capture, &facts));
        effects
    }

    /// A tab's navigation Finished.
    ///
    /// - a Landed record swallows once and is dropped;
    /// - an AwaitingCookies record swallows its FIRST
    ///   finish (marked `finish_seen`) and stays — its
    ///   fate is still pending; a second identical finish
    ///   is a different navigation (a reload) and is NOT
    ///   swallowed.
    pub fn navigation_finished(&mut self, tab: u64, uri: &str) -> bool {
        // Landed records first: a landing already happened,
        // so this finish belongs to the captured navigation
        // and consuming the record ends the capture.
        let landed_token = self
            .captures
            .values()
            .filter(|c| {
                c.tab == tab && c.chain.iter().any(|u| u == uri) && c.phase == CapturePhase::Landed
            })
            .map(|c| c.token)
            .min();
        if let Some(token) = landed_token {
            self.captures.remove(&token);
            return true;
        }
        let waiting_token = self
            .captures
            .values()
            .filter(|c| {
                c.tab == tab
                    && c.chain.iter().any(|u| u == uri)
                    && c.phase == CapturePhase::AwaitingCookies
                    && !c.finish_seen
            })
            .map(|c| c.token)
            .min();
        if let Some(token) = waiting_token {
            if let Some(capture) = self.captures.get_mut(&token) {
                capture.finish_seen = true;
            }
            return true;
        }
        false
    }

    // -- notice machine --------------------------------------------------

    fn set_notice(&mut self, kind: NoticeKind, name: String, reason: Option<String>) {
        // A Failed notice replaces anything, including another
        // Failed notice.
        if kind != NoticeKind::Failed {
            if let Some(current) = &self.notice {
                if current.open && current.kind == NoticeKind::Failed {
                    return;
                }
            }
        }
        self.notice_seq = self.notice_seq.saturating_add(1);
        self.notice = Some(Notice {
            seq: self.notice_seq,
            kind,
            name,
            reason,
            open: true,
        });
    }

    fn retire_notice(&mut self) -> bool {
        match &mut self.notice {
            Some(notice) if notice.open => {
                notice.open = false;
                true
            }
            _ => false,
        }
    }

    /// Genuine exits (notice click, DismissNotice,
    /// panel_opened, page_visited, expiry) keep the hard
    /// `retire_notice`.
    pub fn retire_notice_unless_failed(&mut self) -> Vec<DlEffect> {
        if let Some(notice) = &self.notice {
            if notice.open && notice.kind == NoticeKind::Failed {
                return Vec::new();
            }
        }
        if self.retire_notice() {
            vec![DlEffect::PushChrome]
        } else {
            Vec::new()
        }
    }

    /// The backend's visible state changed. Pulls the
    /// views + version and diffs them against the previous
    /// views:
    ///
    /// After startup, a task whose id has never been seen
    /// (not in `seen_ids`, no entry in `prev_views`) and which
    /// is ALREADY Complete or Failed-and-final at its first
    /// sight was born and finished between two drains of the
    /// event loop — the manager's notify for its creation and
    /// for its transition both read the same live final state.
    /// It counts as newly final, with exactly the normal
    /// transition's toast + badge rules.
    ///
    /// Any views/version change pushes both surfaces; a
    /// notice change rides the same pushes.
    pub fn backend_changed(&mut self) -> Vec<DlEffect> {
        let views = self.backend.views();
        let version = self.backend.version();
        let first = !self.started;
        self.started = true;
        if !first {
            // The notice is chosen ONCE per drain, after the
            // loop. The badge count was always per-task and
            // stays so; the toast now names the NEWEST task of
            // the winning kind, and a Failed still outranks a
            // Finished (the WS5 stickiness law, preserved: the
            // single set_notice call below applies it against
            // any notice already open).
            let mut finished_pick: Option<&DlTaskView> = None;
            let mut failed_pick: Option<&DlTaskView> = None;
            for view in &views {
                let prev = self.prev_views.iter().find(|p| p.id == view.id);
                // First sight after startup: no previous
                // view AND never accounted for. (A prev
                // view implies the id is in `seen_ids`
                // already; the set is what separates a
                // runtime-born task from a restored one
                // and from a coordinator-created
                // already-final record.)
                let first_sight = prev.is_none() && !self.seen_ids.contains(&view.id);
                // Undrained refinalize: Resume/Restart/
                // Refresh cleared the seen mark, but the
                // task re-finalized before any drain saw it
                // active, so `prev` still shows the OLD final
                // status. The cleared mark is the new-attempt
                // signal — its final state is newly final.
                let refinalized = prev.is_some() && !self.seen_ids.contains(&view.id);
                match view.status {
                    TaskStatus::Complete => {
                        let was_active = prev.is_some_and(|p| {
                            matches!(
                                p.status,
                                TaskStatus::Queued | TaskStatus::Downloading | TaskStatus::Paused
                            )
                        });
                        // Newest by added_ms wins the notice,
                        // never backend vec order.
                        if (was_active || first_sight || refinalized)
                            && finished_pick.is_none_or(|p| view.added_ms > p.added_ms)
                        {
                            finished_pick = Some(view);
                        }
                    }
                    TaskStatus::Failed if !view.retry_pending => {
                        let newly_final = refinalized
                            || match prev {
                                Some(p) => {
                                    p.status != TaskStatus::Failed
                                        || (p.retry_pending && !view.retry_pending)
                                }
                                None => first_sight,
                            };
                        if newly_final {
                            self.unseen_failed_ids.insert(view.id);
                            if failed_pick.is_none_or(|p| view.added_ms > p.added_ms) {
                                failed_pick = Some(view);
                            }
                        }
                    }
                    _ => {}
                }
            }
            // Prune unseen failures that are gone or no
            // longer final-failed (deleted, cleared, resumed
            // by another surface) and re-derive the counter.
            self.unseen_failed_ids.retain(|id| {
                views
                    .iter()
                    .any(|v| v.id == *id && v.status == TaskStatus::Failed && !v.retry_pending)
            });
            self.failed_unseen = u32::try_from(self.unseen_failed_ids.len()).unwrap_or(u32::MAX);
            if let Some(view) = failed_pick {
                self.set_notice(NoticeKind::Failed, view.name.clone(), view.error.clone());
            } else if let Some(view) = finished_pick {
                self.set_notice(
                    NoticeKind::Finished,
                    view.name.clone(),
                    Some(view.size_text.clone()),
                );
            }
        }
        // Every id in this snapshot is accounted for from
        // here on — including the startup call's, which is
        // what seeds the set with the restored tasks.
        for view in &views {
            self.seen_ids.insert(view.id);
        }
        let changed = views != self.prev_views || version != self.prev_version;
        self.prev_views = views;
        self.prev_version = version;
        if changed {
            vec![DlEffect::PushChrome, DlEffect::PushPage]
        } else {
            Vec::new()
        }
    }

    /// The notice's display window ended. Closes the
    /// current notice iff `seq` matches it (an older timer
    /// must never retire a newer notice — the rule).
    pub fn notice_expired(&mut self, seq: u64) -> Vec<DlEffect> {
        let matches = self.notice.as_ref().is_some_and(|n| n.seq == seq && n.open);
        if matches && self.retire_notice() {
            vec![DlEffect::PushChrome]
        } else {
            Vec::new()
        }
    }

    /// The downloads panel opened: it IS the list now, so
    /// an open notice retires.
    pub fn panel_opened(&mut self) -> Vec<DlEffect> {
        if self.retire_notice() {
            vec![DlEffect::PushChrome]
        } else {
            Vec::new()
        }
    }

    pub fn page_visited(&mut self) -> Vec<DlEffect> {
        let retired = self.retire_notice();
        if self.failed_unseen > 0 {
            self.failed_unseen = 0;
            self.unseen_failed_ids.clear();
            vec![DlEffect::PushChrome]
        } else if retired {
            vec![DlEffect::PushChrome]
        } else {
            Vec::new()
        }
    }

    /// The notice was clicked: retire it and open the
    /// downloads page.
    pub fn notice_clicked(&mut self) -> Vec<DlEffect> {
        let mut effects = Vec::new();
        if self.retire_notice() {
            effects.push(DlEffect::PushChrome);
        }
        effects.push(DlEffect::OpenDownloadsPage);
        effects
    }

    // -- commands ----------------------------------------------------------

    /// Dispatch one typed command. Task verbs call the
    /// backend and push both surfaces; settings verbs also
    /// update the mirrored settings and emit the persist
    /// effect; routing verbs (`open-page`, `open-panel`,
    /// `close-panel`, `dismiss-notice`) touch no backend
    /// state.
    pub fn dispatch(&mut self, cmd: DlCommand, _source: DlSource) -> Vec<DlEffect> {
        match cmd {
            DlCommand::OpenPanel => vec![DlEffect::OpenPanel],
            DlCommand::ClosePanel => vec![DlEffect::ClosePanel],
            DlCommand::OpenPage => vec![DlEffect::OpenDownloadsPage],
            DlCommand::DismissNotice => {
                if self.retire_notice() {
                    vec![DlEffect::PushChrome]
                } else {
                    Vec::new()
                }
            }
            DlCommand::Pause(id) => {
                self.backend.pause(id);
                pushes()
            }
            DlCommand::Resume(id) => {
                // A record the coordinator created
                // already-final (Blocked) was marked seen at
                // creation — that mark spoke for the BLOCKED
                // failure only. A restart begins a new
                // attempt whose final state is a new event:
                // clear the mark, or an undrained
                // restart→refinalize cycle can never take the
                // first-sight path again and its notice is
                // lost.
                self.seen_ids.remove(&id);
                self.backend.resume(id);
                pushes()
            }
            DlCommand::Cancel(id) => {
                self.backend.cancel(id);
                pushes()
            }
            DlCommand::Restart(id) => {
                // See Resume.
                self.seen_ids.remove(&id);
                self.backend.restart(id);
                pushes()
            }
            DlCommand::Refresh(id, url) => {
                // A refresh also begins a new attempt —
                // same seen-mark clearing as
                // Restart/Resume.
                self.seen_ids.remove(&id);
                self.backend.refresh_link(id, &url);
                pushes()
            }
            DlCommand::Remove(id) => {
                self.backend.remove(id);
                pushes()
            }
            DlCommand::DeleteFile(id) => {
                self.backend.delete_file(id);
                pushes()
            }
            DlCommand::ClearCompleted => {
                self.backend.clear_completed();
                pushes()
            }
            DlCommand::ClearAll => {
                self.backend.clear_all();
                pushes()
            }
            DlCommand::SetConnections(id, n) => {
                self.backend.set_connections(id, n);
                pushes()
            }
            DlCommand::SetDefaultConnections(n) => {
                let n = normalize_settings(DlSettings {
                    default_connections: n,
                    ..self.settings
                })
                .default_connections;
                self.backend.set_default_connections(n);
                self.settings.default_connections = n;
                persist_then_pushes(self.settings)
            }
            DlCommand::SetMaxConcurrent(n) => {
                let n = n.clamp(1, 5);
                self.backend.set_max_concurrent(n);
                self.settings.max_concurrent = n;
                persist_then_pushes(self.settings)
            }
            DlCommand::SetSpeedLimitKbps(kbps) => {
                // 0 is off, never a stored Some(0) the
                // manager and the mirror would spell
                // differently; the cap matches dlcmd.
                let kbps = kbps.filter(|k| *k > 0).map(|k| k.min(1_000_000));
                self.backend.set_speed_limit(kbps);
                self.settings.speed_limit_kbps = kbps;
                persist_then_pushes(self.settings)
            }
            DlCommand::OpenFile(id) => match self.backend.completed_path(id) {
                Some(path) => vec![DlEffect::ShellOpenFile(path)],
                None => vec![DlEffect::Log(format!(
                    "download open-file denied: id={id} (not a completed task)"
                ))],
            },
            DlCommand::OpenFolder(id) => {
                let dir = match id {
                    Some(id) => self
                        .backend
                        .completed_path(id)
                        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
                        .unwrap_or_else(|| self.backend.downloads_dir()),
                    None => self.backend.downloads_dir(),
                };
                vec![DlEffect::ShellOpenFolder(dir)]
            }
            DlCommand::AddUrl(url) => self.add_url(url),
        }
    }

    /// `add-url` dispatch: triage first (mirroring the
    /// capture reject semantics — a refusal is recorded
    /// and noticed, never silent), then the backend add
    /// with the mirrored default connection count, no
    /// cookies and no referer (a pasted link carries no
    /// page session).
    fn add_url(&mut self, url: String) -> Vec<DlEffect> {
        let host = url_host(&url).unwrap_or_else(|| "unknown host".to_string());
        match triage_download_uri(&url) {
            DownloadTriage::Reject(reason) => {
                let mut effects = vec![DlEffect::Log(format!(
                    "download rejected ({reason}): {}",
                    redact_url(&url)
                ))];
                if !url.trim().is_empty() {
                    let id = self.backend.add_failed(&url, None, reason);
                    // Born-Failed and already noticed
                    // (Blocked) — mark seen, as in the
                    // capture reject path.
                    if let Some(id) = id {
                        self.seen_ids.insert(id);
                    }
                    let name = id
                        .and_then(|id| self.backend.name_of(id))
                        .unwrap_or_else(|| suggested_or_host("", &url));
                    self.set_notice(NoticeKind::Blocked, name, Some(reason.to_string()));
                    effects.push(DlEffect::PushChrome);
                    effects.push(DlEffect::PushPage);
                }
                effects
            }
            DownloadTriage::Accept => {
                match self.backend.add(
                    &url,
                    None,
                    Vec::new(),
                    self.settings.default_connections,
                    None,
                ) {
                    Some(id) => {
                        let name = self.backend.name_of(id).unwrap_or_else(|| host.clone());
                        self.set_notice(NoticeKind::Started, name, None);
                        vec![
                            DlEffect::Log(format!("download task created: {host} (0 cookies)")),
                            DlEffect::PushChrome,
                            DlEffect::PushPage,
                        ]
                    }
                    None => {
                        self.set_notice(
                            NoticeKind::Failed,
                            host.clone(),
                            Some("Pico couldn't start this download".to_string()),
                        );
                        vec![
                            DlEffect::LogError(format!(
                                "download creation FAILED (manager refused): {host}"
                            )),
                            DlEffect::PushChrome,
                            DlEffect::PushPage,
                        ]
                    }
                }
            }
        }
    }
}

/// Settings as the manager actually applies them, so the
/// mirror (and the persisted copy) can never disagree with
/// the backend: default connections 0 means the core
/// default, counts clamp to their ranges, a 0 speed limit
/// is off.
fn normalize_settings(settings: DlSettings) -> DlSettings {
    DlSettings {
        default_connections: if settings.default_connections == 0 {
            crate::core::download::DEFAULT_CONNECTIONS
        } else {
            settings.default_connections.clamp(
                crate::core::download::MIN_CONNECTIONS,
                crate::core::download::MAX_CONNECTIONS,
            )
        },
        max_concurrent: settings.max_concurrent.clamp(1, 5),
        speed_limit_kbps: settings
            .speed_limit_kbps
            .filter(|k| *k > 0)
            .map(|k| k.min(1_000_000)),
    }
}

/// The post-mutation pushes: any state-changing verb
/// pushes both surfaces (the snapshot signature gate in
/// the app decides whether anything actually renders).
fn pushes() -> Vec<DlEffect> {
    vec![DlEffect::PushChrome, DlEffect::PushPage]
}

fn persist_then_pushes(settings: DlSettings) -> Vec<DlEffect> {
    vec![
        DlEffect::PersistDownloadsSettings(settings),
        DlEffect::PushChrome,
        DlEffect::PushPage,
    ]
}

fn fate_name(fate: &TabFate) -> &'static str {
    match fate {
        TabFate::None => "None",
        TabFate::RestoreTo(_) => "RestoreTo",
        TabFate::GoBack => "GoBack",
        TabFate::ConvertToStart => "ConvertToStart",
        TabFate::CloseTab => "CloseTab",
    }
}

/// The name a notice speaks when the manager's locked
/// name is unavailable: the suggested name when there is
/// one, else the URL's host.
fn suggested_or_host(suggested: &str, url: &str) -> String {
    if !suggested.is_empty() {
        return suggested.to_string();
    }
    url_host(url).unwrap_or_else(|| "unknown host".to_string())
}

/// The fate revalidation at execution time. The fate was
/// decided ONCE at capture; this only checks the plain
/// landing facts the app supplied:
///
/// - the tab is gone → no fate (a Log line);
/// - the tab's epoch moved → no fate (a Log line: the tab
///   committed a real page since capture and is the
///   user's tab now);
/// - a CloseTab fate on what is NOW the only tab →
///   ConvertToStart (a window never ends with zero tabs);
/// - otherwise the capture-time fate executes.
fn fate_step(capture: &Capture, facts: &LandingFacts) -> Vec<DlEffect> {
    if capture.fate == TabFate::None {
        return Vec::new();
    }
    if !facts.tab_alive {
        return vec![DlEffect::Log(format!(
            "download capture {}: tab gone; fate dropped",
            capture.token
        ))];
    }
    if facts.nav_epoch != capture.epoch {
        return vec![DlEffect::Log(format!(
            "download capture {}: tab moved on; fate dropped",
            capture.token
        ))];
    }
    let mut effects = Vec::new();
    let fate = match &capture.fate {
        TabFate::CloseTab if facts.only_tab => {
            effects.push(DlEffect::Log(format!(
                "download capture {}: tab is now the only tab; close converted to start",
                capture.token
            )));
            TabFate::ConvertToStart
        }
        fate => fate.clone(),
    };
    effects.push(DlEffect::ExecuteFate {
        tab: capture.tab,
        fate,
    });
    effects
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "https://dl2.example.com/soft/s/tool.rar?1794333393";
    const PAGE: &str = "https://example.com/download/tool/";
    const OLDER: &str = "https://example.com/";

    fn facts(
        live: &str,
        committed: Option<&str>,
        prev: Option<&str>,
        origin: CaptureOrigin,
        only_tab: bool,
        traversal: bool,
    ) -> CaptureFacts {
        CaptureFacts {
            live_url: live.to_string(),
            captured_url: FILE.to_string(),
            chain: vec![FILE.to_string()],
            committed_url: committed.map(std::string::ToString::to_string),
            prev_url: prev.map(std::string::ToString::to_string),
            origin,
            only_tab,
            traversal_pending: traversal,
            nav_epoch: 7,
        }
    }

    // The fate matrix — the download_tests.rs unwind
    // expectations, re-pointed at decide_tab_fate (the
    // mapping is 1:1: NavigateTo→RestoreTo, Back→GoBack,
    // StartPage→ConvertToStart).

    #[test]
    fn fate_restores_a_committed_real_page() {
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(PAGE),
                Some(OLDER),
                CaptureOrigin::User,
                false,
                false
            )),
            TabFate::RestoreTo(PAGE.to_string())
        );
        // Origin-independent: an adopted tab with a real
        // committed page restores it too.
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(PAGE),
                Some(OLDER),
                CaptureOrigin::Adopted,
                false,
                false
            )),
            TabFate::RestoreTo(PAGE.to_string())
        );
    }

    #[test]
    fn fate_none_when_the_tab_moved_on_or_a_traversal_is_pending() {
        assert_eq!(
            decide_tab_fate(&facts(
                PAGE,
                Some(PAGE),
                Some(OLDER),
                CaptureOrigin::User,
                false,
                false
            )),
            TabFate::None,
            "live != captured"
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(PAGE),
                Some(OLDER),
                CaptureOrigin::Adopted,
                false,
                true
            )),
            TabFate::None,
            "traversal pending dominates origin"
        );
    }

    #[test]
    fn fate_goes_back_when_the_file_itself_committed_over_a_page() {
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                Some(PAGE),
                CaptureOrigin::User,
                false,
                false
            )),
            TabFate::GoBack
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                Some(PAGE),
                CaptureOrigin::Adopted,
                false,
                false
            )),
            TabFate::GoBack
        );
    }

    #[test]
    fn fate_closes_an_adopted_download_only_tab() {
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                None,
                None,
                CaptureOrigin::Adopted,
                false,
                false
            )),
            TabFate::CloseTab
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                None,
                CaptureOrigin::Adopted,
                false,
                false
            )),
            TabFate::CloseTab
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                Some(FILE),
                CaptureOrigin::Adopted,
                false,
                false
            )),
            TabFate::CloseTab,
            "prev == file would loop a Back, so it closes"
        );
    }

    #[test]
    fn fate_closes_an_adopted_tab_through_a_redirect_chain() {
        const HOP: &str = "https://dl2.example.com/get/tool.rar";
        let mut f = facts(HOP, None, None, CaptureOrigin::Adopted, false, false);
        f.chain = vec![HOP.to_string(), FILE.to_string()];
        assert_eq!(decide_tab_fate(&f), TabFate::CloseTab);
        // A live URL outside the chain still refuses, chain
        // or no chain: a genuine navigation is not this
        // capture's tab to close.
        let mut moved = facts(PAGE, None, None, CaptureOrigin::Adopted, false, false);
        moved.chain = vec![HOP.to_string(), FILE.to_string()];
        assert_eq!(decide_tab_fate(&moved), TabFate::None);
    }

    #[test]
    fn fate_converts_when_closing_is_not_allowed() {
        // The only tab never closes.
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                None,
                None,
                CaptureOrigin::Adopted,
                true,
                false
            )),
            TabFate::ConvertToStart
        );
        // A user's own tab never closes this way.
        assert_eq!(
            decide_tab_fate(&facts(FILE, None, None, CaptureOrigin::User, false, false)),
            TabFate::ConvertToStart
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                None,
                CaptureOrigin::User,
                false,
                false
            )),
            TabFate::ConvertToStart
        );
        assert_eq!(
            decide_tab_fate(&facts(
                FILE,
                Some(FILE),
                Some(FILE),
                CaptureOrigin::User,
                false,
                false
            )),
            TabFate::ConvertToStart
        );
    }

    #[test]
    fn snapshot_serializes_with_the_frozen_field_names() {
        // Worker 3's JS reads exactly these keys.
        let view = DlTaskView {
            id: 7,
            name: "tool.rar".to_string(),
            host: "dl2.example.com".to_string(),
            status: TaskStatus::Complete,
            total: Some(100),
            downloaded: 100,
            percent: Some(100.0),
            size_text: "100 B".to_string(),
            detail_text: "100 B".to_string(),
            connections: 8,
            error: None,
            url: FILE.to_string(),
            added_ms: 1,
            sha256: None,
            hint: None,
            retry_text: None,
            retry_pending: false,
            refreshing: false,
            speed_bps: None,
            eta_secs: None,
            foreign: false,
        };
        let snap = DlSnapshot {
            version: 3,
            tasks: vec![view],
            active_count: 0,
            failed_unseen: 2,
            settings: DlSettings {
                default_connections: 8,
                max_concurrent: 3,
                speed_limit_kbps: None,
            },
            notice: Some(Notice {
                seq: 1,
                kind: NoticeKind::Finished,
                name: "tool.rar".to_string(),
                reason: Some("100 B".to_string()),
                open: true,
            }),
            card: DlCardView::empty(),
        };
        let json = serde_json::to_value(&snap).expect("serialize");
        assert_eq!(json["version"], 3);
        assert_eq!(json["active_count"], 0);
        assert_eq!(json["failed_unseen"], 2);
        assert_eq!(json["settings"]["default_connections"], 8);
        assert_eq!(json["settings"]["max_concurrent"], 3);
        assert_eq!(
            json["settings"]["speed_limit_kbps"],
            serde_json::Value::Null
        );
        assert_eq!(
            json["tasks"][0]["status"], "done",
            "status is the core label"
        );
        assert_eq!(json["tasks"][0]["size_text"], "100 B");
        assert_eq!(
            json["tasks"][0]["speed_bps"],
            serde_json::Value::Null,
            "the producer fields ride the snapshot under exactly these names"
        );
        assert_eq!(json["tasks"][0]["eta_secs"], serde_json::Value::Null);
        assert_eq!(json["notice"]["kind"], "finished");
        assert_eq!(json["notice"]["seq"], 1);
        assert_eq!(json["notice"]["open"], true);
        // The card rides the snapshot under exactly
        // these snake_case names — pinned here for the
        // empty case (the literal above carries the empty
        // card).
        assert_eq!(json["card"]["state"], "empty");
        assert_eq!(json["card"]["count"], 0);
        assert_eq!(json["card"]["speed_bps"], serde_json::Value::Null);
        assert_eq!(json["card"]["paused"], 0);
        assert_eq!(json["card"]["queued"], 0);
        assert_eq!(json["card"]["newest_name"], serde_json::Value::Null);
        assert_eq!(json["card"]["unseen"], false);
    }

    // -- card_view ---------------------------------------------

    fn card_task(
        name: &str,
        status: TaskStatus,
        added_ms: u64,
        speed_bps: Option<u64>,
    ) -> DlTaskView {
        DlTaskView {
            id: added_ms,
            name: name.to_string(),
            host: "dl2.example.com".to_string(),
            status,
            total: None,
            downloaded: 0,
            percent: None,
            size_text: String::new(),
            detail_text: String::new(),
            connections: 1,
            error: None,
            url: FILE.to_string(),
            added_ms,
            sha256: None,
            hint: None,
            retry_text: None,
            retry_pending: false,
            refreshing: false,
            speed_bps,
            eta_secs: None,
            foreign: false,
        }
    }

    struct FakeBackend {
        views: std::cell::RefCell<Vec<DlTaskView>>,
    }
    impl DlBackend for FakeBackend {
        fn add(
            &self,
            _u: &str,
            _s: Option<&str>,
            _c: Vec<CookiePair>,
            _n: u32,
            _r: Option<String>,
        ) -> Option<u64> {
            None
        }
        fn add_failed(&self, _u: &str, _s: Option<&str>, _r: &str) -> Option<u64> {
            None
        }
        fn pause(&self, _id: u64) {}
        fn resume(&self, _id: u64) {}
        fn cancel(&self, _id: u64) {}
        fn restart(&self, _id: u64) {}
        fn refresh_link(&self, _id: u64, _u: &str) {}
        fn remove(&self, _id: u64) {}
        fn delete_file(&self, _id: u64) {}
        fn clear_completed(&self) {}
        fn clear_all(&self) {}
        fn set_connections(&self, _id: u64, _n: u32) {}
        fn set_default_connections(&self, _n: u32) {}
        fn set_max_concurrent(&self, _n: u32) {}
        fn set_speed_limit(&self, _k: Option<u64>) {}
        fn views(&self) -> Vec<DlTaskView> {
            self.views.borrow().clone()
        }
        fn version(&self) -> u64 {
            0
        }
        fn active_count(&self) -> usize {
            0
        }
        fn failed_count(&self) -> usize {
            0
        }
        fn name_of(&self, _id: u64) -> Option<String> {
            None
        }
        fn completed_path(&self, _id: u64) -> Option<PathBuf> {
            None
        }
        fn downloads_dir(&self) -> PathBuf {
            PathBuf::from("/tmp")
        }
    }

    #[test]
    fn unseen_failed_prunes_when_task_deleted() {
        let settings = DlSettings {
            default_connections: 0,
            max_concurrent: 99,
            speed_limit_kbps: Some(0),
        };
        let backend = FakeBackend {
            views: std::cell::RefCell::new(vec![card_task(
                "a.bin",
                TaskStatus::Downloading,
                1,
                None,
            )]),
        };
        let mut coord = Coordinator::new(backend, settings);
        // Settings normalized to what the manager applies.
        assert_eq!(coord.settings().default_connections, 8);
        assert_eq!(coord.settings().max_concurrent, 5);
        assert_eq!(coord.settings().speed_limit_kbps, None);
        coord.backend.views.borrow_mut()[0].status = TaskStatus::Failed;
        coord.backend_changed();
        assert_eq!(coord.snapshot().failed_unseen, 1);
        // Deleted before the page visit: no stale unseen.
        coord.backend.views.borrow_mut().clear();
        coord.backend_changed();
        assert_eq!(coord.snapshot().failed_unseen, 0);
        assert_eq!(coord.snapshot().card.state, "empty");
    }

    #[test]
    fn landed_captures_are_bounded() {
        let backend = FakeBackend {
            views: std::cell::RefCell::new(Vec::new()),
        };
        let mut coord = Coordinator::new(
            backend,
            DlSettings {
                default_connections: 8,
                max_concurrent: 3,
                speed_limit_kbps: None,
            },
        );
        for _ in 0..140 {
            coord.capture_started(
                1,
                String::new(),
                String::new(),
                None,
                facts(
                    FILE,
                    Some(PAGE),
                    Some(OLDER),
                    CaptureOrigin::User,
                    false,
                    false,
                ),
            );
        }
        assert!(
            coord.captures.len() <= 129,
            "landed captures bounded: {}",
            coord.captures.len()
        );
    }

    #[test]
    fn card_empty_when_no_tasks() {
        let card = card_view(&[], 0);
        assert_eq!(card, DlCardView::empty());
        assert_eq!(card.state, "empty");
        assert_eq!(card.count, 0);
        assert_eq!(card.speed_bps, None);
    }

    #[test]
    fn card_active_sums_speeds_and_counts_downloading() {
        let tasks = vec![
            card_task("a.bin", TaskStatus::Downloading, 10, Some(100)),
            card_task("b.bin", TaskStatus::Downloading, 20, None),
            card_task("c.bin", TaskStatus::Downloading, 30, Some(250)),
            card_task("d.bin", TaskStatus::Paused, 40, Some(999)),
        ];
        let card = card_view(&tasks, 0);
        assert_eq!(card.state, "active");
        assert_eq!(card.count, 3);
        assert_eq!(
            card.speed_bps,
            Some(350),
            "None counts as 0; non-downloading speeds never join the sum"
        );
        assert_eq!(card.paused, 1, "paused stays truthful in active");
        assert_eq!(card.queued, 0);
        assert_eq!(card.newest_name, None);
        assert!(!card.unseen);
    }

    #[test]
    fn card_waiting_counts_paused_plus_queued() {
        let tasks = vec![
            card_task("a.bin", TaskStatus::Paused, 10, None),
            card_task("b.bin", TaskStatus::Queued, 20, None),
            card_task("c.bin", TaskStatus::Queued, 30, None),
        ];
        let card = card_view(&tasks, 0);
        assert_eq!(card.state, "waiting");
        assert_eq!(card.count, 3);
        assert_eq!(card.paused, 1);
        assert_eq!(card.queued, 2);
        assert_eq!(card.speed_bps, None);
        assert_eq!(card.newest_name, None);
    }

    #[test]
    fn card_finished_names_newest_complete_by_added_ms_not_vec_order() {
        // The newest Complete sits FIRST in the vec: the
        // pick must follow added_ms, not position.
        let tasks = vec![
            card_task("newest.zip", TaskStatus::Complete, 900, None),
            card_task("older.zip", TaskStatus::Complete, 100, None),
            card_task("middle.zip", TaskStatus::Complete, 500, None),
        ];
        let card = card_view(&tasks, 0);
        assert_eq!(card.state, "finished");
        assert_eq!(card.count, 3);
        assert_eq!(card.newest_name.as_deref(), Some("newest.zip"));
        assert_eq!(card.speed_bps, None);
        assert!(!card.unseen);
    }

    #[test]
    fn card_failed_unseen_beats_active() {
        let tasks = vec![
            card_task("run.bin", TaskStatus::Downloading, 10, Some(500)),
            card_task("old-fail.bin", TaskStatus::Failed, 20, None),
            card_task("new-fail.bin", TaskStatus::Failed, 30, None),
        ];
        let card = card_view(&tasks, 2);
        assert_eq!(card.state, "failed");
        assert_eq!(card.count, 2, "count is the unseen count itself");
        assert!(card.unseen);
        assert_eq!(card.newest_name.as_deref(), Some("new-fail.bin"));
        assert_eq!(card.speed_bps, None, "speed rides only the active state");
    }

    #[test]
    fn card_active_beats_waiting_and_waiting_beats_finished() {
        let active = vec![
            card_task("done.zip", TaskStatus::Complete, 10, None),
            card_task("wait.bin", TaskStatus::Paused, 20, None),
            card_task("run.bin", TaskStatus::Downloading, 30, Some(1)),
        ];
        assert_eq!(card_view(&active, 0).state, "active");
        let waiting = vec![
            card_task("done.zip", TaskStatus::Complete, 10, None),
            card_task("wait.bin", TaskStatus::Queued, 20, None),
        ];
        let card = card_view(&waiting, 0);
        assert_eq!(card.state, "waiting");
        assert_eq!(card.count, 1);
    }

    #[test]
    fn card_seen_failed_is_the_fallback() {
        // Only seen-failed tasks remain (failed_unseen == 0):
        // still "failed", but unseen is false and the count
        // is the total Failed.
        let tasks = vec![
            card_task("first.bin", TaskStatus::Failed, 10, None),
            card_task("second.bin", TaskStatus::Failed, 20, None),
        ];
        let card = card_view(&tasks, 0);
        assert_eq!(card.state, "failed");
        assert_eq!(card.count, 2);
        assert!(!card.unseen);
        assert_eq!(card.newest_name.as_deref(), Some("second.bin"));
        // A Complete alongside a seen failure still reads
        // finished — the fallback is only for when nothing
        // else remains.
        let mixed = vec![
            card_task("fail.bin", TaskStatus::Failed, 10, None),
            card_task("done.zip", TaskStatus::Complete, 20, None),
        ];
        assert_eq!(card_view(&mixed, 0).state, "finished");
    }
}
