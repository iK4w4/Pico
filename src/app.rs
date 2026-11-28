//! Pico v26 GUI shell.
//!
//! One borderless tao window. The browser chrome (merged brand/tab
//! row, address bar, feather) is an HTML/CSS/JS page in a child
//! WebView docked at the top; every tab is its own child WebView
//! below it, created once and shown/hidden on tab switches (never
//! recreated). The content rect starts 12 DIP above the chrome's
//! bottom edge, underneath the chrome's transparent feather strip
//! (core::layout) — the header visually melts into the page.
//!
//! - **Shell resilience : ** v13 shipped a chrome that
//!   could fail *silently* — its deny-all navigation handler also
//!   cancelled the chrome document's own initial load, leaving a
//!   black, empty WebView on screen with no error anywhere. v14's
//!   rules: every surface has an explicit background color; the
//!   chrome navigation handler allows exactly the chrome document;
//!   the chrome's `ready` handshake is recorded, and a watchdog
//!   recreates the chrome once if the handshake never arrives, then
//!   escalates to a native dialog; the window stays hidden until the
//!   shell and first tab exist. The chrome can fail loudly, never
//!   silently.
//! - **v16 transparency exception : ** the *chrome*
//!   WebView's controller background is transparent — the one
//!   deliberate exception to the v14 explicit-background rule, made
//!   so the feather can blend the header into the page. It is safe
//!   because the tao window behind the chrome always carries the
//!   themed background color: a chrome document that fails to paint
//!   shows the theme color through the transparency, never the
//!   platform's unpainted black — and every other v14 mitigation
//!   (handshake, watchdog, warn strip, hidden-until-ready) is
//!   unchanged. Content WebViews keep their explicit themed
//!   backgrounds.
//!
//! State ownership:
//! - **Rust owns all UI state.** The chrome page is a renderer: it
//!   sends typed commands (`pico_core::core::ipc`) and draws the full
//!   snapshots Rust pushes back. Pushes are signature-gated, so an
//!   unchanged state costs zero IPC.
//! - Chrome commands carry `(boot, req)` and are deduped — a
//!   double-fired click can never act twice.
//! - Per-tab session history is the unit-tested
//!   `pico_core::core::history::TabHistory` state machine, reconciled
//!   from native page-load commits *and* the injected navigation
//!   observer (SPA pushState/replaceState/popstate).
//! - **Start-page actions : ** every start-page gesture
//!   (recent file, file picker, service card, social chip) is
//!   decided by the single pure dispatch in `core::action` and
//!   executed in `App::on_start_action`, which logs each decision.
//!   Clicks travel by `window.ipc` (the transport chrome commands
//!   already prove), with the legacy `pico://…` anchor navigation
//!   kept only as a fallback that lands in the same dispatch. The
//!   v16 chain — anchor navigations to an unregistered scheme,
//!   decided by string matching split across two handlers — died
//!   silently on the user's machine; see AUDIT.md V17-1/V17-2.
//! - **Media environment : ** the content
//!   user agent and browser arguments are pinned in `core::media`,
//!   set on *every* builder (all WebViews share one user-data
//!   folder, and environments over one folder must agree on
//!   options); startup logs the runtime version, the effective UA
//!   and its form, and the profile folder; a passive
//!   `WebResourceResponseReceived` probe classifies media-stream
//!   responses (host + status only) in pico.log. v22 composes the
//!   UA in the standard desktop **Chrome** form: the v18–v21
//!   Edge-token form is one of the signals Google's sign-in uses
//!   to refuse embedded contexts ("browser or app may not be
//!   secure"); see
//! - **Video & login : ** anonymous YouTube
//!   playback is refused server-side on the user's egress — his
//!   own pico.log shows googlevideo answering 403
//!   `server-refusal` on main formats while other streams serve
//!   200. That is YouTube's trust decision and Pico does not
//!   circumvent it. What Pico controls is the stated fallback —
//!   sign-in must work and persist: content new-window requests
//!   are routed by the pure `core::addr::route_new_window`
//!   (allowlisted http/https → a new tab, everything else denied
//!   and logged, one pico.log line per decision); the profile is
//!   the pinned persistent folder, witnessed at startup by the
//!   `profile: persistent, cookies db present=<bool>` line.
//! - **Root lifecycle : ** a tab that opens a local folder
//!   *holds* one reference on its server root; the root (and its
//!   file watcher) is released when the last holding tab leaves or
//!   closes. Tabs that merely navigate to a served URL borrow the
//!   root for reload scoping without holding a reference.
//! - **Per-tab failure : ** a content WebView that fails to
//!   create marks only its own tab failed (the reason rides the
//!   snapshot; Reload retries creation). Only chrome/WebView2-at-
//!   boot failures are fatal.
//! - Background work (localhost detector, file watcher, Shield
//!   compile) reaches the UI thread only through `EventLoopProxy`
//!   user events.
//! - Diagnostics go to `<data dir>\pico.log` (0.41.0: the data dir is
//!   `%LOCALAPPDATA%\Pico` — nothing is written beside the exe); URLs are logged
//!   through `redact_url` — queries/fragments never land
//!   in the log.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};
use serde::Serialize;
use tao::dpi::LogicalSize as TaoLogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Window, WindowBuilder};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::http::{Request, Response};
use wry::{DragDropEvent, NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder, RGBA};

mod attach;
mod dlevents;
mod visglue;

use self::attach::*;

use pico_core::core::action::{
    dispatch as dispatch_action, kind_label, looks_like_action, ActionSource, Decision, Requester,
};
use pico_core::core::addr::{
    is_allowed_navigation_url, normalize_pico_url, parse_input, route_new_window, submit_route,
    web_origin, NewWindowRoute, SubmitRoute, Target,
};
use pico_core::core::assets;
use pico_core::core::detect::{signature, Listener, ScanOutcome, Service, TitleCache};
use pico_core::core::dlcmd::DOWNLOADS_URL;
use pico_core::core::dlcoord::{Coordinator, DlSettings};
use pico_core::core::fileopen::{resolve_open_target, OpenResolveError};
use pico_core::core::history::TabHistory;
use pico_core::core::icons::{self, IconCache};
use pico_core::core::ipc::{
    looks_like_lite_chosen, looks_like_lite_unchosen, looks_like_paint_ack,
    looks_like_shield_prune, looks_like_shield_pruned, parse_command, parse_lite_chosen,
    parse_lite_unchosen, parse_nav_note, parse_paint_ack, parse_shield_prune, parse_shield_pruned,
    url_has_userinfo, userinfo_adoption_allowed, userinfo_nav_allowed, Command, Dedupe, Envelope,
    NavNote, PruneItem, SocialSite, NAV_OBSERVER_SCRIPT,
};
use pico_core::core::layout;
use pico_core::core::lite::LiteRuntime;
use pico_core::core::media::MediaProbeBudget;
use pico_core::core::navcmd;
use pico_core::core::navstore::{self, NavStore};
use pico_core::core::redact::redact_url;
use pico_core::core::server::FileServer;
use pico_core::core::shield::ShieldRuntime;
use pico_core::core::state::{self as pstore, LoadOutcome, PersistState, WindowRect};
use pico_core::core::tabcmd;
use pico_core::core::urlstate::{HistEffect, UrlEvent, UrlState};
use pico_core::core::visibility::{self, PaintState, TabViewFact, VisStep};

use crate::log;

/// How long the chrome gets to deliver its `ready` handshake before
/// the watchdog steps in. Generous against a cold
/// WebView2 start on a slow disk; short enough that a dead shell is
/// surfaced while the user is still looking at the window.
const CHROME_WATCHDOG_DELAY: Duration = Duration::from_millis(2500);

/// The nav-save coalescing window (revamp 03, R4): nav
/// mutations mark the store dirty and the write lands
/// at most once per second, flushed early at tab/app
/// close. A crash inside the window loses at most this
/// much history — the bounded batching cost.
const NAV_SAVE_COALESCE_MS: u64 = 1000;

/// Theme surface colors as RGBA, matching `--bg` in
/// assets/style.css. Every content WebView and the window itself get
/// one of these as an explicit background, so a surface
/// that has not painted yet — or failed to — shows the theme color,
/// never unpainted black. The chrome WebView is the single exception
/// (v16): its controller background is transparent and the window's
/// themed color is what shows through it.
fn theme_bg_rgba(palette_id: &str, mode: &str) -> RGBA {
    // the surface of the ACTIVE
    // palette + mode, read from the one derivation in
    // core::themes — the same value the pages' --surface
    // carries, so the feather melt and any unpainted pixel are
    // seamless with the material in all sixteen themes. (Through
    // v26 this was a hard-coded violet pair.)
    pico_core::core::themes::surface_rgba(palette_id, mode == "dark")
}
/// Hard cap on simultaneous tabs: a page abusing `window.open` must
/// not be able to exhaust memory with WebView instances.
const MAX_TABS: usize = 30;
/// Hard cap on simultaneously watched roots (live reload).
const MAX_WATCHED_ROOTS: usize = 32;
const START_URL: &str = "pico://start";
const CHROME_URL: &str = "pico://chrome";
/// The display version (0.30) lives in core, pinned against
/// the Cargo version by a core unit test; the shell only ever
/// shows this form (badge, banner, snapshot).
const DISPLAY_VERSION: &str = pico_core::core::DISPLAY_VERSION;

/// a persistent state-save failure (a full
/// or read-only data dir) used to log one error line per save
/// — and saves ride title-bearing NavNotes, so a long YouTube
/// session could grow pico.log by thousands of identical
/// lines. The failure itself is already user-visible (state
/// simply does not persist); the log now says so ONCE per
/// session and stays quiet after.
static SAVE_FAIL_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn log_save_failure(e: &std::io::Error) {
    if !SAVE_FAIL_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::error(&format!(
            "state save failed: {e} (further failures this session are not logged)"
        ));
    }
}

/// ROUND 3 ST-2/ST-4: the ONE merged+locked state save.
/// Holds the state SaveLock (the nav store's discipline:
/// `SaveLock::acquire_named` on the state file's directory,
/// name `state.lock`) across the whole load → merge → write
/// sequence, so two Pico processes cannot interleave a
/// re-read with another's write and rewind each other.
/// When the lock comes back unheld the save proceeds
/// anyway, exactly as nav's does. Loads the current disk
/// state, merges `ours` against it with `baseline` as the
/// merge baseline, writes the merged value, and returns
/// it (the caller adopts it as its new in-memory state /
/// baseline, or — at startup, before any App exists —
/// simply keeps it as its snapshot).
fn save_state_snapshot_merged(
    path: &Path,
    baseline: &PersistState,
    ours: &PersistState,
) -> PersistState {
    let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let _lock = pico_core::core::download::SaveLock::acquire_named(&dir, "state.lock");
    let merged = match pstore::load_from_checked(path) {
        LoadOutcome::Loaded(disk) => pstore::merge_state_for_save(baseline, &disk, ours),
        _ => ours.clone(),
    };
    if let Err(e) = pstore::save_to(path, &merged) {
        log_save_failure(&e);
    }
    merged
}

/// ROUND 3 SH-2: the Shield acquire thread's wake slot.
/// A generation counter under a Mutex + a Condvar:
/// `toggle_shield` bumps the generation and notifies, so
/// a thread parked in `wait_change` (waiting for the
/// toggle to come ON, or sleeping out a retry backoff)
/// wakes immediately and re-reads the toggle instead of
/// sleeping blind. No state lives here beyond the
/// generation — the toggle itself stays the Shield
/// runtime's `on` atomic, read fresh after every wake.
struct ShieldWake {
    gen: Mutex<u64>,
    cv: std::sync::Condvar,
}

impl ShieldWake {
    fn new() -> Self {
        ShieldWake {
            gen: Mutex::new(0),
            cv: std::sync::Condvar::new(),
        }
    }
    // `generation`/`wait_change` are live in the publish
    // tree's acquire thread; the dev tree installs its
    // embedded lists synchronously and never parks on this
    // Condvar, so there they are carried for the shared
    // shape only.
    #[allow(dead_code)]
    fn generation(&self) -> u64 {
        *self.gen.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn signal(&self) {
        {
            let mut g = self.gen.lock().unwrap_or_else(|p| p.into_inner());
            *g += 1;
        }
        self.cv.notify_all();
    }
    /// Park until the generation differs from `seen` or
    /// `timeout` elapses (`None` = park indefinitely).
    /// Returns the generation observed on waking.
    #[allow(dead_code)]
    fn wait_change(&self, seen: u64, timeout: Option<Duration>) -> u64 {
        let guard = self.gen.lock().unwrap_or_else(|p| p.into_inner());
        if *guard != seen {
            return *guard;
        }
        match timeout {
            None => {
                let guard = self.cv.wait(guard).unwrap_or_else(|p| p.into_inner());
                *guard
            }
            Some(d) => {
                let (guard, _) = self
                    .cv
                    .wait_timeout(guard, d)
                    .unwrap_or_else(|p| p.into_inner());
                *guard
            }
        }
    }
}

/// The nav store's save-failure log (0.41.0): the same
/// once-per-session discipline as the state writer's.
static NAV_SAVE_FAIL_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn log_nav_save_failure(e: &std::io::Error) {
    if !NAV_SAVE_FAIL_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::error(&format!(
            "nav save failed: {e} (further failures this session are not logged)"
        ));
    }
}

/// The favicon store's refusal/failure log (0.41.2): the
/// same once-per-session discipline as the save writers'
/// — a site with an oversized or non-PNG icon must not
/// fill the log, and the degradation (letter tile) is
/// already user-visible.
static FAVICON_STORE_FAIL_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn log_favicon_store_failure(verdict: icons::StoreVerdict) {
    if !FAVICON_STORE_FAIL_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::error(&format!(
            "favicon store refused an icon ({verdict:?}); letter tile remains \
             (further refusals this session are not logged)"
        ));
    }
}

/// Wall-clock milliseconds since the Unix epoch: the
/// timestamp source for the bookmarks/history store — the
/// shared core helper under a local name, so every call
/// site reads unchanged. (`stats_now_ms` is a monotonic
/// process clock — right for durations, wrong for
/// persisted visit times.)
use pico_core::core::now_ms as wall_now_ms;

// ---------------------------------------------------------------------------
// Embedded pages (pico:// protocol)
// ---------------------------------------------------------------------------

/// State shared with the protocol handlers (start page initial render).
#[derive(Default)]
struct SharedData {
    services: Vec<Service>,
    /// Listeners that were seen but did not qualify as dev servers
    /// : rendered as one aggregate line, never as cards.
    other_listeners: usize,
    recents: Vec<String>,
    /// v24: the start page's Recents section starts collapsed.
    recents_hidden: bool,
    theme: String,
    /// v27: the active palette id, mirrored for start renders.
    palette: String,
    /// 0.30: the savings band's figures, mirrored for start
    /// renders (live updates ride `__picoSetStats`).
    stats: pico_core::core::stats::StatsView,
    /// 0.33: the Downloads page's init JSON (the one page-data
    /// shape from the 0.33 contract), mirrored for downloads
    /// renders. `render_downloads` assembles the page from
    /// this string; `push_downloads_page` refreshes it
    /// whenever it rebuilds the JSON, so a fresh page load
    /// renders current data. 0.35.1: this JSON carries NO
    /// theme — an internal page has exactly two theme
    /// inputs, the INIT bake `render_downloads` merges in
    /// at serve time and the live `__picoTheme` push.
    downloads_init: String,
    /// 0.35.1: the start page's Downloads card model (the
    /// coordinator snapshot's `card`, [`DlCardView`]),
    /// mirrored whenever the app pushes state, so
    /// `render_start`'s INIT JSON carries the live card.
    /// Live updates ride `__picoSetDownloadsCard` pushes
    /// from `push_state`.
    downloads_card: pico_core::core::dlcoord::DlCardView,
    /// 0.41.0: the start page's Bookmarks section data,
    /// mirrored for start renders (live updates ride
    /// `__picoSetBookmarks`).
    nav_bookmarks: Vec<navstore::Bookmark>,
    /// 0.41.0: the start page's Recent section data (the
    /// newest few history entries), mirrored for start
    /// renders (live updates ride `__picoSetRecentHistory`).
    nav_recent: Vec<navstore::HistoryEntry>,
    /// 0.41.0: the History page's init JSON (`{entries}`),
    /// mirrored for history renders; `push_history_page`
    /// refreshes it whenever it rebuilds the JSON, like
    /// `downloads_init`. Carries NO theme —
    /// `render_history` bakes it in at serve time.
    history_init: String,
    /// Whether `history_init` holds a built payload yet
    /// (research 07 §5.5: the full history JSON is built
    /// lazily — at startup it is an empty placeholder and
    /// the first history serve / push builds the real one).
    history_init_ready: bool,
    /// The full history entries, mirrored as plain data
    /// (a clone, no JSON) so `render_history` can build the
    /// init payload on first serve without the app.
    nav_history: Vec<navstore::HistoryEntry>,
    /// 0.41.2: the favicon cache's positive entries (host
    /// key → `data:` URI), mirrored for serve-time
    /// renders (`render_start` reads it the way it reads
    /// `nav_bookmarks`); the app refreshes it whenever it
    /// rebuilds the nav payloads.
    icon_uris: std::collections::HashMap<String, String>,
}
type Shared = Arc<Mutex<SharedData>>;

/// Page assembly lives in the core library so the exact
/// bytes served here are covered by asset-integrity tests.
fn render_chrome() -> String {
    assets::assemble_chrome_html()
}

fn render_start(shared: &Shared) -> String {
    let data = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let init = serde_json::json!({
        "services": data.services,
        "otherListeners": data.other_listeners,
        "recents": data.recents,
        "recentsHidden": data.recents_hidden,
        "theme": data.theme,
        "palette": data.palette,
        "stats": data.stats,
        "downloads": data.downloads_card.clone(),
        "bookmarks": bookmarks_json(&data.nav_bookmarks, &data.icon_uris),
        "recentHistory": history_entries_json(&data.nav_recent, &data.icon_uris),
    });
    let init_json = serde_json::to_string(&init).unwrap_or_else(|_| "null".to_string());
    assets::assemble_start_html(&init_json)
}

/// The Downloads page's initial render (0.33): mirrors
/// `render_start` — the shared init JSON (already the one
/// page-data shape) is assembled into the page document.
/// 0.35.1: the CURRENT theme/palette are merged into the
/// INIT here, at assembly time, from the shared mirror
/// (`sync_shared` keeps them current) — exactly like
/// `render_start` bakes them. This serve-time bake and
/// the live `__picoTheme` push are the ONLY two theme
/// inputs an internal page has; the stored init JSON and
/// every data push carry no theme at all. A stored init
/// that fails to parse is served raw (never a panic).
/// One entry's favicon field (0.41.2): the cached
/// icon's `data:` URI for the entry URL's host, or
/// JSON null — the pages render the letter tile for
/// null (and for a missing field: the strict-parser
/// discipline is that an absent icon degrades, never
/// breaks the row). `icons` is a host-key → URI map
/// (`IconCache::uri_map` / the shared mirror of it).
fn icon_json(icons: &std::collections::HashMap<String, String>, url: &str) -> serde_json::Value {
    match icons::icon_host_key(url).and_then(|key| icons.get(&key)) {
        Some(uri) => serde_json::Value::String(uri.clone()),
        None => serde_json::Value::Null,
    }
}

/// One history entry as the internal pages consume it
/// (0.41.0): the store's snake_case fields under the
/// pages' camelCase names (`lastVisited`). 0.41.2: the
/// `icon` field rides along (see [`icon_json`]).
fn history_entry_json(
    e: &navstore::HistoryEntry,
    icons: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    serde_json::json!({
        "url": e.url,
        "title": e.title,
        "lastVisited": e.last_visited,
        "visits": e.visits,
        "icon": icon_json(icons, &e.url),
    })
}

fn history_entries_json(
    entries: &[navstore::HistoryEntry],
    icons: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    serde_json::Value::Array(
        entries
            .iter()
            .map(|e| history_entry_json(e, icons))
            .collect(),
    )
}

/// The History page's payload, version 2 (Lane D, F2):
/// `{v:2, entries:[…], icons:{hostKey: dataUri, …}}`.
/// Each entry carries `iconHost` (its icon host key, or
/// null) instead of the icon's data URI inline — the old
/// v1 shape duplicated the same URI into every entry for
/// a host, so a full history payload carried the same
/// favicon hundreds of times. The side map carries each
/// host's URI exactly once; the page resolves
/// `icons[entry.iconHost]` at render. Only hosts that
/// actually have a cached icon appear in the map.
fn history_payload_json(
    entries: &[navstore::HistoryEntry],
    icons: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    let mut side: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(entries.len());
    for e in entries {
        let key = icons::icon_host_key(&e.url);
        if let Some(k) = &key {
            if let Some(uri) = icons.get(k) {
                side.entry(k.clone())
                    .or_insert_with(|| serde_json::Value::String(uri.clone()));
            }
        }
        out.push(serde_json::json!({
            "url": e.url,
            "title": e.title,
            "lastVisited": e.last_visited,
            "visits": e.visits,
            "iconHost": key,
        }));
    }
    serde_json::json!({
        "v": 2,
        "entries": out,
        "icons": serde_json::Value::Object(side),
    })
}

fn bookmarks_json(
    bookmarks: &[navstore::Bookmark],
    icons: &std::collections::HashMap<String, String>,
) -> serde_json::Value {
    serde_json::Value::Array(
        bookmarks
            .iter()
            .map(|b| {
                serde_json::json!({
                    "url": b.url,
                    "title": b.title,
                    "addedAt": b.added_at,
                    "icon": icon_json(icons, &b.url),
                })
            })
            .collect(),
    )
}

/// The History page's initial render (0.41.0): mirrors
/// `render_downloads` exactly — the shared init JSON is
/// assembled into the page document, with the CURRENT
/// theme/palette merged in at assembly time from the
/// shared mirror (the page's two theme inputs are this
/// bake and the live `__picoTheme` push, nothing else).
fn render_history(shared: &Shared) -> String {
    let data = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Deferred history payload (research 07 §5.5): until the
    // first real build, serve from the plain-data mirror —
    // this serve IS the history surface opening, so the
    // build cost lands here, never at startup.
    let stored_init;
    let stored_ref = if data.history_init_ready {
        &data.history_init
    } else {
        stored_init = history_payload_json(&data.nav_history, &data.icon_uris).to_string();
        &stored_init
    };
    let init_json = match serde_json::from_str::<serde_json::Value>(stored_ref) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "theme".to_string(),
                    serde_json::Value::String(data.theme.clone()),
                );
                obj.insert(
                    "palette".to_string(),
                    serde_json::Value::String(data.palette.clone()),
                );
            }
            serde_json::to_string(&v).unwrap_or_else(|_| stored_ref.clone())
        }
        Err(_) => stored_ref.clone(),
    };
    assets::assemble_history_html(&init_json)
}

fn render_downloads(shared: &Shared) -> String {
    let data = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let init_json = match serde_json::from_str::<serde_json::Value>(&data.downloads_init) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "theme".to_string(),
                    serde_json::Value::String(data.theme.clone()),
                );
                obj.insert(
                    "palette".to_string(),
                    serde_json::Value::String(data.palette.clone()),
                );
            }
            serde_json::to_string(&v).unwrap_or_else(|_| data.downloads_init.clone())
        }
        Err(_) => data.downloads_init.clone(),
    };
    assets::assemble_downloads_html(&init_json)
}

/// Handler for the `pico://` custom protocol, registered on every
/// webview. Serves only four documents: the chrome, the start
/// page, (0.33) the Downloads page and (0.41.0) the History page.
/// (it intentionally does not distinguish webviews — the
/// documents carry no secrets, and content navigation to them is
/// denied by the navigation handler.)
fn pico_protocol_handler(
    shared: Shared,
) -> impl Fn(wry::WebViewId<'_>, Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> + 'static {
    move |_id, request| {
        let uri = normalize_pico_url(&request.uri().to_string());
        let route = uri.split(['?', '#']).next().unwrap_or("");
        let route = route.strip_suffix('/').unwrap_or(route);
        let (status, body): (u16, String) = if route == CHROME_URL {
            (200, render_chrome())
        } else if route == START_URL {
            (200, render_start(&shared))
        } else if route == DOWNLOADS_URL {
            (200, render_downloads(&shared))
        } else if route == navcmd::HISTORY_URL {
            (200, render_history(&shared))
        } else {
            // Styled 404: a minimal themed document built like
            // the other internal pages (shared CSS + one empty
            // well), never bare text in the browser's defaults.
            (404, format!(
                "<!DOCTYPE html>\n<html lang=\"en\" data-theme=\"light\" data-palette=\"forest\">\n<head>\n<meta charset=\"utf-8\">\n<title>Not found</title>\n<style>\n{}\nbody {{ min-height: 100vh; }}\n.page {{ max-width: 880px; margin: 0 auto; padding: 32px 28px 44px; }}\n.empty {{ border-radius: var(--r-xl); padding: 24px; text-align: center; color: var(--faint); font-size: 13px; line-height: 1.55; box-shadow: var(--neu-inset); }}\n</style>\n</head>\n<body>\n<div class=\"page\"><div class=\"empty\">This internal page doesn't exist.</div></div>\n</body>\n</html>",
                assets::shared_css_full()
            ))
        };
        match Response::builder()
            .status(status)
            .header("Content-Type", "text/html; charset=utf-8")
            .body(Cow::Owned(body.into_bytes()))
        {
            Ok(resp) => resp,
            Err(_) => Response::new(Cow::Borrowed(b"Pico: internal protocol error".as_slice())),
        }
    }
}

// (The `pico://` ⇄ `https://pico.` fold lives in
// `pico_core::core::addr::normalize_pico_url` — it now
// folds only Pico's own internal hosts, so real `pico.*` websites
// stay browsable.)
fn is_action_url(u: &str) -> bool {
    // 0.30: delegate to the core classifier. The hand-kept
    // prefix list here had silently fallen behind the
    // dispatch: it never learned the v24 recents-management
    // families (or 0.30's stats-reset), so those gestures'
    // legacy anchor transport dead-ended in the navigation
    // handler instead of reaching the one dispatch. The core
    // classifier is the same one the new-window router uses;
    // the URL here is already normalized, and the core
    // function normalizes idempotently.
    pico_core::core::action::is_action_url(u)
}

fn is_web_url(u: &str) -> bool {
    web_origin(u).is_some()
}

/// Is this URL the start page (0.41.0)? The action
/// dispatch's comparison, shared with the nav gate:
/// normalize, strip query/fragment, trim trailing
/// slashes, compare exactly against the start URL.
fn on_start_page(u: &str) -> bool {
    let n = normalize_pico_url(u);
    let base = n.split(['?', '#']).next().unwrap_or("");
    base.trim_end_matches('/') == START_URL
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Disable WebView2 profile features a local-development browser has
/// no business warehousing: password autosave and general autofill.
/// Reached through the raw WebView2 profile interface (wry exposes
/// the `ICoreWebView2`, but does not surface these two settings).
/// Failures are logged, never fatal: an older runtime may not know
/// the newer profile interface.
///
/// These are the ONLY two profile settings Pico touches (the
/// full inventory): nothing here — or anywhere
/// in the tree — restricts or clears cookies, storage, or cache,
/// which is what lets sign-ins persist across restarts.
#[cfg(windows)]
fn harden_webview_profile(view: &WebView, label: &str) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile6, ICoreWebView2_13};
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view
            .webview()
            .cast::<ICoreWebView2_13>()
            .map_err(|e| format!("cast to ICoreWebView2_13: {e}"))?;
        // SAFETY: `Profile()` on the live core returns the
        // profile object for this view's environment; the call
        // is a documented getter with no preconditions beyond a
        // live core, which `view` guarantees.
        let profile = unsafe { core.Profile() }.map_err(|e| format!("Profile(): {e}"))?;
        let profile6 = profile
            .cast::<ICoreWebView2Profile6>()
            .map_err(|e| format!("cast to ICoreWebView2Profile6: {e}"))?;
        // SAFETY: both setters are documented profile methods
        // taking a plain boolean; the profile6 interface was
        // just obtained from the live core above.
        unsafe {
            profile6
                .SetIsPasswordAutosaveEnabled(false)
                .map_err(|e| format!("SetIsPasswordAutosaveEnabled: {e}"))?;
            profile6
                .SetIsGeneralAutofillEnabled(false)
                .map_err(|e| format!("SetIsGeneralAutofillEnabled: {e}"))?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => log::info(&format!(
            "webview profile hardened ({label}): password autosave + autofill disabled"
        )),
        Err(why) => log::info(&format!(
            "webview profile hardening unavailable for {label}: {why}"
        )),
    }
}

#[cfg(not(windows))]
fn harden_webview_profile(_view: &WebView, _label: &str) {}

/// Tell one view's controller that its parent window
/// moved (revamp 01 G5/R5): wry forwards WM_MOVE to
/// `NotifyParentWindowPositionChanged` only through a
/// subclass it attaches to NON-child WebViews — Pico
/// builds every view as a child, so no Pico controller
/// ever received it, and WebView2 dialogs/accessibility
/// tooling that position from the parent HWND acted on a
/// stale position after a window drag. The shell's tao
/// `Moved` arm calls this for the chrome and every tab
/// view. Best-effort: a failed call is a stale dialog
/// position, never a crash.
#[cfg(windows)]
fn notify_parent_position_changed(view: &WebView) {
    use wry::WebViewExtWindows;
    let controller = view.controller();
    // SAFETY: the controller is the live view's own; the
    // call is a documented notification with no arguments
    // and no preconditions beyond a live controller.
    let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
}

#[cfg(not(windows))]
fn notify_parent_position_changed(_view: &WebView) {}

/// Polish F2 (UX): the controller Stop() for one view —
/// WebView2's own load-stop, the same call the runtime's
/// stop button would make. Best-effort like every view call.
#[cfg(windows)]
fn stop_view_load(view: &WebView) {
    use wry::WebViewExtWindows;
    let controller = view.controller();
    // SAFETY: the controller is the live view's own; Stop is
    // a documented no-arg call on its core.
    let _ = unsafe { controller.CoreWebView2().and_then(|core| core.Stop()) };
}

#[cfg(not(windows))]
fn stop_view_load(view: &WebView) {
    let _ = view.evaluate_script("window.stop()");
}

/// Polish F1 (UX): was this page-initiated window request a
/// modified click? Poll the Ctrl / middle-button state the
/// same way the accelerator handler polls Ctrl — WebView2's
/// NewWindowRequested carries no modifier payload.
#[cfg(windows)]
fn new_window_background_requested() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MBUTTON};
    // SAFETY: GetKeyState is a plain state read.
    unsafe { GetKeyState(i32::from(VK_CONTROL)) < 0 || GetKeyState(i32::from(VK_MBUTTON)) < 0 }
}

#[cfg(not(windows))]
fn new_window_background_requested() -> bool {
    false
}

/// Set one view's WebView2 memory-usage target (revamp
/// 01 G7/R6): Microsoft's inactive-view policy — Low for
/// hidden content views, Normal restored before a view is
/// shown again. Wry already wraps the
/// `ICoreWebView2_19` setter. Best-effort by design (the
/// level is a hint; scripts keep running at Low) and
/// failures are swallowed: a view that stays at Normal
/// costs memory, never correctness. TrySuspend is
/// deliberately NOT used: Microsoft says to pick one
/// system, and suspension pauses scripts — a direct
/// threat to Pico's live-reload/dev-page use case
/// (revamp decision, user-decision item).
#[cfg(windows)]
fn set_view_memory_level(view: &WebView, low: bool) {
    use wry::{MemoryUsageLevel, WebViewExtWindows};
    let level = if low {
        MemoryUsageLevel::Low
    } else {
        MemoryUsageLevel::Normal
    };
    let _ = view.set_memory_usage_level(level);
}

#[cfg(not(windows))]
fn set_view_memory_level(_view: &WebView, _low: bool) {}

// ---------------------------------------------------------------------------
// Revamp2 presentation layer: HWND-only hiding, the container
// theme paint, and the raw controller visibility toggle.
//
// The research verdict (pico-revamp2/research/01, 02, 07):
// wry's `set_visible` couples `ShowWindow` on the container
// HWND with `controller.SetIsVisible` — and the second half
// is the poison for tab switches. `SetIsVisible(false)`
// stops the controller rendering and lets WebView2 purge
// caches, so the next show can present nothing for a beat;
// `ShowWindow` alone merely removes the HWND from DWM
// composition while the controller's surface stays alive.
// Tab visibility therefore runs on the HWND half only, and
// the controller half is touched at exactly three moments:
// set TRUE once at build (so a view composes its first
// frame while its HWND is still hidden), set FALSE by the
// delayed real hide for tabs that STAY hidden
// (`core::visibility::REAL_HIDE_DELAY`), and toggled once
// by the gate's #1077 re-assert. The helpers below are the
// ONLY call sites of either half for content views.
// ---------------------------------------------------------------------------

/// The container erase-background colour (revamp2, research
/// 07): the current theme surface as a Win32 COLORREF,
/// process-wide because the theme is process-wide. Every
/// WebView container HWND presents its own never-painted
/// redirection surface in the interval between `ShowWindow`
/// and the WebView compositor's first commit into it — that
/// surface is what flashed pure black. The subclass proc
/// below paints it with this colour instead, so the
/// interval shows the theme surface. Set at startup from
/// the persisted theme and on every theme change, alongside
/// the existing window/controller re-tints.
static CONTAINER_BG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Convert one theme surface colour (themes::surface_rgba)
/// to a Win32 COLORREF (0x00BBGGRR).
fn surface_colorref(palette_id: &str, mode: &str) -> u32 {
    let (r, g, b, _a) = pico_core::core::themes::surface_rgba(palette_id, mode == "dark");
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Publish the current theme surface as the container
/// erase-background colour (see [`CONTAINER_BG`]).
fn set_container_bg(palette_id: &str, mode: &str) {
    CONTAINER_BG.store(
        surface_colorref(palette_id, mode),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The container HWND of one view (revamp2): the handle
/// wry passed to `CreateCoreWebView2Controller`, read back
/// through the controller's `ParentWindow` — the seam
/// `raise_chrome_above_content` already relies on (wry
/// 0.53.5 exposes no HWND accessor). `None` when the read
/// fails; every caller treats that as "cannot do the HWND
/// half" and falls back to wry's coupled `set_visible`,
/// which is always correct, merely flash-prone.
#[cfg(windows)]
fn container_hwnd(view: &WebView) -> Option<*mut core::ffi::c_void> {
    use wry::WebViewExtWindows;
    let controller = view.controller();
    let mut hwnd: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: ParentWindow writes the controller's parent
    // HWND (a plain handle, no ownership transfer) into
    // the out-pointer; the pointee type in webview2-com's
    // bindings is the `windows` crate's transparent HWND
    // wrapper over the same raw handle, hence the cast
    // (identical to raise_chrome_above_content's).
    let ok = unsafe {
        controller
            .ParentWindow((&mut hwnd) as *mut *mut core::ffi::c_void as _)
            .is_ok()
    };
    if ok && !hwnd.is_null() {
        Some(hwnd)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn container_hwnd(_view: &WebView) -> Option<*mut core::ffi::c_void> {
    None
}

/// Show or hide one view's container HWND — the HWND half
/// of visibility, and the ONLY half tab switches use
/// (revamp2, research 02 fix #1: Tauri's post-#9393
/// position, Clypy's shipped design). The controller is
/// never told, so its surface stays alive and a re-show
/// re-presents an existing frame in the same DWM
/// composite that hides the old container. Falls back to
/// wry's coupled `set_visible` when the container handle
/// cannot be read (correct, merely flash-prone).
#[cfg(windows)]
fn hwnd_set_visible(view: &WebView, show: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW};
    match container_hwnd(view) {
        Some(hwnd) => {
            // SAFETY: the handle is the live view's own
            // container HWND; ShowWindow on it is the
            // documented show/hide for a child window and
            // transfers no ownership.
            let _ = unsafe { ShowWindow(hwnd, if show { SW_SHOW } else { SW_HIDE }) };
        }
        None => {
            let _ = view.set_visible(show);
        }
    }
}

#[cfg(not(windows))]
fn hwnd_set_visible(view: &WebView, show: bool) {
    let _ = view.set_visible(show);
}

/// Set one view's controller visibility directly — the
/// controller half, used ONLY at build (TRUE, so the view
/// composes while HWND-hidden), by the delayed real hide
/// (FALSE, for tabs that stay hidden), and by the gate's
/// one-shot #1077 re-assert toggle. Never on the switch
/// path. Best-effort: a failed call leaves the controller
/// as it was, which is a memory/throttle cost, never a
/// correctness one.
#[cfg(windows)]
fn controller_set_visible(view: &WebView, visible: bool) {
    use wry::WebViewExtWindows;
    let controller = view.controller();
    // SAFETY: the controller is the live view's own; the
    // call is the documented visibility setter.
    let _ = unsafe { controller.SetIsVisible(visible) };
}

#[cfg(not(windows))]
fn controller_set_visible(_view: &WebView, _visible: bool) {}

/// The container subclass proc (revamp2, research 07's
/// decisive probe, productionised): paints the container
/// HWND's erase background with the CURRENT theme surface
/// colour ([`CONTAINER_BG`], read per erase so a theme
/// change needs no per-HWND update pass), and chains
/// everything else to wry's own proc via DefSubclassProc.
/// Installed once per container at build
/// ([`install_container_paint`]); removed by the system
/// when the HWND is destroyed.
#[cfg(windows)]
unsafe extern "system" fn container_subclass_proc(
    hwnd: *mut core::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
    _subclass_id: usize,
    _ref_data: usize,
) -> isize {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC};
    use windows_sys::Win32::UI::Shell::DefSubclassProc;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, WM_ERASEBKGND};
    if msg == WM_ERASEBKGND {
        let color = CONTAINER_BG.load(std::sync::atomic::Ordering::Relaxed);
        // SAFETY: wparam is the erase DC the system handed
        // this proc; the client rect is this HWND's own;
        // the brush is created, used and deleted inside
        // the call.
        unsafe {
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut rc) != 0 {
                let brush = CreateSolidBrush(color);
                if !brush.is_null() {
                    FillRect(wparam as HDC, &rc, brush);
                    let _ = DeleteObject(brush);
                }
            }
        }
        return 1; // background erased — by us, in theme colour
    }
    // SAFETY: chaining to the previous proc is the
    // documented subclass contract.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Install the theme erase paint on one view's container
/// HWND (revamp2). Called once per view at build (content
/// views and the chrome alike — the chrome's container has
/// the same pre-commit exposure during watchdog
/// recreation, research 07 S4). A failed install leaves
/// the container as wry made it (the flash returns for
/// that view; correctness is untouched), so the result is
/// logged once per view, never fatal.
#[cfg(windows)]
fn install_container_paint(view: &WebView) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    let Some(hwnd) = container_hwnd(view) else {
        log::error("container paint: no container HWND; erase paint not installed");
        return;
    };
    // SAFETY: the handle is the live view's own container;
    // the proc chains everything it does not handle, and
    // the subclass id is unique to this install.
    let ok = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(container_subclass_proc),
            0x5049_434F, // "PICO"
            0,
        )
    };
    if ok == 0 {
        log::error("container paint: SetWindowSubclass failed; erase paint not installed");
    }
}

#[cfg(not(windows))]
fn install_container_paint(_view: &WebView) {}

/// Set the process AppUserModelID (revamp 02 G3/R2):
/// Pico's new-window route is a new PROCESS, so several
/// Pico processes are the normal case — exactly the
/// "cooperative or chained processes" shape Microsoft's
/// AppUserModelID doc says must share one explicit ID, or
/// taskbar grouping falls back to path heuristics (the
/// worst case for a portable exe users carry between
/// folders). Called at the very top of `run()`, before
/// any UI exists, per the doc's startup rule. The outcome
/// is returned as text and logged by the caller once the
/// log is open (the dpi outcome's pattern).
#[cfg(windows)]
fn set_app_user_model_id() -> String {
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let id: Vec<u16> = "iK4w4.Pico"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: the id buffer is NUL-terminated and outlives
    // the call; the function is a documented process-wide
    // setter with no other preconditions.
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()) };
    if hr >= 0 {
        "set (iK4w4.Pico)".to_string()
    } else {
        format!("FAILED (hr=0x{hr:08X}) — taskbar grouping falls back to heuristics")
    }
}

#[cfg(not(windows))]
fn set_app_user_model_id() -> String {
    "not applicable (non-Windows)".to_string()
}

/// Set the system clipboard's Unicode text (0.34.1): the
/// context menu's Copy Link / Copy Image Address verbs. The
/// Win32 sequence is the documented one — open, empty, hand
/// over a moveable global allocation holding the UTF-16 text
/// plus its NUL. Once `SetClipboardData` succeeds the SYSTEM
/// owns the handle and it must NOT be freed here; every
/// failure path before that still owns it and frees it.
/// Outcome-logged like harden_webview_profile; the text
/// itself never reaches the log (a copied link can carry a
/// query) — only its length does.
#[cfg(windows)]
fn clipboard_set_text(text: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };

    const CF_UNICODETEXT: u32 = 13;
    let outcome = (|| -> Result<(), String> {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: every handle is null-checked before use; the
        // clipboard is closed on every path past a successful
        // open; the allocation is freed on every failure path
        // and deliberately NOT freed once SetClipboardData
        // succeeds (ownership moves to the system with it).
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err("OpenClipboard failed".to_string());
            }
            let result = (|| -> Result<(), String> {
                if EmptyClipboard() == 0 {
                    return Err("EmptyClipboard failed".to_string());
                }
                let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
                if handle.is_null() {
                    return Err("GlobalAlloc failed".to_string());
                }
                let lock = GlobalLock(handle) as *mut u16;
                if lock.is_null() {
                    GlobalFree(handle);
                    return Err("GlobalLock failed".to_string());
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), lock, wide.len());
                GlobalUnlock(handle);
                if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
                    GlobalFree(handle);
                    return Err("SetClipboardData failed".to_string());
                }
                Ok(())
            })();
            CloseClipboard();
            result
        }
    })();
    match outcome {
        Ok(()) => {
            log::info(&format!(
                "clipboard: text set ({} chars)",
                text.chars().count()
            ));
            Ok(())
        }
        Err(why) => {
            log::info(&format!("clipboard set unavailable: {why}"));
            Err(why)
        }
    }
}

#[cfg(not(windows))]
fn clipboard_set_text(_text: &str) -> Result<(), String> {
    Err("clipboard is Windows-only".to_string())
}

/// Read the system clipboard's Unicode text (0.34.1): the
/// context menu's Paste verb. `None` for "no text format", a
/// failed open, or an unreadable handle alike — Paste simply
/// does nothing then. The text is page-bound input the
/// caller inserts through a JSON-escaped script argument,
/// and it never reaches the log.
#[cfg(windows)]
fn clipboard_get_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: the format gate runs before the open; every
    // handle is null-checked before use; the lock is released
    // and the clipboard closed on every path past a successful
    // open; and the read is bounded by the allocation's own
    // size (plus a hard cap), never by trusting the buffer to
    // be NUL-terminated — though CF_UNICODETEXT data is by
    // contract.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            log::info("clipboard get unavailable: OpenClipboard failed");
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let lock = GlobalLock(handle) as *const u16;
            if lock.is_null() {
                return None;
            }
            let cap = (GlobalSize(handle) / 2).min(1_000_000);
            let mut len = 0usize;
            while len < cap && *lock.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(lock, len));
            GlobalUnlock(handle);
            Some(text)
        })();
        CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn clipboard_get_text() -> Option<String> {
    None
}

/// The cursor's position in window DIP (0.34.1): the ground
/// truth `core::ctxmenu::resolve_anchor` resolves the
/// WebView2 location against. Screen-physical cursor minus
/// the client area's screen origin, divided by the scale —
/// exactly ScreenToClient's translation, computed from tao's
/// `inner_position` (the client area's own screen origin)
/// because windows-sys 0.59 gates ScreenToClient itself
/// behind the not-enabled Win32_Graphics_Gdi feature.
/// `None` on any failure (no cursor read, no window
/// position, a degenerate scale): the anchor resolution
/// then falls back to its documented default reading.
#[cfg(windows)]
fn cursor_client_dip(window: &Window, scale: f64) -> Option<(f64, f64)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: `pt` is a plain local out-cell — the documented
    // GetCursorPos pattern, nothing else is touched.
    if unsafe { GetCursorPos(&mut pt) } == 0 {
        return None;
    }
    let origin = window.inner_position().ok()?;
    Some((
        (pt.x - origin.x) as f64 / scale,
        (pt.y - origin.y) as f64 / scale,
    ))
}

#[cfg(not(windows))]
fn cursor_client_dip(_window: &Window, _scale: f64) -> Option<(f64, f64)> {
    None
}

/// Fetch a captured download's cookies from its tab's
/// WebView (0.32; token shape 0.34): the page's session
/// cookies for the download URL are what let logged-in
/// downloads work. The chain is the profile route —
/// `view.webview()` → `ICoreWebView2_13::Profile()` →
/// `ICoreWebView2Profile5::CookieManager()` → `GetCookies` —
/// with webview2-com's own `GetCookiesCompletedHandler` wrapper
/// (the crate ships one, so no hand-rolled `implement` is
/// needed). The handler normalizes each cookie into a core
/// `CookiePair` (domain: leading `.` stripped, lowercased;
/// cookies with an empty name skipped) and posts it back as
/// [`UserEvent::DownloadCookies`], carrying the capture
/// `token` the coordinator minted and the source `tab` (the
/// landing revalidation needs the tab's current facts).
/// `host_only` is derived from
/// the RAW domain: WebView2 exposes no host-only getter, and a
/// domain cookie is the one whose raw domain carries the
/// leading dot (a domain cookie is sent to subdomains; a
/// host-only cookie's domain is the bare host). Cookie VALUES
/// never touch the log — this function's errors name only the
/// failed step.
///
/// Any failure returns `Err` and the caller lands the capture
/// immediately with no cookies: a download must never hang on
/// its session fetch.
#[cfg(windows)]
fn fetch_download_cookies(
    view: &WebView,
    uri: &str,
    tab: u64,
    token: u64,
    proxy: EventLoopProxy<UserEvent>,
) -> Result<(), String> {
    use webview2_com::GetCookiesCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile5, ICoreWebView2_13};
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let core = view
        .webview()
        .cast::<ICoreWebView2_13>()
        .map_err(|e| format!("cast to ICoreWebView2_13: {e}"))?;
    // SAFETY: `Profile()` on the live core returns the profile
    // object for this view's environment (same getter the
    // profile-hardening path above uses).
    let profile = unsafe { core.Profile() }.map_err(|e| format!("Profile(): {e}"))?;
    let profile5 = profile
        .cast::<ICoreWebView2Profile5>()
        .map_err(|e| format!("cast to ICoreWebView2Profile5: {e}"))?;
    // SAFETY: `CookieManager()` is a documented getter on the
    // live profile just obtained from the core.
    let manager =
        unsafe { profile5.CookieManager() }.map_err(|e| format!("CookieManager(): {e}"))?;
    let handler = GetCookiesCompletedHandler::create(Box::new(move |error_code, cookies| {
        let mut out: Vec<pico_core::core::download::CookiePair> = Vec::new();
        if error_code.is_ok() {
            if let Some(list) = cookies {
                // SAFETY: the cookie list and its entries are
                // valid for the duration of this synchronous
                // completion callback; every getter follows the
                // established PWSTR pattern (`take_pwstr` takes
                // ownership of the CoTaskMem string).
                unsafe {
                    let mut count: u32 = 0;
                    if list.Count(&mut count).is_ok() {
                        for i in 0..count {
                            let Ok(cookie) = list.GetValueAtIndex(i) else {
                                continue;
                            };
                            // One PWSTR getter, the established
                            // pattern: a failed/null read is an
                            // empty string, never a fatal error.
                            macro_rules! cookie_str {
                                ($getter:ident) => {{
                                    let mut ptr = windows_core::PWSTR::null();
                                    match cookie.$getter(&mut ptr) {
                                        Ok(()) if !ptr.is_null() => webview2_com::take_pwstr(ptr),
                                        _ => String::new(),
                                    }
                                }};
                            }
                            let name = cookie_str!(Name);
                            if name.is_empty() {
                                continue;
                            }
                            let value = cookie_str!(Value);
                            let raw_domain = cookie_str!(Domain);
                            let path = cookie_str!(Path);
                            let mut secure = windows_core::BOOL::default();
                            let _ = cookie.IsSecure(&mut secure);
                            // the expiry
                            // rides along (OLE DATE → unix ms in
                            // core) so an already-deleted cookie
                            // (Expires in the past is how servers
                            // delete) is never replayed by the
                            // download engine.
                            let mut expires_raw: f64 = 0.0;
                            let _ = cookie.Expires(&mut expires_raw);
                            out.push(pico_core::core::download::CookiePair {
                                name,
                                value,
                                domain: raw_domain
                                    .strip_prefix('.')
                                    .unwrap_or(&raw_domain)
                                    .to_lowercase(),
                                host_only: !raw_domain.starts_with('.'),
                                secure: secure.as_bool(),
                                path,
                                expires_unix_ms: pico_core::core::download::cookie_expiry_unix_ms(
                                    expires_raw,
                                ),
                            });
                        }
                    }
                }
            }
        }
        let _ = proxy.send_event(UserEvent::DownloadCookies {
            tab,
            token,
            cookies: out,
        });
        Ok(())
    }));
    let uri_wide: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the URI buffer outlives the call, the handler is
    // the crate's own completed-handler object, and the manager
    // is the live profile's cookie manager obtained above.
    unsafe {
        manager
            .GetCookies(windows_core::PCWSTR(uri_wide.as_ptr()), &handler)
            .map_err(|e| format!("GetCookies: {e}"))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn fetch_download_cookies(
    _view: &WebView,
    _uri: &str,
    _tab: u64,
    _token: u64,
    _proxy: EventLoopProxy<UserEvent>,
) -> Result<(), String> {
    Err("cookie fetch is Windows-only".to_string())
}

/// Prepare one canonical downloads body for
/// `core::dlcmd::parse_dl_body` (0.34). ONE transport
/// adaptation lives here, in the app layer only — the core
/// parser stays frozen:
///
/// - The chrome's `send()` wraps every body in the IPC
///   envelope (`v` / `boot` / `req` ride alongside
///   `kind`/`action`). Those three keys are chrome
///   TRANSPORT framing, not downloads payload, so they are
///   stripped before the strict parse (which denies
///   unknown fields). Downloads-page bodies carry no
///   envelope; stripping is a no-op for them.
///
/// The connection-count wire name is `conn` on every
/// surface (the JS emitters' spelling; `core::dlcmd`'s
/// parser expects exactly it since the 0.34 integration
/// settlement) — no field renaming happens here.
///
/// A body that is not a JSON object passes through
/// unchanged — the strict parser denies it there.
fn normalize_dl_body(raw: &str) -> String {
    // the Value round-trip
    // below collapses duplicate keys last-wins, which
    // would launder a body the strict parsers' own
    // duplicate rejection never saw (an action could be
    // switched after the first spelling). A duplicated
    // top-level key is refused here — the empty object
    // denies cleanly at every strict parser.
    if pico_core::core::ipc::json_object_has_duplicate_keys(raw) {
        return "{}".to_string();
    }
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    let Some(obj) = v.as_object_mut() else {
        return raw.to_string();
    };
    obj.remove("v");
    obj.remove("boot");
    obj.remove("req");
    serde_json::to_string(&v).unwrap_or_else(|_| raw.to_string())
}

/// The chrome envelope identity (`boot`, `req`) of one raw
/// chrome body, when it carries both: dl bodies ride the
/// chrome transport, whose double-fire protection is the
/// `(boot, req)` dedupe — the app checks it for dl bodies
/// exactly as for `Command` envelopes (see
/// `App::on_chrome_dl_body`).
fn dl_envelope_id(raw: &str) -> Option<(String, u64)> {
    // the envelope identity
    // now goes through core's strict check — protocol
    // version and boot bounds included. Through 0.41.0
    // this read `boot`/`req` with no validation, so the
    // dl/nav/tab paths accepted envelopes (a future `v`,
    // an over-long boot) that the Command path refused.
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    pico_core::core::ipc::strict_envelope_id(&v)
}

/// Open the downloads FOLDER in Explorer (0.32): ShellExecuteW
/// with the "open" verb on the folder path only — never a file,
/// never a URL (the `download_open_folder` command carries no
/// path; the folder is the manager's own resolved directory).
#[cfg(windows)]
fn open_folder_in_explorer(dir: &Path) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let verb = wide("open");
    let file = wide(&dir.to_string_lossy());
    // SAFETY: both buffers are NUL-terminated and outlive the
    // call; no parent window, no parameters, no working
    // directory override. (windows-sys 0.59 spells PCWSTR as a
    // raw `*const u16`, so the buffers pass as plain pointers.)
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW reports success as a value above 32.
    if (rc as isize) <= 32 {
        log::error(&format!(
            "downloads: folder open failed (ShellExecuteW rc {})",
            rc as isize
        ));
    }
}

#[cfg(not(windows))]
fn open_folder_in_explorer(_dir: &Path) {}

/// Open one completed download FILE (0.33): ShellExecuteW with
/// the "open" verb on the file path only. The path is the
/// manager's own `completed_path` for a task id — never a
/// page-supplied path, never a URL.
#[cfg(windows)]
fn open_file_in_explorer(file: &Path) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let verb = wide("open");
    let file_w = wide(&file.to_string_lossy());
    // SAFETY: both buffers are NUL-terminated and outlive the
    // call; no parent window, no parameters, no working
    // directory override.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW reports success as a value above 32.
    if (rc as isize) <= 32 {
        log::error(&format!(
            "downloads: file open failed (ShellExecuteW rc {})",
            rc as isize
        ));
    }
}

#[cfg(not(windows))]
fn open_file_in_explorer(_file: &Path) {}

/// The installed WebView2 runtime version (e.g. "141.0.3485.0"),
/// queried from the OS before any environment exists — wry wraps
/// `GetAvailableCoreWebView2BrowserVersionString`. Logged at
/// startup and used to compose the content user agent:
/// codec and EME questions are runtime questions,
/// and pico.log must be able to answer "which runtime was this?"
#[cfg(windows)]
fn webview_runtime_version() -> Option<String> {
    wry::webview_version().ok().filter(|v| !v.trim().is_empty())
}

#[cfg(not(windows))]
fn webview_runtime_version() -> Option<String> {
    None
}

/// The process-wide monotonic clock for the savings ledger
/// (0.30): one epoch, millisecond resolution, shared by the
/// request handler (which notes dispatch times) and the
/// response observer (which completes them). Only DIFFERENCES
/// are ever read, and nothing here is persisted or logged.
fn stats_now_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Byte ceiling for the Shield's injected cosmetic payload
/// (generic selectors + the highest-volume host-specific sets);
/// the compile thread builds the script against this budget.
/// Measured on the shipped lists : the generic set
/// alone serializes to ~237 KB, so the generic-first policy
/// needs the ceiling here to also carry the top host sets.
/// v23: raised from 280,000 — with the flag-host JSON honestly
/// counted, the full 358-host payload measures
/// ~288 KB, and the ceiling governs a governor's approximation,
/// not a hard cap.
/// (the value lives in core::shield since v26 —
/// one definition for app, example and tests.)
const COSMETIC_SCRIPT_BUDGET: usize = pico_core::core::shield::COSMETIC_SCRIPT_BUDGET;

/// Byte ceiling for the scriptlet payload : the full
/// compiled set on the shipped lists — 2,913 entries on 2,197
/// hosts — serializes to ~187 KB, so this ceiling ships every
/// host with headroom; if the lists grow, the builder's
/// priority order (YouTube family first, then entry volume)
/// decides what fits.
const SCRIPTLET_SCRIPT_BUDGET: usize = pico_core::core::shield::SCRIPTLET_SCRIPT_BUDGET;

/// Build the neutered response for a blocked request.
/// Empty bodies go through the typed API with a null stream.
/// The one non-empty body (the 1×1 GIF) needs an `IStream` the
/// typed signature names from the `windows` crate — not a direct
/// dependency of Pico, and not nameable from here — so that one
/// call goes through the environment's vtable directly with the
/// SHCreateMemStream pointer as the ABI value, exactly as the
/// generated wrapper does with `content.param().abi()`.
#[cfg(windows)]
fn make_neutered_response(
    env: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
    rtype: pico_core::core::shield::ResourceType,
) -> Result<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceResponse, String>
{
    use pico_core::core::shield::neutered_body;
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2WebResourceResponse;
    use windows_core::Interface;

    let (body, ctype) = neutered_body(rtype);
    let headers = format!("Content-Type: {ctype}\r\nCache-Control: no-store\r\n");
    let headers_wide: Vec<u16> = headers.encode_utf16().chain(std::iter::once(0)).collect();
    let headers_pcw = windows_core::PCWSTR(headers_wide.as_ptr());
    // SAFETY: every pointer below is valid for the duration of
    // the call: `env` is the view's live environment, the header
    // buffer outlives the call, the stream (when created) is a
    // valid COM object whose reference we own until the call
    // returns, and the out cell is a plain local.
    unsafe {
        match body {
            Some(bytes) if !bytes.is_empty() => {
                let raw = windows_sys::Win32::UI::Shell::SHCreateMemStream(
                    bytes.as_ptr(),
                    bytes.len() as u32,
                );
                if raw.is_null() {
                    return Err("SHCreateMemStream failed".to_string());
                }
                // We own the stream's initial reference; the
                // environment AddRefs what it keeps.
                let stream_owner = windows_core::IUnknown::from_raw(raw);
                let mut out: *mut core::ffi::c_void = std::ptr::null_mut();
                let hr = (windows_core::Interface::vtable(env).CreateWebResourceResponse)(
                    windows_core::Interface::as_raw(env),
                    stream_owner.as_raw(),
                    200,
                    windows_core::w!("OK"),
                    headers_pcw,
                    &mut out,
                );
                drop(stream_owner);
                hr.ok()
                    .map_err(|e| format!("CreateWebResourceResponse (stream): {e}"))?;
                if out.is_null() {
                    return Err("CreateWebResourceResponse returned null".to_string());
                }
                windows_core::IUnknown::from_raw(out)
                    .cast::<ICoreWebView2WebResourceResponse>()
                    .map_err(|e| format!("cast neutered response: {e}"))
            }
            _ => env
                .CreateWebResourceResponse(None, 200, windows_core::w!("OK"), headers_pcw)
                .map_err(|e| format!("CreateWebResourceResponse: {e}")),
        }
    }
}

/// A WinHTTP handle that closes itself (the getter below
/// juggles session/connect/request triples per redirect hop;
/// RAII keeps every exit path leak-free).
#[cfg(windows)]
struct WinHttpHandle(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer is a live WinHTTP handle this
            // struct owns exclusively; it is closed exactly
            // once, here.
            unsafe {
                windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Split an `https://` URL into (host, port, path+query) for
/// WinHttpConnect/WinHttpOpenRequest. Anything else — plain
/// http, a missing host, a non-numeric port — is refused:
/// the list download is HTTPS-only by construction.
#[cfg(windows)]
fn split_https_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            (h, p.parse::<u16>().ok()?)
        }
        _ => (authority, 443),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port, path.to_string()))
}

/// One HTTPS GET for the Shield's list download (GitHub
/// edition): WinHTTP — the OS stack — so SChannel TLS and the
/// system proxy configuration come from Windows itself and no
/// third-party HTTP code enters the tree. The transport is
/// deliberately narrow: it exists only for the four canonical
/// list URLs in `core::lists`, sends no cookies and no custom
/// headers (the session's plain `Pico/<version>` User-Agent
/// only, derived from the display version constant),
/// follows at most 5 redirects MANUALLY (automatic following
/// is switched off, so the https→https-only policy is enforced
/// here, hop by hop), and enforces the caller's size cap
/// while streaming — a response is never buffered past
/// `max_bytes`. Returns the body or a short log-safe error
/// (status codes and OS error numbers only).
#[cfg(windows)]
fn winhttp_get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn last_err(what: &str) -> String {
        // SAFETY: GetLastError is a thread-local read with no
        // preconditions; it is called immediately after the
        // failed WinHTTP call, before anything can reset it.
        let code = unsafe { GetLastError() };
        format!("{what} (winhttp error {code})")
    }

    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        let (host, port, path) =
            split_https_url(&current).ok_or_else(|| format!("not an https URL: {current}"))?;
        let host_w = wide(&host);
        let path_w = wide(&path);
        let ua_w = wide(&format!("Pico/{DISPLAY_VERSION}"));
        // SAFETY: every handle below is created by WinHTTP and
        // immediately owned by a WinHttpHandle (closed on drop);
        // all string pointers reference the NUL-terminated wide
        // buffers above, which outlive every call in this
        // iteration; null optional parameters are the documented
        // "none/default" values.
        let (status, location, body) = unsafe {
            let session = WinHttpHandle(WinHttpOpen(
                ua_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            ));
            if session.0.is_null() {
                return Err(last_err("WinHttpOpen failed"));
            }
            if WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000) == 0 {
                return Err(last_err("WinHttpSetTimeouts failed"));
            }
            let decomp: u32 = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
            if WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_DECOMPRESSION,
                &decomp as *const u32 as *const std::ffi::c_void,
                4,
            ) == 0
            {
                return Err(last_err("WinHttpSetOption(decompression) failed"));
            }
            let connect = WinHttpHandle(WinHttpConnect(session.0, host_w.as_ptr(), port, 0));
            if connect.0.is_null() {
                return Err(last_err("WinHttpConnect failed"));
            }
            let verb_w = wide("GET");
            let request = WinHttpHandle(WinHttpOpenRequest(
                connect.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ));
            if request.0.is_null() {
                return Err(last_err("WinHttpOpenRequest failed"));
            }
            // Redirects are followed manually (see the doc
            // comment): switch WinHTTP's own following off.
            let never: u32 = 0; // WINHTTP_OPTION_REDIRECT_POLICY_NEVER
            if WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                &never as *const u32 as *const std::ffi::c_void,
                4,
            ) == 0
            {
                return Err(last_err("WinHttpSetOption(redirect policy) failed"));
            }
            if WinHttpSendRequest(request.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
                return Err(last_err("WinHttpSendRequest failed"));
            }
            if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
                return Err(last_err("WinHttpReceiveResponse failed"));
            }
            let mut status: u32 = 0;
            let mut status_len: u32 = 4;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                &mut status as *mut u32 as *mut std::ffi::c_void,
                &mut status_len,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(last_err("WinHttpQueryHeaders(status) failed"));
            }
            if (300..400).contains(&status) {
                // Two-call sizing for the Location string.
                let mut len: u32 = 0;
                WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    &mut len,
                    std::ptr::null_mut(),
                );
                if len == 0 || len > 8192 {
                    return Err(format!(
                        "redirect with an unusable Location (HTTP {status})"
                    ));
                }
                let mut buf = vec![0u16; (len as usize).div_ceil(2)];
                if WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    std::ptr::null(),
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    &mut len,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(last_err("WinHttpQueryHeaders(location) failed"));
                }
                let loc = String::from_utf16_lossy(&buf)
                    .trim_end_matches('\0')
                    .to_string();
                (status, Some(loc), Vec::new())
            } else if status == 200 {
                let mut body: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; 32 * 1024];
                loop {
                    let mut avail: u32 = 0;
                    if WinHttpQueryDataAvailable(request.0, &mut avail) == 0 {
                        return Err(last_err("WinHttpQueryDataAvailable failed"));
                    }
                    if avail == 0 {
                        break;
                    }
                    let want = avail.min(chunk.len() as u32);
                    let mut read: u32 = 0;
                    if WinHttpReadData(
                        request.0,
                        chunk.as_mut_ptr() as *mut std::ffi::c_void,
                        want,
                        &mut read,
                    ) == 0
                    {
                        return Err(last_err("WinHttpReadData failed"));
                    }
                    if read == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..read as usize]);
                    if body.len() > max_bytes {
                        return Err("response exceeds the size cap".to_string());
                    }
                }
                (status, None, body)
            } else {
                (status, None, Vec::new())
            }
        };
        match location {
            Some(loc) => {
                hops += 1;
                if hops > 5 {
                    return Err("too many redirects".to_string());
                }
                // Absolute https targets are followed as-is;
                // a path-relative Location resolves against the
                // current authority. Anything else (notably an
                // http:// downgrade) is refused by
                // split_https_url on the next pass.
                current = if loc.starts_with("https://") {
                    loc
                } else if loc.starts_with('/') {
                    let (h, p, _) = split_https_url(&current)
                        .ok_or_else(|| "redirect from an invalid URL".to_string())?;
                    if p == 443 {
                        format!("https://{h}{loc}")
                    } else {
                        format!("https://{h}:{p}{loc}")
                    }
                } else {
                    return Err(format!("unfollowable redirect (HTTP {status})"));
                };
            }
            None => {
                if status == 200 {
                    return Ok(body);
                }
                return Err(format!("HTTP {status}"));
            }
        }
    }
}

/// Enumerate this PC's unicast IPv4 addresses for Teleport
/// (RESEARCH_v25.md §b): `GetAdaptersAddresses` with the two-call
/// sizing pattern. Only each address and its adapter's up/down
/// state are read — names/descriptions are never touched, and
/// nothing here is logged. The pure choice among candidates is
/// `core::teleport::choose_lan_ip`'s; if enumeration yields
/// nothing usable, the caller falls back to the UDP egress probe.
#[cfg(windows)]
fn enumerate_lan_candidates() -> Vec<pico_core::core::teleport::LanCandidate> {
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    const GAA_SKIP_ANYCAST_MULTICAST_DNS: u32 = 0x2 | 0x4 | 0x8;
    let mut out = Vec::new();
    // SAFETY: the sizing call passes a null buffer and a valid
    // size cell, exactly the documented pattern; the walk below
    // stays inside the buffer GetAdaptersAddresses filled (its
    // linked lists are NULL-terminated and wholly contained in
    // the allocation), every pointer is null-checked before
    // dereference, and the buffer outlives the walk.
    unsafe {
        let mut size: u32 = 0;
        let first = GetAdaptersAddresses(
            AF_INET as u32,
            GAA_SKIP_ANYCAST_MULTICAST_DNS,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut size,
        );
        if first != ERROR_BUFFER_OVERFLOW || size == 0 {
            return out;
        }
        // the adapter set can GROW between
        // the sizing call and the fill call (a VPN connects, a
        // dock wakes), making the fill itself return
        // ERROR_BUFFER_OVERFLOW with a fresh required size in
        // `size`. Through 0.30 that was a silent empty
        // enumeration — Teleport fell back to the bare egress
        // probe. Retry the fill with the updated size, at most
        // 3 attempts.
        // u64 backing store keeps the buffer 8-byte aligned
        // for the adapter structs.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let mut head: *mut IP_ADAPTER_ADDRESSES_LH = std::ptr::null_mut();
        let mut filled = false;
        for _attempt in 0..3 {
            head = buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            let rc = GetAdaptersAddresses(
                AF_INET as u32,
                GAA_SKIP_ANYCAST_MULTICAST_DNS,
                std::ptr::null(),
                head,
                &mut size,
            );
            if rc == 0 {
                filled = true;
                break;
            }
            if rc != ERROR_BUFFER_OVERFLOW || size == 0 {
                return out;
            }
            // Reallocate at the freshly-reported size for the
            // next attempt.
            buffer = vec![0u64; (size as usize).div_ceil(8)];
        }
        if !filled {
            return out;
        }
        // IpDadStateDuplicate in the IP_DAD_STATE enumeration
        // (iptypes.h): the address is contested on the LAN.
        const IP_DAD_STATE_DUPLICATE: i32 = 2;
        let mut adapter = head;
        while !adapter.is_null() {
            let up = (*adapter).OperStatus == 1; // IfOperStatusUp
                                                 // the adapter kind rides along
                                                 // — the chooser must not let a tunnel outrank a
                                                 // physical adapter.
            let kind = pico_core::core::teleport::lan_kind_for_if_type((*adapter).IfType);
            let mut unicast = (*adapter).FirstUnicastAddress;
            while !unicast.is_null() {
                let next_unicast = (*unicast).Next;
                // DAD-duplicate addresses
                // are excluded HERE, at enumeration (the
                // chooser filters again for other sources).
                let dad_duplicate = (*unicast).DadState == IP_DAD_STATE_DUPLICATE;
                if !dad_duplicate {
                    let sockaddr = (*unicast).Address.lpSockaddr
                        as *const windows_sys::Win32::Networking::WinSock::SOCKADDR_IN;
                    if !sockaddr.is_null() && (*sockaddr).sin_family == AF_INET {
                        let raw = (*sockaddr).sin_addr.S_un.S_addr;
                        out.push(pico_core::core::teleport::LanCandidate {
                            ip: std::net::Ipv4Addr::from(raw.to_ne_bytes()),
                            up,
                            kind,
                            dad_duplicate: false,
                        });
                    }
                }
                unicast = next_unicast;
            }
            adapter = (*adapter).Next;
        }
    }
    out
}

#[cfg(not(windows))]
fn enumerate_lan_candidates() -> Vec<pico_core::core::teleport::LanCandidate> {
    // Non-Windows hosts have no shipped Teleport path; the
    // caller's UDP egress fallback still applies.
    Vec::new()
}

/// Keep the chrome WebView's container HWND at the top of the
/// sibling z-order. The v16 feather only works if the
/// chrome *composites over* the content in the 12-DIP overlap rows:
/// the content's own top rows are opaque page, so a content HWND
/// sitting above the chrome would paint straight over the gradient
/// and the blend would silently vanish. Sibling HWNDs are z-ordered
/// by creation (later = higher), the chrome is created *first*, and
/// every new tab would land on top of it — so each layout pass
/// re-asserts the chrome's place. The handle comes from the
/// controller's ParentWindow (wry 0.53.5 exposes no HWND accessor);
/// the raise is SWP_NOACTIVATE and size/position-preserving, and a
/// failure is benign ( worst case the feather is hidden, exactly
/// the pre-guard behavior), so the result is ignored.
#[cfg(windows)]
fn raise_chrome_above_content(view: &WebView) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    use wry::WebViewExtWindows;

    let controller = view.controller();
    let mut hwnd: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: ParentWindow writes the controller's parent HWND (a
    // plain handle, no ownership transfer) into the out-pointer;
    // the pointee type in webview2-com's bindings is the `windows`
    // crate's transparent HWND wrapper over the same raw handle,
    // hence the pointer cast. SetWindowPos then only re-orders
    // that child window among its siblings.
    unsafe {
        if controller
            .ParentWindow((&mut hwnd) as *mut *mut core::ffi::c_void as _)
            .is_ok()
            && !hwnd.is_null()
        {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(not(windows))]
fn raise_chrome_above_content(_view: &WebView) {}

// ---------------------------------------------------------------------------
// User events (everything async arrives here)
// ---------------------------------------------------------------------------

enum UserEvent {
    /// Raw JSON command string from the chrome page.
    ChromeCmd(String),
    /// SPA navigation note from a content page's observer script.
    NavNote {
        tab: u64,
        note: NavNote,
    },
    /// SourceChanged : the WebView's live
    /// Source property, read by the platform handler at fire
    /// time. This is the authoritative URL signal the v25 shell
    /// never wired — it is what makes the address bar follow
    /// pushState/replaceState navigations.
    SourceChanged {
        tab: u64,
        url: String,
    },
    /// HistoryChanged : the page's
    /// session-history shape changed (SPA pushes/traversals).
    /// Carries no payload: Pico's own history machine is the
    /// authority for the nav buttons (it initiates traversals
    /// itself), so this event only re-pushes the snapshot that
    /// recomputes them.
    HistoryChanged {
        tab: u64,
    },
    TitleChanged {
        tab: u64,
        title: String,
    },
    PageLoad {
        tab: u64,
        finished: bool,
        url: String,
    },
    /// window.open / target=_blank from a content webview. The
    /// handler itself decides nothing : the event
    /// carries the target to the event loop, where the pure
    /// routing decision in `core::addr::route_new_window` is taken
    /// and logged.
    NewWindow {
        tab: u64,
        url: String,
    },
    /// A start-page action request, from either transport:
    /// an IPC message from the start page's script, or a
    /// legacy `pico://…` action navigation. Decided centrally by
    /// `pico_core::core::action::dispatch` in `on_start_action` —
    /// the handlers that produce this event make no decisions.
    StartAction {
        tab: u64,
        source: ActionSource,
    },
    /// A Downloads-page action request (0.33; body shape
    /// 0.34), from the page's IPC channel: the raw canonical
    /// `{"kind":"dl", ...}` body, forwarded undecided.
    /// Decided centrally by `core::dlcmd::parse_dl_body` +
    /// the coordinator in `on_downloads_page_body` — the
    /// handler that produces this event makes no decisions.
    DownloadsAction {
        tab: u64,
        body: String,
    },
    /// A nav-command body (0.41.0) from a CONTENT view —
    /// the start page or the history page: the raw
    /// canonical `{"kind":"nav", ...}` body, forwarded
    /// undecided. Decided centrally by
    /// `core::navcmd::parse_nav_body` + the conjunctive
    /// surface gates in `on_nav_page_body`. (Chrome-surface
    /// nav bodies never arrive here: they ride the chrome
    /// transport as `ChromeCmd` and are routed inside
    /// `on_chrome_cmd`, like dl bodies.)
    NavAction {
        tab: u64,
        body: String,
    },
    /// Ctrl+H was pressed while a CONTENT webview held
    /// focus (0.41.0), or a page-link navigation named the
    /// history page (the start page's History link, a
    /// downloads link's sibling funnel): sent by the
    /// AcceleratorKeyPressed registration (the Ctrl+J
    /// choke point) or the navigation handler. The arm
    /// opens the managed history page through
    /// `App::open_history_page`.
    HistoryPageShortcut,
    /// Polish F3/G4 (UX): Alt+Left / Alt+Right / Alt+Home
    /// forwarded from a content view (the chrome document
    /// handles the same chords when IT has focus).
    AltNavShortcut {
        dir: i32,
    },
    AltHomeShortcut,
    /// Ctrl+D was pressed while a CONTENT webview held
    /// focus (0.41.0): the accelerator registration
    /// forwards it; the arm toggles the ACTIVE tab's
    /// bookmark, exactly like the chrome's star.
    BookmarkShortcut,
    /// A content webview's navigation COMPLETED: sent by
    /// the raw NavigationCompleted registration in
    /// `attach_nav_settled` — the one place the
    /// navigation's verdict survives, since wry's
    /// page-load events discard it. The verdict is THIS
    /// navigation's own (IsSuccess + HttpStatusCode read
    /// from its own args; 0.41.2 — the 0.41.1 form also
    /// carried the core's live Source, which names
    /// whatever page is current at dispatch time, not
    /// the navigation that completed). the
    /// event also carries that navigation's own id
    /// (`nav_id`, 0 when the read failed); the arm pairs
    /// the verdict with its pending history candidate BY
    /// ID, never by URL.
    NavigationSettled {
        tab: u64,
        nav_id: u64,
        success: bool,
        http_status: i32,
    },
    /// A content webview's navigation started loading
    /// its committed document (
    /// F2): sent by the raw ContentLoading registration
    /// in `attach_nav_candidate`, carrying the
    /// navigation's own id and the URL read from the
    /// core's Source INSIDE that dispatch (the loading
    /// document's final URL, before any later navigation
    /// can advance Source). The arm queues the pair as a
    /// pending history candidate in the tab's
    /// `PendingVisit`; the matching
    /// [`UserEvent::NavigationSettled`] verdict decides
    /// it by id.
    NavCandidate {
        tab: u64,
        nav_id: u64,
        url: String,
    },
    /// A tab's page icon arrived (0.41.2): sent by the
    /// `GetFavicon` completion in `attach_favicon`,
    /// carrying the icon host key the handler derived
    /// from the page's Source (core's gate — the event
    /// only exists for recordable web hosts) and the PNG
    /// bytes as served. The arm stores them in the
    /// favicon cache (`core::icons`) and re-pushes the
    /// affected nav payloads; the bytes never touch the
    /// log.
    FaviconReceived {
        tab: u64,
        host_key: String,
        bytes: Vec<u8>,
    },
    /// Ctrl+Shift+PageUp / Ctrl+Shift+PageDown was pressed
    /// while a CONTENT webview held focus (0.41.0,
    /// Workstream C): the accelerator registration
    /// forwards it; the arm moves the ACTIVE tab one
    /// position in `dir` (−1 left, +1 right), clamped at
    /// the ends — the keyboard twin of dragging the tab.
    MoveTabShortcut {
        dir: i32,
    },
    /// A download was requested by the CHROME webview and denied
    /// (0.32: content tabs route to the download manager via
    /// [`UserEvent::DownloadStarting`] instead; the chrome serves
    /// only Pico's internal pages, so a download attempt there is
    /// still a flat denial — its event arm now only logs. No tab
    /// field: the chrome is not a tab, and the pre-0.32 dummy
    /// `tab: 0` carried no information).
    DownloadBlocked {
        uri: String,
    },
    /// A content tab asked WebView2 to download (0.32): the wry
    /// handler cancelled it (returning false always) and carries
    /// the URI plus the suggested file name (the handler path's
    /// file name, lossy; empty when it had none). The event arm
    /// validates the URL, registers a pending download, and
    /// starts the cookie fetch from that tab's webview.
    DownloadStarting {
        tab: u64,
        uri: String,
        suggested: String,
    },
    /// A content webview gained focus (0.32.4): the user
    /// clicked (or tabbed) into the page — every chrome
    /// panel closes. Sent by the GotFocus registration in
    /// build_content_view; the arm is the panel law's
    /// outside-interaction funnel.
    ContentFocus {
        tab: u64,
    },
    /// Ctrl+J was pressed while a CONTENT webview held
    /// focus (0.35, WS5): sent by the AcceleratorKeyPressed
    /// registration in build_content_view — through 0.34
    /// the chord only worked when the CHROME document had
    /// focus (its own key handler), so Ctrl+J from the page
    /// did nothing. The arm opens the downloads page
    /// through the same `App::open_downloads_page` the
    /// coordinator's OpenDownloadsPage effect uses.
    /// 0.41.0: the navigation handler's managed-page
    /// funnel sends this same event for a page-link
    /// navigation naming the Downloads page.
    DownloadsPageShortcut,
    /// A content page raised WebView2's context-menu request
    /// (0.34.1): the registration handler already suppressed
    /// the stock menu (SetHandled, unconditionally) and
    /// carries the target facts plus the event's raw location
    /// here, undecided — the event arm computes the anchor
    /// (`core::ctxmenu::resolve_anchor`), the items
    /// (`core::ctxmenu::menu_items`) and the card position
    /// (`core::layout::ctx_menu_pos`), and stores the one
    /// open menu in App state.
    ContextMenu {
        tab: u64,
        target: pico_core::core::ctxmenu::CtxTarget,
        location: (i32, i32),
    },
    /// A captured download's cookies arrived from its tab's
    /// WebView2 cookie manager (0.32; token shape 0.34).
    /// Whichever of this and
    /// [`UserEvent::DownloadCookiesTimeout`] arrives first
    /// lands the capture in the coordinator; the loser is
    /// logged and ignored there. `tab` rides along because
    /// the coordinator's landing revalidation needs the
    /// tab's CURRENT facts (alive / navigation epoch /
    /// only-tab), which only the app can supply.
    DownloadCookies {
        tab: u64,
        token: u64,
        cookies: Vec<pico_core::core::download::CookiePair>,
    },
    /// A captured download's cookie fetch did not answer in
    /// time (0.32; token shape 0.34): the task is created
    /// with no cookies rather than not at all.
    DownloadCookiesTimeout {
        tab: u64,
        token: u64,
    },
    /// The download manager's visible state changed (0.32):
    /// emitted by the manager on every transition and (throttled)
    /// on progress; the arm only re-pushes the snapshot — the
    /// signature gate decides whether anything is sent.
    DownloadsChanged,
    /// The layout witness's trailing flush timer (Lane D,
    /// F6): fired by the one-shot thread `layout` arms when
    /// it rate-limits a witness line, carrying the arm's
    /// sequence — a superseded arm logs nothing.
    LayoutWitnessFlush {
        seq: u64,
    },
    /// The download notice's display window ended (0.32.3;
    /// coordinator-owned 0.34): fired by the one-shot timer
    /// thread the app arms when a coordinator notice opens
    /// (the cookie timeout's pattern). Carries the notice's
    /// sequence number — a newer notice is never retired by
    /// an older notice's timer (the coordinator checks).
    DownloadNoticeExpired {
        seq: u64,
    },
    DroppedPaths(Vec<PathBuf>),
    ServicesUpdated(ScanOutcome),
    /// A view's presentation proof arrived (revamp2): the
    /// in-page double-`requestAnimationFrame` probe the
    /// gate armed at show time answered through the
    /// content IPC channel, carrying the gate epoch it was
    /// armed with. The arm correlates it against the
    /// CURRENT pending gate (`core::visibility::
    /// gate_ack_verdict`) — a stale epoch releases
    /// nothing. See `App::on_paint_ack`.
    PaintAck {
        tab: u64,
        epoch: u64,
    },
    /// The presentation gate's timer fired (revamp2): armed
    /// at `core::visibility::GATE_TIMEOUT` on every gated
    /// show, and at the floor after an early ack. Carries
    /// the gate epoch; a superseded epoch does nothing.
    /// The arm is the gate's bound — proof or timeout, the
    /// retire it releases is logged either way.
    GateTimer {
        epoch: u64,
    },
    /// The delayed real hide's timer fired (revamp2): a
    /// tab's HWND was hidden `REAL_HIDE_DELAY` ago under
    /// this sequence number. The arm applies the real
    /// controller hide (+ Low memory target) only when
    /// `core::visibility::real_hide_fires` confirms the
    /// tab is still hidden, still background, and the
    /// sequence is still current (any show/hide since the
    /// arm supersedes it).
    RealHide {
        tab: u64,
        seq: u64,
    },
    /// Warm the spare pool (revamp2): posted after startup's
    /// first reveal and after every adoption. The arm is
    /// idempotent and single-flight — a spare that exists
    /// or is already warming makes it a no-op. The spare is
    /// built on THIS turn, never inside a click's turn.
    WarmSpare,
    /// Destroy one graveyard entry on this later turn
    /// (revamp2): posted by `close_tab` when the parked
    /// view was already HWND-hidden with its handover
    /// settled (a background close, or an immediate-retire
    /// close). The arm re-checks `graveyard_destroy_due`
    /// before dropping anything.
    DestroyDying {
        id: u64,
    },
    /// A WebView2 process failed (revamp 01 G1/R1): sent
    /// by the raw ProcessFailed registration in
    /// `attach_process_failed`, carrying only the compact
    /// facts read from that event's own args. `tab` is
    /// `None` for the chrome view. The arm classifies the
    /// kind and decides the recovery through
    /// `core::procfail` — recovery never runs inside the
    /// handler itself.
    ProcessFailed {
        tab: Option<u64>,
        kind: i32,
        reason: i32,
        exit_code: i32,
        description: String,
    },
    /// The shared environment's browser process exited
    /// (revamp 01 G1/R1): sent by the registration in
    /// `attach_browser_process_exited`. Log-only — the
    /// per-view [`UserEvent::ProcessFailed`] events drive
    /// recovery; this is the environment-level witness
    /// that the whole process group went down.
    BrowserProcessExited {
        kind: i32,
        process_id: u32,
    },
    /// The reveal watchdog's timer fired (revamp 02
    /// G4/R4): a fresh tab was activated reveal-pending
    /// and neither its first page-load event nor its
    /// navigation verdict arrived within
    /// `core::visibility::REVEAL_TIMEOUT`. `seq` is the
    /// arming sequence — a timer whose seq no longer
    /// matches the app's current one was superseded by a
    /// newer activation's arm and is ignored.
    RevealWatchdog {
        tab: u64,
        seq: u64,
    },
    /// Ctrl+Shift+T was pressed while a CONTENT webview
    /// held focus (revamp 02 R1): the accelerator
    /// registration forwards it; the arm reopens the most
    /// recently closed tab, exactly like the chrome's own
    /// Ctrl+Shift+T (which rides the tab-command path).
    ReopenClosedTab,
    /// Ctrl+T was pressed while a CONTENT webview held
    /// focus: the accelerator registration forwards it;
    /// the arm opens a new tab through the same path the
    /// chrome's own Ctrl+T command takes.
    NewTabShortcut,
    /// Ctrl+W was pressed while a CONTENT webview held
    /// focus: the accelerator registration forwards it;
    /// the arm closes the ACTIVE tab, exactly like the
    /// chrome's own Ctrl+W command.
    CloseTabShortcut,
    /// Ctrl+Tab / Ctrl+Shift+Tab was pressed while a
    /// CONTENT webview held focus: the accelerator
    /// registration forwards it with the direction the
    /// shift state selects (+1 forward, -1 back); the arm
    /// cycles tabs, exactly like the chrome's own chord.
    CycleTabShortcut {
        dir: i32,
    },
    /// Ctrl+L was pressed while a CONTENT webview held
    /// focus: the accelerator registration forwards it;
    /// the arm raises the one-shot address-focus hint and
    /// moves focus to the chrome, so the chrome focuses
    /// and selects the address input — the same end state
    /// as the chrome document's own Ctrl+L handler.
    FocusAddressShortcut,
    /// Chrome handshake watchdog : fired ~2.5 s after a
    /// chrome WebView of generation `gen` was created. If that
    /// generation never sent its `ready` command, the chrome is
    /// recreated once; a second miss escalates to a native dialog.
    ChromeWatchdog(u64),
    /// Roots whose files changed. The SSE broadcasts already fired at
    /// `broadcast_at`; tabs that began (re)loading after that moment
    /// reloaded themselves and are skipped by the fallback.
    FilesChanged {
        roots: Vec<u64>,
        broadcast_at: Instant,
    },
    /// The Shield's filter lists finished compiling on the
    /// background thread : the engine is installed in
    /// the shared runtime and already deciding requests; this
    /// event only lets the app push the cosmetic script into
    /// pages that loaded before it existed and refresh the shell.
    ShieldReady,
    /// One request was blocked : the counters already
    /// moved in the shared runtime; this only refreshes the
    /// shell's chip (signature-gated, so floods cost nothing).
    ShieldBlocked,
    /// One request was Lite-blocked (v25): same deal — counters
    /// moved in the Lite runtime; refresh the shell's Lite chip.
    LiteBlocked,
    /// The scriptlet payload in one tab reported prune counts
    /// : a diagnostic hint from page context — the
    /// items feed capped sample log lines only, never counters.
    ShieldPrune {
        tab: u64,
        items: Vec<PruneItem>,
    },
    /// A tab's Lite gate designated its chosen video
    /// : a payload-free hint from page context. The
    /// handler validates the sender (a live, public, non-start
    /// content tab with Lite on) before the tab's chosen flag
    /// is set in the Lite runtime; the flag's only effect is
    /// as a `filterpipe` fact.
    LiteChosen {
        tab: u64,
    },
    /// Polish F6: a tab's Lite gate released a STALE chosen
    /// designation (the chosen element left the document).
    /// Payload-free twin of `LiteChosen`; the handler applies
    /// the same sender discipline, then clears the tab's
    /// chosen flag so its Media exemption drops.
    LiteUnchosen {
        tab: u64,
    },
    /// The scriptlet payload in one tab reported MEASURED
    /// pruned payload (0.30): exact serialized bytes of ad
    /// subtrees pruned in-page, plus the subtree count. Unlike
    /// `ShieldPrune` (diagnostic-only), this feeds the savings
    /// book — so the handler validates the sender exactly like
    /// `LiteChosen`'s (Shield on, live public non-start tab)
    /// and the book applies its own rate/bounds gates before
    /// recording.
    ShieldPruned {
        tab: u64,
        bytes: u64,
        events: u64,
    },
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

struct Tab {
    id: u64,
    /// The tab's WebView. `None` when creation failed :
    /// the tab exists in the strip with its failure reason and can be
    /// retried via Reload or closed — the rest of the app lives on.
    view: Option<WebView>,
    /// Creation failure reason, when `view` is `None`.
    failed: Option<String>,
    /// Polish F21: this tab's process failed and recovery
    /// was spent (budget-exhausted) or a background death was
    /// recovered — a per-tab signal the snapshot carries so a
    /// dead background tab is not invisible. Cleared on the
    /// next successful load of the tab.
    proc_failed: bool,
    is_start: bool,
    /// True when this tab is the Downloads page (0.33):
    /// `pico://downloads`, classified live through
    /// `live_downloads_tabs` like `is_start` is through its
    /// set.
    is_downloads: bool,
    /// True when this tab is the History page (0.41.0):
    /// `pico://history`, classified live through
    /// `live_history_tabs` like `is_downloads` is through
    /// its set.
    is_history: bool,
    /// The tab's navigation epoch (0.34): the count of real
    /// page commits this tab has applied, bumped ONLY at
    /// the single commit point in `apply_url_event`
    /// (`HistEffect::Commit`) — never for a swallowed
    /// download finish, which returns before the reducer
    /// runs. A download capture records the epoch at
    /// capture time; the coordinator revalidates the tab's
    /// fate against it at landing — a tab whose epoch moved
    /// has committed a real page since and is the user's
    /// tab now. (This is 0.33's `commits` counter under its
    /// coordinator name; the 0.33 navigation guard and
    /// finish-swallow marker it worked beside are gone —
    /// the coordinator's capture records own that state
    /// now.)
    nav_epoch: u64,
    /// The tab's current URL — a MIRROR of `urlstate`'s live
    /// value. Every write goes through
    /// the reducer (`App::apply_url_event`); the snapshot and
    /// Teleport read this field, the reducer owns it.
    url: String,
    /// The URL state machine : the single
    /// source of truth for this tab's URL. Commits, SourceChanged
    /// events and observer notes all feed it, in arrival order.
    urlstate: UrlState,
    title: String,
    loading: bool,
    /// Static-server root currently shown, if any (live-reload scope).
    root_id: Option<u64>,
    /// True when this tab *holds* a reference on `root_id` (it opened
    /// the folder); false when it merely borrowed the root by
    /// navigating to a served URL. Only holders release.
    root_held: bool,
    /// Reconciled session-history state machine.
    hist: TabHistory,
    /// When the current/last load started (SSE live-reload fallback).
    last_load_start: Option<Instant>,
    /// True when this tab's WebView was built with the Shield's
    /// document script (scriptlets + cosmetics,
    /// document-start script. Tabs built before the
    /// lists finished compiling (or while the Shield was off)
    /// get the script pushed per load instead.
    doc_start_script: bool,
    /// Whether a CommitStart has been applied for the document
    /// currently loading. Set by
    /// `apply_url_event` on CommitStart, consumed by
    /// CommitFinish: a finish WITH a preceding start must not
    /// clear a Lite chosen designation made during that
    /// document's load; a finish WITHOUT one (orphan) still
    /// clears, as every commit did through 0.30.
    commit_started: bool,
    /// True when this tab was opened by a PAGE (the
    /// new-window/popup adoption path), not by the user
    /// (0.32.4). Runtime-only: tabs are rebuilt every
    /// session, nothing persists it. Cleared the moment
    /// the tab commits a real page of its own — from then
    /// on it is a normal tab.
    adopted: bool,
    /// The tab's pending global-history visits (0.41.2;
    /// id-keyed queue):
    /// navigations that have committed (their
    /// ContentLoading candidate arrived) but whose
    /// completion verdicts have not been processed yet.
    /// Candidates and verdicts pair BY NAVIGATION ID —
    /// the ContentLoading registration queues
    /// `(nav_id, url)` here and the NavigationSettled arm
    /// decides the candidate carrying ITS nav_id (see
    /// `core::navstore::PendingVisit`). Runtime-only,
    /// like the rest of the tab's navigation state.
    pending_visit: navstore::PendingVisit,
    /// The next navigation on this tab was submitted
    /// from the address bar / a suggestion pick (revamp
    /// 03, R2): set by `navigate_active`, consumed by
    /// the first `NavCandidate` that follows, and
    /// stashed on the pending-visit candidate so the
    /// record path can count the visit as typed. Link
    /// clicks, reloads and page-initiated navigations
    /// never set it.
    typed_next: bool,
    /// The current unsettled navigation's URL chain
    /// (0.35, WS2): every URL the in-flight navigation
    /// has occupied — its initial target (the
    /// `CommitStart` URL) plus each redirect hop observed
    /// through SourceChanged while the tab is loading.
    /// Maintained in `apply_url_event` (see its chain
    /// block for the event-by-event rule): a CommitStart
    /// RESETS it to that Start's URL, a Source URL
    /// observed while loading APPENDS (consecutive
    /// duplicates deduped), and a real CommitFinish
    /// CLEARS it — the navigation settled into a page, so
    /// the record must hold nothing from it for the next
    /// navigation. A download capture assembles its
    /// `CaptureFacts.chain` from this record: through
    /// 0.34 the capture carried only the post-redirect
    /// URI while the tab's live URL stayed on the
    /// pre-redirect hop, and the fate gate's exact match
    /// between the two could never pass for a redirected
    /// navigation.
    pending_chain: Vec<String>,
    /// The tab's `adopted` flag AS OF the pending
    /// navigation's start (0.35, WS2): snapshotted when
    /// the chain resets (and when its first Source hop is
    /// recorded). A real Commit CLEARS `adopted`, so a
    /// captured navigation whose own Finished landed
    /// BEFORE the capture (the WebView2Feedback-#5172
    /// shape) has already cleared the live flag when the
    /// capture reads its facts — this snapshot is where
    /// `on_download_starting` recovers the origin the
    /// navigation actually started with. A CommitFinish
    /// clears `pending_chain` but deliberately NOT this
    /// snapshot: it still describes the navigation that
    /// just settled, which is exactly the one a
    /// just-late capture belongs to. The next
    /// navigation's start overwrites it.
    pending_adopted: bool,
    /// True while this tab's view is FRESH (0.41.3): built
    /// (by `add_tab` or `retry_tab_view`) but its first load
    /// has not started, so its controller has never composed
    /// a frame and showing it would flash the themed
    /// background while it catches up. While the flag is set
    /// on the ACTIVE tab, the previously visible view stays
    /// on screen; the tab's first page-load event reveals it
    /// (`App::reveal_pending_tab`). The flag clears at that
    /// reveal, when the tab's load starts in the background,
    /// and when another tab is activated (the pending tab is
    /// then an ordinary background tab). A tab with no view
    /// never carries it. See `core::visibility`.
    reveal_pending: bool,
    /// True while this record is the parked SPARE (revamp2):
    /// a real start tab, built and painted in the
    /// background, waiting to be adopted by a new-tab
    /// request. Parked records are projected out of the
    /// tab strip, out of the visibility facts, out of the
    /// close-successor arithmetic and out of tab cycling;
    /// the record is always the LAST element of the tab
    /// vec (the invariant the move arithmetic relies on).
    /// Adoption clears the flag and the tab is ordinary
    /// from that instant. See `App::adopt_spare`.
    parked: bool,
    /// Whether this tab's view container HWND is currently
    /// shown (revamp2): the shell's own record of the HWND
    /// half of visibility, maintained by the show/hide
    /// primitives (the controller half is deliberately not
    /// mirrored — it stays TRUE for every live view until
    /// the delayed real hide). The graveyard's destroy
    /// verdict and the real-hide arm read it: a view whose
    /// HWND is shown is presenting (or covered by one that
    /// is) and must never be destroyed or really hidden.
    hwnd_shown: bool,
    /// Whether this tab's view has EVER proven presentation
    /// (revamp2): set when a gate ack names this tab. The
    /// gate's timeout action reads it — a never-presented
    /// view earns the one-shot #1077 visibility re-assert,
    /// a proven one does not (`core::visibility::
    /// gate_timeout_action`).
    presented_once: bool,
    /// The tab's visibility sequence (revamp2): bumped on
    /// every HWND show and hide of this tab's view. The
    /// delayed real hide arms with the sequence at hide
    /// time; any later show or hide supersedes the arm.
    vis_seq: u64,
}

impl Tab {
    fn view(&self) -> Option<&WebView> {
        self.view.as_ref()
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

/// The shared WebView2 environment's slot type (revamp
/// 01 G2/R2): the real COM interface type on Windows, a
/// never-populated placeholder off Windows so the App
/// struct and its construction need no cfg splits.
#[cfg(windows)]
type SharedEnv = Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment>;
#[cfg(not(windows))]
type SharedEnv = Option<()>;

/// The shell's pending presentation gate (revamp2): the
/// record `core::visibility`'s verdicts judge. Installed
/// by a gated show, released by the target's paint ack
/// (or the bounded timeout), and cleared — never
/// released — by any newer activation plan, whose own
/// gate (if any) replaces it. `shown_at` is the show's
/// Instant: every elapsed the verdicts consume is
/// measured from it, and the release log line reports
/// it, so the PC witness reads ack/timeout timings
/// straight from pico.log.
struct PendingGateState {
    gate: visibility::PendingGate,
    shown_at: Instant,
    /// The target's ack arrived before the floor: the
    /// release is armed for the floor and still counts
    /// as an Ack release.
    acked: bool,
    /// When the ack arrived (revamp2): the release log
    /// line reports ack ms measured from `shown_at`.
    ack_at: Option<Instant>,
    /// The gate already spent its one #1077 re-assert
    /// (see `core::visibility::gate_timeout_action`).
    reasserted: bool,
}

/// One parked closed tab (revamp2): the whole Tab record,
/// view included, moved out of the tab vec by `close_tab`
/// instead of being dropped in the close turn. The view
/// is destroyed only when `core::visibility::
/// graveyard_destroy_due` holds for it. `successor` is
/// the tab whose activation replaced this one on screen;
/// `handover_settled` turns true when a presentation
/// gate release hides the parked view (the successor's
/// own release, or any later release whose retire hid
/// it), or at park time when the view was already hidden
/// and no gate was needed (a background close).
/// `parked_at` times the destroy log line.
struct DyingTab {
    successor: u64,
    handover_settled: bool,
    parked_at: Instant,
    tab: Tab,
}

struct App {
    window: Rc<Window>,
    web_ctx: WebContext,
    chrome: WebView,
    tabs: Vec<Tab>,
    /// The close graveyard (revamp2): closed tabs whose
    /// views still exist, awaiting their destroy verdict.
    /// Declared AFTER `tabs` so it drops AFTER them at
    /// shutdown (fields drop in declaration order — first
    /// declared, first dropped — so the graveyard's views
    /// are destroyed after the tab views, last of all, when
    /// nothing is presenting anyway; research 09 §5.6).
    graveyard: Vec<DyingTab>,
    active: u64,
    next_tab_id: u64,
    server: FileServer,
    persist: PersistState,
    /// The state this process loaded at startup (REMASTER
    /// 04-F1): the baseline `save_state`'s two-process
    /// merge compares against, so a field this process
    /// never changed can take the other process's newer
    /// on-disk value instead of rewinding it. Updated to
    /// the merged value after every save.
    persist_baseline: PersistState,
    shared: Shared,
    proxy: EventLoopProxy<UserEvent>,
    watchers: HashMap<u64, notify::RecommendedWatcher>,
    watch_tx: std::sync::mpsc::SyncSender<(u64, Vec<PathBuf>)>,
    dedupe: Dedupe,
    services_count: usize,
    /// Non-qualifying local listeners.
    others_count: usize,
    /// The downloads coordinator (0.34): the pure core state
    /// machine that owns downloads coordination — capture
    /// triage and tab fate, the cookie race, the notice
    /// machine, command dispatch — over the real manager
    /// through the `dlbackend` adapter. The app feeds it
    /// events and executes the `DlEffect`s it returns; the
    /// 0.32–0.33 app-side patch stack it replaces (pending
    /// downloads, the notice fields, the status-diff map)
    /// is gone. Constructed once at startup with the
    /// resolved downloads folder (inside the manager) and
    /// the persisted downloads settings.
    dl: Coordinator<crate::dlbackend::ManagerBackend>,
    /// Whether the Downloads panel is open (0.32): same overlay
    /// mechanics as Teleport's and the picker's panels, and
    /// mutually exclusive with them — opening one closes the
    /// others. App-owned UI state; the coordinator only
    /// REQUESTS opens/closes through its effects.
    downloads_panel_open: bool,
    /// The coordinator notice sequence the app last armed an
    /// expiry timer for (0.34): a notice is armed exactly
    /// once per sequence, when it is first seen open after
    /// executing effects — an older timer can never retire
    /// a newer notice because the coordinator seq-checks
    /// expiry itself.
    dl_notice_armed_seq: u64,
    /// Signature of the last Downloads-page push (0.33):
    /// (snapshot version, settings tuple) hashed — a
    /// gated-out push costs one hash, like the chrome
    /// snapshot's. (0.35.1: theme left this hash — data
    /// pushes no longer carry theme at all.)
    last_dl_page_sig: u64,
    /// Signature of the last Downloads-card push to the
    /// start tabs (0.35.1): a hash of the serialized card
    /// JSON, so `push_state` re-sends the card only when
    /// the card itself changed — speed ticks move it at
    /// the popover's cadence, idle pushes cost one hash.
    last_dl_card_sig: u64,
    /// Signature of the last snapshot actually sent (
    /// A1-M1): a cheap hash over the snapshot's primitive fields,
    /// computed BEFORE any snapshot construction, so a gated-out
    /// push costs a few hashes — not a themes-catalogue clone, a
    /// QR-matrix clone, and a full JSON serialization.
    last_snap_sig: u64,
    /// Whether the current chrome generation has received the
    /// picker catalogue (research 08 G5/R6): the catalogue is
    /// a process constant, so it rides only the FIRST snapshot
    /// of each chrome generation; later snapshots omit the
    /// field and the chrome keeps the catalogue it has.
    themes_sent: bool,
    /// Chrome shell health : generation of the current
    /// chrome WebView (incremented on recreation), whether its
    /// `ready` handshake arrived, whether the first snapshot push was
    /// logged, and whether the single recreation has been spent.
    chrome_gen: u64,
    chrome_ready: bool,
    chrome_snapshot_logged: bool,
    chrome_recreated: bool,
    /// The explicit user agent set on every content WebView
    /// : composed once at startup
    /// from the installed WebView2 runtime's version
    /// (`core::media::compose_user_agent`).
    user_agent: String,
    /// Per-tab media-probe log budgets, shared with
    /// every content WebView's response-received handler.
    probe_budget: Arc<Mutex<MediaProbeBudget>>,
    /// The Shield runtime : shared with every content
    /// WebView's request handler. The engine is installed by the
    /// background compile thread; until then (and whenever the
    /// Shield is off) requests pass untouched.
    shield: Arc<ShieldRuntime>,
    /// ROUND 3 SH-2: the wake slot shared with the Shield
    /// list-acquire thread; `toggle_shield` signals it so
    /// the thread's waits (for the toggle, and the retry
    /// backoff) are interruptible by a toggle flip.
    shield_wake: Arc<ShieldWake>,
    /// The savings book (0.30): exact blocked counts,
    /// calibrated byte/time credits, the response ledger and
    /// the Shield's exact pruned-payload figures, shared with
    /// every content WebView's request handler and response
    /// observer. In-memory authoritative; `save_state` mirrors
    /// its lifetime half into `persist.stats` (and the legacy
    /// `persist.blocked_total` mirror) at the normal save
    /// points.
    stats: Arc<pico_core::core::stats::StatsBook>,
    /// Signature of the last stats view pushed to the start
    /// tabs (0.30): the band re-renders only when a figure
    /// actually moved, so block floods cost one hash.
    last_stats_sig: u64,
    /// Lite Mode runtime (v25): shared with every content
    /// WebView's request handler, consulted strictly after the
    /// Shield's decision.
    lite: Arc<LiteRuntime>,
    /// The latest Teleport resolution for the active tab (v25),
    /// computed on demand by the chrome's `teleport` command and
    /// cleared whenever the active tab changes. Rides the
    /// snapshot; the chrome renders the panel from it.
    teleport: Option<TeleportSnap>,
    /// Whether the Teleport panel is open (v25): while true the
    /// chrome rect grows by the panel height (an overlay — the
    /// content rect never moves; see core::layout).
    teleport_panel_open: bool,
    /// Monotonic counter bumped at every `teleport` assignment
    /// : the snapshot signature folds this in
    /// instead of hashing/cloning the QR matrix per push.
    teleport_version: u64,
    /// Whether the theme picker panel is open (v27): same
    /// overlay mechanics as Teleport's panel, and mutually
    /// exclusive with it — opening one closes the other.
    palette_panel_open: bool,
    /// Pico's own context menu (0.34.1): the one open menu's
    /// stored state, or None. An overlay like the panels —
    /// while it is open the chrome rect grows to contain the
    /// card (see chrome_phys) — and mutually exclusive with
    /// them: opening it closes every panel through the one
    /// funnel, and opening any panel clears it.
    context_menu: Option<CtxMenuState>,
    /// The tab strip's context menu (0.41.0): the one open
    /// tab menu's stored state, or None. An overlay like
    /// the content menu's — while it is open the chrome
    /// rect grows to contain the card (see chrome_phys) —
    /// and mutually exclusive with the panels and the
    /// content menu through the one funnel.
    tab_menu: Option<TabMenuState>,
    /// The one shared WebView2 environment (revamp 01
    /// G2/R2): taken from the chrome view at startup (the
    /// first view built) and adopted again on every chrome
    /// recreation; every content builder receives it via
    /// `with_environment`, so all views share ONE
    /// environment object over the one user-data folder
    /// instead of wry minting a fresh environment object
    /// per view. The COM reference each view holds keeps
    /// its environment alive, so a chrome recreation never
    /// strands existing content views — they keep the
    /// (still live) environment they were built on, and
    /// only NEW views adopt the replacement. The type is
    /// a WebView2 COM interface on Windows and a unit
    /// placeholder elsewhere (see `SharedEnv` below), so
    /// the field itself needs no cfg.
    shared_env: SharedEnv,
    /// The closed-tab stack (revamp 02 G2/R1): the last
    /// few closed tabs (URL + title + strip index),
    /// in-memory only, recorded by `close_tab` under the
    /// new-Pico credential screen (`core::tabcmd`), and
    /// consumed by the reopen paths (Ctrl+Shift+T, the
    /// tab menu's Reopen Closed Tab row).
    /// Polish F9/F11: the shell notice — a one-line user
    /// message riding the snapshot to the chrome's existing
    /// toast pill (the downloads toast element), for refusals
    /// that otherwise change nothing visible (tab cap,
    /// bookmark cap). (seq, kind, text): kind distinguishes
    /// the refusal ("tab-cap" / "bookmark-cap").
    shell_notice: Option<(u64, String, String)>,
    shell_notice_seq: u64,
    /// Polish F7: whether a Shield engine is actually
    /// installed (lists compiled). The snapshot carries it so
    /// the chrome can say "lists missing — not protecting"
    /// instead of claiming ON. Updated by the Shield thread's
    /// ShieldReady events (sent only on an actual install —
    /// and re-sent by the retry loop when one lands).
    shield_available: bool,
    closed_tabs: tabcmd::ClosedTabStack,
    /// One-shot suppression of the closed-tab record
    /// (revamp 02 R1): set by `open_tab_in_new_pico`
    /// immediately before its MoveAndClose `close_tab` —
    /// a tab that MOVED to a new Pico was not "closed"
    /// and must not land in the undo stack. Consumed
    /// (read and cleared) at the top of `close_tab`.
    suppress_closed_record: bool,
    /// The reveal watchdog's arming sequence (revamp 02
    /// G4/R4): bumped on every arm; a timer event whose
    /// seq no longer matches was superseded and is
    /// ignored, so at most one watchdog is ever live.
    reveal_watchdog_seq: u64,
    /// The pending presentation gate (revamp2): at most
    /// one is ever live — a gated show installs it, a
    /// newer activation plan clears it. While it is
    /// pending, NO view is hidden and NO graveyard view
    /// is destroyed on its account: the gate is the only
    /// road to a retire.
    pending_gate: Option<PendingGateState>,
    /// The gate epoch counter (revamp2): bumped on every
    /// gated show; the correlation token the paint ack
    /// and the gate timer carry back.
    gate_epoch: u64,
    /// The spare pool's single-flight flag (revamp2): a
    /// warm is in progress (its build is synchronous, so
    /// this only ever spans one event-loop turn — the
    /// flag makes the deferred WarmSpare arm idempotent
    /// even when several posts queue up).
    spare_warming: bool,
    /// Process-failure recovery bookkeeping (revamp 01
    /// G1/R1): per view key (tab id; 0 = the chrome), the
    /// count of failures seen inside the current
    /// `core::procfail` window and the window's start.
    /// Every failure counts (even LogOnly ones — the
    /// unresponsive policy strikes on them). Bounds
    /// recovery so a crash-looping page cannot spin
    /// reloads forever.
    proc_recovery: HashMap<u64, (u32, Instant)>,
    /// One-shot address-focus hint : set
    /// when a fresh tab is created via the new-tab paths (the +
    /// button, Ctrl+T, the startup tab, a chrome (re)creation
    /// landing on a start tab); the next snapshot carries it as
    /// `focus_addr` and the chrome focuses + selects the address
    /// input. Consumed by push_state so it fires exactly once.
    pending_focus_addr: bool,
    /// The live set of start-tab ids,
    /// shared with the WebView navigation handlers so their
    /// start-tab classification follows CONVERSION: when a start
    /// tab converts in place it leaves this set, and its
    /// handler stops treating it as a start tab from that
    /// moment. (Through v25 the handlers captured `is_start` at
    /// build time, which made conversion impossible.)
    live_start_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// The live set of Downloads-page tab ids (0.33): the
    /// mirror of `live_start_tabs` for `pico://downloads`,
    /// shared with the WebView navigation / IPC handlers so
    /// their downloads classification is live, not the
    /// build-time flag.
    live_downloads_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// The bookmarks+history store (0.41.0): the user's
    /// navigation record, owned by `core::navstore`,
    /// loaded at startup from `nav.json` in the Pico home
    /// and saved through `save_nav` on every mutation.
    nav: NavStore,
    /// The favicon cache (0.41.2): one icon per web host
    /// under `<Pico home>/icons/`, owned by `core::icons`;
    /// the payload builders read its URI map and the
    /// `FaviconReceived` arm stores through it.
    icons: IconCache,
    /// The live set of History-page tab ids (0.41.0): the
    /// mirror of `live_downloads_tabs` for `pico://history`.
    live_history_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// Whether the address-bar suggestions dropdown is
    /// open (0.41.0): app-owned like the panels' state —
    /// the chrome paints the dropdown from the answer push,
    /// and while this is set the chrome rect grows by
    /// `layout::suggestions_h()` to contain it. Set when a
    /// `suggestions-query` is answered; cleared by the
    /// chrome's `suggest_close`, by navigation, and by tab
    /// switches.
    suggest_open: bool,
    /// Signature of the last nav push to the start tabs:
    /// the (nav_rev, icon_rev) pair packed by
    /// `nav_push_sig` (0.41.2; through 0.41.1 a hash of
    /// the serialized payloads, which cost a full JSON
    /// build on every call just to usually discard it).
    last_nav_sig: u64,
    /// Signature of the last History-page push (0.41.0):
    /// the same packed pair as `last_nav_sig`.
    last_hist_page_sig: u64,
    /// Nav-store revision (0.41.2): bumped at EVERY
    /// shell mutation of the nav store. The census is
    /// small and complete — the store's only mutators
    /// are record_visit, note_title, toggle_bookmark,
    /// remove_bookmark, remove_history and
    /// clear_history; every shell call site observes
    /// the change (five branch on the returned bool;
    /// toggle_bookmark's one no-mutation path — an
    /// unrecordable URL — is unreachable from its sole
    /// caller, which refuses those first; clear runs
    /// only on a non-empty store); the shell never
    /// writes the store's fields directly and never
    /// replaces the store after startup. A missed bump
    /// would freeze the start/history live pushes, so
    /// a new mutation path MUST bump this (see
    /// BUILD_NOTES 0.41.2).
    nav_rev: u64,
    /// Coalesced nav saves (revamp 03, R4): `save_nav`
    /// marks the store dirty and writes at most once
    /// per [`NAV_SAVE_COALESCE_MS`]; `nav_dirty` is the
    /// pending-write flag and `nav_last_save_ms` the
    /// wall time of the last completed write. Flush
    /// points (tab close, app close, the coalesce
    /// window expiring on any later shell beat) call
    /// `flush_nav_save`, so a clean exit never loses a
    /// record; a crash inside the window loses at most
    /// the last second of visits — the bounded,
    /// standard batching cost both reference browsers
    /// also pay. The merge-on-save + tombstone
    /// semantics are untouched: the flush IS
    /// `save_merged`, exactly as before, just not once
    /// per keystroke-paced mutation.
    nav_dirty: bool,
    nav_last_save_ms: u64,
    /// Perf (Lane D, F4): the shared start-page mirror
    /// (`shared.nav_bookmarks` / `nav_recent`) is stale —
    /// set when `push_nav_to_start_tabs` early-outs because
    /// no live start tab exists, cleared when the mirror is
    /// rebuilt (a start tab appearing, activating, or a
    /// forced push). While set, no JSON is built for start
    /// tabs that do not exist.
    nav_mirror_dirty: bool,
    /// Perf (Lane D, F5): the downloads status signature
    /// (task ids + statuses + unseen-failed + notice) at
    /// the last executed DownloadsChanged push, and the
    /// wall time of the last progress-only push — the
    /// 1 Hz coalesce clock for progress ticks when no
    /// downloads surface is visible.
    dl_status_sig: u64,
    dl_last_progress_push_ms: u64,
    /// Perf (Lane D, F6): layout-witness rate limiting —
    /// the wall time of the last witness line actually
    /// logged, the newest suppressed signature waiting for
    /// the trailing flush, and the flush timer's sequence
    /// (a superseded timer is a no-op, like the reveal
    /// watchdog's).
    layout_witness_last_ms: u64,
    layout_witness_pending: Option<String>,
    layout_witness_seq: u64,
    layout_witness_armed: bool,
    /// Icon-cache revision (0.41.2): bumped when a
    /// favicon is freshly stored, so the nav payloads
    /// (which inline icon data URIs) re-push. Packed
    /// with `nav_rev` by `nav_push_sig`.
    icon_rev: u64,
    /// Last layout signature logged : the
    /// layout witness line is written when the computed geometry
    /// changes, so pico.log can answer "what rects did the shell
    /// actually apply" without logging every pass.
    last_layout_sig: String,
    /// One-shot shell navigation expectations (
    /// A6-F2), keyed PER TAB (through
    /// 0.32 a single global slot meant arming tab B silently
    /// disarmed tab A): `tab_id → exact URL` the shell itself
    /// most recently submitted for that tab from USER-TYPED
    /// text. A same-tab navigation to a credentialed
    /// (userinfo) URL is allowed only when it matches this
    /// exactly; the expectation is consumed by the first
    /// navigation event for that tab, matched or not.
    /// Page-initiated credentialed navigations never set it,
    /// so they never match — typed credentialed URLs stay
    /// allowed as the user's own act, page-minted ones are
    /// denied. Shared (like `live_start_tabs`) because the
    /// synchronous navigation handlers — not the event loop —
    /// consume it.
    expected_nav: std::sync::Arc<Mutex<std::collections::HashMap<u64, String>>>,
    /// Credentialed-URL ADOPTION markers (
    /// P3-1): `tab_id → exact URL` set by the navigation
    /// handler at the moment it ALLOWS a userinfo navigation
    /// on the expectation match. `on_page_load` re-checks
    /// only the scheme allowlist, so without this marker a
    /// credentialed URL arriving via a server redirect
    /// (which may not re-run the navigation handler as a
    /// fresh user gesture) would be ADOPTED into tab state /
    /// the address bar without ever passing the expectation
    /// gate. A load carrying userinfo is adopted only when
    /// it equals the marker; a load without userinfo clears
    /// the tab's marker.
    userinfo_adopt: std::sync::Arc<Mutex<std::collections::HashMap<u64, String>>>,
}

/// The Teleport payload as the chrome consumes it (v25): the
/// resolution kind as a wire label, the URL to show (empty for
/// not-teleportable), the researched panel note, and the QR
/// module matrix as `"1"`/`"0"` row strings (empty when there is
/// no encodable URL or the URL exceeds QR capacity — the note
/// then says so and the URL stays copyable as text).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TeleportSnap {
    url: String,
    note: String,
    matrix: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TabSnap {
    id: u64,
    title: String,
    url: String,
    loading: bool,
    start: bool,
    failed: bool,
    /// Polish F21: a process failure hit this tab (see
    /// `Tab::proc_failed`); the chrome reuses the failed-tab
    /// visual language for it.
    proc_failed: bool,
}

/// One palette as the chrome's picker consumes it (v27): the
/// id the `theme_set` command sends back, the display name,
/// and the six palette hexes for the card's dots — all from
/// the one table in core::themes.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ThemeSnap {
    id: String,
    name: String,
    slots: Vec<String>,
}

/// The picker catalogue, built once from the static palette
/// table — it cannot change at runtime, so it
/// is shared by reference instead of being rebuilt (and cloned)
/// on every snapshot.
fn themes_snap() -> &'static Vec<ThemeSnap> {
    static THEMES_SNAP: std::sync::OnceLock<Vec<ThemeSnap>> = std::sync::OnceLock::new();
    THEMES_SNAP.get_or_init(|| {
        pico_core::core::themes::PALETTES
            .iter()
            .map(|p| ThemeSnap {
                id: p.id.to_string(),
                name: p.name.to_string(),
                slots: p.slots.iter().map(|s| s.to_string()).collect(),
            })
            .collect()
    })
}

/// Pico's own context menu state (0.34.1): the ONE open
/// menu — the tab it was raised on, the target facts it was
/// built from (its picks execute against these stored facts,
/// not against whatever the page did since), its window-DIP
/// top-left as resolved by `core::layout::ctx_menu_pos`, and
/// the item rows `core::ctxmenu::menu_items` decided.
/// App-owned UI state like the panels': it lives in exactly
/// one place, closes through the one panel funnel, and any
/// panel opening supersedes it (as it supersedes them).
struct CtxMenuState {
    tab: u64,
    target: pico_core::core::ctxmenu::CtxTarget,
    x: f64,
    y: f64,
    items: Vec<pico_core::core::ctxmenu::CtxItem>,
}

/// The tab strip's context menu state (0.41.0, Workstream
/// C): the ONE open tab menu — the tab it was raised on,
/// its window-DIP top-left as resolved by
/// `core::layout::ctx_menu_pos` (the content menu's
/// geometry, shared), and the item rows
/// `core::tabcmd::tab_menu_items` decided. App-owned UI
/// state like the content menu's: it lives in exactly one
/// place, closes through the one panel funnel, and its
/// picks cross back as `core::tabcmd` bodies, never as
/// `ctx_pick` (that whitelist is the content menu's).
struct TabMenuState {
    tab: u64,
    x: f64,
    y: f64,
    items: Vec<pico_core::core::ctxmenu::CtxItem>,
}

/// The context menu as the chrome consumes it (0.34.1): the
/// card's window-DIP position plus the item rows — the
/// chrome draws exactly this and reports picks back by id.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CtxMenuSnap {
    x: f64,
    y: f64,
    items: Vec<CtxItemSnap>,
}

/// One context-menu row as the chrome consumes it (0.34.1):
/// the pick id (empty for a separator), the frozen label
/// and shortcut from core::ctxmenu's table, the enabled
/// gate, and the separator flag.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CtxItemSnap {
    id: String,
    label: String,
    shortcut: Option<String>,
    enabled: bool,
    sep: bool,
}

/// The context menu card's height for a stored item vec
/// (0.34.1): item rows and separator rows counted separately
/// — core::layout prices them differently.
fn ctx_menu_h_for(items: &[pico_core::core::ctxmenu::CtxItem]) -> f64 {
    let rows = items.iter().filter(|i| !i.sep).count();
    let seps = items.iter().filter(|i| i.sep).count();
    layout::ctx_menu_h(rows, seps)
}

/// Polish F9/F11: one shell notice as the chrome consumes
/// it — rendered into the existing downloads toast pill.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ShellNoticeSnap {
    seq: u64,
    kind: String,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snap {
    tabs: Vec<TabSnap>,
    active: u64,
    theme: String,
    /// The active palette id (v27) + the picker catalogue and
    /// the picker's open state.
    palette: String,
    /// The picker catalogue: a process constant behind a
    /// OnceLock, so a snapshot clone is a pointer (
    /// A1-M1). Sent only on a chrome generation's first
    /// snapshot (research 08 G5/R6) — `None` serializes as
    /// an absent field and the chrome's renderPicker keeps
    /// the catalogue it already holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    themes: Option<&'static Vec<ThemeSnap>>,
    palette_open: bool,
    /// Teleport's open state : the chrome syncs
    /// its panel from this exactly like `palette_open`, so a
    /// Rust-side close (navigation, tab switch, conversion) can
    /// no longer leave a stale panel painted in the chrome.
    teleport_open: bool,
    address: String,
    can_back: bool,
    can_forward: bool,
    services: usize,
    /// THE downloads data shape (0.34): the coordinator's
    /// snapshot, serialized with its frozen field names
    /// (`{version, tasks, active_count, failed_unseen,
    /// settings, notice, card}` — `card` added 0.35.1) —
    /// the same shape the downloads page's init/push JSON
    /// carries. Plus the panel's open state, which stays
    /// app-owned like the other panels'.
    downloads: pico_core::core::dlcoord::DlSnapshot,
    downloads_open: bool,
    /// Whether the ACTIVE tab's URL is bookmarked
    /// (0.41.0): the star's filled state, recomputed from
    /// the store on every snapshot.
    bookmarked: bool,
    /// Pico's own context menu (0.34.1), when one is open:
    /// the chrome draws the card from this and reports picks
    /// back as ctx_pick / ctx_close commands.
    context_menu: Option<CtxMenuSnap>,
    /// The tab strip's context menu (0.41.0), when one is
    /// open: the same card shape as the content menu's —
    /// the chrome draws it into its own element and
    /// reports picks back as `core::tabcmd` bodies.
    tab_context_menu: Option<CtxMenuSnap>,
    active_error: String,
    /// Shield state : on/off, requests blocked this
    /// session, and the active tab's own count.
    shield_on: bool,
    /// Polish F7: a Shield engine is actually installed.
    shield_available: bool,
    /// Polish F9/F11: the shell notice (see `App::shell_notice`),
    /// when one is showing.
    shell_notice: Option<ShellNoticeSnap>,
    blocked_total: u64,
    blocked_tab: u64,
    /// Lite Mode state (v25): on/off and this session's count.
    lite_on: bool,
    lite_blocked: u64,
    /// Teleport payload (v25) when the chrome asked for one.
    teleport: Option<TeleportSnap>,
    /// Address-focus hint : true on the
    /// one snapshot that follows a fresh tab's creation — the
    /// chrome focuses the address input and selects its text.
    focus_addr: bool,
    version: &'static str,
}

/// Convert a core device-pixel rect into a wry bounds rect. Physical
/// units end-to-end: what the tiling math computed is what the HWND
/// gets — no second rounding anywhere.
fn phys_to_rect(r: layout::PhysRect) -> Rect {
    Rect {
        position: PhysicalPosition::new(r.x, r.y).into(),
        size: PhysicalSize::new(r.w.max(1), r.h.max(1)).into(),
    }
}

/// The index of the parked spare in the tab vec, when one
/// exists (revamp2). The spare is always the LAST record;
/// the search is by flag, not position, so a broken
/// invariant degrades to "no spare" instead of corrupting
/// a real tab.
fn parked_index(tabs: &[Tab]) -> Option<usize> {
    tabs.iter().position(|t| t.parked)
}

impl App {
    /// Polish F9/F11: show a one-line shell notice through
    /// the chrome's existing toast pill and force the push
    /// (a refusal changes nothing else in the snapshot, so
    /// an unforced push would be signature-gated away — the
    /// F9 mechanism itself).
    fn set_shell_notice(&mut self, kind: &str, text: &str) {
        self.shell_notice_seq += 1;
        self.shell_notice = Some((self.shell_notice_seq, kind.to_string(), text.to_string()));
        self.push_state(true);
    }

    /// ROUND 3 (notice channel): clear the shell notice.
    /// The dismiss verb's handler; the kind-scoped variant
    /// below is for success paths. Clearing only mutates —
    /// the caller pushes (the dismiss handler forces a
    /// push; success paths already push as part of their
    /// own state change, and the notice's seq is in the
    /// snapshot signature so an unforced push still lands).
    fn clear_shell_notice(&mut self) {
        self.shell_notice = None;
    }

    /// Clear the shell notice ONLY when it is of `kind`,
    /// so one kind's success never clears another kind's
    /// notice (a tab open must not retire a bookmark
    /// refusal, and vice versa). Returns true when a
    /// notice was actually cleared.
    fn clear_shell_notice_kind(&mut self, kind: &str) -> bool {
        if self.shell_notice.as_ref().map(|n| n.1.as_str()) == Some(kind) {
            self.shell_notice = None;
            true
        } else {
            false
        }
    }

    /// Polish F18: focus the revealed tab's view (focus
    /// follows reveal) — used by `reveal_pending_tab` when
    /// the revealed tab was the activation target.
    fn focus_tab_view(&mut self, id: u64) {
        if let Some(v) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.view()) {
            let _ = v.focus();
        }
    }

    /// Polish F2 (UX): stop the ACTIVE tab's load through
    /// the controller's Stop().
    fn stop_active_load(&mut self) {
        let Some(tab) = self.active_tab() else { return };
        if !tab.loading {
            return;
        }
        if let Some(v) = tab.view() {
            stop_view_load(v);
        }
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == self.active) {
            t.loading = false;
        }
        self.push_state(false);
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == self.active)
    }
    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }
    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// The single tiling computation : device-pixel
    /// rects from `pico_core::core::layout`, the only place logical
    /// chrome height becomes physical pixels.
    fn tiling(&self) -> (layout::PhysRect, layout::PhysRect) {
        let size = self.window.inner_size();
        layout::tile(size.width, size.height, self.window.scale_factor())
    }

    fn content_rect(&self) -> Rect {
        let (_, content) = self.tiling();
        phys_to_rect(content)
    }

    /// Any centered panel (Teleport's, the theme picker's, or
    /// Downloads') extends the chrome rect; they are mutually
    /// exclusive, so one bool covers all three.
    fn any_panel_open(&self) -> bool {
        self.teleport_panel_open || self.palette_panel_open || self.downloads_panel_open
    }

    /// Whether the coordinator's current download notice is
    /// open (0.34): the toast's open state lives in the
    /// coordinator's snapshot now — this is its one reader
    /// for the layout/geometry paths.
    fn dl_notice_open(&self) -> bool {
        self.dl
            .snapshot()
            .notice
            .as_ref()
            .map(|n| n.open)
            .unwrap_or(false)
    }

    /// Retire the download notice WITHOUT the toast-click
    /// routing, GUARDED (0.35, WS5): the coordinator's
    /// `retire_notice_unless_failed` — panel open/close
    /// gestures (close_all_panels, the Teleport and Palette
    /// arms) are not the user looking at a failure, so an
    /// open Failed notice survives them. Genuine exits keep
    /// the coordinator's hard retire and never come through
    /// here: the notice click and the `DismissNotice`
    /// dispatch (`notice_clicked` / `Coordinator::dispatch`),
    /// the downloads panel opening (`panel_opened`), the
    /// downloads page visit (`page_visited`) and expiry
    /// (`notice_expired`).
    fn retire_notice_unless_failed(&mut self) {
        let effects = self.dl.retire_notice_unless_failed();
        self.exec_dl_effects(effects);
    }

    /// Close every chrome overlay (0.32.4): the one funnel
    /// every outside-interaction signal uses — a content
    /// webview gaining focus, the window losing focus.
    /// Mirrors each panel's own Close command semantics
    /// (Teleport's payload retires with its panel), retires
    /// the download toast, and pushes only when something
    /// actually changed, so a focus event with nothing open
    /// is a true no-op.
    fn close_all_panels(&mut self) {
        let mut changed = false;
        if self.teleport_panel_open {
            self.teleport = None;
            self.teleport_version += 1;
            self.teleport_panel_open = false;
            changed = true;
        }
        if self.palette_panel_open {
            self.palette_panel_open = false;
            changed = true;
        }
        if self.downloads_panel_open {
            self.downloads_panel_open = false;
            changed = true;
        }
        // The suggestions dropdown (0.41.0) rides the same
        // funnel: focus leaving the chrome retires it.
        if self.suggest_open {
            self.suggest_open = false;
            changed = true;
        }
        // Pico's own context menu (0.34.1) rides the same
        // funnel: a click into the page or a window focus
        // loss dismisses it with the panels.
        if self.context_menu.take().is_some() {
            changed = true;
        }
        // The tab strip's menu (0.41.0) rides it too.
        if self.tab_menu.take().is_some() {
            changed = true;
        }
        let notice_open = self.dl_notice_open();
        if changed {
            self.layout();
        }
        self.retire_notice_unless_failed();
        if changed || notice_open {
            self.push_state(false);
        }
    }

    /// A content page's context-menu request arrived
    /// (0.34.1): the stock menu is already suppressed by the
    /// registration handler; here the event loop owns the
    /// replacement. Every open panel (and any existing menu)
    /// closes first through the one funnel — the menu
    /// supersedes them, as they supersede it. The item model,
    /// the anchor resolution and the card position are core's
    /// pure functions; this arm only supplies the live facts
    /// (the tab's history gates, the scale, the window size,
    /// the real cursor position) and then focuses the chrome,
    /// so the menu's keyboard dismissal engages
    /// deterministically (Escape is the chrome's, and a click
    /// back into the page reaches the GotFocus close funnel).
    fn on_context_menu(
        &mut self,
        tab: u64,
        target: pico_core::core::ctxmenu::CtxTarget,
        location: (i32, i32),
    ) {
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return; // the tab closed while the event was queued
        };
        let can_back = t.hist.can_go_back();
        let can_forward = t.hist.can_go_forward();
        self.close_all_panels();
        let scale = self.window.scale_factor();
        let cursor = cursor_client_dip(&self.window, scale);
        let anchor = pico_core::core::ctxmenu::resolve_anchor(
            (location.0 as f64, location.1 as f64),
            scale,
            layout::SOLID_H,
            cursor,
        );
        let items = pico_core::core::ctxmenu::menu_items(&target, can_back, can_forward);
        let menu_h = ctx_menu_h_for(&items);
        let inner = self.window.inner_size();
        let (x, y) = layout::ctx_menu_pos(
            inner.width as f64 / scale,
            inner.height as f64 / scale,
            anchor,
            menu_h,
        );
        // One log line: the kind, the item count, and the
        // page in redacted form only (redaction law) — the
        // link/source URLs never reach the log at all.
        log::info(&format!(
            "context menu: tab={tab} kind={:?} items={} page={}",
            target.kind,
            items.len(),
            redact_url(&target.page_url)
        ));
        self.context_menu = Some(CtxMenuState {
            tab,
            target,
            x,
            y,
            items,
        });
        self.layout();
        self.push_state(true);
        let _ = self.chrome.focus();
    }

    /// Execute one context-menu pick (0.34.1): the menu
    /// closes first (its state is taken, the chrome rect
    /// restored by the layout pass), then the id executes
    /// against the STORED tab and target — the facts the
    /// menu was built from. The nav verbs act on the active
    /// tab, which is the right-clicked tab by construction
    /// (only the active tab's view is visible, so only it
    /// could raise the menu); everything else acts on the
    /// stored tab explicitly, and a pick whose tab has since
    /// closed stops after the close. The pick is logged by
    /// id only — URLs never ride the log raw (redaction law).
    fn on_ctx_pick(&mut self, id: &str) {
        let Some(state) = self.context_menu.take() else {
            return;
        };
        self.layout();
        log::info(&format!("context menu: pick id={id} tab={}", state.tab));
        if self.tab_index(state.tab).is_none() {
            self.push_state(false);
            return;
        }
        // a pick may only name an item this menu
        // actually offered AND enabled. The IPC gate checks the
        // global whitelist; without this second check a pick
        // naming a whitelisted-but-unoffered (or greyed) item —
        // e.g. Paste with no clipboard text, Back with no
        // history — would still execute.
        if !state.items.iter().any(|i| i.id == id && i.enabled) {
            log::info(&format!(
                "context menu: pick id={id} not offered/enabled; ignored"
            ));
            self.push_state(false);
            return;
        }
        fn find_view(tabs: &[Tab], id: u64) -> Option<&WebView> {
            tabs.iter().find(|t| t.id == id).and_then(|t| t.view())
        }
        let stored_tab = state.tab;
        match id {
            "back" => self.go(false),
            "forward" => self.go(true),
            "reload" => self.reload_active(),
            "open_link" => {
                if let Some(u) = &state.target.link_url {
                    if is_web_url(u) {
                        let u = u.clone();
                        // Revamp2: through the spare funnel
                        // (adopt + convert; create on miss).
                        self.open_new_tab(Some(&u));
                    }
                }
            }
            "open_image" => {
                if let Some(u) = &state.target.source_url {
                    if is_web_url(u) {
                        let u = u.clone();
                        self.open_new_tab(Some(&u));
                    }
                }
            }
            "copy_link" => {
                if let Some(u) = &state.target.link_url {
                    let _ = clipboard_set_text(u);
                }
            }
            "copy_image" => {
                if let Some(u) = &state.target.source_url {
                    let _ = clipboard_set_text(u);
                }
            }
            "download_link" => {
                // The proven capture entry, verbatim: the
                // coordinator reads the tab's LIVE url (the
                // page, not the file URL) as the capture's
                // live_url, so this capture's tab fate is None
                // by construction, and its referer, cookies
                // and host-scoping come from the same triage
                // as a browser-initiated download. 0.35: the
                // capture is flagged as a context-menu
                // capture, so its chain is the file URL alone
                // (see on_download_starting) — the None fate
                // survives the chain gate for the same
                // reason: the page being read is not in it.
                if let Some(u) = state.target.link_url.clone() {
                    self.on_download_starting(state.tab, u, String::new(), true);
                }
            }
            "download_image" => {
                if let Some(u) = state.target.source_url.clone() {
                    self.on_download_starting(state.tab, u, String::new(), true);
                }
            }
            "copy" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    let _ = v.evaluate_script("document.execCommand('copy')");
                }
            }
            "cut" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    let _ = v.evaluate_script("document.execCommand('cut')");
                }
            }
            "select_all" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    let _ = v.evaluate_script("document.execCommand('selectAll')");
                }
            }
            "paste" => {
                if let Some(text) = clipboard_get_text().filter(|s| !s.is_empty()) {
                    if let Some(v) = find_view(&self.tabs, stored_tab) {
                        // Clipboard text is page-bound input: it
                        // crosses as a JSON string literal, never
                        // interpolated raw.
                        let arg = serde_json::to_string(&text).unwrap_or_default();
                        let _ = v.evaluate_script(&format!(
                            "document.execCommand('insertText', false, {arg})"
                        ));
                    }
                }
            }
            "inspect" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    v.open_devtools();
                }
            }
            _ => {
                log::info(&format!("context menu: unknown pick id ignored: {id}"));
            }
        }
        // ROUND 3 (04 F5): a pick closes the menu too —
        // focus returns to the menu tab's content view when
        // that tab is still active (picks that opened and
        // activated another tab leave focus with the new
        // tab's own activation path).
        if self.active == stored_tab && self.tab_index(stored_tab).is_some() {
            self.focus_tab_view(stored_tab);
        }
        self.push_state(false);
    }

    /// The chrome rect in device pixels: the downloads popover
    /// (0.32.2) sizes its extension from the live task count —
    /// a compact dropdown needs far less than the centered
    /// panels' fixed extension — while Teleport/palette keep
    /// the fixed panel extension and the closed state is the
    /// plain tiling.
    fn chrome_phys(&self) -> layout::PhysRect {
        let size = self.window.inner_size();
        let scale = self.window.scale_factor();
        if let Some(state) = &self.context_menu {
            // Pico's own context menu (0.34.1) is the FIRST
            // claim on the chrome rect: the menu supersedes
            // every panel (opening it closed them all), and
            // its card hangs from its stored position — the
            // extension is exactly what the card's bottom
            // needs past the chrome's own height.
            let menu_h = ctx_menu_h_for(&state.items);
            layout::chrome_rect_with_extra(
                size.width,
                size.height,
                scale,
                layout::ctx_menu_extra(state.y, menu_h),
            )
        } else if let Some(state) = &self.tab_menu {
            // The tab strip's context menu (0.41.0): the
            // second claim, priced exactly like the content
            // menu's — the two menus are mutually exclusive
            // through the panel funnel, so their claims can
            // never stack.
            let menu_h = ctx_menu_h_for(&state.items);
            layout::chrome_rect_with_extra(
                size.width,
                size.height,
                scale,
                layout::ctx_menu_extra(state.y, menu_h),
            )
        } else if self.downloads_panel_open {
            layout::chrome_rect_with_extra(size.width, size.height, scale, self.dl_popover_h())
        } else if self.suggest_open {
            // The suggestions dropdown (0.41.0): a fixed
            // claim under the address bar, priced in
            // core::layout like the popover's.
            layout::chrome_rect_with_extra(size.width, size.height, scale, layout::suggestions_h())
        } else if self.any_panel_open() {
            layout::chrome_rect_with_panel(size.width, size.height, scale, self.any_panel_open())
        } else if self.dl_notice_open() {
            // The download toast (0.32.3): a pill under the
            // toolbar needs the same kind of extension as a
            // panel — without it the pill would paint below
            // the chrome HWND and be clipped away entirely.
            // Panels are checked first: their extension is
            // the larger claim and wins while one is open
            // (a notice is also never born open over a panel,
            // and opening a panel retires it).
            layout::chrome_rect_with_extra(
                size.width,
                size.height,
                scale,
                layout::downloads_toast_h(),
            )
        } else {
            layout::tile(size.width, size.height, scale).0
        }
    }

    fn chrome_rect(&self) -> Rect {
        phys_to_rect(self.chrome_phys())
    }

    /// The popover extension the CURRENT snapshot implies:
    /// the single pricing path for the downloads branch of
    /// `chrome_phys`, factored out so `exec_dl_effects` can
    /// notice the price moving while the panel is open
    /// (task/error-row changes used to leave
    /// the chrome rect at the old height indefinitely when
    /// no notice open-state flip happened in the same batch).
    fn dl_popover_h(&self) -> f64 {
        let views = self.dl.snapshot().tasks;
        let rows = views.len();
        let errs = views.iter().filter(|v| v.error.is_some()).count();
        // A failed row with a pending auto-retry renders
        // TWO extra lines (the error and the retry text),
        // but the layout pricing counts only the error
        // line per row — add the retry line's height for
        // every row carrying both (the retry-pending
        // signal is the presence of `retry_text`).
        let retries = views
            .iter()
            .filter(|v| v.error.is_some() && v.retry_text.is_some())
            .count();
        layout::downloads_popover_h(rows, errs) + retries as f64 * f64::from(layout::DL_ROW_RETRY_H)
    }

    /// One layout pass: chrome on top, active content below it. The
    /// two rects come from the single device-pixel tiling in
    /// core::layout: they overlap by exactly the feather (12 DIP),
    /// so the content is already in place beneath the chrome's
    /// transparent fade — no unpainted seam can appear.
    fn layout(&mut self) {
        // the layout witness. The v25 black-band
        // defect shipped with no geometry evidence in pico.log;
        // from v26 the applied rects are on record whenever they
        // change, so a recurrence is diagnosable from the log
        // alone: window inner size, scale, chrome rect, content
        // rect, panel state.
        {
            let inner = self.window.inner_size();
            let scale = self.window.scale_factor();
            let cr = self.chrome_phys();
            let (_, xr) = layout::tile(inner.width, inner.height, scale);
            let sig = format!(
                "layout: win={}x{} scale={:.2} chrome=({},{},{}x{}) content=({},{},{}x{}) panel={}",
                inner.width,
                inner.height,
                scale,
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                xr.x,
                xr.y,
                xr.w,
                xr.h,
                if self.context_menu.is_some() {
                    "contextmenu"
                } else if self.tab_menu.is_some() {
                    "tabmenu"
                } else if self.teleport_panel_open {
                    "teleport"
                } else if self.palette_panel_open {
                    "palette"
                } else if self.downloads_panel_open {
                    "downloads"
                } else if self.suggest_open {
                    "suggest"
                } else if self.dl_notice_open() {
                    "toast"
                } else {
                    "closed"
                },
            );
            if sig != self.last_layout_sig {
                // Perf (Lane D, F6): during a drag-resize a
                // new signature arrives on nearly every
                // event, and each used to cost a log line
                // (a stat + a file append on the UI thread).
                // The witness is now rate-limited to at most
                // one line per 500 ms; a suppressed signature
                // is remembered and a one-shot timer (the
                // gate timers' pattern) flushes the FINAL
                // geometry once the burst settles, so the
                // log still ends up holding the size the
                // resize landed on.
                let now = wall_now_ms();
                if now.saturating_sub(self.layout_witness_last_ms) >= 500 {
                    log::info(&sig);
                    self.last_layout_sig = sig;
                    self.layout_witness_last_ms = now;
                    self.layout_witness_pending = None;
                } else {
                    self.layout_witness_pending = Some(sig);
                    if !self.layout_witness_armed {
                        self.layout_witness_armed = true;
                        self.layout_witness_seq += 1;
                        let seq = self.layout_witness_seq;
                        let proxy = self.proxy.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(500));
                            let _ = proxy.send_event(UserEvent::LayoutWitnessFlush { seq });
                        });
                    }
                }
            }
        }
        let _ = self.chrome.set_bounds(self.chrome_rect());
        // The feather overlap only renders if the chrome composites
        // above the content in the shared rows.
        raise_chrome_above_content(&self.chrome);
        if let Some(tab) = self.active_tab() {
            if let Some(view) = tab.view() {
                let rect = self.content_rect();
                let _ = view.set_bounds(rect);
            }
        }
    }

    /// The layout witness's trailing flush (Lane D, F6):
    /// the one-shot timer armed by a rate-limited witness
    /// lands here; a superseded sequence is a no-op, and a
    /// live one logs the newest suppressed signature — the
    /// final geometry of the resize burst — exactly once.
    fn on_layout_witness_flush(&mut self, seq: u64) {
        if seq != self.layout_witness_seq {
            return;
        }
        self.layout_witness_armed = false;
        if let Some(sig) = self.layout_witness_pending.take() {
            if sig != self.last_layout_sig {
                log::info(&sig);
                self.last_layout_sig = sig;
                self.layout_witness_last_ms = wall_now_ms();
            }
        }
    }

    /// Build one content WebView for a tab. On failure the error is
    /// returned — creating a tab must never kill the app.
    fn build_content_view(
        &mut self,
        id: u64,
        url: &str,
        // Kept for signature stability with the call sites; the
        // handler's start-tab classification is LIVE since v26
        // (see live_start below), not this build-time fact.
        _is_start: bool,
    ) -> Result<WebView, String> {
        let proxy = self.proxy.clone();
        let nav_proxy = proxy.clone();
        let nav_shield = self.shield.clone();
        let load_proxy = proxy.clone();
        let title_proxy = proxy.clone();
        let drop_proxy = proxy.clone();
        let win_proxy = proxy.clone();
        let note_proxy = proxy.clone();
        let action_proxy = proxy.clone();
        let download_proxy = proxy.clone();
        // the navigation handler classifies
        // "is this the start tab" LIVE from this set, not from
        // the build-time flag — a start tab that converts in
        // place leaves the set and its handler follows.
        let live_start = self.live_start_tabs.clone();
        // 0.33: the same live classification for the
        // Downloads page (see `live_downloads_tabs` on App).
        let live_downloads = self.live_downloads_tabs.clone();
        // 0.41.0: the same live classification for the
        // History page (see `live_history_tabs` on App).
        let live_history = self.live_history_tabs.clone();
        // the one-shot credentialed-nav
        // expectation, consumed by this handler (see the
        // `expected_nav` field on App).
        let expected_nav = self.expected_nav.clone();
        // the adoption marker this
        // handler sets when it allows a credentialed URL (see
        // the `userinfo_adopt` field on App).
        let userinfo_adopt = self.userinfo_adopt.clone();

        let rect = self.content_rect();
        let protocol = pico_protocol_handler(self.shared.clone());
        let builder = WebViewBuilder::new_with_web_context(&mut self.web_ctx)
            .with_url(url)
            // Explicit desktop-Chrome-form user agent (form
            // as changed in v22), composed at startup
            // from the installed runtime's version; no Pico token
            // in it, ever.
            .with_user_agent(self.user_agent.clone())
            // Explicit themed background : before the
            // page paints — and if it ever fails to — the surface is
            // the theme color, never unpainted black.
            .with_background_color(theme_bg_rgba(&self.persist.theme_id, &self.persist.theme))
            .with_custom_protocol("pico".to_string(), protocol)
            .with_initialization_script_for_main_only(NAV_OBSERVER_SCRIPT, true)
            .with_ipc_handler(move |request: Request<String>| {
                let body = request.body();
                // drop
                // oversize bodies HERE, like the chrome handler
                // does. Every parser on this channel caps at or
                // below MAX_NAV_BODY_BYTES (16 KB), so a larger
                // body can only be waste — pre-0.40.1 it was
                // cloned and queued before any cap saw it.
                if body.len() > pico_core::core::ipc::MAX_NAV_BODY_BYTES {
                    return;
                }
                // Start-page actions share this IPC
                // channel with navigation notes; the two families
                // are disjoint by their `kind` field. An action
                // body is forwarded undecided — the gate lives in
                // `core::action::dispatch`, applied centrally.
                if looks_like_action(body) {
                    let _ = action_proxy.send_event(UserEvent::StartAction {
                        tab: id,
                        source: ActionSource::Ipc(body.clone()),
                    });
                    return;
                }
                // Downloads-page actions (0.33; canonical
                // body 0.34) share this channel too: disjoint
                // by `kind` ("dl"), forwarded undecided — the
                // gate is `core::dlcmd::page_gate` + the
                // frozen parser, applied centrally in
                // `on_downloads_page_body`.
                if pico_core::core::dlcmd::looks_like_dl_body(body) {
                    let _ = action_proxy.send_event(UserEvent::DownloadsAction {
                        tab: id,
                        body: body.clone(),
                    });
                    return;
                }
                // Nav-command bodies (0.41.0) share this
                // channel too: disjoint by `kind` ("nav")
                // PLUS the `action` key — the navigation
                // OBSERVER notes below share the kind but
                // carry `how`/`href` and must fall through
                // to `parse_nav_note` untouched, which is
                // why `looks_like_nav_body` requires both.
                // Forwarded undecided — the conjunctive
                // gates are applied centrally in
                // `on_nav_page_body`.
                if navcmd::looks_like_nav_body(body) {
                    let _ = action_proxy.send_event(UserEvent::NavAction {
                        tab: id,
                        body: body.clone(),
                    });
                    return;
                }
                // Paint acks (revamp2) share the channel too:
                // the presentation gate's proof reports —
                // disjoint by `kind`, one u64 of payload,
                // validated in core. The arm correlates the
                // epoch and ignores anything stale; a page
                // forging one can only release a retire
                // early, the pre-gate behaviour (see
                // core::ipc::parse_paint_ack).
                if looks_like_paint_ack(body) {
                    if let Some(epoch) = parse_paint_ack(body) {
                        let _ = note_proxy.send_event(UserEvent::PaintAck { tab: id, epoch });
                    }
                    return;
                }
                // Shield prune reports share the
                // channel too: disjoint by `kind`, parsed under
                // strict caps in core, and worth only log lines.
                if looks_like_shield_prune(body) {
                    if let Some(items) = parse_shield_prune(body) {
                        if !items.is_empty() {
                            let _ =
                                note_proxy.send_event(UserEvent::ShieldPrune { tab: id, items });
                        }
                    }
                    return;
                }
                // Lite chosen reports share the
                // channel too: disjoint by `kind`, payload-free,
                // validated in core; the app-side handler applies
                // the sender checks before anything is recorded.
                if looks_like_lite_unchosen(body) {
                    if parse_lite_unchosen(body) {
                        // Polish F6: the page released a stale
                        // (detached) chosen designation — the
                        // event arm drops the host mirror under
                        // the same sender discipline as
                        // lite_chosen.
                        let _ = note_proxy.send_event(UserEvent::LiteUnchosen { tab: id });
                    }
                    return;
                }
                if looks_like_lite_chosen(body) {
                    if parse_lite_chosen(body) {
                        let _ = note_proxy.send_event(UserEvent::LiteChosen { tab: id });
                    }
                    return;
                }
                // Measured prune reports (0.30) share the
                // channel too: disjoint by `kind`, exact-shape
                // validated in core (deny-unknown-fields, hard
                // bounds); the app-side handler applies the
                // sender checks and the book's rate gates
                // before a single figure moves.
                if looks_like_shield_pruned(body) {
                    if let Some(report) = parse_shield_pruned(body) {
                        let _ = note_proxy.send_event(UserEvent::ShieldPruned {
                            tab: id,
                            bytes: report.bytes,
                            events: report.events,
                        });
                    }
                    return;
                }
                if let Some(note) = parse_nav_note(body) {
                    let _ = note_proxy.send_event(UserEvent::NavNote { tab: id, note });
                }
            })
            .with_navigation_handler(move |raw_url: String| -> bool {
                let url = normalize_pico_url(&raw_url);
                let is_start = live_start
                    .lock()
                    .map(|set| set.contains(&id))
                    .unwrap_or(false);
                let is_downloads = live_downloads
                    .lock()
                    .map(|set| set.contains(&id))
                    .unwrap_or(false);
                let is_history = live_history
                    .lock()
                    .map(|set| set.contains(&id))
                    .unwrap_or(false);
                // Shield page-state : WebView2 raises
                // NavigationStarting for the MAIN frame only, so
                // every URL seen here is a main-frame target —
                // record it for the request handler's main-frame
                // determination and party context.
                if url.starts_with("http://") || url.starts_with("https://") {
                    nav_shield.set_pending_main(id, &url);
                }
                // Start-page action links (the legacy transport —
                // clicks now travel by IPC, anchors
                // remain as the fallback) are forwarded UNDECIDED
                // to the single dispatch in `core::action`. This
                // handler only classifies: an action URL from the
                // start tab becomes a StartAction event; from any
                // other webview it is a flat denial — privileged UI
                // gestures are not web content's business.
                if is_action_url(&url) {
                    if is_start {
                        let _ = nav_proxy.send_event(UserEvent::StartAction {
                            tab: id,
                            source: ActionSource::Url(url),
                        });
                    }
                    return false;
                }
                if is_downloads {
                    // The Downloads tab may (re)load only the
                    // Downloads page itself (0.33) — the
                    // mirror of the start arm below. (Action
                    // URLs from a downloads tab already
                    // returned false above: `is_start` is
                    // false there, so they never dispatch.)
                    // The `https://pico.downloads` spellings
                    // are wry's unfolded rewrite of the custom
                    // scheme: `normalize_pico_url` does not
                    // fold the downloads host yet (flagged in
                    // the 0.33 report), so they are admitted
                    // here by name rather than falling through
                    // to the web allowlist.
                    return url == DOWNLOADS_URL
                        || url == "pico://downloads/"
                        || url == "https://pico.downloads"
                        || url == "https://pico.downloads/";
                }
                if is_history {
                    // The History tab may (re)load only the
                    // History page itself (0.41.0) — the
                    // mirror of the downloads arm above.
                    return url == navcmd::HISTORY_URL
                        || url == "pico://history/"
                        || url == "https://pico.history"
                        || url == "https://pico.history/";
                }
                // Managed-page links (0.41.0): a navigation
                // naming the Downloads or History page from
                // any OTHER tab (the start page's Downloads
                // card and History link are the real cases)
                // never loads the document into that tab —
                // its command verbs are gated on the managed
                // tab kind, so a bare load would strand the
                // user on a dead page. The navigation is
                // refused and the managed opener runs
                // instead, through the same events the
                // Ctrl+J / Ctrl+H accelerators send.
                //
                // the funnel is
                // gated to MANAGED tabs. The downloads and
                // history tabs returned above, so the start
                // tab is the only managed tab that can reach
                // here — and the only one whose links this
                // funnel exists for. Through 0.41.0 an
                // ordinary WEB tab reached it too: any web
                // page could force-open the Downloads or
                // History page (focus-stealing, exposing
                // download filenames and the browsing
                // history on screen) with a same-tab
                // navigation to a pico:// spelling — the
                // exact move the 0.40.1 new-window router
                // denies ("a page must not mint a tab
                // showing the downloads page"). A web tab's
                // navigation naming a managed page is now
                // refused outright, like every other
                // pico:// navigation from a web page.
                if pico_core::core::dlcmd::is_downloads_url(&url) || navcmd::is_history_url(&url) {
                    if is_start {
                        if pico_core::core::dlcmd::is_downloads_url(&url) {
                            let _ = nav_proxy.send_event(UserEvent::DownloadsPageShortcut);
                        } else {
                            let _ = nav_proxy.send_event(UserEvent::HistoryPageShortcut);
                        }
                    } else {
                        crate::log::info(&format!(
                            "navigation denied (web page named a managed page): tab={id} {}",
                            redact_url(&url)
                        ));
                    }
                    return false;
                }
                if is_start {
                    if is_web_url(&url) {
                        // Start-page web links (service cards whose
                        // IPC path was unavailable) go through the
                        // same dispatch; the start page itself never
                        // navigates away.
                        let _ = nav_proxy.send_event(UserEvent::StartAction {
                            tab: id,
                            source: ActionSource::Url(url),
                        });
                        return false;
                    }
                    // The start tab may (re)load only the start page.
                    return url == START_URL || url == "pico://start/";
                }
                // same-tab credentialed
                // navigations. Through 0.30 only popup/new-window
                // credentialed URLs were denied — a page could
                // navigate its OWN tab to
                // `https://google.com:443@evil.example/…` and the
                // spoofed prefix landed in the address bar. Now:
                // the tab's one-shot shell expectation is
                // consumed by this first navigation event
                // (matched or not), and a userinfo URL proceeds
                // only on an exact match — the URL the user
                // themselves typed (core::ipc::userinfo_nav_allowed
                // holds the decision table).
                let expected_for_tab = {
                    let mut slot = expected_nav.lock().unwrap_or_else(|p| p.into_inner());
                    slot.remove(&id)
                };
                if !userinfo_nav_allowed(&url, expected_for_tab.as_deref()) {
                    crate::log::info(&format!(
                        "navigation denied (credentialed URL not typed by the user): tab={id} {}",
                        redact_url(&url)
                    ));
                    return false;
                }
                // Allowed. When the URL carries userinfo, this
                // exact URL is the one credentialed load this
                // tab may adopt (P3-1): record the marker the
                // page-load gate checks.
                if url_has_userinfo(&url) {
                    let mut markers = userinfo_adopt.lock().unwrap_or_else(|p| p.into_inner());
                    markers.insert(id, url.clone());
                }
                // Everywhere else: the strict scheme allowlist.
                // javascript:, data:, file:, view-source:, res:, …
                // are all refused as document navigations. Local
                // files reach a tab only as static-server http URLs.
                is_allowed_navigation_url(&url) && !url.starts_with("pico://")
            })
            .with_download_started_handler(move |uri: String, path: &mut PathBuf| -> bool {
                // 0.32: WebView2's own download never runs — the
                // attempt is cancelled here and routed to Pico's
                // download manager by the event arm, which owns
                // the URL validation, the cookie fetch and the
                // task creation. The suggested name is the path
                // argument's file name (lossy; empty when it has
                // none). Returning false ALWAYS: if the manager
                // path fails, the download is simply denied, as
                // it was through 0.31.
                let suggested = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = download_proxy.send_event(UserEvent::DownloadStarting {
                    tab: id,
                    uri,
                    suggested,
                });
                false
            })
            .with_on_page_load_handler(move |event: PageLoadEvent, raw_url: String| {
                let _ = load_proxy.send_event(UserEvent::PageLoad {
                    tab: id,
                    finished: matches!(event, PageLoadEvent::Finished),
                    url: normalize_pico_url(&raw_url),
                });
            })
            .with_document_title_changed_handler(move |title: String| {
                let _ = title_proxy.send_event(UserEvent::TitleChanged { tab: id, title });
            })
            .with_drag_drop_handler(move |ev: DragDropEvent| -> bool {
                if let DragDropEvent::Drop { paths, .. } = ev {
                    if !paths.is_empty() {
                        let _ = drop_proxy.send_event(UserEvent::DroppedPaths(paths));
                    }
                }
                // Claim every phase so WebView2 never navigates to a
                // dropped file:// itself.
                true
            })
            // Sign-in flows and window.open : the
            // handler forwards the target undecided; the event
            // loop takes the pure routing decision in
            // `core::addr::route_new_window`. Deny here only stops
            // WebView2 from spawning its own window — the tab, when
            // the decision allows one, is created by the event arm.
            .with_new_window_req_handler(move |url, _features| {
                let _ = win_proxy.send_event(UserEvent::NewWindow {
                    tab: id,
                    url: normalize_pico_url(&url),
                });
                NewWindowResponse::Deny
            })
            .with_devtools(true)
            .with_bounds(rect)
            .with_visible(false);
        // Pin the WebView2 browser arguments. The
        // pinned string is byte-identical to the default wry
        // substituted in v17 — the change is that it is now Pico's
        // own tested constant, not a framework default nobody
        // here can see. It must be set on EVERY builder (chrome
        // included): all WebViews share one user-data folder, and
        // environments over one folder must agree on options.
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            builder.with_additional_browser_args(pico_core::core::media::PICO_BROWSER_ARGS)
        };
        // Share ONE WebView2 environment across all views
        // (revamp 01 G2/R2): without this, wry mints a
        // fresh ICoreWebView2Environment object for every
        // view — same user-data folder and identical
        // options, so the same process group, but a full
        // environment-creation wait inside every tab build
        // and a divergence from Microsoft's stated
        // tabbed-app pattern. The environment is the
        // chrome's, adopted at startup (and re-adopted on
        // chrome recreation); when none is held (a build
        // before adoption — not a startup shape, kept as a
        // safe fallback) wry creates one as before. The
        // identical-args discipline above is unchanged:
        // environments over one folder must agree on
        // options, and now there is only one environment
        // for them to agree on.
        #[cfg(windows)]
        let builder = match &self.shared_env {
            Some(env) => {
                use wry::WebViewBuilderExtWindows;
                builder.with_environment(env.clone())
            }
            None => builder,
        };
        // Shield document script :
        // when the compiled script exists and the Shield is on,
        // it rides as a document-start script on every frame of
        // this content view (never the chrome view). The script
        // itself no-ops on non-http(s) and loopback pages. Tabs
        // built before compilation finished get the same script
        // pushed on each load instead (see on_page_load).
        let builder = if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            match self.shield.document_script() {
                Some(script) => {
                    builder.with_initialization_script_for_main_only(script.as_str(), false)
                }
                None => builder,
            }
        } else {
            builder
        };
        // Lite play gate : when Lite is on at
        // build, the gate ALSO rides as a document-start script
        // — main frame only (it is a top-document law; subframe
        // players are the documented A2-F10 limitation), chained
        // after the NAV observer so the gate's route hooks wrap
        // the observer's. Through v28 the gate reached a page
        // only via evaluate_script at PageLoad Finished, after
        // the player had already attempted its first play() and
        // its first segment fetches had been decided; the
        // Finished and toggle pushes remain as the re-arm path
        // for tabs built while Lite was off. The runtime itself
        // no-ops on non-http(s) and loopback pages, so start
        // tabs and dev pages are untouched.
        let builder = if self.lite.on.load(std::sync::atomic::Ordering::Relaxed) {
            builder.with_initialization_script_for_main_only(
                pico_core::core::filterpipe::LITE_GATE_RUNTIME,
                true,
            )
        } else {
            builder
        };
        let view = builder
            .build_as_child(&*self.window)
            .map_err(|e| e.to_string())?;
        // Revamp2: paint the container's erase background
        // with the theme surface (research 07) — the
        // container is the presenter of every pre-commit
        // frame this view will ever have.
        install_container_paint(&view);
        // Revamp2: the controller is told it is visible
        // from birth, so it composes its first frame while
        // its HWND is still hidden (the HWND half alone
        // decides screen presence — see the presentation
        // layer helpers). wry's init set it FALSE (the
        // builder's `.with_visible(false)`); this is the
        // one sanctioned flip, and tab switches never
        // touch the controller half again — only the
        // delayed real hide and the gate's re-assert do.
        controller_set_visible(&view, true);
        // Revamp 01 G8: profile hardening is once per
        // PROFILE, not once per view — with the shared
        // environment every view sits on the chrome's
        // profile, which the chrome's own hardening at
        // startup (and at every recreation) already
        // covered. Only the no-shared-environment fallback
        // still hardens per view, as before.
        #[cfg(windows)]
        let profile_hardened = self.shared_env.is_some();
        #[cfg(not(windows))]
        let profile_hardened = false;
        if !profile_hardened {
            harden_webview_profile(&view, "content");
        }
        attach_process_failed(&view, Some(id), self.proxy.clone());
        attach_panel_focus_close(&view, id, self.proxy.clone());
        attach_downloads_shortcut(&view, self.proxy.clone());
        attach_nav_settled(&view, id, self.proxy.clone());
        attach_nav_candidate(&view, id, self.proxy.clone());
        attach_favicon(&view, id, self.proxy.clone());
        attach_context_menu(&view, id, self.proxy.clone());
        attach_media_probe(&view, id, self.probe_budget.clone(), self.stats.clone());
        attach_shield(
            &view,
            id,
            self.shield.clone(),
            self.lite.clone(),
            self.stats.clone(),
            self.proxy.clone(),
        );
        Ok(view)
    }

    /// The tab count the cap judges: real tabs only — the
    /// parked spare rides in the same vec but is not a tab
    /// the user opened, and must never be the reason an
    /// open is refused. (warm_spare's slot check is the one
    /// deliberate exception: it counts the whole vec,
    /// because the spare itself needs a slot.)
    fn tab_count_for_cap(&self) -> usize {
        self.tabs.iter().filter(|t| !t.parked).count()
    }

    fn add_tab(&mut self, url: &str, is_start: bool, activate: bool) -> u64 {
        // Revamp2: the cap counts REAL tabs (tab_count_for_cap).
        if self.tab_count_for_cap() >= MAX_TABS {
            log::error(&format!(
                "tab cap ({MAX_TABS}) reached; refusing to open {}",
                redact_url(url)
            ));
            // Polish F9: a refused open must be VISIBLE — the
            // snapshot otherwise does not change and the push
            // is gated away, so the refusal rides the shell
            // notice through the existing toast pill.
            self.set_shell_notice(
                "tab-cap",
                &format!("({MAX_TABS}) — close a tab to open another."),
            );
            return 0;
        }
        // `is_allowed_navigation_url` (core::addr)
        // pattern-matches the start URL specifically and does
        // not know `pico://downloads` yet — the Downloads page
        // is admitted here, in the shell, under the same
        // exact-spelling discipline. (Flagged for the core
        // allowlist to learn it; see the 0.33 report.)
        if !is_allowed_navigation_url(url) && url != DOWNLOADS_URL && url != "pico://downloads/" {
            log::error(&format!(
                "refusing to open disallowed URL: {}",
                redact_url(url)
            ));
            self.push_state(false);
            return 0;
        }
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        // Was the Shield's cosmetic script available as a
        // document-start script for this build? (Same predicate
        // build_content_view applies;
        let doc_start_script = self.shield.on.load(std::sync::atomic::Ordering::Relaxed)
            && self.shield.document_script().is_some();
        // a new tab's initial load is
        // shell-initiated — record the expectation BEFORE the
        // view is built (the navigation handler fires for the
        // initial load during construction). Every caller of
        // add_tab is a shell/user-gesture path (typed input,
        // argv, gated start-page dispatch, constants); the one
        // page-initiated caller — the new-window event — is
        // pre-gated by route_new_window, which already denies
        // credentialed URLs, so this can never bless one.
        self.expect_nav(id, url);
        // Perf (Lane D, F4): a new start tab's view build
        // serves the start page from the shared mirror —
        // rebuild the mirror FIRST when it went stale while
        // no start tab was live, so the serve-time INIT bake
        // is current, not just the live push that follows.
        if is_start && self.nav_mirror_dirty {
            self.push_nav_to_start_tabs(true);
        }
        let (view, failed) = match self.build_content_view(id, url, is_start) {
            Ok(v) => (Some(v), None),
            Err(why) => {
                log::error(&format!(
                    "content webview creation failed for tab {id} ({}): {why}",
                    redact_url(url)
                ));
                (None, Some(why))
            }
        };
        let failed_flag = failed.is_some();
        let title = if is_start {
            "Start".to_string()
        } else if failed_flag {
            "Couldn't load".to_string()
        } else {
            "Loading…".to_string()
        };
        if is_start {
            self.live_start_tabs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id);
        }
        // Revamp2: the parked spare (when one exists) is
        // always the LAST record — a new real tab inserts
        // BEFORE it, so strip indices and vec indices stay
        // the same thing for every real tab.
        let new_tab = Tab {
            id,
            view,
            failed,
            is_start,
            is_downloads: false,
            is_history: false,
            nav_epoch: 0,
            url: url.to_string(),
            urlstate: UrlState::with_url(url),
            title,
            loading: !failed_flag,
            root_id: self.server.root_id_for_url(url),
            root_held: false,
            hist: TabHistory::new(),
            last_load_start: Some(Instant::now()),
            doc_start_script,
            commit_started: false,
            adopted: false,
            pending_visit: navstore::PendingVisit::new(),
            typed_next: false,
            pending_chain: Vec::new(),
            pending_adopted: false,
            proc_failed: false,
            reveal_pending: !failed_flag,
            parked: false,
            hwnd_shown: false,
            presented_once: false,
            vis_seq: 0,
        };
        match self.tabs.iter().position(|t| t.parked) {
            Some(parked_at) => self.tabs.insert(parked_at, new_tab),
            None => self.tabs.push(new_tab),
        }
        // Seed the Shield's page-state for this tab: the initial
        // URL is both the pending main-frame target and (until the
        // first commit says otherwise) the page context.
        self.shield.set_pending_main(id, url);
        self.shield.set_page_url(id, url);
        if activate {
            self.activate(id, false);
        }
        // Revamp 01 G7/R6: a tab that opens in the
        // BACKGROUND starts at the Low memory target — it
        // was built hidden and nothing has shown it, so
        // the hide loop never saw it. Its activation
        // restores Normal through the plan's ShowNow arm.
        if self.active != id {
            if let Some(v) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.view()) {
                set_view_memory_level(v, true);
            }
            // Revamp2: a tab born in the background arms
            // the same delayed real hide as a retired one —
            // if it is still unshown REAL_HIDE_DELAY from
            // now, its controller gets the real hide too.
            // (The spare is exempted by the verdict itself.)
            self.arm_real_hide(id);
        }
        // ROUND 3 (notice channel): a tab open actually
        // succeeded — a standing tab-cap notice is stale
        // and clears deterministically (tab-cap kind only;
        // the push below carries the clear).
        self.clear_shell_notice_kind("tab-cap");
        self.push_state(false);
        id
    }

    /// Retry creating the WebView of a failed tab (Reload on it).
    fn retry_tab_view(&mut self, id: u64) {
        let Some(idx) = self.tab_index(id) else {
            return;
        };
        if self.tabs[idx].view.is_some() {
            return;
        }
        let url = self.tabs[idx].url.clone();
        let is_start = self.tabs[idx].is_start;
        match self.build_content_view(id, &url, is_start) {
            Ok(v) => {
                let tab = &mut self.tabs[idx];
                tab.view = Some(v);
                tab.failed = None;
                // Polish F4: a rebuilt view is FRESH — its
                // native history has exactly one entry (the
                // URL it was built with). Reset the tab's
                // TabHistory model to a fresh single-entry
                // model for it, so Back/Forward stop claiming
                // traversals the new view cannot make. The
                // first commit of the rebuilt view seeds the
                // entry through the ordinary commit path.
                tab.hist = TabHistory::new();
                // 0.41.3: a retry-built view is FRESH like a
                // new tab's — it has never composed a frame.
                // It reveals on its first page-load event
                // under the same rules (see reveal_pending_tab);
                // it is NOT shown synchronously below.
                tab.reveal_pending = true;
                tab.loading = true;
                tab.last_load_start = Some(Instant::now());
                tab.doc_start_script = self.shield.on.load(std::sync::atomic::Ordering::Relaxed)
                    && self.shield.document_script().is_some();
                log::info(&format!("tab {id} webview created on retry"));
            }
            Err(why) => {
                log::error(&format!("tab {id} webview retry failed: {why}"));
                self.tabs[idx].failed = Some(why);
                // ROUND 3 VIS-2: the active tab just became
                // view-less — retire the others for it now
                // (see visglue::retire_others_for_viewless_active).
                if self.active == id {
                    self.retire_others_for_viewless_active();
                }
            }
        }
        let is_active = self.active == id;
        if is_active {
            // 0.41.3: bounds correct before presentation, and
            // nothing else — the fresh view stays hidden (the
            // content region keeps the themed window
            // background, which is the failed tab's surface
            // already) until its first load event reveals it.
            // Through 0.41.2 this arm showed the view at once,
            // presenting an unpainted controller.
            self.layout();
            // Revamp 02 G4/R4: the retry-built view is
            // reveal-pending on the ACTIVE tab — the same
            // watchdog the activation path arms.
            self.arm_reveal_watchdog(id);
        } else {
            // Revamp2: a background retry is born hidden
            // like a background add — Low now, and the
            // delayed real hide armed for if it stays
            // unshown (the parked spare never reaches this
            // path; its failures discard instead).
            if let Some(v) = self.tabs[idx].view() {
                set_view_memory_level(v, true);
            }
            self.arm_real_hide(id);
        }
        self.push_state(false);
    }

    /// Move a tab's root pointer, releasing the old root first when
    /// this tab held a reference on it. The new root is
    /// *borrowed* (reload scoping only) until explicitly held.
    fn set_tab_root(&mut self, idx: usize, new_root: Option<u64>) {
        let old_root = self.tabs[idx].root_id;
        let old_held = self.tabs[idx].root_held;
        if old_root == new_root {
            return;
        }
        if old_held {
            if let Some(r) = old_root {
                self.server.release_root(r);
                self.note_root_maybe_gone(r);
            }
        }
        self.tabs[idx].root_id = new_root;
        self.tabs[idx].root_held = false;
    }

    /// When a root's last reference is gone it leaves the server; its
    /// file watcher (if any) goes with it.
    fn note_root_maybe_gone(&mut self, root_id: u64) {
        if self.server.root_refs(root_id).is_none() && self.watchers.remove(&root_id).is_some() {
            log::info(&format!(
                "root #{root_id} released by last tab; watcher dropped"
            ));
        }
    }

    /// The tabs' view facts for the pure visibility plan
    /// (0.41.3, `core::visibility`): the shell's only
    /// translation of its live tab records into plan inputs.
    /// Revamp2: the parked spare is excluded — it is not a
    /// tab a plan may show, hide or retire against.
    fn view_facts(&self) -> Vec<TabViewFact> {
        self.tabs
            .iter()
            .filter(|t| !t.parked)
            .map(|t| TabViewFact {
                id: t.id,
                paint: if t.view.is_none() {
                    PaintState::NoView
                } else if t.reveal_pending {
                    PaintState::Fresh
                } else {
                    PaintState::Painted
                },
            })
            .collect()
    }

    /// The real (non-parked) tab ids in vec order
    /// (revamp2): the close-successor arithmetic's input —
    /// the parked spare is never a close successor (it is
    /// adopted explicitly, by the last-tab path only).
    fn real_tab_ids(&self) -> Vec<u64> {
        self.tabs
            .iter()
            .filter(|t| !t.parked)
            .map(|t| t.id)
            .collect()
    }

    fn activate(&mut self, id: u64, focus_content: bool) {
        if !self.tabs.iter().any(|t| t.id == id) {
            return;
        }
        // A Teleport payload belongs to the tab it was computed
        // for (v25): switching tabs invalidates it, and the
        // chrome closes the panel on the active-tab change.
        if id != self.active {
            self.teleport = None;
            self.teleport_version += 1;
            self.teleport_panel_open = false;
            // The suggestions dropdown belongs to the tab
            // it was typed in (0.41.0): a switch retires
            // the app's rect claim (the chrome retires its
            // own painting on the same snapshot).
            self.suggest_open = false;
            // The picker closes on tab switches too (v27): its
            // local UI dismisses on the active change, and the
            // app state must agree or the chrome rect would stay
            // extended under a closed panel.
            self.palette_panel_open = false;
            // A tab menu names ONE tab (0.41.0): a switch
            // retires it, like the panels above.
            self.tab_menu = None;
            // Polish F3: the CONTENT context menu retires on
            // a switch too — its Back/Forward/Reload picks run
            // against the ACTIVE tab, so a menu surviving a
            // switch would navigate the wrong tab.
            self.context_menu = None;
        }
        // 0.41.3: activating a DIFFERENT tab retires every
        // other tab's reveal-pending flag — a pending tab
        // the user switched away from is an ordinary
        // background tab from here (its view stays hidden;
        // its load, whenever it starts, finds the flag
        // already clear and changes nothing visible).
        for t in &mut self.tabs {
            // Revamp2: the parked spare is NOT cleared —
            // its reveal-pending flag is what keeps its
            // adoption verdict honest until its own first
            // load proves it (see `adopt_spare`).
            if t.id != id && !t.parked {
                t.reveal_pending = false;
            }
        }
        self.active = id;
        // Layout FIRST (0.41.3): the active view's bounds are
        // correct before anything is shown, so the frame the
        // compositor presents is already at its final rect.
        self.layout();
        // The visibility sequencing itself is core's pure
        // plan (core::visibility): a painted target shows
        // now and the others retire on a later event-loop
        // turn; a fresh target stays hidden (and the current
        // view stays up) until its first load reveals it; a
        // failed target retires the others at once. Through
        // 0.41.2 a single pass in vec order hid the current
        // view before showing a later-vec target — the
        // hide-before-show black frame.
        let plan = visibility::activation_plan(&self.view_facts(), id);
        let shown_now = plan.contains(&VisStep::ShowNow(id));
        self.exec_vis_plan(&plan, id);
        // Revamp 02 G4/R4: a fresh target waits for its
        // first load event — arm the reveal watchdog so a
        // navigation that never starts AND never settles
        // cannot strand the previous view on screen
        // forever (see `arm_reveal_watchdog`).
        if plan.contains(&VisStep::RevealOnFirstLoad(id)) {
            self.arm_reveal_watchdog(id);
        }
        if focus_content && shown_now {
            if let Some(tab) = self.active_tab() {
                if let Some(v) = tab.view() {
                    let _ = v.focus();
                }
            }
        }
        // The Downloads PAGE tab becoming the active page
        // (0.34): the user has SEEN the failed tasks — the
        // coordinator clears the unseen-failed count and any
        // open notice. Idempotent: a no-change visit returns
        // no effects; the activation's own snapshot push
        // below still runs either way.
        if self.tabs.iter().any(|t| t.id == id && t.is_downloads) {
            let effects = self.dl.page_visited();
            self.exec_dl_effects(effects);
        }
        self.push_state(false);
        // Perf (Lane D, F2a/F4): activation is the refresh
        // guarantee for surfaces whose live pushes are now
        // active-only / early-outed. A history tab that
        // becomes active is force-pushed the current
        // history payload here; a start tab whose shared
        // mirror went stale while no start tab was live is
        // rebuilt and pushed here.
        if self.tabs.iter().any(|t| t.id == id && t.is_history) {
            self.push_history_page(true);
        }
        if self.nav_mirror_dirty && self.tabs.iter().any(|t| t.id == id && t.is_start) {
            self.push_nav_to_start_tabs(true);
        }
    }

    fn close_tab(&mut self, id: u64) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        // A tab menu open on the dying tab dies with it
        // (0.41.0) — its picks name this tab and nothing else.
        if self.tab_menu.as_ref().map(|m| m.tab) == Some(id) {
            self.tab_menu = None;
        }
        // Polish F3: the content context menu dies with ANY
        // close, exactly like the tab menu — a surviving menu
        // would act on whatever tab becomes active.
        self.context_menu = None;
        // Revamp 02 G2/R1: the undo-close record, captured
        // BEFORE anything about the tab changes. The
        // screen is the tab's own new-Pico plan
        // (`core::tabcmd::closed_tab_recordable`): a URL
        // that may not cross to a new process (local-server
        // token, userinfo, query/fragment secret) is never
        // recorded, and an internal page has no openable
        // URL to record. The one-shot suppression is the
        // new-Pico MOVE's: that close is a handoff, not a
        // close, and the flag is consumed here whether or
        // not the record would have passed the screen.
        let suppress_record = std::mem::take(&mut self.suppress_closed_record);
        let closed_entry = if suppress_record {
            None
        } else {
            let plan = tabcmd::new_pico_plan(&self.new_pico_facts(&self.tabs[idx]));
            if tabcmd::closed_tab_recordable(plan) {
                Some(tabcmd::ClosedTabEntry {
                    url: self.tabs[idx].url.clone(),
                    title: self.tabs[idx].title.clone(),
                    index: idx,
                })
            } else {
                None
            }
        };
        let was_active = self.active == id;
        // Per-tab cleanup that does NOT involve the view
        // (0.41.3: unchanged semantics, unchanged position —
        // all of it runs before the record goes, as the
        // pending-visit flush in particular must).
        self.shield.forget_tab(id);
        self.lite.clear_chosen(id);
        self.stats.forget_tab(id);
        // The download coordinator's capture records and
        // the process-recovery attempt record for this tab
        // die with it too — neither is reachable once the
        // tab is gone, and tab ids are never reused.
        self.dl.forget_tab(id);
        self.proc_recovery.remove(&id);
        // 0.41.2: a visit still pending its verdict
        // records before the tab goes — the page
        // committed and displayed, and its verdict can
        // no longer arrive once the view is gone.
        // the pending set is the id-keyed
        // candidate queue — flush ALL of it, each record
        // carrying the tab's settled title (A-F4).
        for rec in self.tabs[idx].pending_visit.flush_all() {
            self.record_visit_and_title(idx, &rec.url, rec.typed, None);
        }
        // Revamp 03 (R4): tab close is a nav-save flush
        // point — the records above (and any coalesced
        // mutation still pending) persist now, not at
        // some later window.
        self.flush_nav_save();
        // the media probe budget's per-tab
        // entry was the one per-tab map never forgotten here —
        // closed tab ids accumulated for the app's lifetime.
        self.probe_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget_tab(id);
        // the per-tab navigation
        // expectation and adoption marker die with the tab.
        self.expected_nav
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.userinfo_adopt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.live_start_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.live_downloads_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        self.live_history_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        // Revamp2: the branch arithmetic counts REAL tabs —
        // the parked spare (always the vec's last record)
        // is not a successor candidate and must not make a
        // one-real-tab close take the multi-tab branch.
        if was_active && self.tabs.iter().filter(|t| !t.parked).count() > 1 {
            // 0.41.3: activate the successor FIRST, while the
            // closing tab (and its view) still exists — the
            // successor is shown under the new visibility
            // rules and the closing view is dropped only
            // after. Through 0.41.2 the record was removed
            // and the view dropped BEFORE this activation,
            // guaranteeing an empty content region for at
            // least one frame on every active-tab close.
            // The successor is core's pure arithmetic over
            // the CURRENT vec (core::visibility), the same
            // neighbour the old post-removal index picked.
            // Revamp2: the arithmetic runs over the REAL
            // tab ids — the parked spare is never a close
            // successor.
            let ids: Vec<u64> = self.real_tab_ids();
            if let Some(next) = visibility::successor_after_close(&ids, id) {
                self.activate(next, true);
            }
        } else if was_active {
            // Closing the LAST tab (0.41.3): create the
            // replacement start tab FIRST — not activated
            // the old way (add_tab with activate would have
            // run while the dying tab was already gone in
            // the old shape; here it is created beside it) —
            // then activate it under the fresh-tab rules:
            // the dying view stays on screen until the new
            // start page's first load reveals its tab. Only
            // then is the old record removed, below.
            // Revamp2: the replacement comes from the spare
            // pool when a painted spare is parked (its
            // activation takes the Painted arm — no fresh
            // reveal wait at all); the create path is the
            // pool-miss fallback, unchanged.
            let new_id = self
                .adopt_spare()
                .unwrap_or_else(|| self.add_tab(START_URL, true, false));
            if new_id > 0 {
                self.activate(new_id, false);
            }
        }
        // Re-find the record: the activations above never
        // remove tabs, but the downloads page-visited
        // effects an activation can run are not this
        // function's business to predict — the id is the
        // identity, the index is recomputed.
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            self.push_state(false);
            return;
        };
        let removed = self.tabs.remove(idx);
        // Revamp 02 R1: the record lands only now, when
        // the close has actually happened.
        if let Some(entry) = closed_entry {
            self.closed_tabs.push(entry);
        }
        if removed.root_held {
            if let Some(r) = removed.root_id {
                self.server.release_root(r);
                self.note_root_maybe_gone(r);
            }
        }
        // Revamp2: the record is NOT dropped here. Through
        // revamp1 this drop ran `controller.Close()` +
        // `DestroyWindow` synchronously in the close turn —
        // for an active close, destroying the one surface
        // that was certainly presenting before its
        // successor had proven presentation (the blank-
        // frame failure the deferred destroy exists to
        // avoid; research 03/09). The
        // record moves to the graveyard instead; its view
        // is hidden and destroyed by `drain_graveyard` once
        // the successor's gate releases (or, for a
        // background close whose handover is already
        // settled, on the next turn via DestroyDying).
        let settled = !was_active;
        // Polish F13: when the successor has NO view (a failed
        // tab), its activation plan retires others immediately
        // and no presentation gate will ever fire for it — so
        // nothing would ever settle this handover. Treat the
        // handover as settled in that case too: the DestroyDying
        // posted below (after activation has settled, on the
        // next turn) destroys the parked closing view instead
        // of leaking it until an unrelated switch.
        let successor_has_no_view = self
            .tabs
            .iter()
            .find(|t| t.id == self.active)
            .map(|t| t.view.is_none())
            .unwrap_or(false);
        let settled = settled || (was_active && successor_has_no_view);
        self.graveyard.push(DyingTab {
            successor: self.active,
            handover_settled: settled,
            parked_at: Instant::now(),
            tab: removed,
        });
        if settled {
            let _ = self.proxy.send_event(UserEvent::DestroyDying { id });
        }
        if !self.tabs.iter().any(|t| !t.parked) {
            // Defensive only: the active paths above both
            // guarantee a successor or a replacement exists,
            // and a background close cannot empty the vec
            // while an active tab remains. Kept so no future
            // caller shape can strand a tab-less window.
            self.add_tab(START_URL, true, true);
            return;
        }
        self.push_state(false);
    }

    // -- The spare pool (revamp2) ---------------------------

    /// Adopt the parked spare, when it is adoptable
    /// (`core::visibility::spare_adoptable`: a live view
    /// whose start page has presented). Returns the
    /// adopted tab's id; the caller runs the ordinary
    /// activation (and, for a URL open, the start-tab
    /// conversion). A FAILED spare is discarded and a
    /// re-warm posted — a dead renderer is never adopted.
    /// A FRESH spare (still loading its start page) is
    /// left parked and the caller falls back to the
    /// create path. Adoption posts the replenishment
    /// warm — deferred to a later turn, never built
    /// inside the click that consumed the spare.
    fn adopt_spare(&mut self) -> Option<u64> {
        let pidx = parked_index(&self.tabs)?;
        let (id, failed, adoptable) = {
            let t = &self.tabs[pidx];
            (
                t.id,
                t.failed.is_some(),
                visibility::spare_adoptable(t.view.is_some(), t.reveal_pending),
            )
        };
        if failed {
            let dead = self.tabs.remove(pidx);
            log::error(&format!(
                "spare: parked tab={} failed before adoption; discarded, re-warming",
                dead.id
            ));
            drop(dead);
            let _ = self.proxy.send_event(UserEvent::WarmSpare);
            return None;
        }
        if !adoptable {
            return None;
        }
        if let Some(t) = self.tab_mut(id) {
            t.parked = false;
        }
        log::info(&format!("spare: adopted tab={id} (painted start tab)"));
        let _ = self.proxy.send_event(UserEvent::WarmSpare);
        Some(id)
    }

    /// The new-tab funnel (revamp2): every user-facing
    /// open that used to create a fresh start tab goes
    /// through here — adopt the spare when one is ready,
    /// create otherwise (a pool miss is today's path,
    /// never a wait). A plain open activates the adopted
    /// spare under the ordinary plan (it takes the
    /// Painted arm: open collapses into switch). A URL
    /// open adopts, activates, then converts the start
    /// tab onto the URL through the ordinary conversion —
    /// the spare's painted start frame covers the load
    /// under the presentation gate.
    fn open_new_tab(&mut self, url: Option<&str>) -> u64 {
        self.open_new_tab_mode(url, false)
    }

    /// Polish F1 (UX): the new-tab funnel with an open
    /// disposition. `background` = create + load, do NOT
    /// activate (Ctrl+click / middle-click semantics). A
    /// background plain open adopts the spare WITHOUT
    /// activating it (adoption is just un-parking); a
    /// background URL open takes the create path directly —
    /// spare conversion is activation-bound (it converts the
    /// ACTIVE start tab), so this is the pool-miss shape.
    fn open_new_tab_mode(&mut self, url: Option<&str>, background: bool) -> u64 {
        match url {
            None => {
                if let Some(id) = self.adopt_spare() {
                    if !background {
                        self.activate(id, true);
                    } else {
                        // ROUND 3 VIS-S1: background adoption
                        // only un-parks the spare — it was
                        // exempt from the real hide while
                        // parked, and no other path arms one
                        // for it. Bump vis_seq (superseding
                        // any warm-time arm) and arm the real
                        // hide now, so the 45 s grace runs
                        // from adoption, not from warming.
                        if let Some(t) = self.tab_mut(id) {
                            t.vis_seq += 1;
                        }
                        self.arm_real_hide(id);
                    }
                    self.push_state(false);
                    id
                } else {
                    self.add_tab(START_URL, true, !background)
                }
            }
            Some(u) => {
                if u == START_URL {
                    return self.open_new_tab_mode(None, background);
                }
                if background {
                    return self.add_tab(u, false, false);
                }
                if let Some(id) = self.adopt_spare() {
                    self.activate(id, true);
                    self.convert_start_tab(u);
                    id
                } else {
                    // Pool miss = the create path the
                    // context menu always used: a direct
                    // tab on the URL.
                    self.add_tab(u, false, true)
                }
            }
        }
    }

    /// The WarmSpare arm (revamp2): build the parked
    /// spare, unless one exists or a warm is in flight
    /// (idempotent, single-flight). The spare is an
    /// ordinary background start tab built by `add_tab`,
    /// flagged parked at birth and left at Memory-Low —
    /// the one designed exception to the delayed real
    /// hide, since it has never been shown. With no spare
    /// present, `add_tab` appends it at the vec end: the
    /// always-last invariant's home.
    fn warm_spare(&mut self) {
        if self.spare_warming || parked_index(&self.tabs).is_some() {
            return;
        }
        if self.tabs.len() >= MAX_TABS {
            return; // no room even counting the spare slot
        }
        self.spare_warming = true;
        let t0 = Instant::now();
        let id = self.add_tab(START_URL, true, false);
        self.spare_warming = false;
        if id == 0 {
            return;
        }
        if let Some(t) = self.tab_mut(id) {
            t.parked = true;
        }
        log::info(&format!(
            "spare: warmed tab={id} in {}ms (parked; start page presenting in background)",
            t0.elapsed().as_millis()
        ));
    }

    /// Polish F19/A4: cycle relative to the FOCUSED tab
    /// (named by the strip's arrow-key handler), wrapping —
    /// the ARIA tablist pattern: arrows move focus, and the
    /// newly focused tab is the one activated by the strip.
    fn cycle_tab_from(&mut self, from: u64, dir: i32) {
        let ids = self.real_tab_ids();
        if ids.len() < 2 {
            return;
        }
        let Some(pos) = ids.iter().position(|&t| t == from) else {
            return self.cycle_tab(dir);
        };
        let n = ids.len() as i32;
        let next = ((pos as i32 + dir).rem_euclid(n)) as usize;
        let id = ids[next];
        self.activate(id, true);
    }

    fn cycle_tab(&mut self, dir: i32) {
        // Revamp2: cycling runs over the REAL tabs — the
        // parked spare is not a cycle stop (activating it
        // would surface an invisible record the strip does
        // not show).
        let ids = self.real_tab_ids();
        if ids.len() < 2 {
            return;
        }
        let Some(pos) = ids.iter().position(|&t| t == self.active) else {
            return;
        };
        let n = ids.len() as i32;
        let next = ((pos as i32 + dir).rem_euclid(n)) as usize;
        let id = ids[next];
        self.activate(id, true);
    }

    // -- Movable tabs (0.41.0, Workstream C) -----------------------------

    /// Apply ONE reorder of tab `id` to its final index
    /// (the shared tail of the drag and step paths): the
    /// Tab record — WebView, history, root, everything —
    /// moves as a unit, so the view follows its tab by
    /// construction. `self.active` is an ID, not an index,
    /// so the active tab stays active whichever way the
    /// vec turns, and no view's visibility changes (only
    /// the active view is visible, and it still is). Tab
    /// order lives ONLY in this vec: nothing persists it
    /// (sessions do not restore tabs — startup opens argv
    /// or a start tab), so there is no second store to
    /// keep in sync.
    fn apply_tab_move(&mut self, id: u64, from: usize, fin: usize) {
        if fin == from {
            log::info(&format!("tab move: tab={id} at {from} (no-op)"));
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(fin, tab);
        log::info(&format!("tab move: tab={id} from={from} to={fin}"));
        self.push_state(true);
    }

    /// Drag-to-reorder (0.41.0; named-neighbour form):
    /// the strip names the
    /// NEIGHBOUR tab the dragged tab should land
    /// immediately before (`before`; `None` = the end of
    /// the strip) — never a bare gap index, which named a
    /// position in the order the SENDER rendered and
    /// landed elsewhere if the shell's order had moved
    /// since. The pure math (`final_from_neighbor`)
    /// converts (current ids, dragged id, neighbour id)
    /// to the final index against the CURRENT vec — the
    /// strip's own order is never trusted as state, and
    /// an id that names nothing in it denies the move.
    fn move_tab_before(&mut self, id: u64, before: Option<u64>) {
        let Some(from) = self.tab_index(id) else {
            log::error(&format!("tab move: tab={id} decision=deny reason=tab-gone"));
            return;
        };
        // Revamp2: the neighbour math runs over the REAL
        // ids — the parked spare is not a strip neighbour,
        // and because it is always the vec's last record,
        // a real subsequence index IS the vec index.
        let ids: Vec<u64> = self.real_tab_ids();
        let Some(fin) = tabcmd::final_from_neighbor(&ids, id, before) else {
            log::error(&format!(
                "tab move: tab={id} before={before:?} decision=deny reason=neighbour-not-found"
            ));
            return;
        };
        self.apply_tab_move(id, from, fin);
    }

    /// One-step move (0.41.0): Ctrl+Shift+PageUp/PageDown
    /// (the active tab) and the tab menu's Move Left/Right
    /// rows. Clamped at the ends by `core::tabcmd::step_final`
    /// — a step at an edge is a logged no-op, never a wrap.
    fn move_tab_step(&mut self, id: u64, dir: i32) {
        let Some(from) = self.tab_index(id) else {
            log::error(&format!("tab move: tab={id} decision=deny reason=tab-gone"));
            return;
        };
        // Revamp2: the step clamps at the last REAL tab —
        // the parked spare rides past it in the vec and is
        // never a move target.
        let real_len = self.tabs.iter().filter(|t| !t.parked).count();
        let Some(fin) = tabcmd::step_final(real_len, from, dir) else {
            log::error(&format!(
                "tab move: tab={id} dir={dir} decision=deny reason=bad-step"
            ));
            return;
        };
        self.apply_tab_move(id, from, fin);
    }

    /// The new-Pico facts for one tab (0.41.0), assembled
    /// from the shell's own records — the requesting body
    /// named only the tab id. The assembly itself is
    /// core's pure `new_pico_facts_for` since 0.41.1
    /// (Front C F1/F3): the shell only gathers the raw
    /// observations, including this server's port, so the
    /// parsed alias-aware served check
    /// (`server::is_served_url` — the one the Teleport
    /// path uses) classifies localhost-spelled
    /// local-server tabs too.
    fn new_pico_facts(&self, tab: &Tab) -> tabcmd::NewPicoFacts {
        tabcmd::new_pico_facts_for(
            &tab.url,
            tab.is_start || tab.is_downloads || tab.is_history,
            tab.root_id.is_some(),
            self.server.root_id_for_url(&tab.url).is_some(),
            Some(self.server.port()),
            self.dl.has_pending_capture(tab.id),
            tab.view.is_none(),
        )
    }

    /// Open the tab strip's context menu (0.41.0): a
    /// right-click on a tab. Mirrors `on_context_menu`'s
    /// discipline — every open panel (and any existing
    /// menu of either kind) closes first through the one
    /// funnel, the item model and the card position are
    /// core's pure functions, the app supplies only the
    /// live facts (the tab's strip position and its
    /// new-Pico plan), and the chrome is focused so the
    /// menu's keyboard dismissal engages deterministically.
    fn open_tab_menu(&mut self, tab_id: u64, x: f64, y: f64) {
        let Some(idx) = self.tab_index(tab_id) else {
            return; // the tab closed while the command was queued
        };
        self.close_all_panels();
        let plan = tabcmd::new_pico_plan(&self.new_pico_facts(&self.tabs[idx]));
        let items = tabcmd::tab_menu_items(
            idx,
            self.tabs.iter().filter(|t| !t.parked).count(),
            plan,
            !self.closed_tabs.is_empty(),
        );
        let menu_h = ctx_menu_h_for(&items);
        let scale = self.window.scale_factor();
        let inner = self.window.inner_size();
        let (mx, my) = layout::ctx_menu_pos(
            inner.width as f64 / scale,
            inner.height as f64 / scale,
            (x, y),
            menu_h,
        );
        log::info(&format!(
            "tab menu: tab={tab_id} items={} plan={plan:?}",
            items.len()
        ));
        self.tab_menu = Some(TabMenuState {
            tab: tab_id,
            x: mx,
            y: my,
            items,
        });
        self.layout();
        self.push_state(true);
        let _ = self.chrome.focus();
    }

    /// The tab menu's new-window action (0.41.0): launch a
    /// NEW Pico process for this tab. THE ROUTE DECISION,
    /// from the code: Pico is single-window by
    /// construction — `App` owns exactly one
    /// `Rc<Window>`, one chrome WebView and one
    /// `WebContext`; the event loop matches
    /// `Event::WindowEvent { event, .. }` WITHOUT a window
    /// id, every content view is built as a child of the
    /// one window, and the downloads coordinator, the
    /// theme pushes and the panel funnel all assume that
    /// one window. A second in-process window would need
    /// window-id routing through all of it — a redesign,
    /// not a tab action. The safe route is a new PROCESS:
    /// argv handling already opens every openable argument
    /// (`parse_input` per arg in `run`), and two Pico
    /// processes are an accepted, documented posture
    /// (0.40.1's accepted-risk note: state saves are
    /// per-pid-temp atomic renames; 0.41.0 added the
    /// downloads save lock). The plan (`core::tabcmd`)
    /// decides the argument and whether the original
    /// closes; the spawn's SUCCESS is the handoff point —
    /// a failed spawn keeps the original, always.
    fn open_tab_in_new_pico(&mut self, tab_id: u64) {
        let Some(idx) = self.tab_index(tab_id) else {
            log::error(&format!(
                "tab new-pico: tab={tab_id} decision=deny reason=tab-gone"
            ));
            return;
        };
        let plan = tabcmd::new_pico_plan(&self.new_pico_facts(&self.tabs[idx]));
        let url = self.tabs[idx].url.clone();
        let arg = match plan {
            tabcmd::NewPicoPlan::MoveAndClose | tabcmd::NewPicoPlan::OpenWithUrl => {
                Some(url.as_str())
            }
            tabcmd::NewPicoPlan::OpenBare => None,
            tabcmd::NewPicoPlan::NotOffered => {
                log::error(&format!(
                    "tab new-pico: tab={tab_id} decision=deny reason=not-offered url={}",
                    redact_url(&url)
                ));
                return;
            }
        };
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                log::error(&format!("tab new-pico: current_exe failed: {e}"));
                return;
            }
        };
        let mut cmd = std::process::Command::new(&exe);
        if let Some(u) = arg {
            cmd.arg(u);
        }
        match cmd.spawn() {
            Ok(_child) => {
                log::info(&format!(
                    "tab new-pico: tab={tab_id} plan={plan:?} spawned {}",
                    exe.display()
                ));
                if plan == tabcmd::NewPicoPlan::MoveAndClose {
                    // The handoff landed: the original
                    // closes (close_tab picks the neighbour
                    // activation, and never leaves the
                    // window tab-less — it opens a start tab
                    // if this was the only one, which is the
                    // honest end state of "moved away").
                    // Revamp 02 R1: a moved tab is not a
                    // CLOSED tab — keep it out of the
                    // undo-close stack.
                    self.suppress_closed_record = true;
                    self.close_tab(tab_id);
                }
            }
            Err(e) => {
                log::error(&format!(
                    "tab new-pico: tab={tab_id} plan={plan:?} spawn failed: {e} (tab kept)"
                ));
            }
        }
        self.push_state(false);
    }

    /// Execute one parsed tab command whose surface gate
    /// has ALREADY passed (the handler owns parsing,
    /// gating and the one-log-line law). A menu pick is a
    /// tab command too: any executed verb retires the open
    /// tab menu first (its rows are spent), exactly like a
    /// content-menu pick closes its menu.
    fn exec_tab(&mut self, cmd: &tabcmd::TabCommand) {
        if self.tab_menu.take().is_some() {
            self.layout();
        }
        match cmd {
            tabcmd::TabCommand::Move { tab, before } => self.move_tab_before(*tab, *before),
            tabcmd::TabCommand::MoveStep { tab, dir } => self.move_tab_step(*tab, *dir),
            tabcmd::TabCommand::OpenInNewPico { tab } => self.open_tab_in_new_pico(*tab),
            tabcmd::TabCommand::ReopenClosed => self.reopen_closed_tab(),
        }
    }

    /// Reopen the most recently closed tab (revamp 02
    /// G2/R1): pop the closed-tab stack and re-open its
    /// URL as a fresh tab at the strip index it closed
    /// from (clamped to the current strip). The reopen is
    /// an ordinary `add_tab` — fresh-tab reveal rules,
    /// the tab cap, and the URL allowlist all apply as
    /// for any new tab; a refusal (the cap, above all)
    /// puts the entry BACK on the stack rather than
    /// losing it. The position restore rides the one
    /// reorder path (`apply_tab_move`), so the record —
    /// view, history, root — moves as a unit like every
    /// other reorder. An empty stack is a logged no-op:
    /// Ctrl+Shift+T with nothing closed does nothing,
    /// visibly explainable from the log.
    fn reopen_closed_tab(&mut self) {
        let Some(entry) = self.closed_tabs.pop() else {
            log::info("tab reopen: closed-tab stack empty; nothing to reopen");
            return;
        };
        log::info(&format!(
            "tab reopen: {} (closed at index {})",
            redact_url(&entry.url),
            entry.index
        ));
        // Revamp2: a painted spare adopts the reopen —
        // activate + convert, then the same position
        // restore. A miss is the create path, unchanged.
        let id = if entry.url == START_URL {
            self.open_new_tab(None)
        } else if let Some(sid) = self.adopt_spare() {
            self.activate(sid, true);
            self.convert_start_tab(&entry.url);
            sid
        } else {
            self.add_tab(&entry.url, false, true)
        };
        if id == 0 {
            self.closed_tabs.push(entry);
            log::error("tab reopen: refused (tab cap or allowlist); entry kept on the stack");
            return;
        }
        if let Some(from) = self.tab_index(id) {
            // The clamp counts REAL tabs (post-open): the
            // parked spare is never a move target.
            let real_len = self.tabs.iter().filter(|t| !t.parked).count();
            let fin = entry.index.min(real_len - 1);
            if fin != from {
                self.apply_tab_move(id, from, fin);
            }
        }
        self.push_state(false);
    }

    /// One tab body from the CHROME (0.41.0): tab bodies
    /// ride the chrome transport like dl/nav bodies, so
    /// the (boot, req) envelope dedupe guards them exactly
    /// the same way — the envelope is mandatory, a
    /// duplicate or stale-boot body is dropped, and every
    /// body writes exactly one log line.
    fn on_chrome_tab_body(&mut self, raw: &str) {
        let Some((boot, req)) = dl_envelope_id(raw) else {
            log::info("tab command dropped (missing chrome envelope)");
            return;
        };
        if !self.dedupe.check(&Envelope {
            boot,
            req,
            cmd: Command::WinMin,
        }) {
            log::info(&format!(
                "tab command dropped (duplicate or stale boot, req {req})"
            ));
            return;
        }
        let body = normalize_dl_body(raw);
        match tabcmd::parse_tab_body(&body) {
            Ok(cmd) => {
                let name = cmd.name();
                if !tabcmd::spec_for(name).is_some_and(|s| s.allows(tabcmd::TabSurface::Chrome)) {
                    log::error(&format!(
                        "tab command: surface=chrome action={name} decision=deny reason=surface"
                    ));
                    return;
                }
                log::info(&format!(
                    "tab command: surface=chrome action={name} tab={} decision=ok",
                    cmd.tab()
                ));
                self.exec_tab(&cmd);
            }
            Err(deny) => {
                log::error(&format!(
                    "tab command: surface=chrome action={} decision=deny reason={}",
                    tabcmd::action_label(&body),
                    deny.as_str()
                ));
            }
        }
    }

    /// Push the UI state snapshot to the chrome page. Signature-gated:
    /// if the snapshot's content is unchanged, nothing is sent.
    ///
    /// the gate used to be the serialized JSON
    /// itself — every call cloned the themes catalogue and the
    /// Teleport QR matrix and serialized the whole snapshot just
    /// to discover nothing changed, and block events call this
    /// per blocked request. The gate is now a cheap hash over the
    /// primitive fields, computed BEFORE any construction; the
    /// snapshot (and its clones) is built only when the push will
    /// actually be sent, when forced, or when the one-shot focus
    /// hint rides it.
    fn push_state(&mut self, force: bool) {
        // Revamp 03 (R4): push_state runs on every shell
        // beat, so it is the coalesced nav save's clock —
        // a dirty store whose window has expired flushes
        // here even if no further nav mutation arrives.
        if self.nav_dirty
            && wall_now_ms().saturating_sub(self.nav_last_save_ms) >= NAV_SAVE_COALESCE_MS
        {
            self.flush_nav_save();
        }
        use std::hash::{Hash, Hasher};
        let (address, can_back, can_forward, active_error) = match self.active_tab() {
            Some(t) => (
                self.display_address(t),
                t.hist.can_go_back(),
                t.hist.can_go_forward(),
                t.failed.clone().unwrap_or_default(),
            ),
            None => (String::new(), false, false, String::new()),
        };
        let shield_on = self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        let blocked_total = self
            .shield
            .session_blocked
            .load(std::sync::atomic::Ordering::Relaxed);
        let blocked_tab = self.shield.tab_blocked(self.active);
        let lite_on = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        let lite_blocked = self
            .lite
            .session_blocked
            .load(std::sync::atomic::Ordering::Relaxed);
        // The star's filled state (0.41.0): the ACTIVE
        // tab's URL against the bookmark store.
        let bookmarked = self
            .active_tab()
            .map(|t| self.nav.is_bookmarked(&t.url))
            .unwrap_or(false);
        // The cheap signature: every field the snapshot carries,
        // hashed from primitives. The themes catalogue is a
        // process constant (excluded); the Teleport payload is
        // represented by its version counter.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for t in &self.tabs {
            t.id.hash(&mut hasher);
            t.title.hash(&mut hasher);
            t.url.hash(&mut hasher);
            t.loading.hash(&mut hasher);
            t.is_start.hash(&mut hasher);
            t.failed.is_some().hash(&mut hasher);
            t.proc_failed.hash(&mut hasher);
            // Revamp2: the parked flag rides the signature —
            // adoption flips it without touching any hashed
            // field above, and the strip must re-render the
            // moment the spare becomes a real tab.
            t.parked.hash(&mut hasher);
        }
        self.active.hash(&mut hasher);
        self.persist.theme.hash(&mut hasher);
        self.persist.theme_id.hash(&mut hasher);
        self.palette_panel_open.hash(&mut hasher);
        self.teleport_panel_open.hash(&mut hasher);
        self.teleport_version.hash(&mut hasher);
        address.hash(&mut hasher);
        can_back.hash(&mut hasher);
        can_forward.hash(&mut hasher);
        self.services_count.hash(&mut hasher);
        // Downloads (0.32; coordinator 0.34): the panel's open
        // state, the manager's version counter (it bumps on
        // every visible change, so the task list itself needs
        // no hashing) and the persisted settings trio. Notice
        // changes and failed-badge clears always arrive with
        // a FORCED push from the coordinator's effects, so
        // they need no hash here.
        self.downloads_panel_open.hash(&mut hasher);
        // Context menu (0.34.1): its presence, its tab and
        // its item count. (An open always arrives with a
        // forced push from its event arm; this keeps a
        // later unforced push honest about a menu that
        // closed or changed without one.)
        self.context_menu.is_some().hash(&mut hasher);
        if let Some(m) = &self.context_menu {
            m.tab.hash(&mut hasher);
            m.items.len().hash(&mut hasher);
        }
        // Tab menu (0.41.0): same treatment — presence, its
        // tab and its item count. (Tab ORDER itself needs
        // no extra hash: the per-tab loop above hashes ids
        // in vec order, so a reorder moves the signature.)
        self.tab_menu.is_some().hash(&mut hasher);
        if let Some(m) = &self.tab_menu {
            m.tab.hash(&mut hasher);
            m.items.len().hash(&mut hasher);
        }
        self.dl.backend().0.version().hash(&mut hasher);
        self.persist.download_connections.hash(&mut hasher);
        self.persist.downloads_max_concurrent.hash(&mut hasher);
        self.persist.downloads_speed_limit_kbps.hash(&mut hasher);
        active_error.hash(&mut hasher);
        shield_on.hash(&mut hasher);
        self.shield_available.hash(&mut hasher);
        // Polish F9/F11: the shell notice's seq — a new notice
        // always moves the signature.
        self.shell_notice.as_ref().map(|n| n.0).hash(&mut hasher);
        blocked_total.hash(&mut hasher);
        blocked_tab.hash(&mut hasher);
        lite_on.hash(&mut hasher);
        lite_blocked.hash(&mut hasher);
        bookmarked.hash(&mut hasher);
        self.suggest_open.hash(&mut hasher);
        let sig = hasher.finish();
        // The hint is one-shot : it rides exactly
        // one snapshot, and a gated-out push would strand it — so
        // a set hint forces the send, exactly as before.
        let focus_hint = self.pending_focus_addr;
        if !force && !focus_hint && sig == self.last_snap_sig {
            return;
        }
        self.pending_focus_addr = false;
        self.last_snap_sig = sig;
        // The ONE downloads snapshot (0.34): the coordinator's
        // view of tasks, settings, the unseen-failed count
        // and the notice — the chrome's `downloads` key, and
        // (0.35.1, via its `card`) the start page's Downloads
        // card, which the shared state mirrors below for the
        // next start-page render and this push re-sends live
        // after the chrome eval.
        let dl_snapshot = self.dl.snapshot();
        let dl_card = dl_snapshot.card.clone();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            data.downloads_card = dl_snapshot.card.clone();
        }
        let snap = Snap {
            tabs: self
                .tabs
                .iter()
                // Revamp2: the parked spare is projected OUT
                // of the strip — the chrome never learns it
                // exists until adoption unflags it.
                .filter(|t| !t.parked)
                .map(|t| TabSnap {
                    id: t.id,
                    title: t.title.clone(),
                    url: t.url.clone(),
                    loading: t.loading,
                    start: t.is_start,
                    failed: t.failed.is_some(),
                    proc_failed: t.proc_failed,
                })
                .collect(),
            active: self.active,
            theme: self.persist.theme.clone(),
            palette: self.persist.theme_id.clone(),
            themes: if self.themes_sent {
                None
            } else {
                Some(themes_snap())
            },
            palette_open: self.palette_panel_open,
            teleport_open: self.teleport_panel_open,
            address,
            can_back,
            can_forward,
            services: self.services_count,
            downloads: dl_snapshot,
            downloads_open: self.downloads_panel_open,
            bookmarked,
            context_menu: self.context_menu.as_ref().map(|m| CtxMenuSnap {
                x: m.x,
                y: m.y,
                items: m
                    .items
                    .iter()
                    .map(|i| CtxItemSnap {
                        id: i.id.to_string(),
                        label: i.label.to_string(),
                        shortcut: i.shortcut.map(|s| s.to_string()),
                        enabled: i.enabled,
                        sep: i.sep,
                    })
                    .collect(),
            }),
            tab_context_menu: self.tab_menu.as_ref().map(|m| CtxMenuSnap {
                x: m.x,
                y: m.y,
                items: m
                    .items
                    .iter()
                    .map(|i| CtxItemSnap {
                        id: i.id.to_string(),
                        label: i.label.to_string(),
                        shortcut: i.shortcut.map(|s| s.to_string()),
                        enabled: i.enabled,
                        sep: i.sep,
                    })
                    .collect(),
            }),
            active_error,
            shield_on,
            shield_available: self.shield_available,
            shell_notice: self
                .shell_notice
                .as_ref()
                .map(|(seq, kind, text)| ShellNoticeSnap {
                    seq: *seq,
                    kind: kind.clone(),
                    text: text.clone(),
                }),
            blocked_total,
            blocked_tab,
            lite_on,
            lite_blocked,
            teleport: self.teleport.clone(),
            focus_addr: focus_hint,
            version: DISPLAY_VERSION,
        };
        let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
        if snap.themes.is_some() {
            self.themes_sent = true;
        }
        let _ = self
            .chrome
            .evaluate_script(&format!("window.__pico&&window.__pico({json})"));
        // The start page's Downloads card (0.35.1): pushed
        // live to every start tab, gated on a hash of the
        // serialized card so an unchanged card costs one
        // hash and no eval. This sits in push_state's
        // non-gated region (past the signature early-return):
        // the gate above hashes the dl backend version, so
        // download ticks — speed changes included — pass it
        // and the card updates at the popover's cadence,
        // while a fully idle push_state never reaches here.
        // The card JSON is never logged: `newest_name` is
        // the user's own download name on his own start
        // page — page content, not log content.
        {
            use std::hash::{Hash, Hasher};
            let card_json = serde_json::to_string(&dl_card).unwrap_or_else(|_| "{}".to_string());
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            card_json.hash(&mut hasher);
            let card_sig = hasher.finish();
            if card_sig != self.last_dl_card_sig {
                self.last_dl_card_sig = card_sig;
                // Neutralize the script-breakout sequence
                // exactly as the neighbouring pushes do.
                let safe = card_json.replace("</", "<\\/");
                for t in &self.tabs {
                    if t.is_start {
                        if let Some(v) = t.view() {
                            let _ = v.evaluate_script(&format!(
                                "window.__picoSetDownloadsCard&&window.__picoSetDownloadsCard({safe})"
                            ));
                        }
                    }
                }
            }
        }
        // The start page's Bookmarks + Recent sections
        // (0.41.0): pushed live to every start tab, gated
        // on the payloads' own signature inside.
        self.push_nav_to_start_tabs(false);
    }

    /// What the address bar shows for a tab: the file path for locally
    /// served pages (friendlier than the 127.0.0.1 URL), blank for the
    /// start page, the URL otherwise. Derived from the server's
    /// structured URL parse, never substring splitting.
    fn display_address(&self, tab: &Tab) -> String {
        if tab.is_start {
            return String::new();
        }
        if let Some((root_id, rel)) = self.server.url_parts(&tab.url) {
            if let Some(root) = self.server.root_path(root_id) {
                if rel.is_empty() {
                    return clean_display_path(&root);
                }
                let full = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                return clean_display_path(&full);
            }
        }
        tab.url.clone()
    }

    fn sync_shared(&self) {
        let mut data = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        data.theme = self.persist.theme.clone();
        data.palette = self.persist.theme_id.clone();
        data.recents = self.persist.recents.clone();
        data.recents_hidden = self.persist.recents_hidden;
        data.stats = self.stats.view();
    }

    fn push_services_to_start_tabs(&mut self) {
        let json = {
            let data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            serde_json::to_string(&data.services).unwrap_or_else(|_| "[]".to_string())
        };
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetServices&&window.__picoSetServices({json})"
                    ));
                }
            }
        }
    }

    /// Push the "other listeners" aggregate to live start tabs
    /// : one muted count line, never per-port cards.
    fn push_others_to_start_tabs(&mut self) {
        let n = self.others_count;
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetOthers&&window.__picoSetOthers({n})"
                    ));
                }
            }
        }
    }

    fn push_recents_to_start_tabs(&mut self) {
        let json =
            serde_json::to_string(&self.persist.recents).unwrap_or_else(|_| "[]".to_string());
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetRecents&&window.__picoSetRecents({json})"
                    ));
                }
            }
        }
    }

    /// Push the Recents section's visibility to live start tabs
    /// (v24): the bool is a literal from our own state, safe to
    /// interpolate into the hook call.
    fn push_recents_hidden_to_start_tabs(&mut self) {
        let hidden = self.persist.recents_hidden;
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetRecentsHidden&&window.__picoSetRecentsHidden({hidden})"
                    ));
                }
            }
        }
    }

    /// Push the savings band's figures to live start tabs
    /// (0.30). Signature-gated like the chrome snapshot: the
    /// view is hashed first and the JSON is built only when a
    /// figure actually moved, so a block flood costs one hash
    /// per event, not a serialization per request. The band
    /// exists ONLY on the start page — no chrome surface ever
    /// receives these numbers.
    fn push_stats_to_start_tabs(&mut self, force: bool) {
        let sig = self.stats.view_signature();
        if !force && sig == self.last_stats_sig {
            return;
        }
        self.last_stats_sig = sig;
        let view = self.stats.view();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            data.stats = view;
        }
        let json = serde_json::to_string(&view).unwrap_or_else(|_| "{}".to_string());
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetStats&&window.__picoSetStats({json})"
                    ));
                }
            }
        }
    }

    /// The ONE live theme channel (0.35.1): every internal
    /// page (start + downloads) receives theme changes ONLY
    /// through this push — the versioned payload
    /// `{"v":1,"mode":"dark"|"light","palette":"<id>"}`
    /// handed to `window.__picoTheme`. (Through 0.35 the
    /// push reached start tabs only, as `__picoSetTheme`,
    /// and an open Downloads page kept the old theme until
    /// its next data push happened to carry one.) A page's
    /// only other theme input is the INIT bake at serve
    /// time (`render_start` / `render_downloads`).
    fn push_theme_to_internal_tabs(&mut self) {
        // Mode and palette both come from closed sets
        // ("light"/"dark", the palette table).
        // that safety rests entirely on
        // upstream sanitization, so re-check the closed sets AT
        // the sink: a value outside them (a future state-load
        // regression, a hand-edited state.json) must never
        // reach the page — the push is refused whole, before
        // any eval.
        let theme = self.persist.theme.clone();
        let palette = self.persist.theme_id.clone();
        if !matches!(theme.as_str(), "dark" | "light")
            || !pico_core::core::themes::PALETTES
                .iter()
                .any(|p| p.id == palette)
        {
            // (The values are only logged — the log writer
            // strips control/format characters — never
            // interpolated anywhere.)
            log::error(&format!(
                "theme push refused: mode/palette outside the closed sets (mode={theme}, palette={palette})"
            ));
            return;
        }
        let payload = serde_json::json!({
            "v": 1,
            "mode": theme,
            "palette": palette,
        });
        let json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        for t in &self.tabs {
            if t.is_start || t.is_downloads || t.is_history {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoTheme&&window.__picoTheme({json})"
                    ));
                }
            }
        }
    }

    /// The Downloads page's one data shape (0.34 contract):
    /// the coordinator's snapshot JSON — the frozen
    /// `DlSnapshot` fields verbatim. The same JSON is the
    /// page's stored init data and every
    /// `__picoSetDownloads` push. 0.35.1: it carries NO
    /// theme — an internal page's only theme inputs are
    /// the INIT bake at serve time (`render_downloads`
    /// merges the current theme/palette in) and the live
    /// `__picoTheme` push.
    /// Serialize an ALREADY-TAKEN downloads snapshot
    /// (0.41.2): `push_downloads_page` used to snapshot
    /// twice per push — once for its signature, once
    /// again for the payload — cloning every task view
    /// both times (measured ~25 µs at 100 tasks,
    /// ~255 µs at 1000). One snapshot is also more
    /// correct: the signature and the payload now
    /// describe the same instant.
    fn downloads_snapshot_json_of(snap: &pico_core::core::dlcoord::DlSnapshot) -> String {
        serde_json::to_string(snap).unwrap_or_else(|_| "{}".to_string())
    }

    /// Push the Downloads page's data to every live downloads
    /// tab (0.33; payload 0.34). Signature-gated on (snapshot
    /// version, settings tuple) unless forced, like the
    /// start pages' pushes. (0.35.1: theme/palette left the
    /// gate — data pushes carry no theme; theme changes
    /// ride `push_theme_to_internal_tabs`.) Whenever the
    /// JSON is rebuilt the shared init data is refreshed
    /// with it, so a fresh page load renders current data
    /// — never a stale first paint.
    fn push_downloads_page(&mut self, force: bool) {
        use std::hash::{Hash, Hasher};
        let snap = self.dl.snapshot();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        snap.version.hash(&mut hasher);
        snap.settings.default_connections.hash(&mut hasher);
        snap.settings.max_concurrent.hash(&mut hasher);
        snap.settings.speed_limit_kbps.hash(&mut hasher);
        let sig = hasher.finish();
        if !force && sig == self.last_dl_page_sig {
            return;
        }
        self.last_dl_page_sig = sig;
        let json = Self::downloads_snapshot_json_of(&snap);
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            data.downloads_init = json.clone();
        }
        // The JSON rides a <script>-adjacent evaluate, so the
        // script-breakout sequence is neutralized exactly as
        // the asset assembly neutralizes init data.
        let safe = json.replace("</", "<\\/");
        for t in &self.tabs {
            if t.is_downloads {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetDownloads&&window.__picoSetDownloads({safe})"
                    ));
                }
            }
        }
    }

    /// Open the Downloads page (0.33): focus its tab when one
    /// exists, otherwise create it. Opening the page marks
    /// every failed task as seen and retires an open notice
    /// (0.34: the coordinator's `page_visited` owns that
    /// state now — the page IS the failure list).
    fn open_downloads_page(&mut self) {
        let effects = self.dl.page_visited();
        self.exec_dl_effects(effects);
        let existing = self.tabs.iter().find(|t| t.is_downloads).map(|t| t.id);
        match existing {
            Some(id) => {
                self.activate(id, true);
                self.push_state(true);
            }
            None => {
                let id = self.add_tab(DOWNLOADS_URL, false, true);
                if id > 0 {
                    if let Some(t) = self.tab_mut(id) {
                        t.is_downloads = true;
                        t.title = "Downloads".to_string();
                    }
                    self.live_downloads_tabs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(id);
                }
            }
        }
        self.push_downloads_page(true);
    }

    // -- Bookmarks + history (0.41.0, Workstream B) ----------------

    /// Persist the nav store (0.41.0), coalesced
    /// (revamp 03, R4): called at every mutation point,
    /// but the write itself is batched — a burst of
    /// visits (a page load used to cost TWO full
    /// read-merge-rewrite cycles, one for the visit and
    /// one for its title follow) now costs at most one
    /// write per [`NAV_SAVE_COALESCE_MS`]. The write,
    /// when it happens, is the unchanged merge-on-save:
    /// a second running Pico (Move to New Window spawns
    /// one) must not have its records silently erased by
    /// this process's whole-store write, nor erase ours —
    /// and deletions in particular still ride the
    /// in-memory store's tombstones into that merge, so
    /// coalescing can delay a deletion's persistence by
    /// the window but can never resurrect what it
    /// deleted.
    fn save_nav(&mut self) {
        self.nav_dirty = true;
        if wall_now_ms().saturating_sub(self.nav_last_save_ms) >= NAV_SAVE_COALESCE_MS {
            self.flush_nav_save();
        }
    }

    /// Write the nav store NOW if a coalesced save is
    /// pending (revamp 03, R4): the flush half of
    /// `save_nav`, called by the coalesce check itself,
    /// by `push_state` when the window has expired, and
    /// unconditionally at the clean-exit points (tab
    /// close, WinClose, CloseRequested) so a clean exit
    /// never loses a record.
    fn flush_nav_save(&mut self) {
        if !self.nav_dirty {
            return;
        }
        self.nav_dirty = false;
        self.nav_last_save_ms = wall_now_ms();
        // Lane D (F1): the adopting save — on success
        // `self.nav` becomes the merged, sanitized store
        // that was written, which is what licenses the
        // stat-guard fast path's direct write next time
        // (see `core::navstore::save_merged_adopt`).
        if let Err(e) =
            navstore::save_merged_adopt(&navstore::nav_path(), &mut self.nav, wall_now_ms())
        {
            log_nav_save_failure(&e);
        }
    }

    /// The favicon URI map for the nav payloads
    /// (0.41.2): preload the cache for every bookmarked /
    /// visited host (one disk pass, then memory), and
    /// return the positive host-key → `data:` URI map
    /// the payload builders stamp `icon` fields from.
    fn nav_icon_map(&mut self) -> std::collections::HashMap<String, String> {
        let urls: Vec<&str> = self
            .nav
            .bookmarks
            .iter()
            .map(|b| b.url.as_str())
            .chain(self.nav.history.iter().map(|e| e.url.as_str()))
            .collect();
        self.icons.preload(urls);
        self.icons.uri_map()
    }

    /// The start surface's icon map (research 07 §5.5):
    /// preload only what the start page actually paints —
    /// bookmarks + the recent tiles. History-only hosts load
    /// lazily through the full map when the history surface
    /// opens (`nav_icon_map` via `push_history_page`).
    fn nav_icon_map_start(&mut self) -> std::collections::HashMap<String, String> {
        let recent = self.nav.recent(navcmd::RECENT_TILES);
        let urls: Vec<&str> = self
            .nav
            .bookmarks
            .iter()
            .map(|b| b.url.as_str())
            .chain(recent.iter().map(|e| e.url.as_str()))
            .collect();
        self.icons.preload(urls);
        self.icons.uri_map()
    }

    /// The History page's one data shape (0.41.0): the full
    /// entry list as `{entries: [...]}` — the page's stored
    /// init data and every full `__picoSetHistory` push.
    /// (Search answers are a second, query-tagged shape,
    /// built in `exec_nav`.) Carries NO theme, like the
    /// downloads shape. 0.41.2: entries carry `icon`.
    fn history_init_json(&mut self) -> String {
        let icon_map = self.nav_icon_map();
        history_payload_json(&self.nav.history, &icon_map).to_string()
    }

    /// Push the History page's data to every live history
    /// tab (0.41.0). Signature-gated on the serialized
    /// payload unless forced, like the downloads page's
    /// push; whenever the JSON is rebuilt the shared init
    /// data is refreshed with it, so a fresh page load
    /// renders current data.
    /// The nav push signature (0.41.2): the nav-store
    /// and icon-cache revisions packed into one word —
    /// injective for any plausible session (both
    /// counters only increase), so equal signatures
    /// mean the payloads are byte-identical and
    /// different ones mean something the pages show has
    /// changed. O(1): the pre-0.41.2 gates serialized
    /// the full payloads and hashed them on EVERY call
    /// (push_state calls the start-tabs push on every
    /// state push) — measured at up to ~4 ms per call
    /// with a full history, spent even when nothing had
    /// changed.
    fn nav_push_sig(&self) -> u64 {
        (self.nav_rev << 32) | self.icon_rev
    }

    fn push_history_page(&mut self, force: bool) {
        let sig = self.nav_push_sig();
        if !force && sig == self.last_hist_page_sig {
            return;
        }
        self.last_hist_page_sig = sig;
        let json = self.history_init_json();
        let icon_map = self.nav_icon_map();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            data.history_init = json.clone();
            data.history_init_ready = true;
            data.nav_history = self.nav.history.clone();
            data.icon_uris = icon_map;
        }
        let safe = json.replace("</", "<\\/");
        // Perf (Lane D, F2a): only the ACTIVE history tab
        // receives the push. A background history tab used
        // to pay the full payload + DOM rebuild on every
        // recorded navigation in another tab; it now keeps
        // its last paint and is refreshed when it becomes
        // active — `activate` force-pushes the history page
        // for a history tab (see there), and a history tab's
        // own load finish does the same, so an activated
        // history tab never shows stale data. The shared
        // init mirror above is refreshed either way, so a
        // fresh serve is current too.
        for t in &self.tabs {
            if t.is_history && t.id == self.active {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetHistory&&window.__picoSetHistory({safe})"
                    ));
                }
            }
        }
    }

    /// Open the History page (0.41.0): focus its tab when
    /// one exists, otherwise create it — the mirror of
    /// `open_downloads_page`, minus the coordinator's
    /// page-visited bookkeeping (history has none).
    fn open_history_page(&mut self) {
        let existing = self.tabs.iter().find(|t| t.is_history).map(|t| t.id);
        match existing {
            Some(id) => {
                self.activate(id, true);
                self.push_state(true);
            }
            None => {
                let id = self.add_tab(navcmd::HISTORY_URL, false, true);
                if id > 0 {
                    if let Some(t) = self.tab_mut(id) {
                        t.is_history = true;
                        t.title = "History".to_string();
                    }
                    self.live_history_tabs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(id);
                }
            }
        }
        self.push_history_page(true);
    }

    /// Push the start page's Bookmarks + Recent data to
    /// every live start tab (0.41.0), and refresh the
    /// shared mirrors `render_start` bakes into INIT.
    /// Signature-gated on the serialized payloads unless
    /// forced, like the Downloads-card push in
    /// `push_state`.
    fn push_nav_to_start_tabs(&mut self, force: bool) {
        let sig = self.nav_push_sig();
        if !force && sig == self.last_nav_sig {
            return;
        }
        // Perf (Lane D, F4): with no live start tab there is
        // nobody to push to — early-out BEFORE building any
        // JSON or cloning the bookmark/recent mirrors. The
        // signature is NOT consumed and the mirror is marked
        // dirty: the mirror is rebuilt when a start surface
        // actually appears — `add_tab` force-pushes before a
        // new start tab's view is built (so its serve-time
        // INIT bake reads the fresh mirror), `activate`
        // force-pushes a start tab while the mirror is
        // dirty, and the start page's own bookmarks-list
        // request force-pushes after load.
        if !force && !self.tabs.iter().any(|t| t.is_start) {
            self.nav_mirror_dirty = true;
            return;
        }
        self.last_nav_sig = sig;
        self.nav_mirror_dirty = false;
        let icon_map = self.nav_icon_map_start();
        let bookmarks = bookmarks_json(&self.nav.bookmarks, &icon_map).to_string();
        let recent =
            history_entries_json(self.nav.recent(navcmd::RECENT_TILES), &icon_map).to_string();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            data.nav_bookmarks = self.nav.bookmarks.clone();
            data.nav_recent = self.nav.recent(navcmd::RECENT_TILES).to_vec();
            data.icon_uris = icon_map;
        }
        let safe_b = bookmarks.replace("</", "<\\/");
        let safe_r = recent.replace("</", "<\\/");
        for t in &self.tabs {
            if t.is_start {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetBookmarks&&window.__picoSetBookmarks({safe_b})"
                    ));
                    let _ = v.evaluate_script(&format!(
                        "window.__picoSetRecentHistory&&window.__picoSetRecentHistory({safe_r})"
                    ));
                }
            }
        }
    }

    /// Record one committed navigation in the history
    /// store (0.41.0). Called through
    /// `record_visit_and_title` from
    /// the NavigationSettled arm when a pending
    /// candidate's verdict confirms it, and from the
    /// pending-candidate flush points (CommitStart, tab
    /// close, app close) when no verdict arrived. The
    /// title is deliberately NOT taken here: the entry
    /// starts from the host fallback and the helper's
    /// `nav_follow_title` call (or a later title channel
    /// report) corrects it. Internal pages and every
    /// other unrecordable URL are refused inside the
    /// store (the recording rules live in
    /// `core::navstore`, nowhere else).
    fn record_nav_visit(&mut self, url: &str, typed: bool, verdict: Option<(bool, i32)>) {
        // visits to Pico's
        // own file-server pages (per-session port + root
        // token URLs) are not history — the entry would
        // be a dead link next session, and the start
        // page's Recent list must not fill with them.
        if self.server.root_id_for_url(url).is_some()
            || pico_core::core::server::is_served_url(url, self.server.port())
        {
            return;
        }
        // Revamp 03 (R2+R3): the record carries the
        // candidate's typed flag and, on the verdict
        // path, the verdict itself — the store counts
        // typed visits and applies the hidden rule.
        // Verdict-less flush records pass `None` and
        // count as proven, never hidden.
        if self
            .nav
            .record_visit_full(url, "", wall_now_ms(), typed, verdict)
        {
            self.nav_rev += 1;
            self.save_nav();
            self.push_nav_to_start_tabs(false);
            self.push_history_page(false);
        }
    }

    /// Record one visit AND follow the recording tab's
    /// already-settled title into the new entry
    /// : every `PendingVisit` record
    /// site (verdict, flush, eviction) goes through here
    /// instead of calling `record_nav_visit` bare. The
    /// title follow is what the bare call missed: at
    /// flush time the tab's title is still the outgoing
    /// page's — exactly the title the flushed entry
    /// should carry — and at verdict time it may already
    /// be the new page's final title; either way a
    /// settled title (non-empty, not the "Loading…"
    /// placeholder) belongs on the entry now, not only
    /// if a later title event happens to fire for it.
    fn record_visit_and_title(
        &mut self,
        idx: usize,
        url: &str,
        typed: bool,
        verdict: Option<(bool, i32)>,
    ) {
        self.record_nav_visit(url, typed, verdict);
        let title = self.tabs[idx].title.clone();
        if !title.is_empty() && title != "Loading…" {
            self.nav_follow_title(url, &title);
        }
    }

    /// Follow a page's reported title into its history
    /// entry (0.41.0): called from the title channels
    /// (DocumentTitleChanged, observer notes) once the
    /// tab's title settles.
    fn nav_follow_title(&mut self, url: &str, title: &str) {
        if self.nav.note_title(url, title) {
            self.nav_rev += 1;
            self.save_nav();
            self.push_nav_to_start_tabs(false);
            self.push_history_page(false);
        }
    }

    /// Toggle the ACTIVE tab's bookmark (0.41.0): the
    /// star button, Ctrl+D (both focus worlds), one path.
    /// An unrecordable active URL (an internal page, a
    /// failed tab) is a logged no-op — the star is a
    /// mirror, and there is nothing to mirror.
    fn toggle_active_bookmark(&mut self) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let url = tab.url.clone();
        let title = if tab.title == "Loading…" {
            String::new()
        } else {
            tab.title.clone()
        };
        if !navstore::is_recordable_url(&url) {
            log::info(&format!(
                "nav command: action=bookmark-toggle decision=skip reason=unrecordable url={}",
                redact_url(&url)
            ));
            // ROUND 3 (audit 02 F2): when the refusal is
            // because the address carries a secret
            // (userinfo, or a secret query/fragment value),
            // the user gets the bookmark-secret notice —
            // a silent star on a secret-bearing page read
            // as a broken star. Other unrecordable shapes
            // (internal pages, local files) stay log-only.
            if url_has_userinfo(&url) || tabcmd::has_persisted_secret(&url) {
                self.set_shell_notice(
                    "bookmark-secret",
                    "The address carries a secret, so it isn't saved.",
                );
            }
            return;
        }
        // the doc above always
        // promised a failed tab is a logged no-op, but
        // only the recordability check ran — a failed tab
        // (no view) bookmarked its dead URL, and a tab
        // still loading bookmarked the PREVIOUS page's
        // URL wearing the previous page's title, which
        // then stuck (titles only update history entries,
        // never bookmarks).
        if tab.view.is_none() || tab.loading {
            log::info(&format!(
                "nav command: action=bookmark-toggle decision=skip reason=not-settled url={}",
                redact_url(&url)
            ));
            return;
        }
        // Pico's own file-
        // server pages carry a per-session port + root
        // token — a bookmark of one is a dead link next
        // session. (The local FILE stays reachable from
        // the start page's services/recents, as before.)
        if self.server.root_id_for_url(&url).is_some()
            || pico_core::core::server::is_served_url(&url, self.server.port())
        {
            log::info(&format!(
                "nav command: action=bookmark-toggle decision=skip reason=server-root url={}",
                redact_url(&url)
            ));
            return;
        }
        // Polish F11: the outcome is distinguishable — a cap
        // refusal is not an un-bookmark, and it gets feedback
        // through the shell notice instead of a silent star.
        let outcome = self
            .nav
            .toggle_bookmark_outcome(&url, &title, wall_now_ms());
        let on = outcome == navstore::BookmarkOutcome::Added;
        self.nav_rev += 1;
        log::info(&format!(
            "nav command: action=bookmark-toggle decision=ok bookmarked={on} outcome={outcome:?} url={}",
            redact_url(&url)
        ));
        self.save_nav();
        self.push_state(true);
        self.push_nav_to_start_tabs(false);
        if outcome == navstore::BookmarkOutcome::RefusedCap {
            self.set_shell_notice(
                "bookmark-cap",
                "(1,000) — remove a bookmark to add another.",
            );
        } else if outcome == navstore::BookmarkOutcome::Unrecordable {
            // ROUND 3 (audit 02 F2): the Unrecordable
            // outcome got no feedback at all — the star
            // silently did nothing. Same notice as the
            // secret-bearing early refusal above.
            self.set_shell_notice(
                "bookmark-secret",
                "The address carries a secret, so it isn't saved.",
            );
        } else if outcome == navstore::BookmarkOutcome::Added {
            // ROUND 3 (notice channel): a bookmark actually
            // landed — any standing bookmark notice (cap or
            // secret kind) is stale and clears; a tab-cap
            // notice is a different kind and survives.
            let cleared = self.clear_shell_notice_kind("bookmark-cap")
                || self.clear_shell_notice_kind("bookmark-secret");
            if cleared {
                self.push_state(true);
            }
        }
    }

    /// Execute one parsed nav command whose surface gate
    /// has ALREADY passed (the handlers own parsing,
    /// gating and the one-log-line law). `tab_id` is the
    /// sending content tab for page surfaces, `None` for
    /// the chrome.
    fn exec_nav(&mut self, cmd: &navcmd::NavCommand, tab_id: Option<u64>) {
        use navcmd::NavCommand as C;
        match cmd {
            C::BookmarkToggle => self.toggle_active_bookmark(),
            C::BookmarkQuery => self.push_state(true),
            C::BookmarksList => self.push_nav_to_start_tabs(true),
            C::BookmarkRemove { url } => {
                if self.nav.remove_bookmark(url, wall_now_ms()) {
                    self.nav_rev += 1;
                    self.save_nav();
                    self.push_nav_to_start_tabs(true);
                    self.push_state(true);
                }
            }
            C::HistoryList => self.push_history_page(true),
            C::HistorySearch { query } => {
                let entries = self.nav.search_history(query);
                let icon_map = self.nav_icon_map();
                // Lane D (F2b): the search answer rides the
                // same v2 side-map shape as the full payload,
                // plus its query tag.
                let mut payload = history_payload_json(&entries, &icon_map);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert(
                        "query".to_string(),
                        serde_json::Value::String(query.clone()),
                    );
                }
                let safe = payload.to_string().replace("</", "<\\/");
                if let Some(t) = tab_id.and_then(|id| self.tabs.iter().find(|t| t.id == id)) {
                    if let Some(v) = t.view() {
                        let _ = v.evaluate_script(&format!(
                            "window.__picoSetHistory&&window.__picoSetHistory({safe})"
                        ));
                    }
                }
            }
            C::HistoryRemove { url } => {
                if self.nav.remove_history(url, wall_now_ms()) {
                    self.nav_rev += 1;
                    self.save_nav();
                    self.push_history_page(true);
                    self.push_nav_to_start_tabs(false);
                }
            }
            C::HistoryClear => {
                if !self.nav.history.is_empty() {
                    self.nav.clear_history(wall_now_ms());
                    self.nav_rev += 1;
                    // Polish F15: Clear History also clears
                    // the closed-tab stack — the session's
                    // revisitable list of closed pages must not
                    // survive an explicit clear. Per-tab
                    // back/forward stacks STAY: that is the
                    // mainstream convention (a clear empties
                    // the stored history, not the live session's
                    // traversal state) — recorded here as a
                    // deliberate decision.
                    self.closed_tabs.clear();
                    // Polish F14 (flow B): visits still pending
                    // their verdict at the clear belong to the
                    // cleared history — drop every tab's pending
                    // candidates now, so a later flush cannot
                    // record them past the watermark.
                    for t in &mut self.tabs {
                        let _ = t.pending_visit.flush_all();
                    }
                    self.save_nav();
                    self.push_history_page(true);
                    self.push_nav_to_start_tabs(false);
                }
            }
            C::SuggestionsQuery { query } => {
                let items = self
                    .nav
                    .suggestions(query, wall_now_ms(), navcmd::SUGGESTION_LIMIT);
                // 0.41.2: each row's favicon rides along as
                // its host's cached `data:` URI (or null —
                // the chrome keeps the kind glyph then).
                self.icons.preload(items.iter().map(|s| s.url.as_str()));
                let payload = serde_json::json!({
                    "query": query,
                    "items": items.iter().map(|s| serde_json::json!({
                        "url": s.url,
                        "title": s.title,
                        "kind": match s.kind {
                            navstore::SuggestionKind::Bookmark => "bookmark",
                            navstore::SuggestionKind::History => "history",
                        },
                        "icon": self.icons.cached_uri_for_url(&s.url)
                            .map(serde_json::Value::String)
                            .unwrap_or(serde_json::Value::Null),
                    })).collect::<Vec<_>>(),
                });
                let safe = payload.to_string().replace("</", "<\\/");
                let _ = self.chrome.evaluate_script(&format!(
                    "window.__picoNavSuggestions&&window.__picoNavSuggestions({safe})"
                ));
                if !self.suggest_open {
                    self.suggest_open = true;
                    self.layout();
                }
            }
        }
    }

    /// One nav body from the CHROME (0.41.0): nav bodies
    /// ride the chrome transport like dl bodies, so the
    /// (boot, req) envelope dedupe guards them exactly
    /// the same way — the envelope is mandatory, a
    /// duplicate or stale-boot body is dropped, and every
    /// body writes exactly one log line.
    fn on_chrome_nav_body(&mut self, raw: &str) {
        let Some((boot, req)) = dl_envelope_id(raw) else {
            log::info("nav command dropped (missing chrome envelope)");
            return;
        };
        if !self.dedupe.check(&Envelope {
            boot,
            req,
            cmd: Command::WinMin,
        }) {
            log::info(&format!(
                "nav command dropped (duplicate or stale boot, req {req})"
            ));
            return;
        }
        let body = normalize_dl_body(raw);
        match navcmd::parse_nav_body(&body) {
            Ok(cmd) => {
                let name = cmd.name();
                if !navcmd::spec_for(name).is_some_and(|s| s.allows(navcmd::NavSurface::Chrome)) {
                    log::error(&format!(
                        "nav command: surface=chrome action={name} decision=deny reason=surface"
                    ));
                    return;
                }
                log::info(&format!(
                    "nav command: surface=chrome action={name} decision=ok"
                ));
                self.exec_nav(&cmd, None);
            }
            Err(deny) => {
                log::error(&format!(
                    "nav command: surface=chrome decision=deny reason={}",
                    deny.as_str()
                ));
            }
        }
    }

    /// One nav body from a CONTENT page (0.41.0) — the
    /// start page or the history page. The surface is
    /// decided by the SENDING tab's kind under the
    /// conjunctive gates (history: history tab AND on the
    /// history URL; start: start tab AND on the start
    /// URL — the action dispatch's gate shape), BEFORE
    /// parsing; then the frozen parser and the per-verb
    /// surface table decide. Every body writes exactly
    /// one log line.
    fn on_nav_page_body(&mut self, tab_id: u64, raw: &str) {
        let label = navcmd::action_label(raw);
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            log::error(&format!(
                "nav action: kind={label} tab={tab_id} decision=deny reason=tab-gone"
            ));
            return;
        };
        let surface = if navcmd::history_page_gate(tab.is_history, navcmd::is_history_url(&tab.url))
        {
            Some(navcmd::NavSurface::History)
        } else if tab.is_start && on_start_page(&tab.url) {
            Some(navcmd::NavSurface::Start)
        } else {
            None
        };
        let Some(surface) = surface else {
            log::error(&format!(
                "nav action: kind={label} tab={tab_id} decision=deny reason=not-on-nav-page"
            ));
            return;
        };
        match navcmd::parse_nav_body(raw) {
            Ok(cmd) => {
                if !navcmd::spec_for(cmd.name()).is_some_and(|s| s.allows(surface)) {
                    log::error(&format!(
                        "nav action: kind={label} tab={tab_id} decision=deny reason=surface"
                    ));
                    return;
                }
                log::info(&format!(
                    "nav action: kind={label} tab={tab_id} decision=ok cmd={}",
                    cmd.name()
                ));
                self.exec_nav(&cmd, Some(tab_id));
            }
            Err(deny) => {
                log::error(&format!(
                    "nav action: kind={label} tab={tab_id} decision=deny reason={}",
                    deny.as_str()
                ));
            }
        }
    }

    /// The coordinator's landing facts for one tab RIGHT
    /// NOW (0.34): whether the capture's tab still exists,
    /// its current navigation epoch (0 when the tab is
    /// gone — the coordinator's `tab_alive: false`
    /// dominates), and whether it is the only tab. These
    /// are the app's live answers to the questions the
    /// coordinator's deferred fate decision asks.
    fn landing_facts_now(&self, tab_id: u64) -> pico_core::core::dlcoord::LandingFacts {
        match self.tabs.iter().find(|t| t.id == tab_id) {
            Some(t) => pico_core::core::dlcoord::LandingFacts {
                tab_alive: true,
                nav_epoch: t.nav_epoch,
                only_tab: self.tabs.len() <= 1,
            },
            None => pico_core::core::dlcoord::LandingFacts {
                tab_alive: false,
                nav_epoch: 0,
                only_tab: self.tabs.len() <= 1,
            },
        }
    }

    /// Execute the coordinator's effects (0.34): the ONE
    /// funnel every coordinator call's output runs through.
    /// Effects are executed in order; an effect that itself
    /// produces effects (opening the panel reports back
    /// into the coordinator) queues behind the rest. The
    /// notice timer is armed at the end, from the resulting
    /// snapshot.
    fn exec_dl_effects(&mut self, effects: Vec<pico_core::core::dlcoord::DlEffect>) {
        use pico_core::core::dlcoord::DlEffect;
        let notice_was_open = self.dl_notice_open();
        let popover_h_before = self.dl_popover_h();
        let mut queue: std::collections::VecDeque<DlEffect> = effects.into();
        while let Some(effect) = queue.pop_front() {
            match effect {
                DlEffect::Log(msg) => log::info(&msg),
                DlEffect::LogError(msg) => log::error(&msg),
                DlEffect::ExecuteFate { tab, fate } => {
                    self.exec_dl_fate(tab, fate);
                }
                DlEffect::PushChrome => self.push_state(true),
                DlEffect::PushPage => self.push_downloads_page(false),
                DlEffect::OpenDownloadsPage => self.open_downloads_page(),
                DlEffect::OpenPanel => {
                    // Mirror the old chrome Downloads arm:
                    // the panels are mutually exclusive.
                    self.teleport = None;
                    self.teleport_version += 1;
                    self.teleport_panel_open = false;
                    self.palette_panel_open = false;
                    // A panel opening supersedes the context
                    // menu (0.34.1), as the menu supersedes it.
                    self.context_menu = None;
                    self.downloads_panel_open = true;
                    self.layout();
                    self.push_state(true);
                    // The funnel law: opening the panel
                    // (any route) reports back.
                    queue.extend(self.dl.panel_opened());
                }
                DlEffect::ClosePanel => {
                    self.downloads_panel_open = false;
                    self.layout();
                    self.push_state(true);
                }
                DlEffect::ShellOpenFolder(path) => {
                    open_folder_in_explorer(&path);
                }
                DlEffect::ShellOpenFile(path) => {
                    open_file_in_explorer(&path);
                }
                DlEffect::PersistDownloadsSettings(settings) => {
                    self.persist.download_connections = settings.default_connections;
                    self.persist.downloads_max_concurrent = settings.max_concurrent;
                    self.persist.downloads_speed_limit_kbps =
                        settings.speed_limit_kbps.unwrap_or(0);
                    self.save_state();
                }
            }
        }
        // The toast changes the chrome's height claim: if
        // its open state flipped during this batch, relayout
        // once (the per-effect paths already relayout for
        // panel changes; the notice had no such hook in
        // 0.33's field writes either — its show/retire
        // helpers called layout() directly).
        // the popover's height claim moves with
        // the task list too — a task added/removed or an
        // error row appearing while the panel is open changes
        // the implied extension without any notice flip, and
        // through 0.34.1 nothing relayouted, so the rect sat
        // at the stale height (indefinitely under a Failed
        // notice, which has no expiry timer). Relayout when
        // the price moved during this batch.
        if self.dl_notice_open() != notice_was_open
            || (self.downloads_panel_open && self.dl_popover_h() != popover_h_before)
        {
            self.layout();
        }
        self.arm_dl_notice_timer();
    }

    /// Execute ONE tab fate (0.34): the tab-side action a
    /// landed capture decided. The restore/go-back bodies
    /// are 0.33's capture-unwind EXECUTION code, reused
    /// verbatim minus the decision (the coordinator owns
    /// the decision now; `capture_started` already applied
    /// the fate's state half where the capture is
    /// concerned — these run the view/history half).
    ///
    /// each executed fate
    /// logs exactly one `download tab fate: …` line, at
    /// the point of commitment inside its arm (see the
    /// RestoreTo / GoBack notes) — through 0.34 a fate
    /// executed with no log line at all, so a field log
    /// could not say what happened to the capturing tab.
    fn exec_dl_fate(&mut self, tab_id: u64, fate: pico_core::core::dlcoord::TabFate) {
        use pico_core::core::dlcoord::TabFate;
        match fate {
            TabFate::None => {}
            TabFate::RestoreTo(url) => {
                // the fate
                // log line sits AFTER this early return, at
                // the point of commitment below — a missing
                // tab restores nothing, so it must not claim
                // a restore. (fate_step already revalidated
                // the tab alive, so this path is defensive
                // only.)
                let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
                    return;
                };
                // The restore target is host data; if it
                // carries userinfo, register the navigation
                // expectation first (an
                // unmarked expectation-free load of a
                // credentialed URL is denied by the
                // navigation handler).
                if pico_core::core::ipc::url_has_userinfo(&url) {
                    self.expect_nav(tab_id, &url);
                }
                let tab = &mut self.tabs[idx];
                // The finish of the file navigation is
                // swallowed by the coordinator
                // (`navigation_finished`) — no marker is
                // needed here.
                tab.urlstate = UrlState::with_url(&url);
                tab.url = url.clone();
                if let Some(view) = tab.view() {
                    let _ = view.load_url(&url);
                }
                // 0.34.1: exactly one fate line per
                // execution, after the point of commitment.
                let redacted = redact_url(&url);
                log::info(&format!(
                    "download tab fate: restored tab {tab_id} to {redacted}"
                ));
            }
            TabFate::GoBack => {
                // `App::go`'s back half, verbatim in shape:
                // record the traversal intent in the history
                // machine (it returns the target), let the
                // webview perform the move, and re-arm the
                // one-shot expectation if the target is a
                // credentialed entry.
                // The landing reconciles through the reducer
                // like any traversal.
                let now_ms = stats_now_ms();
                let mut target_url: Option<String> = None;
                if let Some(tab) = self.tab_mut(tab_id) {
                    if let Some(target) = tab.hist.go_back(now_ms) {
                        target_url = Some(target.to_string());
                        if let Some(v) = tab.view() {
                            let _ = v.evaluate_script("history.back()");
                        }
                        // 0.34.1: the fate line fires only
                        // here — go_back returning a target
                        // is the point of commitment; with
                        // no target (or no tab) no traversal
                        // happened and no line is claimed.
                        log::info(&format!("download tab fate: tab {tab_id} back"));
                    }
                }
                if let Some(target) = &target_url {
                    if pico_core::core::ipc::url_has_userinfo(target) {
                        self.expect_nav(tab_id, target);
                    }
                }
            }
            TabFate::ConvertToStart => {
                self.convert_tab_to_start(tab_id);
                // 0.34.1: exactly one fate line per
                // execution (fate_step revalidated the tab
                // alive, so the conversion has a tab).
                log::info(&format!(
                    "download tab fate: converted tab {tab_id} to start"
                ));
            }
            TabFate::CloseTab => {
                self.close_tab(tab_id);
                log::info(&format!("download tab fate: closed tab {tab_id}"));
            }
        }
        if self.tabs.iter().any(|t| t.id == tab_id) {
            self.push_state(true);
        }
    }

    /// Arm the notice expiry timer (0.34): after effects
    /// execute, if the coordinator's notice is open and no
    /// timer was armed for its sequence yet, spawn the
    /// one-shot sleep thread (the cookie timeout's pattern)
    /// that posts `DownloadNoticeExpired`. Durations are
    /// 0.33's, preserved exactly: started 4 s, blocked 4 s,
    /// finished 5 s, failed NEVER (a failed notice retires
    /// only by click or by opening the downloads page).
    fn arm_dl_notice_timer(&mut self) {
        use pico_core::core::dlcoord::NoticeKind;
        let snap = self.dl.snapshot();
        let Some(notice) = snap.notice else {
            return;
        };
        if !notice.open || notice.seq == self.dl_notice_armed_seq {
            return;
        }
        let ms = match notice.kind {
            NoticeKind::Started => 4000,
            NoticeKind::Blocked => 4000,
            NoticeKind::Finished => 5000,
            NoticeKind::Failed => return,
        };
        self.dl_notice_armed_seq = notice.seq;
        let seq = notice.seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            let _ = proxy.send_event(UserEvent::DownloadNoticeExpired { seq });
        });
    }

    /// One downloads body from the CHROME (0.34): the dl
    /// bodies ride the chrome transport, so the (boot, req)
    /// dedupe guards them exactly like `Command` envelopes
    /// (a transport double-fire must not double-apply a
    /// downloads verb). Parse via the frozen dlcmd parser
    /// over the normalized body; a denial writes exactly
    /// one log line — no silent drop.
    fn on_chrome_dl_body(&mut self, raw: &str) {
        // the envelope is mandatory on this
        // transport. Through 0.35.1 a body whose boot/req were
        // absent or mistyped skipped the dedupe — and with it
        // the stale/retired-boot rejection — and dispatched
        // anyway. Pico's own chrome JS always sends a valid
        // envelope (`send()` sets v/boot/req after the payload
        // merge), so an envelope-less body is dropped like a
        // parse failure.
        let Some((boot, req)) = dl_envelope_id(raw) else {
            log::info("downloads command dropped (missing chrome envelope)");
            return;
        };
        {
            // The dedupe consults the command only for its
            // Ready-ness (boot adoption); a non-Ready
            // placeholder preserves the strict rule that a
            // fresh boot's count starts at its first Ready.
            // `check` returns true for a FIRST delivery (the
            // pair was unseen and is now recorded) — the same
            // polarity as the command path in `on_chrome_cmd`.
            // through 0.34.1 this guard was
            // inverted (it returned early on a variable
            // holding the check's "accepted"), which dropped every
            // chrome-surface downloads verb on its normal
            // single delivery — the toolbar button, the
            // popover's rows, Add URL, the toast's dismiss —
            // while re-deliveries and stale-boot bodies (for
            // which `check` returns false) were dispatched,
            // repeatedly. The downloads PAGE surface has no
            // dedupe and kept working, which is why the dead
            // chrome surface shipped unnoticed.
            if !self.dedupe.check(&Envelope {
                boot,
                req,
                cmd: Command::WinMin,
            }) {
                log::info(&format!(
                    "downloads command dropped (duplicate or stale boot, req {req})"
                ));
                return;
            }
        }
        let body = normalize_dl_body(raw);
        match pico_core::core::dlcmd::parse_dl_body(&body) {
            Ok(cmd) => {
                let name = cmd.name();
                // the per-verb surface table is a
                // gate, not documentation — a verb the chrome
                // surface never emits is denied here, so a
                // compromised chrome context cannot reach
                // page-only verbs (delete-file, refresh, …).
                if !pico_core::core::dlcmd::spec_for(name)
                    .is_some_and(|s| s.allows(pico_core::core::dlcmd::DlSurface::Chrome))
                {
                    log::error(&format!(
                        "downloads command: surface=chrome action={name} decision=deny reason=surface"
                    ));
                    return;
                }
                let effects = if cmd == pico_core::core::dlcmd::DlCommand::DismissNotice {
                    self.dl.notice_clicked()
                } else {
                    self.dl
                        .dispatch(cmd, pico_core::core::dlcoord::DlSource::Chrome)
                };
                log::info(&format!(
                    "downloads command: surface=chrome action={name} decision=ok"
                ));
                self.exec_dl_effects(effects);
            }
            Err(deny) => {
                log::error(&format!(
                    "downloads command: surface=chrome decision=deny reason={}",
                    deny.label()
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Paths, navigation, watcher (App)
// ---------------------------------------------------------------------------

/// File paths go into the address bar as the plain OS path — no file://
/// form, no backslash noise.
fn clean_display_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        s.trim_start_matches(r"\\?\").to_string()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

impl App {
    fn save_state(&mut self) {
        // The Shield's persisted fields ride along :
        // the toggle mirrors the runtime flag. 0.30: the
        // savings book is the lifetime authority — its figures
        // mirror into `persist.stats`, and the legacy
        // `blocked_total` is kept equal to the book's Shield
        // count so a downgrade-era reader still sees the true
        // lifetime (and a pre-0.30 file's value seeds the book
        // at startup, once).
        self.persist.shield_on = self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        self.persist.lite_on = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        self.persist.stats = self.stats.lifetime();
        self.persist.blocked_total = self.persist.stats.shield.blocked;
        // REMASTER 04-F1: two-process merge on save, the
        // state.json counterpart of the nav store's
        // merge-on-save. Move to New Window spawns a second
        // process by design; without this, whichever
        // process saved last rewound the other's whole
        // session from its startup snapshot (theme, recents,
        // the lifetime stats book, the set-once legacy
        // downloads folder). Re-read the on-disk state
        // through the checked loader, merge against the
        // startup baseline, save the merged value, and
        // adopt it as both the in-memory state and the new
        // baseline. A disk read that fails (missing or
        // corrupt) saves ours exactly as before.
        // ROUND 3 ST-2: the load → merge → write sequence
        // runs under the state SaveLock (see
        // `save_state_snapshot_merged`), mirroring the nav
        // store's discipline.
        let merged = save_state_snapshot_merged(
            &pstore::state_path(),
            &self.persist_baseline,
            &self.persist,
        );
        self.persist = merged.clone();
        self.persist_baseline = merged;
        self.sync_shared();
    }

    /// The Shield's lists finished compiling : pages
    /// that loaded before the cosmetic script existed get it
    /// pushed now (later loads of doc-start-less tabs are handled
    /// in on_page_load), and the shell learns the blocked counts.
    fn on_shield_ready(&mut self) {
        // Polish F7: ShieldReady is now sent ONLY when an
        // engine actually installed (the acquire thread's
        // contract) — so this log line is true, and the
        // snapshot's shield_available flips with it.
        self.shield_available = self.shield.engine_snapshot().is_some();
        if self.shield_available && self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            log::info("shield: engine active");
        } else if self.shield_available {
            // ROUND 3 SH-S2: an engine is installed but the
            // toggle is off — say that, not "engine active".
            log::info("shield: engine installed, Shield off");
        } else {
            log::error("shield: lists unavailable — Shield is NOT protecting this session yet");
        }
        if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(script) = self.shield.document_script() {
                for t in &self.tabs {
                    if t.doc_start_script || t.is_start {
                        continue;
                    }
                    if let Some(v) = t.view() {
                        let _ = v.evaluate_script(&script);
                    }
                }
            }
        }
        self.push_state(true);
    }

    /// Scriptlet prune reports : log a capped sample
    /// — `shield prune: host=<page host> path=<p> n=<count>` —
    /// so pico.log carries positive proof the scriptlet layer
    /// stripped ad data. The items come from page context and
    /// are otherwise worthless by design: they move no counter
    /// and gate nothing (a page could forge them; the log is a
    /// diagnostic, not a ledger).
    /// through 0.41.2 this handler had
    /// NO sender checks at all — any page context (including
    /// the start tab's privileged channel) could write these
    /// lines naming arbitrary paths. It now carries the same
    /// sender discipline as `on_lite_chosen` /
    /// `on_shield_pruned`, verbatim in shape: the Shield
    /// engine on, a live content tab (never the start tab),
    /// currently on a PUBLIC origin. (The parse layer's
    /// credential-shaped-head drop is core's half of C-F2;
    /// this gate is the shell's half.)
    fn on_shield_prune(&mut self, tab: u64, items: &[PruneItem]) {
        if !self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return; // stale event for a closed tab
        };
        if t.is_start || t.view().is_none() {
            return;
        }
        if pico_core::core::filterpipe::classify_origin(&t.url)
            != pico_core::core::filterpipe::OriginClass::Public
        {
            return;
        }
        let (committed, pending) = self.shield.page_state(tab);
        let page = if committed.is_empty() {
            &pending
        } else {
            &committed
        };
        let host = pico_core::core::shield::host_of(page).unwrap_or_default();
        for item in items {
            if !self.shield.claim_prune_log() {
                break;
            }
            log::info(&format!(
                "shield prune: host={host} path={} n={}",
                item.path, item.count
            ));
        }
    }

    /// A tab's Lite gate designated its chosen video
    ///. The report is a payload-free hint from page
    /// context — any page can post it — so it is honored only
    /// when the sender is exactly what the gate runs on: a live
    /// content tab (never the start tab, whose privileged
    /// channel this is not), currently on a PUBLIC origin, with
    /// Lite on. The flag's only effect is as a `filterpipe`
    /// fact; the first designation per document logs one line.
    fn on_lite_chosen(&mut self, tab: u64) {
        if !self.lite.on.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return; // stale event for a closed tab
        };
        if t.is_start || t.view().is_none() {
            return;
        }
        if pico_core::core::filterpipe::classify_origin(&t.url)
            != pico_core::core::filterpipe::OriginClass::Public
        {
            return;
        }
        if self.lite.mark_chosen(tab) && self.lite.claim_chosen_log() {
            let host = pico_core::core::shield::host_of(&t.url).unwrap_or_default();
            log::info(&format!("lite chosen: tab={tab} host={host}"));
        }
    }

    /// Polish F6: a tab's Lite gate released its chosen
    /// designation because the chosen element is no longer in
    /// the document. Same sender discipline as
    /// `on_lite_chosen`; the effect is only clearing the host
    /// mirror, so the tab's chosen Media exemption drops.
    fn on_lite_unchosen(&mut self, tab: u64) {
        if !self.lite.on.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return;
        };
        if t.is_start || t.view().is_none() {
            return;
        }
        if pico_core::core::filterpipe::classify_origin(&t.url)
            != pico_core::core::filterpipe::OriginClass::Public
        {
            return;
        }
        self.lite.clear_chosen(tab);
    }

    /// A measured prune report (0.30). The figures come from
    /// page context — a page can post this IPC directly — so
    /// the sender discipline matches `on_lite_chosen` exactly
    /// (a live, public, non-start content tab, the relevant
    /// engine ON), and the book applies its own gates on top:
    /// per-tab rate floor, session byte ceiling, payload
    /// bounds. A report that passes moves ONLY the pruned
    /// figures (never the blocked counts, never the ≈
    /// estimates); accepted reports log a capped sample.
    fn on_shield_pruned(&mut self, tab: u64, bytes: u64, events: u64) {
        if !self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return; // stale event for a closed tab
        };
        if t.is_start || t.view().is_none() {
            return;
        }
        if pico_core::core::filterpipe::classify_origin(&t.url)
            != pico_core::core::filterpipe::OriginClass::Public
        {
            return;
        }
        if self.stats.record_prune(tab, bytes, events, stats_now_ms()) {
            if self.stats.claim_prune_log() {
                let host = pico_core::core::shield::host_of(&t.url).unwrap_or_default();
                log::info(&format!(
                    "shield pruned: tab={tab} host={host} bytes={bytes} events={events}"
                ));
            }
            self.push_stats_to_start_tabs(false);
        }
    }

    /// Convert a content tab into the start tab in place
    /// (0.32.3): the mirror image of `convert_start_tab`.
    /// Used by the download unwind when the tab has no
    /// committed page to return to — a fresh tab or a popup
    /// adoption whose first navigation was the captured
    /// file. The start classification is LIVE (the shared
    /// set the navigation handler reads), so the existing
    /// view follows the flip immediately; the record reset
    /// mirrors the start half of `add_tab`'s seeding.
    fn convert_tab_to_start(&mut self, tab_id: u64) {
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        if self.tabs[idx].is_start {
            return;
        }
        // The tab may hold or borrow a static-server root
        // (it was showing a local page): release through
        // the one path that owns root bookkeeping.
        self.set_tab_root(idx, None);
        // 0.33 hygiene: a downloads tab converting to start
        // leaves the downloads classification too.
        self.live_downloads_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tab_id);
        // 0.41.0 hygiene: same for a history tab.
        self.live_history_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tab_id);
        // the tab's one-shot
        // navigation expectation and userinfo adoption
        // marker die with the conversion too — the start
        // page this tab becomes must not inherit a
        // credentialed-navigation blessing minted for the
        // page it was. Mirrors `close_tab`'s removals.
        self.expected_nav
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tab_id);
        self.userinfo_adopt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tab_id);
        self.live_start_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(tab_id);
        let was_active = self.active == tab_id;
        if was_active {
            // The page the panels name is gone: retire them
            // exactly as a start conversion does.
            self.teleport = None;
            self.teleport_version += 1;
            self.teleport_panel_open = false;
            self.palette_panel_open = false;
            self.downloads_panel_open = false;
        }
        {
            let tab = &mut self.tabs[idx];
            tab.is_start = true;
            tab.is_downloads = false;
            tab.is_history = false;
            tab.hist = TabHistory::new();
            tab.urlstate = UrlState::with_url(START_URL);
            tab.url = START_URL.to_string();
            tab.title = "Start".to_string();
            tab.failed = None;
            tab.commit_started = false;
            tab.pending_chain.clear();
            tab.pending_adopted = false;
            tab.loading = tab.view.is_some();
            tab.last_load_start = if tab.view.is_some() {
                Some(Instant::now())
            } else {
                None
            };
        }
        self.shield.set_page_url(tab_id, START_URL);
        self.shield.set_pending_main(tab_id, START_URL);
        self.lite.clear_chosen(tab_id);
        if let Some(v) = self.tabs[idx].view() {
            let _ = v.load_url(START_URL);
            if was_active {
                let _ = v.focus();
            }
        } else {
            // A failed view: the record is already retargeted;
            // rebuild it for the start page (the A6-3 retry).
            self.retry_tab_view(tab_id);
        }
        if was_active {
            self.layout();
        }
        self.push_state(true);
    }

    /// Flip the Shield. Turning off is immediate for
    /// the network layer (a flag the handlers read per request)
    /// and best-effort for the in-page layers already applied to
    /// live documents: the injected stylesheet is removed and
    /// the scriptlet wrappers are disarmed through the one
    /// atomic in-page flag they all consult (`__picoShieldOff`,
    /// documents get no payload at all. The choice persists via
    /// save_state.
    fn toggle_shield(&mut self) {
        let now = !self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        self.shield
            .on
            .store(now, std::sync::atomic::Ordering::Relaxed);
        // ROUND 3 SH-2: wake the list-acquire thread — an
        // ON flip starts an attempt now (or interrupts a
        // backoff wait); an OFF flip returns it to
        // waiting-for-on before any new attempt starts.
        self.shield_wake.signal();
        log::info(&format!("shield: {}", if now { "on" } else { "off" }));
        // the collapse layer's arming flag is
        // maintained on toggles too, not only at load
        // boundaries — through v27 a mid-session toggle left
        // live documents in the previous posture until the next
        // navigation. both_off is computed AFTER the flip.
        let lite_on = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        let both_off = !now && !lite_on;
        if !now {
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script(
                        "window.__picoShieldOff=1;\
                         var e=document.getElementById('pico-shield-style');\
                         if(e)e.remove();window.__picoShieldCosmetic=0;",
                    );
                    if both_off {
                        let _ = v.evaluate_script("window.__picoCollapseOff=1;");
                    }
                }
            }
        } else if let Some(script) = self.shield.document_script() {
            // Re-arm live documents: clear the OFF flag first
            // (pages that kept their wrappers wake up), then push
            // the document script (idempotent per document; the
            // off path reset the cosmetic guard flag). Future
            // documents of doc-start tabs re-run it automatically.
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script("window.__picoShieldOff=0;");
                    let _ = v.evaluate_script("window.__picoCollapseOff=0;");
                    let _ = v.evaluate_script(&script);
                }
            }
        }
        self.save_state();
    }

    /// Flip Lite Mode (v25). The flag is read per request by
    /// the shared handler, so the network flip is immediate for
    /// every tab; already-loaded heavy resources are not
    /// retroactively removed (a reload shows the full effect).
    /// Persists via save_state, like the Shield's flag.
    ///
    /// v28: the DOCUMENT layers follow the live toggle too
    /// (the hover-preview fix's state sync, plus
    /// Turning on pushes the combined Lite document script
    /// (collapse layer + play gate) into every live content
    /// view — idempotent per document: pages that already have
    /// the gate re-arm and sweep, pages that never had it
    /// install it. Turning off sets the gate's disarm flag on
    /// live documents (the play() wrapper passes through
    /// untouched from that line on) and, when the Shield is off
    /// too, disarms the collapse layer. The sync is logged —
    /// when a hover preview is reported on-device, pico.log
    /// answers whether the gate was ever pushed.
    fn toggle_lite(&mut self) {
        let now = !self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        self.lite
            .on
            .store(now, std::sync::atomic::Ordering::Relaxed);
        // designations reset on Lite toggle — the
        // gate resets its own state on re-arm, and the app-side
        // flags clear in step, in both directions.
        self.lite.clear_all_chosen();
        let shield_on = self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        // the sync count names only the
        // views the document layers can actually arm — public
        // content tabs. Through v28 the line also counted the
        // start tab and loopback pages, where both runtimes
        // early-return by law, overstating the sync it reports.
        let syncable = |t: &Tab| {
            !t.is_start
                && pico_core::core::filterpipe::classify_origin(&t.url)
                    == pico_core::core::filterpipe::OriginClass::Public
        };
        let mut synced = 0usize;
        if now {
            let script = pico_core::core::filterpipe::lite_document_script();
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script("window.__picoCollapseOff=0;");
                    let _ = v.evaluate_script(&script);
                    if syncable(t) {
                        synced += 1;
                    }
                }
            }
        } else {
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script("window.__picoLiteGateOff=1;");
                    if !shield_on {
                        let _ = v.evaluate_script("window.__picoCollapseOff=1;");
                    }
                    if syncable(t) {
                        synced += 1;
                    }
                }
            }
        }
        log::info(&format!(
            "lite: {} (document layers synced to {synced} live views)",
            if now { "on" } else { "off" }
        ));
        self.save_state();
    }

    /// Phone Teleport (v25): resolve the active tab's URL for the
    /// phone and stash the payload for the next snapshot. Pure
    /// resolution lives in `core::teleport`; this method only
    /// supplies the platform facts (the tab URL, whether Pico's
    /// own server serves it, the LAN candidates) and logs the
    /// single mandated line with the host redacted per log laws.
    fn request_teleport(&mut self) {
        use pico_core::core::teleport::{choose_lan_ip_with_egress, resolve};
        // The centered panels are mutually exclusive (v27,
        // Downloads added 0.32): asking for Teleport retires
        // the picker and the Downloads panel.
        self.palette_panel_open = false;
        self.downloads_panel_open = false;
        let Some(tab) = self.active_tab() else {
            return;
        };
        let url = tab.url.clone();
        let is_start = tab.is_start;
        // Pico-served pages are the ones the built-in server
        // serves. detection is the PARSED
        // check in core::server — through 0.30 url_parts
        // string-matched this server's canonical 127.0.0.1
        // prefix, so the same server spelled localhost /
        // userinfo / trailing-dot was not recognized as
        // Pico-served and could be teleported at the phone.
        let is_pico_served = pico_core::core::server::is_served_url(&url, self.server.port());
        let lan_ip = if is_start {
            None
        } else {
            // the egress address — the interface
            // this machine actually routes through — is probed
            // ALWAYS and given to the chooser as a hint, not only
            // as a last-resort candidate: a merely-enumerated
            // adapter on the wrong subnet used to win on tier
            // while the phone could never reach it. If enumeration
            // yields nothing usable, the (already usability-
            // filtered) egress is the fallback.
            let egress = pico_core::core::teleport::udp_egress_ip();
            let candidates = enumerate_lan_candidates();
            choose_lan_ip_with_egress(&candidates, egress).or(egress)
        };
        let resolved = resolve(&url, lan_ip, is_pico_served);
        let host_label = pico_core::core::shield::host_of(&url).unwrap_or_default();
        log::info(&format!(
            "teleport: kind={} host={}",
            resolved.kind.label(),
            host_label
        ));
        // The QR encodes the QR-eligible URL only (
        // A4-L5): for NoNetwork the display URL is a loopback
        // address a phone cannot open, so no matrix is encoded —
        // the text stays copyable for use on this PC. A URL
        // beyond QR capacity keeps the panel honest: no matrix,
        // the note says why, the text stays copyable.
        let mut note = resolved.note.clone();
        let mut matrix: Vec<String> = Vec::new();
        if let Some(target) = resolved.qr_url() {
            match pico_core::core::qr::encode_str(target) {
                Ok(qr) => matrix = qr.rows(),
                Err(pico_core::core::qr::QrError::TooLong { .. }) => {
                    note = format!(
                        "{note} This link is too long for a QR code \u{2014} use Copy link instead."
                    );
                }
                Err(pico_core::core::qr::QrError::Empty) => {}
            }
        }
        self.teleport = Some(TeleportSnap {
            url: resolved.url.clone().unwrap_or_default(),
            note,
            matrix,
        });
        self.teleport_version += 1;
        // Grow the chrome overlay so the panel has somewhere to
        // paint (the content rect does not move).
        if !self.teleport_panel_open {
            // A panel opening supersedes the context menu
            // (0.34.1), as the menu supersedes it.
            self.context_menu = None;
            self.teleport_panel_open = true;
            self.layout();
        }
        self.push_state(true);
    }

    /// Record the current window geometry into the persisted state
    ///. Called on Resized (so the in-memory value is always
    /// fresh) and again before the state file is written on close.
    /// A maximized window does not overwrite the stored restore size —
    /// only the flag moves.
    fn capture_geometry(&mut self) {
        if self.window.is_maximized() {
            if let Some(w) = self.persist.window.as_mut() {
                w.maximized = true;
            } else {
                // No restore rect exists yet; use the current size.
                let sf = self.window.scale_factor().max(0.25);
                let size = self.window.inner_size();
                let w = ((size.width as f64 / sf) as u32).max(760);
                let h = ((size.height as f64 / sf) as u32).max(500);
                self.persist.window = Some(WindowRect {
                    x: 80,
                    y: 80,
                    w,
                    h,
                    maximized: true,
                });
            }
            return;
        }
        let sf = self.window.scale_factor().max(0.25);
        let pos = self.window.outer_position().unwrap_or_default();
        let size = self.window.inner_size();
        self.persist.window = Some(WindowRect {
            x: (pos.x as f64 / sf).round() as i32,
            y: (pos.y as f64 / sf).round() as i32,
            w: (size.width as f64 / sf).round() as u32,
            h: (size.height as f64 / sf).round() as u32,
            maximized: false,
        });
    }

    /// Open a filesystem path (file or directory) in a tab. Directories
    /// resolve to index.html; HTML files are always served through the
    /// static server (never file://), so relative assets and live
    /// reload work. The opening tab holds the root reference (M2).
    ///
    /// Resolution itself — the lexical UNC gate, canonicalization,
    /// and the folder/rel split — is the host-tested core function
    /// `core::fileopen::resolve_open_target` (the
    /// in-line version checked `canonical.join(&rel)`, which for a
    /// file appends its name to itself and failed EVERY file open
    /// from v13 to v16).
    fn open_path(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(OpenResolveError::UnsafePath) => {
                log::error(&format!(
                    "open_path: refusing network/device path {}",
                    path.display()
                ));
                return;
            }
            Err(OpenResolveError::CannotResolve(why)) => {
                log::error(&format!(
                    "open_path: cannot resolve {}: {why}",
                    path.display()
                ));
                return;
            }
            Err(OpenResolveError::NoParent) => {
                log::error(&format!(
                    "open_path: no parent folder for {}",
                    path.display()
                ));
                return;
            }
            Err(OpenResolveError::MissingFile(target)) => {
                log::error(&format!("open_path: no file at {}", target.display()));
                return;
            }
        };
        let folder = resolved.folder;
        let rel = resolved.rel;
        let canonical = resolved.file;
        // check the tab cap BEFORE taking a root
        // reference and a watcher — at the cap, add_tab refuses,
        // and the pre-registered root/watcher used to leak for
        // the whole session (and the file was still recorded in
        // Recents as if it had opened).
        if self.tab_count_for_cap() >= MAX_TABS {
            log::error(&format!(
                "open_path: tab cap ({MAX_TABS}) reached; refusing to open {}",
                canonical.display()
            ));
            // Polish F9: same visible refusal as add_tab's.
            self.set_shell_notice(
                "tab-cap",
                &format!("({MAX_TABS}) — close a tab to open another."),
            );
            return;
        }
        let root_id = match self.server.register_root(&folder) {
            Ok(id) => id,
            Err(e) => {
                log::error(&format!(
                    "open_path: cannot register root {}: {e}",
                    folder.display()
                ));
                return;
            }
        };
        ensure_watch(&mut self.watchers, &self.watch_tx, &self.server, root_id);
        let url = self.server.url_for(root_id, &rel);
        let id = self.add_tab(&url, false, true);
        if id > 0 {
            if let Some(t) = self.tab_mut(id) {
                // The opening tab owns the reference register_root took.
                t.root_held = t.root_id == Some(root_id);
            }
            pstore::push_recent(&mut self.persist, &canonical.to_string_lossy());
            self.save_state();
            self.push_recents_to_start_tabs();
        } else {
            // Belt-and-braces for any other add_tab refusal: the
            // reference and watcher come back off.
            self.server.release_root(root_id);
            self.note_root_maybe_gone(root_id);
        }
    }

    /// Polish F1 (UX): open_path's background twin — same
    /// resolution and root registration, but the tab is
    /// created WITHOUT activation (Ctrl/middle-click on a
    /// start-page recent).
    fn open_path_background(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(e) => {
                log::error(&format!(
                    "open_path_background: cannot resolve {}: {e:?}",
                    path.display()
                ));
                return;
            }
        };
        let folder = resolved.folder;
        let rel = resolved.rel;
        let canonical = resolved.file;
        if self.tab_count_for_cap() >= MAX_TABS {
            self.set_shell_notice(
                "tab-cap",
                &format!("({MAX_TABS}) — close a tab to open another."),
            );
            return;
        }
        let root_id = match self.server.register_root(&folder) {
            Ok(id) => id,
            Err(e) => {
                log::error(&format!(
                    "open_path_background: cannot register root {}: {e}",
                    folder.display()
                ));
                return;
            }
        };
        ensure_watch(&mut self.watchers, &self.watch_tx, &self.server, root_id);
        let url = self.server.url_for(root_id, &rel);
        let id = self.add_tab(&url, false, false);
        if id > 0 {
            if let Some(t) = self.tab_mut(id) {
                t.root_held = t.root_id == Some(root_id);
            }
            pstore::push_recent(&mut self.persist, &canonical.to_string_lossy());
            self.save_state();
            self.push_recents_to_start_tabs();
        } else {
            self.server.release_root(root_id);
            self.note_root_maybe_gone(root_id);
        }
    }

    fn open_target(&mut self, target: Target) {
        match target {
            Target::Url(url) => {
                let is_start = url == START_URL;
                let id = self.add_tab(&url, is_start, true);
                if id > 0 {
                    if let Some(v) = self.active_tab().and_then(|t| t.view()) {
                        let _ = v.focus();
                    }
                }
            }
            Target::File(path) => self.open_path(&path),
        }
    }

    /// Convert the ACTIVE start tab into a content tab in place
    /// : an address-bar submission on a
    /// fresh start tab navigates THAT tab instead of spawning
    /// another one. The conversion is total and immediate: the
    /// tab leaves the live start set (its navigation handler
    /// follows within the same instant), `is_start` flips (the
    /// action dispatch's Requester gate closes for this webview
    /// from this moment — proven in tests/dispatch_tests.rs),
    /// history and URL state restart at the target, and the
    /// existing webview loads it. Start-PAGE launcher actions
    /// (cards, recents, socials) do NOT come through here —
    /// they keep their open-in-new-tab design.
    fn convert_start_tab(&mut self, url: &str) {
        let Some(idx) = self
            .tabs
            .iter()
            .position(|t| t.id == self.active && t.is_start)
        else {
            return;
        };
        let id = self.tabs[idx].id;
        self.live_start_tabs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        // the conversion load below is a
        // shell-initiated load of user-typed text.
        self.expect_nav(id, url);
        // the conversion retires any Teleport
        // payload/panel naming the start page, immediately — not
        // whenever a later URL event happens to land.
        self.teleport = None;
        self.teleport_version += 1;
        self.teleport_panel_open = false;
        // the theme picker panel retires on
        // conversion too, mirroring Teleport (layout() follows).
        self.palette_panel_open = false;
        self.layout();
        {
            let tab = &mut self.tabs[idx];
            tab.is_start = false;
            tab.hist = TabHistory::new();
            tab.urlstate = UrlState::with_url(url);
            tab.url = url.to_string();
            tab.pending_chain.clear();
            tab.pending_adopted = tab.adopted;
            tab.title = String::new();
            // A conversion IS a load start: stale timing from the
            // start page's own load must not leak into the
            // live-reload fallback's comparisons.
            tab.loading = tab.view.is_some();
            tab.last_load_start = if tab.view.is_some() {
                Some(Instant::now())
            } else {
                None
            };
        }
        self.shield.set_page_url(id, url);
        self.shield.set_pending_main(id, url);
        if let Some(v) = self.tabs[idx].view() {
            let _ = v.load_url(url);
            let _ = v.focus();
        } else {
            // a FAILED start tab converts
            // its record but has no view to load into — the
            // A6-3 retry existed only on the content-tab arm.
            // The record is already retargeted above; build
            // the view for the new URL.
            log::info(&format!(
                "start tab {id} converted while failed; retrying with {}",
                redact_url(url)
            ));
            self.retry_tab_view(id);
        }
        log::info(&format!(
            "start tab {id} converted in place: {}",
            redact_url(url)
        ));
        self.push_state(true);
    }

    /// The file-target half of the conversion :
    /// resolve + register exactly like `open_path`, then convert
    /// the start tab onto the served URL instead of opening a
    /// new tab.
    fn convert_start_tab_to_file(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(e) => {
                log::error(&format!("convert: cannot open {}: {e:?}", path.display()));
                return;
            }
        };
        let folder = resolved.folder;
        let rel = resolved.rel;
        let canonical = resolved.file;
        let root_id = match self.server.register_root(&folder) {
            Ok(id) => id,
            Err(e) => {
                log::error(&format!(
                    "convert: cannot register root {}: {e}",
                    folder.display()
                ));
                return;
            }
        };
        ensure_watch(&mut self.watchers, &self.watch_tx, &self.server, root_id);
        let url = self.server.url_for(root_id, &rel);
        let active_id = self.active;
        self.convert_start_tab(&url);
        if let Some(idx) = self.tab_index(active_id) {
            // The converted tab owns the reference register_root
            // took (the same fixup open_path applies to a new
            // tab), and it is scoped to the root immediately.
            self.set_tab_root(idx, Some(root_id));
            if let Some(t) = self.tab_mut(active_id) {
                t.root_held = t.root_id == Some(root_id);
            }
        }
        pstore::push_recent(&mut self.persist, &canonical.to_string_lossy());
        self.save_state();
        self.push_recents_to_start_tabs();
    }

    /// Record the one-shot navigation expectation for a
    /// shell-initiated load : the NEXT
    /// navigation event for `tab` — and only that one — may
    /// carry userinfo if it is exactly `url`. See the
    /// `expected_nav` field.
    fn expect_nav(&self, tab: u64, url: &str) {
        let mut slot = self.expected_nav.lock().unwrap_or_else(|p| p.into_inner());
        slot.insert(tab, url.to_string());
    }

    /// Address-bar submission : routed by
    /// core::addr::submit_route — on a start tab the submission
    /// converts the tab in place; on a content tab a URL loads
    /// in place and a file opens in a new tab (the v12-proven
    /// split for content tabs).
    fn navigate_active(&mut self, input: &str) {
        // Any address-bar submission retires the
        // suggestions dropdown (0.41.0): the chrome closes
        // its painting on blur, the app drops the rect
        // claim here so no route can strand it.
        if self.suggest_open {
            self.suggest_open = false;
            self.layout();
        }
        // The routing fix (0.41.0): a typed managed page —
        // pico://downloads, pico://history — opens the
        // MANAGED page through its opener, never a bare
        // load into a normal tab (whose command verbs
        // would all be gate-denied). The classifier is
        // core's exact-spelling rule: lookalikes
        // (pico://downloads.evil, pico://historyx) do not
        // classify and fall through to the wall below,
        // which refuses the pico: scheme as it always has.
        match pico_core::core::addr::typed_internal_page(input) {
            Some(pico_core::core::addr::TypedInternalPage::Downloads) => {
                self.open_downloads_page();
                return;
            }
            Some(pico_core::core::addr::TypedInternalPage::History) => {
                self.open_history_page();
                return;
            }
            None => {}
        }
        let active_is_start = self.active_tab().map(|t| t.is_start).unwrap_or(false);
        // the start page's own URL typed
        // into the address bar means "home" — it must never
        // enter the route table. Through v28 it dead-ended on
        // content tabs (the navigation handler refuses pico:
        // loads for them, silently) and CORRUPTED a start tab
        // (conversion flipped is_start and reset the tab, then
        // the same refusal stranded it on an unusable internal
        // URL). Home semantics already exist: go_home().
        if let Some(Target::Url(u)) = parse_input(input) {
            if u == START_URL {
                self.go_home();
                self.push_state(true);
                return;
            }
        }
        match parse_input(input) {
            Some(target) => match submit_route(active_is_start, &target) {
                SubmitRoute::ConvertStart => {
                    if let Target::Url(url) = target {
                        // Revamp 03 (R2): a typed
                        // submission — flag the tab before
                        // the conversion load; the first
                        // NavCandidate consumes the flag.
                        if let Some(tab) = self.tab_mut(self.active) {
                            tab.typed_next = true;
                        }
                        self.convert_start_tab(&url);
                    }
                }
                SubmitRoute::ConvertStartWithFile => {
                    if let Target::File(path) = target {
                        self.convert_start_tab_to_file(&path);
                    }
                }
                SubmitRoute::LoadCurrent => {
                    if let Target::Url(url) = target {
                        if let Some(tab_id) = self.active_tab().map(|t| t.id) {
                            // user-typed text
                            // loaded in place — record the
                            // one-shot expectation before loading.
                            self.expect_nav(tab_id, &url);
                            // Revamp 03 (R2): typed
                            // submission — the first
                            // NavCandidate for this tab
                            // consumes the flag.
                            if let Some(tab) = self.tab_mut(tab_id) {
                                tab.typed_next = true;
                            }
                            if let Some(tab) = self.tab_mut(tab_id) {
                                // A fresh navigation pre-empts any
                                // pending back/forward intent.
                                tab.hist.cancel_pending();
                            }
                            let has_view = self
                                .tab_mut(tab_id)
                                .map(|t| t.view.is_some())
                                .unwrap_or(false);
                            if has_view {
                                if let Some(tab) = self.tab_mut(tab_id) {
                                    if let Some(v) = tab.view() {
                                        let _ = v.load_url(&url);
                                        let _ = v.focus();
                                    }
                                }
                            } else {
                                // a FAILED tab has
                                // no view to load into — the typed
                                // URL used to vanish silently.
                                // Retarget the tab record first
                                // (the same write convert_start_tab
                                // makes), then take Reload's retry
                                // path, which builds the view for
                                // the NEW URL.
                                if let Some(tab) = self.tab_mut(tab_id) {
                                    tab.urlstate = UrlState::with_url(&url);
                                    tab.url = url.clone();
                                    tab.title = String::new();
                                    // the
                                    // retarget is total, like
                                    // convert_start_tab's — the
                                    // stale history machine and
                                    // pending-main fact survived
                                    // into the retry in v28 and
                                    // the first commit could
                                    // landing-reconcile the new
                                    // URL as a move inside a dead
                                    // session's entries.
                                    tab.hist = TabHistory::new();
                                }
                                // the
                                // retarget rewrites the tab's URL
                                // directly, and a failed tab has
                                // no view — so no URL event will
                                // ever retire a Teleport panel
                                // naming the old page (the
                                // retirement apply_url_event
                                // performs on adoption, and
                                // convert_start_tab performs on
                                // conversion). Retire it here.
                                if self.teleport_panel_open {
                                    self.teleport = None;
                                    self.teleport_version += 1;
                                    self.teleport_panel_open = false;
                                    self.layout();
                                }
                                self.shield.set_page_url(tab_id, &url);
                                self.shield.set_pending_main(tab_id, &url);
                                log::info(&format!(
                                    "address submission on failed tab {tab_id}; retrying with {}",
                                    redact_url(&url)
                                ));
                                self.retry_tab_view(tab_id);
                            }
                        }
                    }
                }
                SubmitRoute::OpenFileInNewTab => {
                    if let Target::File(path) = target {
                        self.open_path(&path);
                    }
                }
            },
            None => {
                log::error(&format!(
                    "address input rejected: {}",
                    truncate_chars(&redact_url(input), 120)
                ));
                self.push_state(true);
            }
        }
    }

    fn go_home(&mut self) {
        // Revamp2: the parked spare is a start tab by URL
        // but NOT a Home target — it is invisible in the
        // strip, and activating it directly would surface
        // a record the user never opened (and strand its
        // parked bookkeeping). With no real start tab,
        // Home goes through the new-tab funnel, which
        // ADOPTS the spare through the front door.
        let start_ids: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.is_start && !t.parked)
            .map(|t| t.id)
            .collect();
        if let Some(&first) = start_ids.first() {
            self.activate(first, true);
            if start_ids.len() > 1 {
                for id in &start_ids[1..] {
                    log::info(&format!(
                        "home: closing duplicate start tab {id} (self-heal)"
                    ));
                    self.close_tab(*id);
                }
            }
        } else {
            self.open_new_tab(None);
        }
    }

    /// Back/forward traversal: record the intent in the history
    /// machine (the index moves only when the resulting pop/commit
    /// lands), then ask the *page itself* to traverse — WebView2 has
    /// no native traverse API through wry, and `history.back()` keeps
    /// same-document entries working.
    fn go(&mut self, forward: bool) {
        let Some(t) = self.active_tab() else { return };
        let id = t.id;
        // no view, no intent. A failed tab
        // used to record the pending intent anyway; nothing
        // would ever land it, and the no-stacking guard then
        // blocked every later go() until an unrelated commit
        // happened to cancel it.
        if t.view.is_none() {
            return;
        }
        let ok = if forward {
            t.hist.can_go_forward()
        } else {
            t.hist.can_go_back()
        };
        if !ok {
            return;
        }
        // never stack a second intent on a
        // pending one — the single pending slot cannot represent
        // both, and the eventual landing would reconcile against
        // the wrong direction's branch.
        // …unless the pending
        // intent is dead. An intent whose landing signal never
        // arrives (the webview's stack and Pico's model diverged
        // far enough that `history.back()` was a silent no-op)
        // used to wedge every later go() behind this guard until
        // an unrelated navigation happened to clear it. Real
        // landings arrive in the same event-loop breath, so an
        // intent older than INTENT_TTL_MS is retired here — the
        // user's re-click IS the expiry event — and this click
        // issues its own intent instead.
        let now_ms = stats_now_ms();
        if t.hist.has_pending() {
            if t.hist.pending_expired(now_ms) {
                log::info(
                    "history: pending back/forward intent expired with no landing signal; re-issuing",
                );
                if let Some(tab) = self.tab_mut(id) {
                    tab.hist.cancel_pending();
                }
            } else {
                return;
            }
        }
        let mut target_url: Option<String> = None;
        if let Some(tab) = self.tab_mut(id) {
            let target = if forward {
                tab.hist.go_forward(now_ms)
            } else {
                tab.hist.go_back(now_ms)
            };
            if target.is_some() {
                target_url = target.map(str::to_string);
                if let Some(v) = tab.view() {
                    let _ = v.evaluate_script(if forward {
                        "history.forward()"
                    } else {
                        "history.back()"
                    });
                }
            }
        }
        // a traversal landing on a
        // credentialed history entry must re-arm the one-shot
        // expectation, exactly as the original typed
        // submission did — through 0.32 reload/traversal never
        // armed it, so a legitimately typed credentialed page
        // could never be reloaded or gone back to (the
        // navigation handler denied its own user's page).
        if let Some(target) = &target_url {
            if url_has_userinfo(target) {
                self.expect_nav(id, target);
            }
        }
    }

    fn reload_active(&mut self) {
        let Some(tab) = self.active_tab() else { return };
        let id = tab.id;
        if tab.view.is_none() {
            // Failed tab: Reload retries WebView creation.
            self.retry_tab_view(id);
            return;
        }
        // reloading a credentialed page
        // re-arms the one-shot expectation for its exact URL
        // (see go()) — the navigation the reload triggers is
        // the user's own act on their own typed URL.
        let current = tab.url.clone();
        if url_has_userinfo(&current) {
            self.expect_nav(id, &current);
        }
        if let Some(v) = tab.view() {
            let _ = v.reload();
        }
    }

    /// Apply a palette chosen in the picker (v27). Validated
    /// against the core table — an unknown id is logged and
    /// ignored, never persisted. The switch itself is the same
    /// discipline as the mode toggle: persist through the one
    /// save path, repaint every explicit background, push the
    /// theme to the internal tabs, and let the snapshot
    /// re-token the chrome. The theme law (0.35.1): internal
    /// pages (start + downloads) are themed live through the
    /// one `__picoTheme` channel; regular web pages are
    /// never touched.
    fn set_palette(&mut self, id: &str) {
        if !pico_core::core::themes::is_known_palette(id) {
            log::error(&format!("theme: unknown palette id refused: {id}"));
            return;
        }
        if self.persist.theme_id == id {
            // a same-id re-pick still re-pushes
            // the theme to internal tabs — an internal page that
            // missed the first push (recreated, not yet ready)
            // heals here instead of staying on the old palette
            // forever.
            self.push_theme_to_internal_tabs();
            self.push_state(true);
            return;
        }
        self.persist.theme_id = id.to_string();
        log::info(&format!("theme: palette set to {id}"));
        self.save_state();
        // Revamp2: the container erase paint follows the
        // theme — the subclass proc reads this atomic per
        // erase, so one store re-tints every container.
        set_container_bg(&self.persist.theme_id, &self.persist.theme);
        let rgba = theme_bg_rgba(&self.persist.theme_id, &self.persist.theme);
        self.window.set_background_color(Some(rgba));
        for t in &self.tabs {
            if let Some(v) = t.view() {
                let _ = v.set_background_color(rgba);
            }
        }
        self.push_theme_to_internal_tabs();
        self.push_state(true);
    }

    fn toggle_theme(&mut self) {
        self.persist.theme = if self.persist.theme == "dark" {
            "light".to_string()
        } else {
            "dark".to_string()
        };
        self.save_state();
        // Keep every surface's explicit background in step with the
        // theme — an unpainted frame mid-toggle must
        // show the new surface, not the old one and never black.
        // Revamp2: the container erase paint follows too.
        set_container_bg(&self.persist.theme_id, &self.persist.theme);
        let rgba = theme_bg_rgba(&self.persist.theme_id, &self.persist.theme);
        self.window.set_background_color(Some(rgba));
        // The chrome is deliberately NOT re-backgrounded:
        // its controller background is transparent, and
        // wry's runtime set_background_color forces alpha to 255 —
        // calling it here would silently turn the chrome opaque and
        // kill the feather on the first theme toggle. The chrome
        // document repaints itself from the theme tokens in the
        // snapshot pushed below; the window's new color is what
        // shows through its transparent regions.
        for t in &self.tabs {
            if let Some(v) = t.view() {
                let _ = v.set_background_color(rgba);
            }
        }
        self.push_theme_to_internal_tabs();
        self.push_state(true);
    }

    // -- command processing ------------------------------------------------

    fn on_chrome_cmd(&mut self, raw: &str, control_flow: &mut ControlFlow) {
        // Downloads bodies (0.34) ride the chrome transport
        // as the canonical `{"kind":"dl", ...}` shape — they
        // are NOT chrome `Command`s (the downloads family
        // left `core::ipc` in 0.34). Route them to the
        // coordinator before the command parser sees the
        // body; the dl handler applies the envelope dedupe
        // itself.
        if pico_core::core::dlcmd::looks_like_dl_body(raw) {
            self.on_chrome_dl_body(raw);
            self.push_state(false);
            return;
        }
        // Nav bodies (0.41.0) ride the chrome transport the
        // same way — the canonical `{"kind":"nav", ...}`
        // shape is not a chrome `Command` either. Route
        // before the command parser; the nav handler
        // applies the envelope dedupe itself.
        if navcmd::looks_like_nav_body(raw) {
            self.on_chrome_nav_body(raw);
            self.push_state(false);
            return;
        }
        // Tab bodies (0.41.0, Workstream C) ride the chrome
        // transport the same way — the canonical
        // `{"kind":"tab", ...}` shape is not a chrome
        // `Command` either. Route before the command
        // parser; the tab handler applies the envelope
        // dedupe itself.
        if tabcmd::looks_like_tab_body(raw) {
            self.on_chrome_tab_body(raw);
            self.push_state(false);
            return;
        }
        // ROUND 3 (notice channel): the shell-notice
        // dismiss verb (`{t:"shell_notice_dismiss"}`) rides
        // the chrome transport like the bodies above — it
        // is not a `Command` either. Clear the notice and
        // force a push so the chrome mirrors the clear.
        // Idempotent: a duplicate delivery finds no notice
        // and does nothing.
        if serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| {
                v.get("t")
                    .and_then(|t| t.as_str())
                    .map(|t| t == "shell_notice_dismiss")
            })
            .unwrap_or(false)
        {
            self.clear_shell_notice();
            self.push_state(true);
            return;
        }
        let env = match parse_command(raw) {
            Ok(e) => e,
            Err(why) => {
                log::info(&format!(
                    "ipc: rejected chrome command ({why}): {}",
                    truncate_chars(&redact_url(raw), 120)
                ));
                return;
            }
        };
        if !self.dedupe.check(&env) {
            log::info(&format!("ipc: duplicate command dropped (req {})", env.req));
            return; // exact duplicate delivery — already handled
        }
        match env.cmd {
            Command::Ready => {
                // Shell health bookkeeping : pico.log
                // must always be able to answer "did the chrome come
                // up?" — the handshake and the first snapshot are
                // logged unconditionally.
                if !self.chrome_ready {
                    self.chrome_ready = true;
                    log::info(&format!(
                        "chrome handshake received (generation {})",
                        self.chrome_gen
                    ));
                    log_startup_summary();
                }
                // landing on a start tab (first
                // boot, or a watchdog chrome recreation) focuses
                // the address bar — the hint rides this very
                // (forced) snapshot, so recreation cannot strand
                // the user's typing focus.
                if self.tabs.iter().any(|t| t.id == self.active && t.is_start) {
                    self.pending_focus_addr = true;
                }
                self.push_state(true);
                if !self.chrome_snapshot_logged {
                    self.chrome_snapshot_logged = true;
                    log::info("first snapshot delivered to chrome");
                }
                return;
            }
            Command::Navigate { text } => self.navigate_active(&text),
            Command::NewTab => {
                // Revamp2: through the spare funnel — an
                // adopted spare is already painted, so the
                // open is a switch, not a cold creation.
                let id = self.open_new_tab(None);
                if id > 0 {
                    // the fresh tab's snapshot
                    // carries the address-focus hint (add_tab's
                    // own push already ran without it, so push
                    // once more with the hint set).
                    self.pending_focus_addr = true;
                    self.push_state(true);
                    // Focus stays on the chrome so the user can type.
                    let _ = self.chrome.focus();
                }
            }
            Command::CloseTab { tab } => self.close_tab(tab),
            Command::SwitchTab { tab } => self.activate(tab, true),
            Command::Back => self.go(false),
            Command::Forward => self.go(true),
            Command::Reload => self.reload_active(),
            Command::StopLoad => self.stop_active_load(),
            Command::Home => self.go_home(),
            Command::CycleTab { dir } => self.cycle_tab(dir),
            Command::CycleTabFrom { tab, dir } => self.cycle_tab_from(tab, dir),
            Command::ThemeToggle => self.toggle_theme(),
            Command::ShieldToggle => self.toggle_shield(),
            Command::LiteToggle => self.toggle_lite(),
            Command::Teleport => {
                // The download toast retires when any panel
                // opens (0.32.3), Teleport included — guarded
                // since 0.35 (WS5): an open Failed notice
                // survives panel gestures.
                self.retire_notice_unless_failed();
                self.request_teleport();
            }
            Command::TeleportClose => {
                self.teleport = None;
                self.teleport_version += 1;
                if self.teleport_panel_open {
                    self.teleport_panel_open = false;
                    self.layout();
                }
            }
            Command::TeleportCopy => {
                log::info("teleport: copy");
            }
            Command::Palette => {
                // Mutually exclusive with Teleport (v27) and
                // Downloads (0.32): the picker replaces them,
                // payload and all. The download toast retires
                // with the other panels' opening (0.32.3) —
                // guarded since 0.35 (WS5), like Teleport's.
                self.retire_notice_unless_failed();
                self.teleport = None;
                self.teleport_version += 1;
                self.teleport_panel_open = false;
                self.downloads_panel_open = false;
                // A panel opening supersedes the context menu
                // (0.34.1), as the menu supersedes it.
                self.context_menu = None;
                if !self.palette_panel_open {
                    self.palette_panel_open = true;
                    self.layout();
                }
                self.push_state(true);
            }
            Command::PaletteClose => {
                if self.palette_panel_open {
                    self.palette_panel_open = false;
                    self.layout();
                }
            }
            Command::CtxClose => {
                // Context menu dismissed without a pick
                // (0.34.1): drop the stored state and restore
                // the plain chrome bounds; a close with no
                // menu open is a no-op.
                if let Some(state) = self.context_menu.take() {
                    self.layout();
                    // ROUND 3 (04 F5): the menu held keyboard
                    // focus in the chrome — on close, focus
                    // returns to the content view of the tab
                    // the menu belonged to (the same
                    // `view.focus()` mechanism reveal uses),
                    // when that tab is still the active one.
                    if self.active == state.tab {
                        self.focus_tab_view(state.tab);
                    }
                    self.push_state(false);
                }
            }
            Command::CtxPick { id } => self.on_ctx_pick(&id),
            Command::SuggestClose => {
                // The suggestions dropdown closed (0.41.0):
                // drop the chrome-rect extension claim.
                if self.suggest_open {
                    self.suggest_open = false;
                    self.layout();
                }
            }
            Command::HistoryPage => self.open_history_page(),
            Command::TabMenuOpen { tab, x, y } => self.open_tab_menu(tab, x as f64, y as f64),
            Command::TabMenuClose => {
                // Tab menu dismissed without a pick
                // (0.41.0): drop the stored state and
                // restore the plain chrome bounds; a close
                // with no menu open is a no-op.
                if self.tab_menu.take().is_some() {
                    self.layout();
                    self.push_state(false);
                }
            }
            Command::ThemeSet { id } => self.set_palette(&id),
            Command::OpenFile => self.open_file_dialog(),
            Command::Social { site } => self.open_social(site),
            Command::WinMin => self.window.set_minimized(true),
            Command::WinMax => self.window.set_maximized(!self.window.is_maximized()),
            Command::WinDrag => {
                let _ = self.window.drag_window();
            }
            Command::WinClose => {
                // Downloads (0.32): pause every running task and
                // persist its live progress BEFORE teardown, so
                // a close never loses downloaded bytes' record.
                self.dl.backend().0.pause_all_and_persist();
                self.capture_geometry();
                // 0.41.2: visits still pending their verdict
                // record before the final save — those pages
                // committed and displayed, and no verdict can
                // arrive after teardown.
                // flush the whole id-keyed
                // candidate queue per tab, titles included
                // (A-F4).
                for idx in 0..self.tabs.len() {
                    for rec in self.tabs[idx].pending_visit.flush_all() {
                        self.record_visit_and_title(idx, &rec.url, rec.typed, None);
                    }
                }
                self.save_state();
                // Revamp 03 (R4): app close flushes any
                // coalesced nav save unconditionally.
                self.flush_nav_save();
                *control_flow = ControlFlow::Exit;
            }
        }
        self.push_state(false);
    }

    /// Adopt the CURRENT chrome view's WebView2
    /// environment as the one shared environment (revamp
    /// 01 G2/R2): called once at startup (before the first
    /// content view is built) and again after every chrome
    /// recreation, so views built afterwards share the
    /// live chrome's environment. Also (re)registers the
    /// environment's BrowserProcessExited log observer —
    /// the registration belongs to the environment object,
    /// so a replacement environment needs its own. Views
    /// built on a previous environment keep working: each
    /// holds its own COM reference to it.
    #[cfg(windows)]
    fn adopt_chrome_environment(&mut self) {
        use wry::WebViewExtWindows;
        let env = self.chrome.environment();
        attach_browser_process_exited(&env, self.proxy.clone());
        self.shared_env = Some(env);
    }

    #[cfg(not(windows))]
    fn adopt_chrome_environment(&mut self) {}

    /// Forward a parent-window move to the controllers
    /// that can composite against the parent right now
    /// (revamp 01 G5/R5; narrowed by Lane D, F7): the tao
    /// `Moved` arm's body. Wry's own WM_MOVE forwarding
    /// subclass never attaches to child views, so the shell
    /// does it — but only for the chrome, the ACTIVE tab's
    /// view, and a reveal-pending gate target (a view about
    /// to be shown mid-drag). The old shape notified every
    /// tab view (up to 31 COM calls per Moved event, ~100/s
    /// during a drag); background views are HWND-hidden and
    /// cannot composite against the parent, and a view that
    /// becomes active runs `layout()` on activation and
    /// receives the notify on the next Moved event, so its
    /// dialogs/IME never anchor to a stale position once it
    /// is actually shown.
    fn notify_parent_moved(&mut self) {
        notify_parent_position_changed(&self.chrome);
        let gate_target = self.pending_gate.as_ref().map(|pg| pg.gate.target);
        for t in &self.tabs {
            if t.id == self.active || Some(t.id) == gate_target {
                if let Some(v) = t.view() {
                    notify_parent_position_changed(v);
                }
            }
        }
    }

    /// One WebView2 process failure (revamp 01 G1/R1):
    /// the event arm for [`UserEvent::ProcessFailed`].
    /// Core's pure policy (`core::procfail`) classifies
    /// the kind and picks the recovery against this view's
    /// attempt budget; the shell executes. Every failure
    /// is logged with its facts — through the revamp these
    /// deaths were invisible. Recovery by kind: a
    /// browser-process exit recreates the view (its
    /// controller is Closed; nothing less recovers it —
    /// the chrome goes through `recreate_chrome_view`),
    /// a renderer exit reloads within budget, renderer
    /// unresponsiveness is logged and only reloaded after
    /// repeated strikes, and utility/GPU exits are
    /// diagnostics only (the runtime recreates those
    /// itself). A view whose recreation build fails lands
    /// in the ordinary failed-tab state — Reload retries
    /// it, as for any creation failure.
    fn on_process_failed(
        &mut self,
        tab: Option<u64>,
        kind_raw: i32,
        reason: i32,
        exit_code: i32,
        description: String,
    ) {
        use pico_core::core::procfail::{self, ProcRecovery};
        let kind = procfail::classify(kind_raw);
        // Revamp2: a parked spare's renderer failure is
        // not a recovery case — the spare is invisible and
        // unadopted, so the whole handling is: discard the
        // record and re-warm. (Reloading or recreating an
        // invisible spare through the user-facing recovery
        // ladder would surface failure UI for a tab the
        // user never opened.)
        if let Some(tid) = tab {
            if let Some(pidx) = parked_index(&self.tabs).filter(|&p| self.tabs[p].id == tid) {
                let dead = self.tabs.remove(pidx);
                log::error(&format!(
                    "spare: parked tab={tid} renderer failed kind={kind:?}; discarded, re-warming"
                ));
                drop(dead);
                let _ = self.proxy.send_event(UserEvent::WarmSpare);
                return;
            }
        }
        let is_chrome = tab.is_none();
        let key = tab.unwrap_or(0);
        let now = Instant::now();
        let attempts = {
            let slot = self.proc_recovery.entry(key).or_insert((0, now));
            if now.duration_since(slot.1).as_secs() > procfail::RECOVERY_WINDOW_SECS {
                *slot = (0, now);
            }
            slot.0
        };
        let recovery = procfail::recovery(kind, is_chrome, attempts);
        log::error(&format!(
            "webview process failed: view={} kind={kind:?} reason={reason} \
             exit_code={exit_code} process={description:?} recovery={recovery:?} \
             (failure {} in window)",
            tab.map(|t| format!("tab {t}"))
                .unwrap_or_else(|| "chrome".to_string()),
            attempts + 1
        ));
        // Polish F5: only failures whose kind CONSUMES the
        // budget count toward the window (core::procfail::
        // consumes_budget). Benign Other failures (utility /
        // GPU exits, answered LogOnly) used to increment the
        // shared slot and starve a later genuine renderer
        // death of its recovery. Unresponsive strikes still
        // count — their LogOnly strikes ARE the count the
        // reload-on-third-strike policy reads.
        if procfail::consumes_budget(kind) {
            if let Some(slot) = self.proc_recovery.get_mut(&key) {
                slot.0 += 1;
            }
        }
        if recovery == ProcRecovery::LogOnly {
            // Polish F21: a budget-exhausted failure (a real
            // recovery kind answered LogOnly because the
            // budget is spent) marks the tab — the user gets
            // a per-tab signal instead of a silent error page.
            if !matches!(kind, procfail::ProcKind::Other) {
                if let Some(id) = tab {
                    if attempts >= procfail::RECOVERY_BUDGET {
                        if let Some(t) = self.tab_mut(id) {
                            t.proc_failed = true;
                        }
                        self.push_state(false);
                    }
                }
            }
            return;
        }
        // Polish F21: a recovered process death is still a
        // signal worth one snapshot flag (a background tab
        // that silently reloaded) — set it; the next
        // successful load clears it.
        if let Some(id) = tab {
            if let Some(t) = self.tab_mut(id) {
                t.proc_failed = true;
            }
        }
        match recovery {
            ProcRecovery::ReloadView => {
                if is_chrome {
                    let _ = self.chrome.reload();
                } else if let Some(v) = tab
                    .and_then(|id| self.tabs.iter().find(|t| t.id == id))
                    .and_then(|t| t.view())
                {
                    let _ = v.reload();
                }
            }
            ProcRecovery::RecreateView => {
                if let Some(id) = tab {
                    if let Some(t) = self.tab_mut(id) {
                        t.view = None;
                        t.failed = Some(
                            "the WebView2 browser process exited; the view was recreated"
                                .to_string(),
                        );
                    }
                    self.retry_tab_view(id);
                }
            }
            ProcRecovery::RecreateChrome => self.recreate_chrome_view(),
            ProcRecovery::LogOnly => {}
        }
    }

    /// Rebuild the chrome view after its controller died
    /// (revamp 01 G1/R1): the watchdog recreation's shape
    /// — retire the dead generation's boot id, rebuild,
    /// re-harden, re-register the process-failure
    /// observer, adopt the replacement environment,
    /// re-arm the handshake watchdog — driven by a
    /// process failure instead of a missing handshake. A
    /// failed rebuild escalates like a failed watchdog
    /// recreation: a native dialog, never a silent black
    /// rectangle.
    fn recreate_chrome_view(&mut self) {
        self.dedupe.retire_current_boot();
        let bounds = self.chrome_rect();
        match build_chrome(
            &self.window,
            &mut self.web_ctx,
            &self.shared,
            &self.proxy,
            bounds,
        ) {
            Ok(view) => {
                self.chrome = view;
                harden_webview_profile(&self.chrome, "chrome");
                attach_process_failed(&self.chrome, None, self.proxy.clone());
                self.adopt_chrome_environment();
                self.chrome_gen += 1;
                self.chrome_ready = false;
                self.last_snap_sig = 0;
                self.layout();
                log::error(&format!(
                    "chrome webview recreated after process failure (generation {}); \
                     awaiting handshake",
                    self.chrome_gen
                ));
                let gen = self.chrome_gen;
                self.schedule_chrome_watchdog(gen);
            }
            Err(e) => {
                log::error(&format!(
                    "chrome recreation after process failure failed: {e}"
                ));
                self.escalate_chrome_failure();
            }
        }
    }

    /// Arm the handshake watchdog for chrome generation `gen`
    /// : a one-shot timer thread that reports back
    /// through the event loop after [`CHROME_WATCHDOG_DELAY`].
    fn schedule_chrome_watchdog(&self, gen: u64) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(CHROME_WATCHDOG_DELAY);
            let _ = proxy.send_event(UserEvent::ChromeWatchdog(gen));
        });
    }

    /// Watchdog verdict for chrome generation `gen`: a healthy or
    /// stale timer is ignored; a missing handshake spends the single
    /// recreation; a second miss escalates to a native dialog. The
    /// shell's failure is a headline event, never a silent black
    /// rectangle.
    fn on_chrome_watchdog(&mut self, gen: u64) {
        if gen != self.chrome_gen || self.chrome_ready {
            return;
        }
        if !self.chrome_recreated {
            log::error(&format!(
                "chrome handshake missing (generation {gen}); recreating the chrome webview once"
            ));
            self.chrome_recreated = true;
            // the destroyed generation must never speak
            // again — retire its boot id so any of its commands still
            // queued in the event loop (including a late `ready`) are
            // dropped instead of being adopted by the new generation.
            self.dedupe.retire_current_boot();
            let bounds = self.chrome_rect();
            match build_chrome(
                &self.window,
                &mut self.web_ctx,
                &self.shared,
                &self.proxy,
                bounds,
            ) {
                Ok(view) => {
                    self.chrome = view;
                    harden_webview_profile(&self.chrome, "chrome");
                    // Revamp 01 G1/G2: the replacement
                    // chrome gets its process-failure
                    // observer, and its environment becomes
                    // the shared one for views built later.
                    attach_process_failed(&self.chrome, None, self.proxy.clone());
                    self.adopt_chrome_environment();
                    self.chrome_gen += 1;
                    // Force the next snapshot out even if its bytes
                    // match the one the dead chrome never received.
                    self.last_snap_sig = 0;
                    // The new chrome has no picker catalogue yet.
                    self.themes_sent = false;
                    self.layout();
                    log::info(&format!(
                        "chrome webview recreated (generation {}); awaiting handshake",
                        self.chrome_gen
                    ));
                    let gen = self.chrome_gen;
                    self.schedule_chrome_watchdog(gen);
                }
                Err(e) => {
                    log::error(&format!("chrome recreation failed: {e}"));
                    self.escalate_chrome_failure();
                }
            }
        } else {
            log::error("chrome handshake still missing after recreation; the shell cannot start");
            self.escalate_chrome_failure();
        }
    }

    /// Last-resort surfacing for a dead shell: a native dialog
    /// naming the problem and the log path (the message is also in
    /// the log at ERROR).
    fn escalate_chrome_failure(&self) {
        let msg = format!(
            "Pico's browser chrome (the tab bar and address bar) failed to start.\n\n\
             The pages themselves are unaffected, but Pico cannot be controlled without its chrome. \
             Please restart Pico.\n\nDetails were written to the log:\n{}",
            crate::log::log_path().display()
        );
        log::error(&msg);
        #[cfg(windows)]
        show_native_dialog("Pico — chrome failed to start", &msg);
    }

    /// Decide and execute ONE start-page action. The
    /// decision itself is the pure core function
    /// `core::action::dispatch` over the app's own tab state (the
    /// requester identity and current URL come from `self.tabs`,
    /// never from the page). EVERY dispatch — allowed or denied —
    /// writes exactly one pico.log line naming the action kind and
    /// the decision, so a dead button is always diagnosable from
    /// the log; file paths are logged by basename only, service
    /// URLs redacted.
    fn on_start_action(&mut self, tab_id: u64, source: ActionSource) {
        let kind = kind_label(&source);
        // Polish F1 (UX): the click's open disposition,
        // forwarded by postAction (Ctrl/middle = background).
        let background = pico_core::core::action::open_mode(&source)
            == pico_core::core::action::OpenMode::Background;
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            log::error(&format!(
                "start action: kind={kind} tab={tab_id} decision=deny reason=tab-gone"
            ));
            return;
        };
        let requester = Requester {
            is_start_tab: tab.is_start,
            // ROUND 3 (history background-open): the
            // internal-page flag comes from the app's own
            // tab records (start or history tab), never
            // from the page — it widens the dispatch gate
            // for `service` actions only (see core::action).
            is_internal_tab: tab.is_start || tab.is_history,
            current_url: tab.url.clone(),
        };
        match dispatch_action(&source, &requester, &self.persist.recents) {
            Decision::OpenRecent(path) => {
                let base = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=open-recent file={base} background={background}"
                ));
                if background {
                    self.open_path_background(&path);
                } else {
                    self.open_path(&path);
                }
            }
            Decision::OpenPicker => {
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=open-picker"
                ));
                self.open_file_dialog();
            }
            Decision::OpenService(url) => {
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=open-service url={} background={background}",
                    redact_url(&url)
                ));
                // Revamp2: through the spare funnel (polish
                // F1: in the background disposition when the
                // click asked for one).
                let id = self.open_new_tab_mode(Some(&url), background);
                if id > 0 && !background {
                    if let Some(v) = self.active_tab().and_then(|t| t.view()) {
                        let _ = v.focus();
                    }
                }
            }
            Decision::OpenSocial(site) => {
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=open-social site={} background={background}",
                    redact_url(site.url())
                ));
                if background {
                    self.open_new_tab_mode(Some(site.url()), true);
                } else {
                    self.open_social(site);
                }
            }
            Decision::RemoveRecent(idx) => {
                // dispatch range-checked idx against this same
                // list; the guard here keeps the arm total even
                // if that contract is ever revisited.
                if idx < self.persist.recents.len() {
                    let removed = self.persist.recents.remove(idx);
                    let base = Path::new(&removed)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    log::info(&format!(
                        "start action: kind={kind} tab={tab_id} decision=remove-recent index={idx} file={base}"
                    ));
                    self.save_state();
                    self.push_recents_to_start_tabs();
                } else {
                    log::error(&format!(
                        "start action: kind={kind} tab={tab_id} decision=deny reason=recent-out-of-range"
                    ));
                }
            }
            Decision::ClearRecents => {
                let n = self.persist.recents.len();
                self.persist.recents.clear();
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=clear-recents count={n}"
                ));
                self.save_state();
                self.push_recents_to_start_tabs();
            }
            Decision::SetRecentsHidden(hidden) => {
                self.persist.recents_hidden = hidden;
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=recents-hidden hidden={hidden}"
                ));
                self.save_state();
                self.push_recents_hidden_to_start_tabs();
            }
            Decision::ResetStats => {
                // 0.30: zero the whole book (lifetime, session,
                // calibration ledger, correlation state) and
                // persist the zero at this same save point, so
                // the reset survives a restart like any other
                // start-page gesture's effect.
                self.stats.reset();
                log::info(&format!(
                    "start action: kind={kind} tab={tab_id} decision=reset-stats"
                ));
                self.save_state();
                self.push_stats_to_start_tabs(true);
            }
            Decision::Deny(reason) => {
                log::error(&format!(
                    "start action: kind={kind} tab={tab_id} decision=deny reason={}",
                    reason.as_str()
                ));
            }
        }
    }

    fn open_file_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Open a local web page")
            .add_filter("Web pages", &["html", "htm", "xhtml"])
            .pick_file()
        {
            self.open_path(&path);
        }
    }

    /// Open one of the author's social pages (v15 branding) in a new
    /// tab. The destination comes from the [`SocialSite`] enum's
    /// constant mapping — no URL ever arrives from a page for this.
    fn open_social(&mut self, site: SocialSite) {
        let url = site.url();
        log::info(&format!("social link opened: {}", redact_url(url)));
        // Revamp2: through the spare funnel.
        let id = self.open_new_tab(Some(url));
        if id > 0 {
            if let Some(v) = self.active_tab().and_then(|t| t.view()) {
                let _ = v.focus();
            }
        }
    }

    // -- user-event processing ----------------------------------------------

    /// Feed one URL event into a tab's state machine and apply
    /// the outcome : mirror the live URL
    /// into the tab record, record the history effect, keep the
    /// Shield's page state and the live-reload root scope keyed
    /// to the LIVE URL (never a stale commit), and close a
    /// Teleport panel whose payload the navigation just made
    /// stale. This is the ONLY writer of `Tab.url` besides tab
    /// creation/conversion.
    /// Returns whether the event was a refused (stale) observer
    /// note — the only outcome any caller acts on directly.
    fn apply_url_event(&mut self, idx: usize, ev: UrlEvent) -> bool {
        // the chosen-flag retirement
        // below judges the change from the URL being replaced
        // and the event's kind (a commit is a new document; a
        // Source/Note is the same document changing its URL) —
        // both must be captured before the reducer consumes
        // the event.
        let old_url = self.tabs[idx].url.clone();
        // which commit event this is,
        // judged BEFORE the reducer consumes it — CommitStart
        // and CommitFinish now retire the Lite chosen flag
        // under different rules (see the adopted block below).
        let is_commit_start = matches!(ev, UrlEvent::CommitStart(_));
        let is_commit_finish = matches!(ev, UrlEvent::CommitFinish(_));
        let commit_start_url = match &ev {
            UrlEvent::CommitStart(u) => Some(u.clone()),
            _ => None,
        };
        // 0.41.2: a new navigation starting flushes the
        // tab's pending history visit as a record — the
        // page committed and displayed, so it records
        // rather than being lost. candidates are
        // queued by navigation id (the ContentLoading
        // registration), so a verdict can legitimately
        // still be outstanding for an earlier navigation
        // when this Start runs; flushing records every
        // drained candidate, and a verdict that arrives
        // afterwards for a flushed id matches nothing and
        // decides nothing (`VerdictOutcome::NoMatch`).
        // Each record carries the tab's settled title —
        // at this point still the outgoing page's, which
        // is the point (A-F4).
        if is_commit_start {
            for rec in self.tabs[idx].pending_visit.flush_all() {
                self.record_visit_and_title(idx, &rec.url, rec.typed, None);
            }
        }
        // The pending-navigation chain (0.35, WS2), maintained
        // event by event BEFORE the reducer consumes the event
        // (the chain describes the navigation the event belongs
        // to, judged from the state that navigation started
        // in):
        //
        // - CommitStart(url): a full navigation is starting.
        //   Every CommitStart begins a NEW navigation (the
        //   previous one either settled at its Finish or is
        //   being pre-empted), so the chain RESETS to
        //   `[url]` and the record snapshots the tab's
        //   CURRENT `adopted` — the origin this navigation
        //   starts with, before any commit of its own can
        //   clear the live flag. (The brief's "a Start
        //   arriving while the tab is not loading resets"
        //   is this same moment seen from the load flags:
        //   `on_page_load` has already set `loading` for a
        //   Start by the time this runs, so the reset is
        //   unconditional here rather than flag-gated.)
        // - Source(url): while the tab is loading (a load
        //   in flight: `loading` or `commit_started`), the
        //   URL is a hop of the in-flight navigation — a
        //   redirect target, or the final URL the Source
        //   settled on — and APPENDS, consecutive
        //   duplicates deduped. Recording the FIRST hop of
        //   an as-yet empty chain snapshots `adopted` the
        //   same way a Start does (a Source can precede its
        // document's CommitStart,
        //   Start that follows resets to the same URL and
        //   re-snapshots the same flag). A Source observed
        //   while NOT loading is a same-document change of
        //   an already settled page — not a navigation hop
        //   — and never touches the chain.
        // - CommitFinish: the navigation settled into a
        //   page, so the chain CLEARS — it must hold
        //   nothing from a settled navigation. The
        //   `pending_adopted` snapshot deliberately
        //   survives (see the field): a download capture
        //   that arrives just after this Finish can still
        //   recover the settled navigation's origin.
        // - Note: an observer hint about the CURRENT
        //   document, never a navigation hop — ignored.
        //
        // Unusable URLs (empty / about:blank / non-web, the
        // reducer's `usable` gate) never enter the chain:
        // the reducer refuses them, so the record must not
        // carry a URL no event could have adopted.
        match &ev {
            UrlEvent::CommitStart(u)
                if !u.is_empty()
                    && u != "about:blank"
                    && pico_core::core::addr::web_origin(u).is_some() =>
            {
                let tab = &mut self.tabs[idx];
                tab.pending_adopted = tab.adopted;
                tab.pending_chain.clear();
                tab.pending_chain.push(u.clone());
            }
            UrlEvent::Source(u)
                if !u.is_empty()
                    && u != "about:blank"
                    && pico_core::core::addr::web_origin(u).is_some() =>
            {
                let tab = &mut self.tabs[idx];
                if tab.loading || tab.commit_started {
                    if tab.pending_chain.is_empty() {
                        tab.pending_adopted = tab.adopted;
                    }
                    if tab.pending_chain.last().map(|s| s.as_str()) != Some(u.as_str()) {
                        tab.pending_chain.push(u.clone());
                    }
                }
            }
            UrlEvent::CommitFinish(_) => {
                self.tabs[idx].pending_chain.clear();
            }
            _ => {}
        }
        let pending = self.tabs[idx].hist.pending_target().map(|t| t.to_string());
        // a commit start is a
        // history-machine fact in its own right — note it
        // before the reducer runs, so the machine can tell a
        // traversal's commit from a fresh navigation's.
        if let Some(u) = &commit_start_url {
            self.tabs[idx].hist.note_commit_start(u);
            self.tabs[idx].commit_started = true;
        }
        // for a Source event, does its URL
        // already live in this tab's history at a non-current
        // entry? That fact is what separates an uninitiated
        // traversal (Pop) from a genuine push in the reducer.
        let in_history = match &ev {
            UrlEvent::Source(u) => {
                let hist = &self.tabs[idx].hist;
                let cur = hist.index();
                hist.entries()
                    .iter()
                    .enumerate()
                    .any(|(j, e)| Some(j) != cur && e == u)
            }
            _ => false,
        };
        let outcome = self.tabs[idx]
            .urlstate
            .apply_landing(ev, pending.as_deref(), in_history);
        let stale_note = outcome.stale_note;
        // a CommitFinish consumes the
        // tab's commit_started flag whether or not it adopts
        // a URL. It clears the chosen flag only when it is an
        // ORPHAN finish (no CommitStart was applied for this
        // document) — a designation made DURING a document's
        // load (start seen, then the in-page gate chose its
        // video, then finish) survives its own finish.
        let finish_clears_chosen = if is_commit_finish {
            let orphan = !self.tabs[idx].commit_started;
            self.tabs[idx].commit_started = false;
            orphan
        } else {
            false
        };
        let live = self.tabs[idx].urlstate.url().to_string();
        match outcome.hist {
            // record_commit is the
            // started-aware commit — it consumes the
            // note_commit_start recorded above, so a load that
            // started on a history entry under a pending
            // intent lands THERE (the finish URL replacing
            // that entry), never step-replaces the intent's
            // one-step neighbour.
            HistEffect::Commit => self.tabs[idx].hist.record_commit(&live),
            HistEffect::Push => self.tabs[idx].hist.record_push(&live),
            HistEffect::Replace => self.tabs[idx].hist.record_replace(&live),
            HistEffect::Pop => self.tabs[idx].hist.record_pop(&live),
            // a Traversal outcome is NOT a no-op —
            // the intent only recorded `pending`, so this signal
            // is what moves the history index and consumes it.
            HistEffect::Traversal => self.tabs[idx].hist.record_traversal(&live),
            HistEffect::None => {}
        }
        if matches!(outcome.hist, HistEffect::Commit) {
            // 0.32.4: a real page landing in this tab's
            // history makes the tab its own — an adopted
            // (site-opened) tab that commits a page is a
            // normal tab from then on, and a later download
            // capture in it must never close it.
            // the clear is gated on COMMIT
            // only. The pre-0.33 rule cleared on ANY landing
            // (Push/Replace included), and a download file's
            // SourceChanged — classified Push — cleared it
            // before the capture ever decided, converting a
            // download-only tab's close into a start-page
            // conversion. Nothing is lost by the narrower
            // rule: a same-document landing presupposes an
            // earlier Commit of that document, which already
            // cleared the flag. The same Commit also bumps
            // the tab's NAVIGATION EPOCH (0.34) — the SINGLE
            // point where the epoch moves: a real commit
            // landed. A swallowed download finish returns
            // before the reducer runs, so it never reaches
            // here; the coordinator's capture revalidation
            // reads the epoch as "has this tab committed a
            // real page since the capture".
            self.tabs[idx].adopted = false;
            self.tabs[idx].nav_epoch += 1;
            // 0.41.0: the same Commit was the history
            // store's recording point — one real page
            // landing, one visit. (Push/Replace outcomes
            // are same-document moves and never record;
            // the store itself refuses internal pages and
            // every other unrecordable URL.)
            // The recording point moved OUT of
            // this Commit — see the A-F2 block below.
            // 0.41.2: the commit did not record at once
            // — it stashed the URL as the tab's pending
            // visit for the completion verdict to decide.
            // the stash is GONE. The
            // candidate now arrives on its own channel —
            // the ContentLoading registration queues
            // `(nav_id, url)` in the tab's `PendingVisit`
            // (see the `NavCandidate` event arm), with the
            // URL read from Source inside that dispatch —
            // and this navigation's verdict, carrying the
            // SAME nav_id, decides exactly that candidate
            // in the NavigationSettled arm: a transport
            // failure (no response received) never enters
            // the global history, while every page that was
            // actually displayed does. This Commit point
            // itself records nothing and stashes nothing;
            // it only moves the epoch/adopted state above.
            // (0.41.1 gated this point on the tab's
            // last-failed-source mark instead; that mark
            // was keyed by a live Source read and refused
            // genuine visits — see BUILD_NOTES 0.41.2. The
            // 0.41.2 stash read its URL from this Finished
            // event, whose URL wry derives from live
            // Source at dispatch, so a superseding
            // navigation could swap the URL under the
            // previous navigation's verdict — the F2
            // interleave id pairing removes.)
        }
        if let Some(new_url) = outcome.adopted {
            let id = self.tabs[idx].id;
            self.tabs[idx].url = new_url.clone();
            // retire the tab's
            // chosen-video flag when the designation does not
            // survive this URL change. The document gate resets
            // its designation on every route change; through
            // 0.30 the host flag cleared only at load start, so
            // after an SPA route change away from a watch page
            // it kept blessing preview media/streams on the new
            // page indefinitely. A commit retires it (new
            // document — the same law load start already
            // applied), with ONE 0.31 exception (A2-F1): a
            // CommitFinish that had a CommitStart must not
            // retire a designation made during THIS document's
            // load — the gate designated it, and the host flag
            // is what lets its streams through; a finish
            // WITHOUT a start (orphan) retires as every commit
            // did through 0.30. A same-document change
            // consults the survival matrix in core::lite (the
            // same-video bridge keeps it).
            let clear_for_commit = is_commit_start || finish_clears_chosen;
            if clear_for_commit
                || !pico_core::core::lite::chosen_survives_url_change(&old_url, &new_url)
            {
                self.lite.clear_chosen(id);
            }
            // The Shield's party/main-frame facts and the media
            // probe's context follow the live URL (D7-4).
            self.shield.set_page_url(id, &new_url);
            let root = self.server.root_id_for_url(&new_url);
            self.set_tab_root(idx, root);
            if id == self.active
                && (self.teleport_panel_open
                    || self.palette_panel_open
                    || self.downloads_panel_open)
            {
                // The panel names the page it was computed for;
                // a navigation retires it.
                // the theme picker follows
                // the same dismissal law — through 0.30 only
                // Teleport was retired here, so the picker (and
                // the grown chrome rect) survived navigation.
                // 0.32.2: the downloads popover joins the same
                // law — a committed navigation in the active tab
                // is a content interaction and retires it too.
                if self.teleport_panel_open {
                    self.teleport = None;
                    self.teleport_version += 1;
                    self.teleport_panel_open = false;
                }
                self.palette_panel_open = false;
                self.downloads_panel_open = false;
                self.layout();
            }
        }
        stale_note
    }

    /// SourceChanged : the platform's
    /// live URL for a tab. Start tabs are skipped (their URL is
    /// the internal start URL by definition; a converted tab is
    /// no longer start and flows normally from then on).
    fn on_source_changed(&mut self, tab_id: u64, url: String) {
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        if self.tabs[idx].is_start || self.tabs[idx].view.is_none() {
            return;
        }
        if !is_allowed_navigation_url(&url) {
            return;
        }
        self.apply_url_event(idx, UrlEvent::Source(url));
        self.push_state(false);
    }

    /// A same-document navigation note from the observer script.
    fn on_nav_note(&mut self, tab_id: u64, note: NavNote) {
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        if self.tabs[idx].is_start {
            return; // the start page manages itself
        }
        // Observer notes are untrusted hints from page script
        // : the reducer owns acceptance now. In
        // the pre-Source window it applies the same-origin gate
        // v25 applied here (a page must never spoof another
        // origin into the bar); once Source has settled the
        // document, a disagreeing note is stale and refused —
        // that refusal is what un-wedges the v25 freeze, where
        // one host-form flip (www <-> bare) made every later
        // note "cross-origin" against the frozen stored URL.
        let stale = self.apply_url_event(
            idx,
            UrlEvent::Note {
                how: note.how,
                href: note.href.clone(),
            },
        );
        if stale {
            log::info(&format!(
                "nav note dropped (stale): {} -> {}",
                redact_url(&self.tabs[idx].url),
                redact_url(&note.href)
            ));
            return;
        }
        if !note.title.is_empty() && self.tabs[idx].title != note.title {
            self.tabs[idx].title = note.title.clone();
            // 0.41.0: the observer's title is a title
            // channel too — the history entry follows it.
            let url = self.tabs[idx].url.clone();
            let title = note.title.clone();
            self.nav_follow_title(&url, &title);
        }
        self.push_state(false);
    }

    fn on_page_load(&mut self, tab_id: u64, finished: bool, url: String) {
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        // 0.41.3: a reveal-pending tab's first page-load
        // event — Started or Finished, whichever arrives
        // first — is its reveal point (see
        // reveal_pending_tab). This runs before every branch
        // below, including the ones that refuse or swallow
        // this load, so a failed/refused first navigation
        // resolves the reveal in this same call instead of
        // stranding the previous view. (The reveal adds and
        // removes no tabs, so `idx` stays valid.)
        self.reveal_pending_tab(tab_id);
        // The download-finish swallow (0.33 WS1; coordinator
        // 0.34), FIRST — before any URL application, exactly
        // where 0.33 checked its marker. A captured download's
        // navigation completion (WebView2 reports it as a
        // Finished load for the file URL) is dropped whole:
        // no CommitFinish (so no navigation-epoch bump), no
        // history record of the file as a page, no error
        // state, no Shield/Lite tail. The coordinator owns
        // the pending-swallow records now; this asks it
        // whether THIS finish is one.
        if finished && self.dl.navigation_finished(tab_id, &url) {
            let tab = &mut self.tabs[idx];
            tab.loading = false;
            tab.commit_started = false;
            // 0.35, WS2: the captured navigation has settled
            // (as a download, not a page) — its pending chain
            // clears here exactly as a real CommitFinish
            // clears it in apply_url_event; the coordinator
            // keeps its own copy of the chain for the landing.
            tab.pending_chain.clear();
            log::info(&format!("download finish swallowed: tab={tab_id}"));
            self.push_state(true);
            return;
        }
        let root_id = self.server.root_id_for_url(&url);
        let real = !url.is_empty() && url != "about:blank";
        // the Downloads page's own load is exempt
        // from the allowlist check for its tab, under the
        // same exact-spelling discipline as add_tab's
        // admission (core's allowlist does not know
        // `pico://downloads` yet — flagged in the 0.33
        // report).
        let is_downloads_load =
            self.tabs[idx].is_downloads && (url == DOWNLOADS_URL || url == "pico://downloads/");
        // 0.41.0: the History page's own load gets the
        // same exemption (the core allowlist knows the
        // history spellings since this release, so this
        // is belt-and-braces symmetry with downloads).
        let is_history_load =
            self.tabs[idx].is_history && (url == navcmd::HISTORY_URL || url == "pico://history/");
        if real && !is_allowed_navigation_url(&url) && !is_downloads_load && !is_history_load {
            // Defense in depth behind the navigation handler: never
            // let state track a document outside the allowlist.
            log::error(&format!(
                "page load outside allowlist ignored: {}",
                redact_url(&url)
            ));
            self.tabs[idx].loading = false;
            self.push_state(false);
            return;
        }
        if real {
            // the same defense for
            // credentialed URLs. The layer above checks only
            // the scheme, so a userinfo URL that reached the
            // load stage without the navigation handler's
            // expectation match (e.g. adopted through a
            // redirect) would land in tab state as if typed.
            // Adoption now requires the exact marker the
            // handler set when it allowed the navigation; a
            // plain (non-credentialed) load retires the tab's
            // marker.
            if url_has_userinfo(&url) {
                let marker = {
                    let markers = self
                        .userinfo_adopt
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    markers.get(&tab_id).cloned()
                };
                if !userinfo_adoption_allowed(&url, marker.as_deref()) {
                    log::info(&format!(
                        "page load with credentialed URL not adopted: tab={tab_id} {}",
                        redact_url(&url)
                    ));
                    self.tabs[idx].loading = false;
                    self.push_state(false);
                    return;
                }
            } else {
                let mut markers = self
                    .userinfo_adopt
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                markers.remove(&tab_id);
            }
        }
        if !finished {
            // a new document retires the old
            // document's chosen-video designation.
            if real {
                self.lite.clear_chosen(tab_id);
            }
            {
                let tab = &mut self.tabs[idx];
                tab.loading = true;
                tab.last_load_start = Some(Instant::now());
                // A load that is not the pending traversal's target
                // pre-empts the intent (user clicked a link while a
                // back/forward was in flight) —
                // (A6-F1): UNLESS the load's start URL is itself
                // an entry in this tab's history. That is a
                // coalesced traversal landing (the webview raced
                // our one-step intent with its own multi-step
                // move): cancelling here forced the finish into
                // a plain push and manufactured a phantom
                // forward branch. The intent survives and the
                // started-aware commit reconciles it.
                if real {
                    if let Some(target) = tab.hist.pending_target() {
                        if target != url.as_str() && !tab.hist.entries().iter().any(|e| e == &url) {
                            tab.hist.cancel_pending();
                        }
                    }
                }
            }
            if real {
                // the commit feeds the reducer —
                // it adopts the URL (a redirect chain's final hop
                // wins) and re-arms note acceptance for the new
                // document.
                self.apply_url_event(idx, UrlEvent::CommitStart(url.clone()));
            }
        } else {
            {
                let tab = &mut self.tabs[idx];
                tab.loading = false;
                // Polish F21: a successful load clears the
                // tab's process-failure signal.
                if real {
                    tab.proc_failed = false;
                }
                if real {
                    if tab.is_start {
                        tab.title = "Start".to_string();
                    } else if tab.title.is_empty() || tab.title == "Loading…" {
                        tab.title = url.clone();
                    }
                }
            }
            if real {
                // The reducer records the history commit
                // — one writer for URL + history. (A
                // swallowed download finish never reaches here;
                // it returned at the top.)
                self.apply_url_event(idx, UrlEvent::CommitFinish(url.clone()));
            }
        }
        if real {
            self.set_tab_root(idx, root_id);
            // Shield page-state : the committed URL is
            // the party/`domain=` context for this tab's requests.
            self.shield.set_page_url(tab_id, &url);
            if !self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
                // Shield OFF : a view built while the
                // Shield was on keeps its document-start script
                // registered (WebView2 cannot unregister one), so
                // every fresh document of such a view starts with
                // the payload installed. Disarm it at load start
                // and again at finish: the in-page wrappers check
                // the flag on every action, so from load-start on
                // the page is untouched; the network layer never
                // needed this (it reads the atomic flag per
                // request). The residual window — document-start
                // to load-start, before any page content runs —
                // is documented in
                if let Some(v) = self.tabs[idx].view() {
                    let _ = v.evaluate_script(
                        "window.__picoShieldOff=1;\
                         var e=document.getElementById('pico-shield-style');\
                         if(e)e.remove();window.__picoShieldCosmetic=0;",
                    );
                }
            }
            // the collapse
            // layer's arming flag is maintained with the same
            // discipline — 1 only when BOTH filters are off
            // (byte-identical passthrough), 0 whenever either is
            // on. The Shield-off eval above cannot express the
            // Lite dimension, so it is a separate line, evaluated
            // at every load boundary.
            {
                let lite_on = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
                let both_off =
                    !self.shield.on.load(std::sync::atomic::Ordering::Relaxed) && !lite_on;
                if let Some(v) = self.tabs[idx].view() {
                    let _ = v.evaluate_script(if both_off {
                        "window.__picoCollapseOff=1;"
                    } else {
                        "window.__picoCollapseOff=0;"
                    });
                    // The Lite play gate's disarm flag is
                    // maintained at the same boundary (v28): a
                    // document born while Lite is off carries
                    // the flag, so a gate pushed later the same
                    // document (toggle) starts from a known
                    // state; the runtime clears it on install.
                    let _ = v.evaluate_script(if lite_on {
                        "window.__picoLiteGateOff=0;"
                    } else {
                        "window.__picoLiteGateOff=1;"
                    });
                }
                // A page on a view that never got the Shield
                // document script (Shield off at build, or lists
                // still compiling) still needs the collapse layer
                // when Lite is on: push it per load, idempotent
                // per document (guarded inside the runtime).
                // v28: with Lite on, the push is the COMBINED
                // Lite document script (collapse + play gate).
                if !both_off && !self.tabs[idx].doc_start_script && finished {
                    if let Some(v) = self.tabs[idx].view() {
                        if lite_on {
                            let _ = v.evaluate_script(
                                &pico_core::core::filterpipe::lite_document_script(),
                            );
                        } else {
                            let _ =
                                v.evaluate_script(pico_core::core::filterpipe::COLLAPSE_RUNTIME);
                        }
                    }
                } else if lite_on && finished {
                    // The Shield's document script (doc-start or
                    // the per-load push below) carries the
                    // collapse layer but never the play gate:
                    // the gate rides separately, always.
                    if let Some(v) = self.tabs[idx].view() {
                        let _ = v.evaluate_script(pico_core::core::filterpipe::LITE_GATE_RUNTIME);
                    }
                }
            }
            if self.shield.on.load(std::sync::atomic::Ordering::Relaxed)
                && finished
                && !self.tabs[idx].doc_start_script
            {
                // This view was built without the document script
                // (lists still compiling, or the Shield was off):
                // push it per load — it is idempotent per document.
                if let Some(script) = self.shield.document_script() {
                    if let Some(v) = self.tabs[idx].view() {
                        let _ = v.evaluate_script(&script);
                    }
                }
            }
        }
        // a downloads tab's own load finish pushes
        // the page data (forced — the freshly loaded page must
        // render current data even when the signature gate
        // would call it unchanged). 0.34: the committed
        // downloads page also counts as VISITED for the
        // coordinator (failed tasks seen, open notice
        // retired) — the same hook point 0.33 used to know a
        // downloads tab committed.
        if finished && self.tabs[idx].is_downloads {
            let effects = self.dl.page_visited();
            self.exec_dl_effects(effects);
            self.push_downloads_page(true);
        }
        // 0.41.0: a history tab's own load finish pushes
        // the page data (forced, same reasoning as the
        // downloads arm above).
        if finished && self.tabs[idx].is_history {
            self.push_history_page(true);
        }
        // Heal on load (0.35.1): an internal page (start or
        // downloads) that finished loading re-receives the
        // current theme through the one live channel — a
        // page that loaded before (or while) a theme change
        // landed converges instead of keeping the theme its
        // INIT was baked with. Unconditional but cheap: the
        // push is two small evals at most (one per internal
        // tab).
        if finished
            && (self.tabs[idx].is_start || self.tabs[idx].is_downloads || self.tabs[idx].is_history)
        {
            self.push_theme_to_internal_tabs();
        }
        self.push_state(false);
    }
}

/// Watch a root folder for changes and report root ids on the sync
/// channel. Shared with `open_path` and the re-watch pass in `run()`.
/// The watcher callback does zero filtering per event (debounce and
/// ignore-rules live in the drain thread): latency here is pure noise.
fn ensure_watch(
    watchers: &mut HashMap<u64, notify::RecommendedWatcher>,
    tx: &std::sync::mpsc::SyncSender<(u64, Vec<PathBuf>)>,
    server: &FileServer,
    root_id: u64,
) {
    if watchers.contains_key(&root_id) {
        return;
    }
    if watchers.len() >= MAX_WATCHED_ROOTS {
        log::error(&format!(
            "watcher cap ({MAX_WATCHED_ROOTS}) reached; root #{root_id} will not live-reload"
        ));
        return;
    }
    let Some(root) = server.root_path(root_id) else {
        return;
    };
    let tx = tx.clone();
    match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            // Paths ride along so the drain thread can apply the
            // ignore filter before waking any page.
            let _ = tx.try_send((root_id, event.paths));
        }
    }) {
        Ok(mut w) => {
            if w.watch(&root, RecursiveMode::Recursive).is_err() {
                log::error(&format!("watch failed for {}", root.display()));
                return;
            }
            watchers.insert(root_id, w);
        }
        Err(e) => log::error(&format!("watcher create failed: {e}")),
    }
}

/// Should a change under this relative path trigger a reload?
/// The rule itself lives in the testable core
/// (`pico_core::core::server::is_relevant_change`): ignored
/// directories (node_modules/.git) plus editor save artifacts
/// (Area 06 F7).
fn is_relevant_change(rel: &Path) -> bool {
    pico_core::core::server::is_relevant_change(rel)
}

// ---------------------------------------------------------------------------
// Localhost detector (Windows): TCP listeners -> probes -> start-page cards
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn spawn_detector(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        use pico_core::core::detect::scan_services;
        let our_pid = std::process::id();
        let mut titles = TitleCache::new();
        let mut name_cache: HashMap<u32, String> = HashMap::new();
        let mut prev_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut last_sig = String::new();
        loop {
            let listeners = enum_listeners();
            // the PID->name cache forgot nothing in v12, so a
            // recycled PID could wear a dead process's name forever.
            // Evict any PID that is not listening any more, and only
            // look up names for PIDs we have never seen.
            let current_pids: std::collections::HashSet<u32> =
                listeners.iter().map(|l| l.pid).collect();
            name_cache.retain(|pid, _| current_pids.contains(pid));
            for pid in current_pids.difference(&prev_pids) {
                if let Some(name) = process_image_name(*pid) {
                    name_cache.insert(*pid, name);
                }
            }
            prev_pids = current_pids;
            let cache = name_cache.clone();
            let outcome = scan_services(
                &listeners,
                our_pid,
                Duration::from_millis(300),
                &mut titles,
                &move |pid| cache.get(&pid).cloned(),
            );
            let sig = signature(&outcome);
            if sig != last_sig {
                last_sig = sig;
                let ports: Vec<String> = outcome.cards.iter().map(|s| s.port.to_string()).collect();
                log::info(&format!(
                    "detector: {} service card(s) [{}]; {} other listener(s) not shown as cards",
                    outcome.cards.len(),
                    ports.join(", "),
                    outcome.other_listeners
                ));
                if proxy
                    .send_event(UserEvent::ServicesUpdated(outcome))
                    .is_err()
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(2500));
        }
    });
}

#[cfg(not(windows))]
fn spawn_detector(_proxy: EventLoopProxy<UserEvent>) {}

/// Fetch the TCP listener table for one address family (4 or 6),
/// retrying the allocate-and-call dance when the required size moves
/// between the two calls (
/// race blanked the whole scan cycle).
#[cfg(windows)]
fn get_tcp_table(af: u32) -> Option<Vec<u8>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let family = if af == 6 { AF_INET6 } else { AF_INET };
    for _ in 0..3 {
        let mut size: u32 = 0;
        // SAFETY: first call passes a null table pointer purely to
        // learn the required buffer size through `size` — the
        // documented sizing idiom for GetExtendedTcpTable.
        unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
        }
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` is exactly the measured size and stays alive
        // for the call; the API writes at most `size` bytes into it
        // and reports the real size back through the same cell.
        let rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == 0 {
            return Some(buf);
        }
        if rc != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        // Size moved under us; loop and re-measure.
    }
    None
}

#[cfg(windows)]
fn enum_listeners() -> Vec<Listener> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    };
    let mut out = Vec::new();
    // The tables are read as (u32 count, packed rows). The row
    // count is clamped to what the buffer can physically hold, so a
    // lying header can never walk the parse off the end.
    if let Some(buf) = get_tcp_table(4) {
        let n = u32::from_ne_bytes(buf[0..4].try_into().unwrap_or([0; 4])) as usize;
        let max_rows = (buf.len().saturating_sub(4)) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        for row in read_rows::<MIB_TCPROW_OWNER_PID>(&buf, n.min(max_rows)) {
            if row.dwState == 2 {
                // MIB_TCP_STATE_LISTEN
                let port = u16::from_be((row.dwLocalPort & 0xffff) as u16);
                let ip = std::net::Ipv4Addr::from(u32::from_be(row.dwLocalAddr));
                out.push(Listener {
                    addr: ip.to_string(),
                    port,
                    pid: row.dwOwningPid,
                });
            }
        }
    }
    if let Some(buf) = get_tcp_table(6) {
        let n = u32::from_ne_bytes(buf[0..4].try_into().unwrap_or([0; 4])) as usize;
        let max_rows = (buf.len().saturating_sub(4)) / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
        for row in read_rows::<MIB_TCP6ROW_OWNER_PID>(&buf, n.min(max_rows)) {
            if row.dwState == 2 {
                // MIB_TCP_STATE_LISTEN
                let port = u16::from_be((row.dwLocalPort & 0xffff) as u16);
                let ip = std::net::Ipv6Addr::from(row.ucLocalAddr);
                out.push(Listener {
                    addr: ip.to_string(),
                    port,
                    pid: row.dwOwningPid,
                });
            }
        }
    }
    out
}

#[cfg(windows)]
fn read_rows<T: Copy>(buf: &[u8], count: usize) -> Vec<T> {
    // The tables are packed arrays of POD rows with no padding between
    // entries (Win32 guarantees this layout for these structures).
    let mut out = Vec::with_capacity(count);
    let stride = std::mem::size_of::<T>();
    for i in 0..count {
        let off = 4 + i * stride;
        let Some(slice) = buf.get(off..off + stride) else {
            break;
        };
        // SAFETY: `slice` is exactly size_of::<T>() bytes from the OS
        // table buffer and T is a plain-old-data Win32 row struct.
        let row = unsafe { std::ptr::read_unaligned(slice.as_ptr() as *const T) };
        out.push(row);
    }
    out
}

/// Executable file name for a PID (`QueryFullProcessImageNameW` —
/// needs only PROCESS_QUERY_LIMITED_INFORMATION, so protected
/// processes answer too; v12-proven approach).
#[cfg(windows)]
fn process_image_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return None;
    }
    // SAFETY: the handle is checked non-null before use and closed
    // on every path; the buffer is a fixed 512-wide-char array the
    // API bounds through `len` (in/out), and the returned length is
    // clamped to the buffer before slicing.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        let _ = CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        path.rsplit(['\\', '/'])
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }
}

// ---------------------------------------------------------------------------
// Fatal startup errors
// ---------------------------------------------------------------------------

/// Show a fatal-startup explanation and exit. These are the failures
/// where continuing is impossible (no window, no chrome WebView, no
/// file server port). On Windows the user gets a native dialog — the
/// console is compiled out of release builds.
fn fatal_webview(context: &str, err: &str) -> ! {
    log::error(&format!("fatal: {context}: {err}"));
    let msg = format!(
        "Pico could not start: {context}.\n\n{err}\n\nPico needs the Microsoft Edge WebView2 Runtime (it ships with Windows 11 and recent Windows 10). Details were written to pico.log in Pico's data folder (%LOCALAPPDATA%\\Pico)."
    );
    #[cfg(windows)]
    {
        show_native_dialog("Pico — cannot start", &msg);
    }
    #[cfg(not(windows))]
    {
        eprintln!("{msg}");
    }
    std::process::exit(1);
}

#[cfg(windows)]
fn show_native_dialog(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let text_w = to_wide(text);
    let title_w = to_wide(title);
    // SAFETY: both buffers are NUL-terminated, outlive the modal
    // call, and stay put while it runs; no parent window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

type WebContext = wry::WebContext;

/// Build the chrome WebView — used at startup and by the watchdog's
/// single recreation, so both paths construct the
/// shell in exactly the same way.
///
/// The navigation handler is the v14 fix for the v13 black shell
/// : it allows *exactly* the chrome document (the
/// initial `with_url` load and its protocol-internal rewrite) and
/// denies everything else — v13's deny-all version also cancelled
/// the initial load, because wry applies the handler to WebView2's
/// `NavigationStarting` for every navigation including the first.
///
/// Transparency : the controller background is
/// transparent (wry's `with_transparent` maps to WebView2's
/// `DefaultBackgroundColor` = transparent in the pinned wry 0.53.5)
/// so the document's feather strip can blend the header into the
/// content beneath it. This is the single deliberate exception to
/// the v14 explicit-background rule, and it is confined to the
/// chrome: the tao window behind it always carries the themed
/// background color, so an unpainted or failed chrome shows the
/// theme surface — never unpainted black. Nothing may call
/// `set_background_color` on this WebView afterwards (wry forces
/// alpha to 255 there, which would silently undo the transparency;
/// see `toggle_theme`).
fn build_chrome(
    window: &Rc<Window>,
    web_ctx: &mut WebContext,
    shared: &Shared,
    proxy: &EventLoopProxy<UserEvent>,
    bounds: Rect,
) -> Result<WebView, String> {
    let proxy_ipc = proxy.clone();
    let proxy_dl = proxy.clone();
    let builder = WebViewBuilder::new_with_web_context(web_ctx)
        .with_url(CHROME_URL)
        // Transparent controller background.
        .with_transparent(true)
        .with_custom_protocol("pico".to_string(), pico_protocol_handler(shared.clone()))
        .with_ipc_handler(move |request: Request<String>| {
            // drop oversize bodies HERE. The
            // 64 KB command cap used to be enforced only in the
            // event loop, after the body had been cloned out of
            // the request and queued as an event — the cap
            // existed, but the allocation it exists to prevent
            // had already happened.
            let body = request.body();
            if body.len() > pico_core::core::ipc::MAX_COMMAND_BODY_BYTES {
                return;
            }
            let _ = proxy_ipc.send_event(UserEvent::ChromeCmd(body.clone()));
        })
        .with_download_started_handler(move |uri: String, _path: &mut PathBuf| -> bool {
            let _ = proxy_dl.send_event(UserEvent::DownloadBlocked { uri });
            false
        })
        .with_navigation_handler(|url: String| {
            let url = normalize_pico_url(&url);
            url == CHROME_URL || url == "pico://chrome/"
        })
        // the chrome has no window.open surface by
        // design; deny explicitly instead of relying on wry/WebView2
        // defaults, so a future chrome-page change can never turn a
        // popup into a shell escape. (Content views route popups to
        // new tabs through their own handler —
        .with_new_window_req_handler(|url, _features| {
            crate::log::info(&format!(
                "chrome new-window request denied: {}",
                redact_url(&normalize_pico_url(&url))
            ));
            NewWindowResponse::Deny
        })
        .with_devtools(true)
        .with_bounds(bounds)
        .with_visible(true);
    // The same pinned browser arguments as every content WebView
    // : one user-data folder, one options set — see
    // build_content_view. (No user agent and no media probe here:
    // the chrome serves only Pico's internal pages.)
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_additional_browser_args(pico_core::core::media::PICO_BROWSER_ARGS)
    };
    let view = builder
        .build_as_child(&**window)
        .map_err(|e| e.to_string())?;
    // Revamp2 (research 07 S4): the chrome's container has
    // the same pre-commit erase exposure as a content
    // container during watchdog recreation — same paint.
    // (The chrome view itself is built visible and stays
    // visible; only its container background is painted,
    // never the view's own background colour — the feather
    // law in the visibility tests is untouched.)
    install_container_paint(&view);
    Ok(view)
}

/// Startup phase timings (research 07 §5.4): millisecond
/// marks recorded by `run_with_server` (state loaded, nav
/// loaded, icons preloaded, window shown), read once at the
/// chrome handshake to emit ONE summary line. Durations
/// only — no URLs, no paths, nothing else ever rides this.
static STARTUP_MARKS: Mutex<[u128; 4]> = Mutex::new([0; 4]);
static STARTUP_T0: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn startup_mark(idx: usize, t0: std::time::Instant) {
    let mut marks = STARTUP_MARKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    marks[idx] = t0.elapsed().as_millis();
}

/// The one startup summary line (research 07 §5.4): total
/// plus phase deltas, all durations in milliseconds.
fn log_startup_summary() {
    let (t0, marks) = {
        let t = STARTUP_T0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let m = STARTUP_MARKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (*t, *m)
    };
    let Some(t0) = t0 else { return };
    log::info(&format!(
        "startup summary: total={}ms state={}ms nav={}ms icons={}ms window={}ms (durations from server start)",
        t0.elapsed().as_millis(),
        marks[0],
        marks[1],
        marks[2],
        marks[3]
    ));
}

pub fn run() {
    // AppUserModelID first (revamp 02 G3/R2): Microsoft's
    // rule is that the explicit ID is set during initial
    // startup BEFORE the application presents any UI —
    // this line precedes the event loop, the window, and
    // every WebView. The outcome is logged below, once
    // the log is open (the dpi outcome's pattern).
    let aumid_outcome = set_app_user_model_id();
    // Data relocation (0.41.0): ALL persistent state lives in
    // %LOCALAPPDATA%\Pico now — nothing beside the exe. The
    // legacy migration runs BEFORE the log opens, because
    // (a) pico.log itself initializes into the NEW home (the
    // legacy log is carried into it by the migration), and
    // (b) the copy must land before anything reads state or
    // creates a WebView. The migration is silent while it
    // runs; every step is logged immediately after init,
    // from the outcome records. Source choice: the
    // beside-exe `data\` tree (the v27–0.40 home) wins when
    // present; otherwise the Roaming %APPDATA%\Pico tree
    // (pre-v27 / the v27 fallback home). The beside-exe tree
    // is removed after a VERIFIED copy; the Roaming tree
    // stays as the standing backup, as in the v27 move.
    let exe = pstore::exe_dir();
    let home_dir = pstore::pico_dir();
    let legacy_exe = pstore::legacy_exe_data_dir(&exe);
    // the source choice is a
    // fall-through, not an if/else on existence. Through
    // 0.41.0 a beside-exe `data\` folder that existed but
    // yielded NO migration (empty, or log-only) shadowed
    // the Roaming tree forever — the Roaming state and
    // profile were never even attempted, and nothing was
    // logged. Now: the beside-exe tree goes first; if it
    // attempted nothing, the Roaming tree gets its turn;
    // if both held data and the beside-exe tree won, the
    // shadowed Roaming tree is named in the log.
    let mut migration_source: Option<PathBuf> = None;
    let mut migration = pstore::LegacyMigrationOutcome::default();
    let mut shadowed_source: Option<PathBuf> = None;
    if legacy_exe.is_dir() && legacy_exe != home_dir {
        migration = pstore::migrate_legacy_home(&legacy_exe, &home_dir, true);
        migration_source = Some(legacy_exe.clone());
    }
    {
        let roaming = pstore::appdata_pico_dir();
        if roaming.is_dir() && roaming != home_dir && migration_source.as_ref() != Some(&roaming) {
            if !migration.attempted {
                migration = pstore::migrate_legacy_home(&roaming, &home_dir, false);
                migration_source = Some(roaming);
            } else {
                shadowed_source = Some(roaming);
            }
        }
    }
    // A beside-exe WebView2 user-data folder (a
    // default-context leftover — the current build always
    // passes its explicit folder, see run_with_server)
    // migrates into the new WebView2 dir here too, before
    // any WebView exists. Best-effort; never removes.
    let (wv_attempted, wv_report) = pstore::migrate_beside_exe_webview(&exe, &home_dir);

    log::init();
    log::install_panic_hook();
    log::info(&format!(
        "Pico {DISPLAY_VERSION} starting (pid {})",
        std::process::id()
    ));
    log::info(&format!("dpi awareness: {}", crate::dpi::outcome()));
    log::info(&format!("app user model id: {aumid_outcome}"));
    // Say where everything lives (0.41.0): the AppData home,
    // and how it was resolved.
    {
        let choice = pstore::data_dir_choice();
        log::info(&format!(
            "data: appdata ({}) {}",
            choice.reason,
            choice.dir.display()
        ));
        // say plainly when the home
        // lives on a network path (a UNC-pointed profile) —
        // state and profile I/O then cross the network,
        // which explains slow or odd startup and must not
        // be a silent surprise.
        if choice.dir.to_string_lossy().starts_with("\\\\") {
            log::info(
                "data: note — the data directory is on a network (UNC) path; state, log and profile are read/written over the network",
            );
        }
    }
    if migration.attempted {
        let source = migration_source
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let report = &migration.report;
        // the itemized
        // failures and pure skips log BEFORE the summary
        // line — relative paths only, never contents, so
        // the summary's counts are always preceded by the
        // items that make them up.
        for detail in &report.details {
            match &detail.error {
                Some(error) => log::error(&format!(
                    "data: migration item failed: {} {} — {}",
                    detail.kind, detail.path, error
                )),
                None => log::info(&format!(
                    "data: migration item skipped: {} {}",
                    detail.kind, detail.path
                )),
            }
        }
        log::info(&format!(
            "data: migration from {source}: state {}, {} files copied, {} skipped, {} failed",
            if report.state_copied {
                "copied"
            } else {
                "absent"
            },
            report.profile_files,
            report.skipped,
            report.failed
        ));
        if migration.log_carried {
            log::info("data: migration carried the legacy pico.log into the new home");
        }
        // a legacy log that
        // could not be carried is said out loud — through
        // 0.41.0 the failure was silent even as the source
        // holding the only copy was removed.
        if migration.source_had_log && !migration.log_carried {
            log::error(
                "data: migration could NOT carry the legacy pico.log — it exists only in the legacy folder",
            );
        }
        if migration.verified {
            if migration.source_removed {
                log::info("data: migration verified — legacy folder removed");
            } else if migration.removal_withheld_for_log {
                log::error(
                    "data: migration verified but the legacy folder is KEPT — its pico.log could not be carried, and the folder holds the only copy",
                );
            } else if migration.remove_failed {
                match &migration.remove_leftover {
                    Some(leftover) => log::error(&format!(
                        "data: migration verified but the legacy folder could not be fully removed; its remains are at {}",
                        leftover.display()
                    )),
                    None => log::error(
                        "data: migration verified but the legacy folder could not be removed; it is left in place",
                    ),
                }
            } else {
                log::info("data: migration verified — legacy folder kept as backup");
            }
        } else {
            // Verification failed (or a copy item failed):
            // the legacy folder is UNTOUCHED and Pico runs
            // from the migrated copies; the plan re-issues
            // next start. Loud, per the 0.41.0 brief.
            log::error(&format!(
                "data: migration NOT VERIFIED ({} failed) — legacy folder left untouched at {source}; running from the migrated copies, will retry next start",
                report.failed
            ));
        }
    }
    // a second legacy home
    // that lost the source choice is named, not silent.
    if let Some(shadowed) = &shadowed_source {
        log::info(&format!(
            "data: note — a second legacy home at {} also holds data; the beside-exe tree was migrated, this one is left in place untouched",
            shadowed.display()
        ));
    }
    // if the migration ran
    // and the new home could not even hold the log (an
    // unwritable home is exactly the case where every
    // outcome line above went nowhere), leave the outcome
    // record somewhere reachable: the legacy source (it
    // survived any failed migration) and the temp dir.
    if migration.attempted && !home_dir.join("pico.log").exists() {
        let record = format!(
            "Pico {DISPLAY_VERSION}: legacy migration attempted from {} — {} files copied, {} failed, verified: {}. The new data home at {} could not hold the log; this record is the fallback.\n",
            migration_source
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            migration.report.profile_files,
            migration.report.failed,
            migration.verified,
            home_dir.display(),
        );
        if let Some(source) = &migration_source {
            let _ = std::fs::write(source.join("pico-migration-fallback.txt"), &record);
        }
        let _ = std::fs::write(
            std::env::temp_dir().join("pico-migration-fallback.txt"),
            &record,
        );
    }
    if wv_attempted {
        for detail in &wv_report.details {
            match &detail.error {
                Some(error) => log::error(&format!(
                    "data: webview migration item failed: {} {} — {}",
                    detail.kind, detail.path, error
                )),
                None => log::info(&format!(
                    "data: webview migration item skipped: {} {}",
                    detail.kind, detail.path
                )),
            }
        }
        if wv_report.failed > 0 {
            log::error(&format!(
                "data: beside-exe WebView2 profile migration INCOMPLETE ({} failed, {} skipped; source left in place beside the exe)",
                wv_report.failed, wv_report.skipped
            ));
        } else {
            log::info(&format!(
                "data: beside-exe WebView2 profile migrated ({} files, {} skipped; source left in place beside the exe)",
                wv_report.profile_files, wv_report.skipped
            ));
        }
    }
    match FileServer::start() {
        Ok(server) => run_with_server(server),
        Err(e) => {
            fatal_webview(
                "start the built-in file server (no free local port)",
                &e.to_string(),
            );
        }
    }
}

fn run_with_server(server: FileServer) {
    let startup_t0 = std::time::Instant::now();
    {
        let mut t0 = STARTUP_T0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *t0 = Some(startup_t0);
    }
    log::info(&format!("file server on 127.0.0.1:{}", server.port()));

    let load_outcome = pstore::load_from_checked(&pstore::state_path());
    let state_was_loaded = matches!(load_outcome, LoadOutcome::Loaded(_));
    let mut persist = match load_outcome {
        LoadOutcome::Loaded(s) => {
            log::info("state loaded");
            *s
        }
        LoadOutcome::Missing => {
            log::info("no state file yet; defaults in use");
            PersistState::default()
        }
        LoadOutcome::Corrupt(why) => {
            log::error(&format!(
                "state file unusable ({why}); defaults in use, file left untouched"
            ));
            PersistState::default()
        }
    };
    // the sanitizer replaced an unknown
    // palette id — say so once, here, because the next save
    // makes the replacement permanent and this line is the
    // only trace of what the file used to say.
    if persist.theme_id_replaced {
        log::info("state: unknown palette id in state file; default palette applied");
        persist.theme_id_replaced = false;
    }
    // Palette migration : an empty theme_id is a
    // pre-v27 state (the field did not exist). The user's order
    // was "use this as the new theme" (Forest, the first card
    // of his set), so a migrated install lands on Forest —
    // Violet remains one picker click away. A fresh install
    // already defaults to Forest in PersistState::default.
    if persist.theme_id.is_empty() {
        // ROUND 3 ST-4: this migration save goes through
        // the same merged+locked discipline as `save_state`
        // (baseline = the snapshot as loaded, ours = the
        // migrated snapshot), never a direct `pstore::save`.
        let baseline = persist.clone();
        persist.theme_id = pico_core::core::themes::DEFAULT_PALETTE_ID.to_string();
        if state_was_loaded {
            log::info(
                "theme: pre-v27 state migrated to the forest palette (violet is in the theme picker)",
            );
            persist = save_state_snapshot_merged(&pstore::state_path(), &baseline, &persist);
        }
    }
    log::info(&format!(
        "theme: palette={} mode={}",
        persist.theme_id, persist.theme
    ));
    // Revamp2 (research 02 C2 + 07): two pre-environment
    // theme seeds, both BEFORE any WebView2 environment
    // exists in this process. (1) The container erase
    // paint's colour, so the first container ever created
    // already erases in theme colour. (2) The documented
    // WEBVIEW2_DEFAULT_BACKGROUND_COLOR environment
    // variable — the runtime's own default surface for a
    // controller whose app has not set one yet; Pico ALSO
    // sets the controller background explicitly at build
    // (ControllerOptions3), so this is the belt to that
    // suspender: it covers any surface the explicit set
    // cannot reach. Format per Microsoft's doc: 8 hex
    // digits, alpha first (AARRGGBB).
    set_container_bg(&persist.theme_id, &persist.theme);
    {
        let (r, g, b, a) =
            pico_core::core::themes::surface_rgba(&persist.theme_id, persist.theme == "dark");
        // SAFETY: single-threaded process start — no
        // environment or view exists yet, and nothing in
        // the process reads env concurrently.
        unsafe {
            std::env::set_var(
                "WEBVIEW2_DEFAULT_BACKGROUND_COLOR",
                format!("{a:02X}{r:02X}{g:02X}{b:02X}"),
            );
        }
    }
    startup_mark(0, startup_t0);

    // The savings book (0.30): load the persisted lifetime,
    // then the one-time seed — a pre-0.30 file carries the
    // Shield's history in the legacy `blocked_total` only, and
    // the count carries over (bytes/time honestly start at
    // zero: they were never measured). From here the book is
    // the authority and `blocked_total` is its mirror.
    let stats_book = Arc::new(pico_core::core::stats::StatsBook::new());
    stats_book.load(persist.stats);
    if persist.stats.shield.blocked == 0 && persist.blocked_total > 0 {
        // the seed applies only into a
        // COMPLETELY empty book; the log must say what actually
        // happened — through 0.30 this line claimed "carried
        // over" even when the book's gate refused the seed.
        if stats_book.seed_shield_blocked(persist.blocked_total) {
            log::info(&format!(
                "stats: pre-0.30 state seeded — shield lifetime count {} carried over (byte/time estimates start at zero)",
                persist.blocked_total
            ));
        } else {
            log::info(&format!(
                "stats: pre-0.30 seed NOT applied — the savings book already holds figures, so legacy count {} was left unseeded rather than merged",
                persist.blocked_total
            ));
        }
    }
    {
        let lt = stats_book.lifetime();
        log::info(&format!(
            "stats: shield blocked={} est_bytes={} lite blocked={}",
            lt.shield.blocked, lt.shield.est_bytes, lt.lite.blocked
        ));
    }

    // The bookmarks+history store (0.41.0): its own file
    // (nav.json in the Pico home), loaded with the state
    // file's discipline — a missing file is defaults, a
    // corrupt one is defaults with one log line saying so
    // (0.41.1: the corrupt bytes are quarantined to
    // nav.json.corrupt first, so this session's saves
    // cannot silently overwrite the only copy).
    let nav_store = match navstore::load_from_checked(&navstore::nav_path(), wall_now_ms()) {
        navstore::NavLoadOutcome::Loaded(s) => {
            log::info(&format!(
                "nav store loaded: {} bookmarks, {} history entries",
                s.bookmarks.len(),
                s.history.len()
            ));
            *s
        }
        navstore::NavLoadOutcome::Missing => {
            log::info("no nav file yet; empty bookmarks/history in use");
            NavStore::default()
        }
        navstore::NavLoadOutcome::Corrupt(why) => {
            log::error(&format!(
                "nav file unusable ({why}); empty bookmarks/history in use, corrupt file quarantined as nav.json.corrupt"
            ));
            NavStore::default()
        }
    };

    startup_mark(1, startup_t0);

    // The favicon cache (0.41.2): `<Pico home>/icons/`,
    // resolved here exactly like the nav file's home —
    // core never resolves the home itself. Preloaded for
    // the loaded store's hosts so the first start /
    // history renders already carry icons.
    let mut icons_cache = IconCache::new(pstore::pico_dir().join("icons"));
    {
        // Scoped preload (research 07 §5.5): only what the
        // start page paints — bookmarks + the recent tiles.
        // History-only hosts load lazily when the history
        // surface opens.
        let recent = nav_store.recent(navcmd::RECENT_TILES);
        let urls: Vec<&str> = nav_store
            .bookmarks
            .iter()
            .map(|b| b.url.as_str())
            .chain(recent.iter().map(|e| e.url.as_str()))
            .collect();
        icons_cache.preload(urls);
    }
    let startup_icon_map = icons_cache.uri_map();
    log::info(&format!(
        "favicon cache: {} host icons loaded from {}",
        startup_icon_map.len(),
        icons_cache.dir().display()
    ));
    startup_mark(2, startup_t0);

    let shared: Shared = Arc::new(Mutex::new(SharedData {
        services: Vec::new(),
        other_listeners: 0,
        recents: persist.recents.clone(),
        recents_hidden: persist.recents_hidden,
        theme: persist.theme.clone(),
        palette: persist.theme_id.clone(),
        stats: stats_book.view(),
        nav_bookmarks: nav_store.bookmarks.clone(),
        nav_recent: nav_store.recent(navcmd::RECENT_TILES).to_vec(),
        // Deferred (research 07 §5.5): an empty placeholder —
        // the full payload builds on the first history serve
        // (from the nav_history mirror) or the first history
        // push, never at startup.
        history_init: "{\"v\":2,\"entries\":[],\"icons\":{}}".to_string(),
        history_init_ready: false,
        nav_history: nav_store.history.clone(),
        icon_uris: startup_icon_map,
        // 0.34: the Downloads page's initial data — an
        // empty-but-valid snapshot JSON (the frozen
        // `DlSnapshot` shape, seeded from the persisted
        // settings). 0.35.1: no theme in it — `render_downloads`
        // bakes the current theme/palette in at serve time.
        // `push_downloads_page` refreshes it with live data
        // on the first push (which run() makes once the App
        // exists). The start page's card starts empty and is
        // mirrored by the first snapshot push.
        downloads_init: serde_json::json!({
            "version": 0,
            "tasks": [],
            "active_count": 0,
            "failed_unseen": 0,
            "settings": {
                "default_connections": persist.download_connections,
                "max_concurrent": persist.downloads_max_concurrent,
                "speed_limit_kbps": if persist.downloads_speed_limit_kbps == 0 {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(persist.downloads_speed_limit_kbps)
                },
            },
            "notice": null,
            "card": pico_core::core::dlcoord::DlCardView::empty(),
        })
        .to_string(),
        downloads_card: pico_core::core::dlcoord::DlCardView::empty(),
    }));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // The runtime window icon : the Pico mark
    // resampled from the master artwork by scripts/gen_icon.py,
    // handed to tao as raw RGBA at window
    // creation. This is the icon route with ZERO resource risk —
    // it involves no resource section at all — and it is what the
    // taskbar button shows. A malformed asset degrades to the
    // platform default icon plus a log line, never a failed launch.
    let window_icon = match tao::window::Icon::from_rgba(
        assets::ICON_RGBA_64.to_vec(),
        assets::ICON_SIZE,
        assets::ICON_SIZE,
    ) {
        Ok(icon) => Some(icon),
        Err(e) => {
            log::error(&format!(
                "window icon: asset rejected ({e}); default icon in use"
            ));
            None
        }
    };
    let icon_set = window_icon.is_some();

    // Restore the previous window geometry when we have a valid one
    //; tao clamps nothing itself, and WindowRect validation
    // at load keeps the values sane.
    let mut builder = WindowBuilder::new()
        .with_title("Pico")
        .with_window_icon(window_icon)
        .with_decorations(false)
        // No-flash startup : the window stays hidden
        // until the chrome and the first tab exist and are laid out,
        // so the user's first frame is the finished shell — never an
        // empty (black) window mid-construction.
        .with_visible(false)
        .with_min_inner_size(TaoLogicalSize::new(760.0, 500.0));
    let restore_maximized = match &persist.window {
        Some(rect) => {
            builder = builder
                .with_position(tao::dpi::LogicalPosition::new(rect.x as f64, rect.y as f64))
                .with_inner_size(TaoLogicalSize::new(rect.w as f64, rect.h as f64));
            rect.maximized
        }
        None => {
            builder = builder.with_inner_size(TaoLogicalSize::new(1180.0, 780.0));
            false
        }
    };
    let window = match builder.build(&event_loop) {
        Ok(w) => Rc::new(w),
        Err(e) => fatal_webview("create the main window", &e.to_string()),
    };
    if icon_set {
        log::info("window icon: set (runtime)");
    }
    // The window's own background is the theme surface too:
    // any pixel no webview covers — during the first layout,
    // a resize, a DPI change — shows the theme, not black.
    window.set_background_color(Some(theme_bg_rgba(&persist.theme_id, &persist.theme)));
    if restore_maximized {
        window.set_maximized(true);
    }

    // Media environment diagnostics : the runtime
    // version, the effective content user agent, and the profile
    // folder are the three facts every media/cookie question
    // starts from — put them on the record before anything loads.
    let runtime_version = webview_runtime_version();
    match &runtime_version {
        Some(v) => log::info(&format!("webview2 runtime version: {v}")),
        None => log::info("webview2 runtime version: unavailable (query failed)"),
    }
    let user_agent = pico_core::core::media::compose_user_agent(runtime_version.as_deref());
    log::info(&format!(
        "content user-agent ({}): {}",
        pico_core::core::media::UA_FORM,
        truncate_chars(&user_agent, 80)
    ));
    // The profile folder : derived once in core,
    // the same on every launch, never deleted by anything in Pico.
    let data_dir = pstore::webview_data_dir();
    log::info(&format!("webview data dir: {}", data_dir.display()));
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        log::error(&format!(
            "cannot create WebView2 data dir {}: {e}",
            data_dir.display()
        ));
    }
    // The remember-me witness : the profile above is
    // the one pinned folder every launch reuses; whether a cookies
    // database already exists inside it is the ground truth for
    // "a previous session's sign-ins persisted". Existence only —
    // the database's contents are never read.
    log::info(&format!(
        "profile: persistent, cookies db present={}",
        pico_core::core::media::cookies_db_present(&data_dir)
    ));
    // 0.41.0: THE explicit WebView2 user-data folder. Every
    // WebView in the app (the chrome, built by build_chrome,
    // and every content/internal view, built by
    // build_content_view) is created on this ONE context —
    // there is no other WebViewBuilder in the tree — so the
    // runtime never falls back to a default folder and no
    // `Pico.exe.WebView2` / `EBWebView` folder can appear
    // beside the exe. Pinned by a source-scan test in
    // tests/portable_data.rs.
    let mut web_ctx = WebContext::new(Some(data_dir));

    // The chrome is the app's only control surface; if it cannot be
    // created there is no app — per-tab resilience (M6) starts below
    // this line, and the handshake watchdog guards the
    // softer failure where creation succeeds but the page never
    // comes up.
    let (chrome_phys, _) = {
        let s = window.inner_size();
        layout::tile(s.width, s.height, window.scale_factor())
    };
    let chrome = match build_chrome(
        &window,
        &mut web_ctx,
        &shared,
        &proxy,
        phys_to_rect(chrome_phys),
    ) {
        Ok(v) => v,
        Err(e) => fatal_webview(
            "create the browser chrome (WebView2 runtime may be missing or damaged)",
            &e,
        ),
    };
    harden_webview_profile(&chrome, "chrome");
    // Revamp 01 G1/R1: the chrome's process-failure
    // observer (content views get theirs in
    // build_content_view; chrome recreations get theirs
    // in the recreation paths).
    attach_process_failed(&chrome, None, proxy.clone());
    log::info("chrome webview created (generation 1); awaiting ready handshake");

    let (watch_tx, watch_rx) = std::sync::mpsc::sync_channel::<(u64, Vec<PathBuf>)>(256);

    // The Shield : the runtime exists from the first
    // WebView (handlers consult it per request and fail open
    // while it is empty); the filter lists compile on a
    // background thread so window creation never waits on them.
    let shield = Arc::new(ShieldRuntime::new(persist.shield_on));
    let lite = Arc::new(LiteRuntime::new(persist.lite_on));
    log::info(&format!(
        "lite: {}",
        if persist.lite_on { "on" } else { "off" }
    ));
    log::info(&format!(
        "shield: {} (lists loading in background)",
        if persist.shield_on { "on" } else { "off" }
    ));
    let shield_wake = Arc::new(ShieldWake::new());
    {
        let shield_bg = shield.clone();
        let shield_wake_bg = shield_wake.clone();
        let proxy_bg = proxy.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            // Public build: no list content ships in the
            // binary. The lists come from the data/lists cache
            // or a first-run download of the four canonical
            // sources (core::lists owns the policy; winhttp_get
            // is the transport). Acquisition retries in-session
            // on a backoff (60 s, 2 m, 5 m, then every 10 m)
            // until an engine installs — the fail-open law
            // throughout, so a listless Pico is a working Pico.
            //
            // ROUND 3 SH-2: the retry respects the Shield
            // toggle. No fetch attempt starts while Shield is
            // off — the thread parks on the wake Condvar
            // until it is toggled on. Backoff waits are
            // interruptible the same way: toggling ON during
            // a wait wakes the thread for an immediate
            // attempt, toggling OFF returns it to
            // waiting-for-on. An in-flight fetch may finish
            // and install (harmless — the per-request
            // decide() reads the toggle), but no NEW attempt
            // starts while off.
            let cache_dir = pico_core::core::lists::lists_dir(&pstore::pico_dir());
            let fetch = |url: &str, max_bytes: usize| winhttp_get(url, max_bytes);
            // ROUND 3 SH-4: before the first full acquire
            // attempt, compile an engine from the standing
            // cache only (no network) and install it at
            // once, so protection is live during the refresh
            // the full acquire may do. The full acquire's
            // result replaces it when Ready.
            if let Some(engine) = pico_core::core::lists::compile_from_cache(&cache_dir) {
                let (script, _info) = engine.build_document_script(
                    engine.derived_cosmetic_budget().max(COSMETIC_SCRIPT_BUDGET),
                    engine
                        .derived_scriptlet_budget()
                        .max(SCRIPTLET_SCRIPT_BUDGET),
                );
                log::info("shield: engine installed from standing cache (refresh follows)");
                shield_bg.install(engine, script);
                let _ = proxy_bg.send_event(UserEvent::ShieldReady);
            }
            let mut attempt = 0usize;
            // Polish F7: a first-run offline launch must not
            // stay unprotected all session — keep retrying
            // list acquisition on a backoff (60s, 2m, 5m, then
            // every 10m) until an engine installs.
            let backoff_secs = [60u64, 120, 300, 600];
            'acquire: loop {
                // SH-2 (a): park until Shield is toggled on.
                loop {
                    if shield_bg.on.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let seen = shield_wake_bg.generation();
                    if shield_bg.on.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    shield_wake_bg.wait_change(seen, None);
                }
                attempt += 1;
                match pico_core::core::lists::acquire_lists(&cache_dir, &fetch) {
                    pico_core::core::lists::AcquireOutcome::Ready(engine) => {
                        let engine = *engine;
                        let report = engine.report().clone();
                        let (script, info) = engine.build_document_script(
                            engine.derived_cosmetic_budget().max(COSMETIC_SCRIPT_BUDGET),
                            engine
                                .derived_scriptlet_budget()
                                .max(SCRIPTLET_SCRIPT_BUDGET),
                        );
                        log::info(&format!(
                            "shield: lists compiled — {} network, {} cosmetic ({} generic + {} specific on {} hosts), {} scriptlets ({} entries on {} hosts), {} skipped — in {}ms; document script {} bytes ({} cosmetic hosts, {} scriptlet hosts)",
                            report.network_rules + report.network_exceptions,
                            report.cosmetic_generic + report.cosmetic_specific_rules,
                            report.cosmetic_generic,
                            report.cosmetic_specific_rules,
                            report.cosmetic_specific_hosts,
                            report.scriptlet_entries,
                            report.scriptlet_entries,
                            report.scriptlet_hosts,
                            report.skipped_total(),
                            t0.elapsed().as_millis(),
                            info.bytes,
                            info.cosmetic_hosts,
                            info.scriptlet_hosts,
                        ));
                        shield_bg.install(engine, script);
                        break 'acquire;
                    }
                    pico_core::core::lists::AcquireOutcome::Unavailable(why) => {
                        let wait = backoff_secs[(attempt - 1).min(backoff_secs.len() - 1)];
                        log::error(&format!(
                            "shield: lists unavailable ({why}); retrying in {wait}s"
                        ));
                        // SH-2 (b): interruptible backoff —
                        // park on the wake Condvar until the
                        // deadline, a toggle signal, or the
                        // toggle going off. A signal with the
                        // toggle ON retries immediately; the
                        // toggle OFF falls back to the
                        // waiting-for-on park at the loop head.
                        let seen = shield_wake_bg.generation();
                        let deadline = Instant::now() + Duration::from_secs(wait);
                        loop {
                            if !shield_bg.on.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            if shield_wake_bg.wait_change(seen, Some(remaining)) != seen {
                                break;
                            }
                        }
                    }
                }
            }
            // Polish F7: ShieldReady means an engine actually
            // installed — it is sent only on the Ready path
            // above (the loop breaks only there).
            let _ = proxy_bg.send_event(UserEvent::ShieldReady);
        });
    }

    // Downloads (0.32; relocated 0.41.0): resolve the
    // downloads folder ONCE, the same way the data dir is
    // resolved — facts in, one pure decision out
    // (`core::download::resolve_downloads_dir`). 0.41.0:
    // the default is the standard Windows Downloads folder
    // (FOLDERID_Downloads / %USERPROFILE%\Downloads, via
    // `core::state::user_downloads_dir`); there is no
    // user-changed downloads-directory setting, so the
    // custom slot is None; the last resort is a Downloads
    // folder inside the AppData home — NEVER beside the
    // exe. Task state lives under the data dir's
    // `downloads` folder.
    // Legacy downloads folder (0.41.0 Workstream D, F-A1):
    // part of the startup migration sequence above — when
    // a legacy `<exe>\Downloads` folder (where ≤0.40.3
    // downloads actually landed) exists and differs from
    // the new default downloads folder, its path is
    // persisted in the app state so task-file resolution
    // can fall back to it. The folder and its files are
    // never moved, copied, or rewritten, and task
    // records are never rewritten. A fresh install (no
    // such folder) leaves the field unset forever.
    {
        let current_for_legacy = pico_core::core::download::resolve_downloads_dir(
            None,
            pstore::user_downloads_dir().as_deref(),
            &pstore::pico_dir(),
        );
        if let Some(candidate) =
            pstore::legacy_downloads_candidate(&pstore::exe_dir(), &current_for_legacy)
        {
            let candidate_text = candidate.to_string_lossy().into_owned();
            if persist.legacy_downloads_dir.as_deref() != Some(candidate_text.as_str()) {
                // ROUND 3 ST-4: merged+locked like every
                // state save (baseline = the snapshot before
                // this change, ours = with the legacy folder
                // recorded), never a direct `pstore::save`.
                let baseline = persist.clone();
                persist.legacy_downloads_dir = Some(candidate_text);
                persist = save_state_snapshot_merged(&pstore::state_path(), &baseline, &persist);
            }
        }
        if let Some(legacy) = &persist.legacy_downloads_dir {
            log::info(&format!(
                "downloads: legacy folder {legacy} (fallback for pre-0.41 task files)"
            ));
        }
    }
    let downloads_manager = {
        let user_downloads = pstore::user_downloads_dir();
        let dir = pico_core::core::download::resolve_downloads_dir(
            None,
            user_downloads.as_deref(),
            &pstore::pico_dir(),
        );
        if user_downloads.is_none() {
            log::info(&format!(
                "downloads: folder {} (fallback: AppData home — user Downloads folder unknown)",
                dir.display()
            ));
        } else {
            log::info(&format!("downloads: folder {}", dir.display()));
        }
        // W2's constructor note: `UserEvent` is private to this
        // module, so the manager takes the proxy through its
        // generic `new_with_proxy` adapter with the event
        // factory — the brief's `new(proxy, …)` shape, one
        // indirection removed from app types.
        let manager = crate::downloads::DownloadManager::new_with_proxy(
            proxy.clone(),
            || UserEvent::DownloadsChanged,
            dir,
            pstore::pico_dir().join("downloads"),
            persist.download_connections,
            persist.downloads_max_concurrent,
            persist.downloads_speed_limit_kbps,
        );
        // F-A1: hand the manager the persisted legacy
        // fallback folder (see the migration block above).
        manager.set_legacy_downloads_dir(
            persist
                .legacy_downloads_dir
                .as_ref()
                .map(std::path::PathBuf::from),
        );
        // 0.34: the coordinator owns the manager from here,
        // through the adapter; its settings seed from the
        // same persisted trio (the persisted speed limit is
        // stored as 0 = off; the coordinator's shape is
        // `Option`).
        Coordinator::new(
            crate::dlbackend::ManagerBackend::new(manager),
            DlSettings {
                default_connections: persist.download_connections,
                max_concurrent: persist.downloads_max_concurrent,
                speed_limit_kbps: if persist.downloads_speed_limit_kbps == 0 {
                    None
                } else {
                    Some(persist.downloads_speed_limit_kbps)
                },
            },
        )
    };

    let mut app = App {
        window: window.clone(),
        web_ctx,
        chrome,
        graveyard: Vec::new(),
        tabs: Vec::new(),
        active: 0,
        next_tab_id: 1,
        server,
        persist_baseline: persist.clone(),
        persist,
        shared: shared.clone(),
        proxy: proxy.clone(),
        watchers: HashMap::new(),
        watch_tx: watch_tx.clone(),
        dedupe: Dedupe::new(512),
        services_count: 0,
        others_count: 0,
        dl: downloads_manager,
        downloads_panel_open: false,
        dl_notice_armed_seq: 0,
        last_dl_page_sig: 0,
        last_dl_card_sig: 0,
        last_snap_sig: 0,
        themes_sent: false,
        chrome_gen: 1,
        chrome_ready: false,
        chrome_snapshot_logged: false,
        chrome_recreated: false,
        user_agent,
        probe_budget: Arc::new(Mutex::new(MediaProbeBudget::new())),
        shield,
        shield_wake,
        stats: stats_book,
        last_stats_sig: 0,
        lite,
        teleport: None,
        teleport_panel_open: false,
        teleport_version: 0,
        palette_panel_open: false,
        context_menu: None,
        tab_menu: None,
        shared_env: None,
        shell_notice: None,
        shell_notice_seq: 0,
        shield_available: false,
        closed_tabs: tabcmd::ClosedTabStack::new(),
        suppress_closed_record: false,
        reveal_watchdog_seq: 0,
        pending_gate: None,
        gate_epoch: 0,
        spare_warming: false,
        proc_recovery: HashMap::new(),
        pending_focus_addr: false,
        live_start_tabs: std::sync::Arc::new(Mutex::new(std::collections::HashSet::new())),
        live_downloads_tabs: std::sync::Arc::new(Mutex::new(std::collections::HashSet::new())),
        nav: nav_store,
        icons: icons_cache,
        live_history_tabs: std::sync::Arc::new(Mutex::new(std::collections::HashSet::new())),
        suggest_open: false,
        last_nav_sig: 0,
        last_hist_page_sig: 0,
        nav_rev: 0,
        nav_dirty: false,
        nav_last_save_ms: 0,
        nav_mirror_dirty: false,
        dl_status_sig: 0,
        dl_last_progress_push_ms: 0,
        layout_witness_last_ms: 0,
        layout_witness_pending: None,
        layout_witness_seq: 0,
        layout_witness_armed: false,
        icon_rev: 0,
        last_layout_sig: String::new(),
        expected_nav: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
        userinfo_adopt: std::sync::Arc::new(Mutex::new(std::collections::HashMap::new())),
    };

    // Revamp 01 G2/R2: adopt the chrome's environment as
    // the one shared environment BEFORE the first content
    // view is built, so every content builder can share it
    // (see the `shared_env` field). Also registers the
    // environment's BrowserProcessExited log observer.
    app.adopt_chrome_environment();

    // 0.34: seed the shared Downloads-page init data with the
    // coordinator's REAL snapshot (restored tasks included)
    // before any tab can render the page.
    app.push_downloads_page(true);
    // History init data is NOT seeded here (research 07
    // §5.5): the payload is deferred until the history
    // surface is actually opened — `open_history_page`
    // forces the push, and `render_history` builds from
    // the mirror on a first serve that beats it.

    // Startup tabs: open every command-line argument that resolves —
    // files, directories, URLs, bare ports (v12 opened
    // argv[1] only and silently dropped the rest).
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut opened_any = false;
    for arg in &args {
        if arg.starts_with('-') {
            continue; // runtime switches, not content
        }
        if let Some(target) = parse_input(arg) {
            app.open_target(target);
            opened_any = true;
        } else {
            // the raw argument went to the
            // log unredacted — a pasted URL's query (OAuth
            // codes, tokens) landed in pico.log verbatim.
            let shown = pico_core::core::redact::redact_url(arg);
            log::info(&format!(
                "startup argument ignored (not openable): {}",
                truncate_chars(&shown, 120)
            ));
        }
    }
    if !opened_any {
        app.add_tab(START_URL, true, true);
        // startup lands on a fresh start tab —
        // the address bar takes focus for immediate typing.
        app.pending_focus_addr = true;
        log::info("no openable startup arguments; start tab opened");
    }
    app.layout();

    // Shell complete: show the window and arm the chrome handshake
    // watchdog. Log order is deliberate — pico.log
    // can reconstruct the whole startup sequence from these lines.
    window.set_visible(true);
    startup_mark(3, startup_t0);
    log::info("window shown (chrome + initial tab created and laid out)");
    // v16 layout witness: the merged compact header with the feather
    // overlap, straight from the single source of truth in
    // core::layout (the feather mode is "overlap" — the content
    // starts at SOLID_H, beneath the chrome's transparent strip).
    log::info(&format!(
        "layout: chrome_h={} feather=overlap",
        layout::CHROME_H as u32
    ));
    app.schedule_chrome_watchdog(app.chrome_gen);

    // File-watcher drain: coalesce bursts (editor saves fire dozens of
    // events), drop changes confined to ignored directories
    // (node_modules/.git), skip roots that already left the server
    //, and fire the per-root SSE broadcast immediately
    //; the UI thread then runs its fallback for tabs that
    // missed it.
    {
        let proxy = proxy.clone();
        let hub = app.server.reload_hub();
        let server = app.server.clone_handle();
        std::thread::spawn(move || loop {
            let first = match watch_rx.recv() {
                Ok(m) => m,
                Err(_) => return,
            };
            // Area 06 F6: sliding quiet period (~200 ms of
            // silence, ~1 s cap) instead of the fixed 120 ms
            // delay — a write still in progress keeps the
            // batch open, so the reload never fires mid-write.
            let pending = pico_core::core::server::collect_watch_batch(&watch_rx, first);
            // Group paths by root.
            let mut by_root: HashMap<u64, Vec<PathBuf>> = HashMap::new();
            for (root_id, paths) in pending {
                by_root.entry(root_id).or_default().extend(paths);
            }
            let mut changed = Vec::new();
            for (root_id, paths) in by_root {
                let Some(root_path) = server.root_path(root_id) else {
                    continue; // root left the server (M2 cleanup)
                };
                let relevant = paths.iter().any(|p| match p.strip_prefix(&root_path) {
                    Ok(rel) => is_relevant_change(rel),
                    Err(_) => true, // unknown provenance: reload, don't swallow
                });
                if relevant || paths.is_empty() {
                    changed.push(root_id);
                }
            }
            if changed.is_empty() {
                continue;
            }
            for root_id in &changed {
                hub.broadcast(*root_id);
            }
            let _ = proxy.send_event(UserEvent::FilesChanged {
                roots: changed,
                broadcast_at: Instant::now(),
            });
        });
    }

    spawn_detector(proxy.clone());
    log::info("detector started");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(user_event) => match user_event {
                UserEvent::ChromeCmd(raw) => app.on_chrome_cmd(&raw, control_flow),
                UserEvent::NavNote { tab, note } => app.on_nav_note(tab, note),
                UserEvent::SourceChanged { tab, url } => app.on_source_changed(tab, url),
                UserEvent::HistoryChanged { tab } => {
                    // (The tab id rides along for the log record
                    // Pico keeps of platform signals; the push
                    // itself is shell-global.)
                    let _ = tab;
                    // No state of our own changes — the history
                    // machine is fed by the URL reducer and by
                    // our own traversal calls; the
                    // snapshot recomputes the nav buttons from it
                    // and the signature gate suppresses a no-op
                    // push.
                    app.push_state(false);
                }
                UserEvent::TitleChanged { tab, title } => {
                    let clean = truncate_chars(title.trim(), 512);
                    if !clean.is_empty() {
                        let mut follow: Option<(String, String)> = None;
                        if let Some(t) = app.tab_mut(tab) {
                            if !t.is_start && t.title != clean {
                                t.title = clean.clone();
                                follow = Some((t.url.clone(), clean.clone()));
                            }
                        }
                        // 0.41.0: the page's reported title
                        // settles into its history entry.
                        if let Some((url, title)) = follow {
                            app.nav_follow_title(&url, &title);
                        }
                    }
                    app.push_state(false);
                }
                UserEvent::PageLoad { tab, finished, url } => app.on_page_load(tab, finished, url),
                UserEvent::PaintAck { tab, epoch } => app.on_paint_ack(tab, epoch),
                UserEvent::GateTimer { epoch } => app.on_gate_timer(epoch),
                UserEvent::RealHide { tab, seq } => app.on_real_hide(tab, seq),
                UserEvent::WarmSpare => app.warm_spare(),
                UserEvent::DestroyDying { id } => {
                    // The wake-up is the whole payload: the
                    // drain re-judges every entry against
                    // the pure verdict (this entry's
                    // handover was settled at park time;
                    // anything else due goes with it).
                    if app.graveyard.iter().any(|d| d.tab.id == id) {
                        app.drain_graveyard();
                    }
                }
                UserEvent::NewWindow { tab, url: raw_url } => {
                    // the event is keyed by its
                    // source tab like every other URL event — a
                    // popup queued by a tab that has since closed
                    // is dropped, not opened.
                    if app.tab_index(tab).is_none() {
                        log::info(&format!(
                            "new-window: dropped (source tab {tab} closed): {}",
                            redact_url(&raw_url)
                        ));
                    } else {
                        // The routing decision is core's pure function
                        // : allowlisted http/https
                        // opens a new tab (add_tab enforces the 30-tab
                        // cap and logs its own refusal); internal
                        // action URLs and every other scheme are denied
                        // with their reason. One pico.log line per
                        // decision either way, so a popup that "does
                        // nothing" is always explainable from the log.
                        match route_new_window(&raw_url) {
                            NewWindowRoute::OpenTab(url) => {
                                let is_start = url == START_URL;
                                // Polish F1 (UX): Ctrl+click /
                                // middle-click on a page link
                                // opens a BACKGROUND tab — poll
                                // the modifier state here, in the
                                // NewWindow path, and thread it
                                // through the funnel.
                                let background = new_window_background_requested();
                                // Revamp2: popups ride the spare
                                // funnel too — an adopted spare
                                // converts onto the popup URL,
                                // a miss is the create path below
                                // it always was.
                                let new_id = if is_start {
                                    app.open_new_tab_mode(None, background)
                                } else {
                                    app.open_new_tab_mode(Some(&url), background)
                                };
                                if new_id > 0 {
                                    // 0.32.4: a tab a PAGE opened
                                    // is adopted, not the user's
                                    // — the download unwind's
                                    // CloseTab decision keys off
                                    // this (a start tab is Pico's
                                    // own page, never adopted).
                                    if !is_start {
                                        if let Some(t) = app.tab_mut(new_id) {
                                            t.adopted = true;
                                        }
                                    }
                                    log::info(&format!(
                                        "new-window: opened in new tab: {}",
                                        redact_url(&url)
                                    ));
                                } else {
                                    log::info(&format!(
                                        "new-window: popup refused (tab cap or allowlist): {}",
                                        redact_url(&url)
                                    ));
                                }
                            }
                            NewWindowRoute::Deny(reason) => {
                                log::info(&format!(
                                    "new-window: denied reason={reason} url={}",
                                    redact_url(&raw_url)
                                ));
                            }
                        }
                    }
                }
                UserEvent::StartAction { tab, source } => {
                    // The ONLY place start-page actions are decided
                    // : both transports land here and
                    // go through core::action::dispatch.
                    app.on_start_action(tab, source);
                }
                UserEvent::DownloadBlocked { uri } => {
                    // The chrome webview's downloads stay denied
                    // (0.32): the line is the whole handling —
                    // no counter, no notice, no snapshot field.
                    log::info(&format!("chrome download denied: {}", redact_url(&uri)));
                }
                UserEvent::ContentFocus { tab } => {
                    // (The tab id rides along for symmetry with
                    // the other per-tab events; the funnel is
                    // shell-global, like HistoryChanged's push.)
                    let _ = tab;
                    app.close_all_panels();
                }
                UserEvent::DownloadsPageShortcut => {
                    // Ctrl+J from content focus (0.35, WS5),
                    // or a managed-page link naming the
                    // Downloads page (0.41.0 funnel — the
                    // same event, the same opener): open the
                    // downloads page through the same code
                    // the coordinator's OpenDownloadsPage
                    // effect uses (which also performs
                    // page_visited).
                    log::info("downloads page opened (ctrl+j)");
                    app.open_downloads_page();
                }
                UserEvent::AltNavShortcut { dir } => {
                    if dir < 0 {
                        app.go(false);
                    } else {
                        app.go(true);
                    }
                }
                UserEvent::AltHomeShortcut => {
                    app.go_home();
                }
                UserEvent::HistoryPageShortcut => {
                    // Ctrl+H from content focus, or a
                    // managed-page link naming the History
                    // page (0.41.0): open the managed page.
                    log::info("history page opened (shortcut or page link)");
                    app.open_history_page();
                }
                UserEvent::BookmarkShortcut => {
                    // Ctrl+D from content focus (0.41.0):
                    // the star's keyboard twin.
                    app.toggle_active_bookmark();
                }
                UserEvent::NavCandidate { tab, nav_id, url } => {
                    // a navigation's
                    // committed document started loading —
                    // queue its (nav_id, url) candidate in
                    // the tab's PendingVisit. A candidate
                    // evicted by the bounded queue records
                    // at once (the lost-verdict doctrine),
                    // with the tab's settled title (A-F4).
                    // A candidate for a gone tab has nowhere
                    // to queue and is dropped silently — the
                    // tab's close flush already ran.
                    if let Some(idx) = app.tab_index(tab) {
                        // Revamp 03 (R2): the tab's typed
                        // flag (set by `navigate_active`)
                        // is consumed by the FIRST
                        // candidate that follows it and
                        // stashed on that candidate.
                        let typed = std::mem::take(&mut app.tabs[idx].typed_next);
                        if let Some(evicted) = app.tabs[idx]
                            .pending_visit
                            .note_candidate(nav_id, &url, typed)
                        {
                            app.record_visit_and_title(idx, &evicted.url, evicted.typed, None);
                        }
                    }
                }
                UserEvent::NavigationSettled {
                    tab,
                    nav_id,
                    success,
                    http_status,
                } => {
                    // the verdict
                    // decides the pending history candidate
                    // carrying ITS OWN nav_id — candidates
                    // are queued by the ContentLoading
                    // registration under the navigation's
                    // id, so a verdict can never be stamped
                    // onto a different navigation's URL (the
                    // 0.41.2 stash read its URL from the
                    // Finished event, whose URL wry derives
                    // from live Source at dispatch, and the
                    // supersede interleave could swap it).
                    // A verdict whose id matches nothing
                    // (NoMatch — the candidate was already
                    // flushed or evicted, or the navigation
                    // never produced a candidate) decides
                    // nothing, silently.
                    // 0.41.3: the verdict is ALSO the reveal
                    // resolution for a navigation refused at
                    // NavigationStarting — such a navigation
                    // produces no page-load event, so without
                    // this a fresh tab refused that way would
                    // strand the previous view visible under
                    // its own tab strip entry forever.
                    app.reveal_pending_tab(tab);
                    if let Some(idx) = app.tab_index(tab) {
                        use navstore::VerdictOutcome;
                        match app.tabs[idx]
                            .pending_visit
                            .note_verdict(nav_id, success, http_status)
                        {
                            VerdictOutcome::Record {
                                url,
                                typed,
                                success,
                                http_status,
                            } => app.record_visit_and_title(
                                idx,
                                &url,
                                typed,
                                Some((success, http_status)),
                            ),
                            VerdictOutcome::Drop(url) => log::info(&format!(
                                "nav record skipped (failed navigation): {}",
                                redact_url(&url)
                            )),
                            VerdictOutcome::NoMatch => {}
                        }
                    }
                }
                UserEvent::FaviconReceived {
                    tab,
                    host_key,
                    bytes,
                } => {
                    // 0.41.2: store the icon in the cache
                    // (core owns the bounds and the file
                    // discipline) and re-push the nav
                    // payloads — their signature gates make
                    // an unchanged icon cost nothing. A
                    // refusal degrades to the letter tile
                    // the rows already show.
                    match app.icons.store_key(&host_key, &bytes) {
                        icons::StoreVerdict::Stored => {
                            app.icon_rev += 1;
                            log::info(&format!(
                                "favicon cached: {host_key} ({} bytes, tab {tab})",
                                bytes.len()
                            ));
                            app.push_nav_to_start_tabs(false);
                            app.push_history_page(false);
                        }
                        icons::StoreVerdict::AlreadyCached => {}
                        verdict => log_favicon_store_failure(verdict),
                    }
                }
                UserEvent::MoveTabShortcut { dir } => {
                    // Ctrl+Shift+PageUp/PageDown from
                    // content focus (0.41.0): move the
                    // ACTIVE tab one position.
                    let active = app.active;
                    log::info(&format!("tab move shortcut: dir={dir} (ctrl+shift+page)"));
                    app.move_tab_step(active, dir);
                }
                UserEvent::NavAction { tab, body } => {
                    // The ONLY place start/history-page nav
                    // bodies are decided (0.41.0): the IPC
                    // handler forwards the raw body
                    // undecided; the conjunctive gates + the
                    // frozen parser decide centrally.
                    app.on_nav_page_body(tab, &body);
                }
                UserEvent::ContextMenu {
                    tab,
                    target,
                    location,
                } => {
                    // Pico's own context menu (0.34.1): the
                    // registration handler suppressed the stock
                    // menu and forwarded the target facts; the
                    // app computes the menu and stores it.
                    app.on_context_menu(tab, target, location);
                }
                UserEvent::DownloadStarting {
                    tab,
                    uri,
                    suggested,
                } => {
                    app.on_download_starting(tab, uri, suggested, false);
                }
                UserEvent::DownloadCookies {
                    tab,
                    token,
                    cookies,
                } => {
                    app.on_download_cookies(tab, token, cookies);
                }
                UserEvent::DownloadCookiesTimeout { tab, token } => {
                    app.on_download_cookies_timeout(tab, token);
                }
                UserEvent::LayoutWitnessFlush { seq } => {
                    app.on_layout_witness_flush(seq);
                }
                UserEvent::DownloadsChanged => {
                    // The manager's state moved (0.34): the
                    // coordinator diffs task statuses into
                    // transition notices itself; its effects
                    // re-push the surfaces through the
                    // signature gates.
                    let effects = app.dl.backend_changed();
                    // Perf (Lane D, F5): progress-only ticks
                    // coalesce to ~1 Hz when neither the
                    // downloads popover nor a downloads page
                    // is the visible surface. A tick is
                    // progress-only when the status signature
                    // (task ids + statuses + retry flags, the
                    // unseen-failed count, the notice) is
                    // unchanged — started / finished / failed
                    // / paused transitions all move it and
                    // push immediately, as does any tick
                    // while a downloads surface is visible.
                    // A dropped tick's effects are only the
                    // two snapshot pushes, and the next
                    // executed tick pushes the then-current
                    // snapshot, so nothing goes stale; the
                    // chrome badge rides those pushes and
                    // stays fresh at the 1 Hz cadence.
                    {
                        use std::hash::{Hash, Hasher};
                        let snap = app.dl.snapshot();
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        for t in &snap.tasks {
                            t.id.hash(&mut hasher);
                            t.status.label().hash(&mut hasher);
                            t.retry_pending.hash(&mut hasher);
                        }
                        snap.failed_unseen.hash(&mut hasher);
                        snap.notice
                            .as_ref()
                            .map(|n| (n.seq, n.open))
                            .hash(&mut hasher);
                        let status_sig = hasher.finish();
                        let transition = status_sig != app.dl_status_sig;
                        app.dl_status_sig = status_sig;
                        let surface_visible = app.downloads_panel_open
                            || app
                                .tabs
                                .iter()
                                .any(|t| t.id == app.active && t.is_downloads);
                        let now = wall_now_ms();
                        if transition
                            || surface_visible
                            || now.saturating_sub(app.dl_last_progress_push_ms) >= 1000
                        {
                            app.dl_last_progress_push_ms = now;
                            app.exec_dl_effects(effects);
                        }
                    }
                }
                UserEvent::DownloadsAction { tab, body } => {
                    // The ONLY place Downloads-page actions are
                    // decided (0.33; dlcmd 0.34): the IPC handler
                    // forwards the raw body undecided;
                    // `core::dlcmd::page_gate` + the parser
                    // decide centrally.
                    app.on_downloads_page_body(tab, &body);
                }
                UserEvent::DownloadNoticeExpired { seq } => {
                    // The notice's display window ended
                    // (0.32.3; coordinator 0.34): the
                    // coordinator retires it only if it is
                    // still THIS notice — a newer notice
                    // re-arms its own timer and must not be
                    // retired by this one.
                    let effects = app.dl.notice_expired(seq);
                    app.exec_dl_effects(effects);
                }
                UserEvent::DroppedPaths(paths) => {
                    for p in &paths {
                        app.open_path(p);
                    }
                }
                UserEvent::ServicesUpdated(outcome) => {
                    let other = outcome.other_listeners;
                    app.services_count = outcome.cards.len();
                    app.others_count = other;
                    {
                        let mut data = app
                            .shared
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        data.services = outcome.cards;
                        data.other_listeners = other;
                    }
                    app.push_services_to_start_tabs();
                    app.push_others_to_start_tabs();
                    app.push_state(false);
                }
                UserEvent::ChromeWatchdog(gen) => {
                    app.on_chrome_watchdog(gen);
                }
                UserEvent::ProcessFailed {
                    tab,
                    kind,
                    reason,
                    exit_code,
                    description,
                } => {
                    // Revamp 01 G1/R1: the recovery runs
                    // HERE, in the event loop — never
                    // inside the ProcessFailed handler,
                    // which only forwarded the facts.
                    app.on_process_failed(tab, kind, reason, exit_code, description);
                }
                UserEvent::BrowserProcessExited { kind, process_id } => {
                    // Revamp 01 G1/R1: the environment's
                    // witness that the browser process went
                    // down (kind 0 = normal exit, 1 =
                    // failed). Log-only: the per-view
                    // ProcessFailed events drive recovery.
                    log::error(&format!(
                        "webview browser process exited: kind={kind} pid={process_id}"
                    ));
                }
                UserEvent::RevealWatchdog { tab, seq } => {
                    app.on_reveal_watchdog(tab, seq);
                }
                UserEvent::ReopenClosedTab => {
                    // Ctrl+Shift+T from content focus
                    // (revamp 02 R1).
                    app.reopen_closed_tab();
                }
                UserEvent::NewTabShortcut => {
                    // Ctrl+T from content focus: the same
                    // path the chrome's Ctrl+T command takes
                    // (spare funnel, address-focus hint, one
                    // forced push, focus stays on the chrome).
                    let id = app.open_new_tab(None);
                    if id > 0 {
                        app.pending_focus_addr = true;
                        app.push_state(true);
                        let _ = app.chrome.focus();
                    }
                }
                UserEvent::CloseTabShortcut => {
                    // Ctrl+W from content focus: closes the
                    // ACTIVE tab, like the chrome's own
                    // Ctrl+W command naming the active tab.
                    let active = app.active;
                    app.close_tab(active);
                }
                UserEvent::CycleTabShortcut { dir } => {
                    // Ctrl+Tab / Ctrl+Shift+Tab from content
                    // focus: the chrome command's own cycle.
                    app.cycle_tab(dir);
                }
                UserEvent::FocusAddressShortcut => {
                    // Ctrl+L from content focus: raise the
                    // one-shot address-focus hint and move
                    // focus to the chrome, so the snapshot
                    // focuses and selects the address input.
                    app.pending_focus_addr = true;
                    app.push_state(true);
                    let _ = app.chrome.focus();
                }
                UserEvent::ShieldReady => {
                    app.on_shield_ready();
                }
                UserEvent::ShieldBlocked => {
                    app.push_state(false);
                    app.push_stats_to_start_tabs(false);
                }
                UserEvent::LiteBlocked => {
                    app.push_state(false);
                    app.push_stats_to_start_tabs(false);
                }
                UserEvent::ShieldPrune { tab, items } => {
                    app.on_shield_prune(tab, &items);
                }
                UserEvent::ShieldPruned { tab, bytes, events } => {
                    app.on_shield_pruned(tab, bytes, events);
                }
                UserEvent::LiteChosen { tab } => {
                    app.on_lite_chosen(tab);
                }
                UserEvent::LiteUnchosen { tab } => {
                    app.on_lite_unchosen(tab);
                }
                UserEvent::FilesChanged {
                    roots,
                    broadcast_at,
                } => {
                    // SSE already told every connected page of these
                    // roots to reload. Fallback for tabs that missed it
                    // (e.g. were mid-load with no SSE socket yet):
                    // reload them here unless they (re)started loading
                    // after the broadcast.
                    for t in &mut app.tabs {
                        let in_root = t.root_id.map(|r| roots.contains(&r)).unwrap_or(false);
                        if !in_root || t.view.is_none() {
                            continue;
                        }
                        if t.last_load_start.map(|s| s > broadcast_at).unwrap_or(false) {
                            continue;
                        }
                        if let Some(v) = t.view() {
                            let _ = v.reload();
                        }
                    }
                }
            },
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::Moved(_) => {
                    // Revamp 01 G5/R5: wry's move
                    // forwarding never attaches to child
                    // views, so the shell forwards window
                    // moves to every controller itself.
                    app.notify_parent_moved();
                }
                WindowEvent::Resized(_) => {
                    app.layout();
                    app.capture_geometry();
                    app.push_state(false);
                }
                WindowEvent::ScaleFactorChanged { .. } => {
                    app.layout();
                    app.push_state(false);
                }
                WindowEvent::CloseRequested => {
                    // Same pre-teardown download pause as the
                    // WinClose command arm (0.32).
                    app.dl.backend().0.pause_all_and_persist();
                    app.capture_geometry();
                    // 0.41.2: pending visits record before
                    // the final save, as in the WinClose arm.
                    // the whole id-keyed
                    // candidate queue, titles included (A-F4).
                    for idx in 0..app.tabs.len() {
                        for rec in app.tabs[idx].pending_visit.flush_all() {
                            app.record_visit_and_title(idx, &rec.url, rec.typed, None);
                        }
                    }
                    app.save_state();
                    // Revamp 03 (R4): app close flushes
                    // any coalesced nav save.
                    app.flush_nav_save();
                    *control_flow = ControlFlow::Exit;
                }
                WindowEvent::Focused(false) => {
                    // The user left the window entirely
                    // (0.32.4): panels close, same law as a
                    // click into the page.
                    app.close_all_panels();
                }
                _ => {}
            },
            _ => {}
        }
    });
}
