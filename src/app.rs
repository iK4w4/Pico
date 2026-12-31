//! One borderless tao window. The browser chrome (merged brand/tab
//! row, address bar, feather) is an HTML/CSS/JS page in a child
//! WebView docked at the top; every tab is its own child WebView
//! below it, created once and shown/hidden on tab switches (never
//! recreated). The content rect starts 12 DIP above the chrome's
//! bottom edge, underneath the chrome's transparent feather strip
//! (core::layout) — the header visually melts into the page.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    external_protocol_allowed, is_allowed_navigation_url, is_external_protocol, normalize_pico_url,
    parse_input, route_new_window, submit_route, web_origin, NewWindowRoute, SubmitRoute, Target,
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
use pico_core::core::redact::{redact_free_text, redact_url};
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

/// The nav-save coalescing window: nav
/// mutations mark the store dirty and the write lands
/// at most once per second, flushed early at tab/app
/// close. A crash inside the window loses at most this
/// much history — the bounded batching cost.
const NAV_SAVE_COALESCE_MS: u64 = 1000;

/// Coalesce window for `state.json` saves. A state save is a
/// load-merge-write with an fsync and a durable replace, so a
/// user-facing action that fires it repeatedly (a zoom ladder
/// step, a recents push, a theme click) must not pay a disk
/// round-trip per step. One second matches the nav store's
/// window; the clean-exit paths flush unconditionally.
const STATE_SAVE_COALESCE_MS: u64 = 1000;

/// Theme surface colors as RGBA, matching `--bg` in
/// assets/style.css. Every content WebView and the window itself get
/// one of these as an explicit background, so a surface
/// that has not painted yet — or failed to — shows the theme color,
/// never unpainted black. The chrome WebView is the single exception:
/// its controller background is transparent and the window's
/// themed color is what shows through it.
fn theme_bg_rgba(palette_id: &str, mode: &str) -> RGBA {
    // The surface of the ACTIVE palette + mode, read from the
    // one derivation in core::themes — the same value the pages'
    // --surface carries, so the feather melt and any unpainted
    // pixel are seamless with the material in all sixteen
    // themes.
    pico_core::core::themes::surface_rgba(palette_id, mode == "dark")
}
/// Hard cap on simultaneous tabs: a page abusing `window.open` must
/// not be able to exhaust memory with WebView instances.
const MAX_TABS: usize = 30;
/// Hard cap on simultaneously watched roots (live reload).
const MAX_WATCHED_ROOTS: usize = 32;
const START_URL: &str = "pico://start";
const CHROME_URL: &str = "pico://chrome";
/// The display version lives in core, pinned against
/// the Cargo version by a core unit test; the shell only ever
/// shows this form (badge, banner, snapshot).
const DISPLAY_VERSION: &str = pico_core::core::DISPLAY_VERSION;

/// The failure itself is already user-visible (state simply
/// does not persist); the log now says so ONCE per session and
/// stays quiet after.
static SAVE_FAIL_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn log_save_failure(e: &std::io::Error) {
    if !SAVE_FAIL_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        log::error(&format!(
            "state save failed: {e} (further failures this session are not logged)"
        ));
    }
}

/// Holds the state SaveLock (the nav store's discipline:
/// `SaveLock::acquire_named` on the state file's directory,
/// name `state.lock`) across the whole load → merge → write
/// sequence, so two Pico processes cannot interleave a re-read
/// with another's write and rewind each other. When the lock
/// comes back unheld the save proceeds anyway, exactly as nav's
/// does. Loads the current disk state, merges `ours` against it
/// with `baseline` as the merge baseline, writes the merged
/// value, and returns it with whether the write landed. The
/// caller adopts the merged value as its in-memory state either
/// way, but advances its merge baseline ONLY on a landed write:
/// adopting a failed save as the baseline would make the next
/// merge see "unchanged since baseline" everywhere and pick the
/// old disk copy, silently rewinding the unsaved change instead
/// of retrying it.
fn save_state_snapshot_merged(
    path: &Path,
    baseline: &PersistState,
    ours: &PersistState,
) -> (PersistState, bool) {
    let dir = path.parent().map_or_default(std::path::Path::to_path_buf);
    let _lock = pico_core::core::download::SaveLock::acquire_named(&dir, "state.lock");
    let merged = match pstore::load_from_checked(path) {
        LoadOutcome::Loaded(disk) => pstore::merge_state_for_save(baseline, &disk, ours),
        _ => ours.clone(),
    };
    let landed = match pstore::save_to(path, &merged) {
        Ok(()) => true,
        Err(e) => {
            log_save_failure(&e);
            false
        }
    };
    (merged, landed)
}

/// A generation counter under a Mutex + a Condvar:
/// `toggle_shield` bumps the generation and notifies, so a
/// thread parked in `wait_change` (waiting for the toggle to
/// come ON, or sleeping out a retry backoff) wakes immediately
/// and re-reads the toggle instead of sleeping blind. No state
/// lives here beyond the generation — the toggle itself stays
/// the Shield runtime's `on` atomic, read fresh after every
/// wake.
/// Retry ladder for list acquisition: 60 s, 2 m, 5 m,
/// then every 10 m. Progress (a list newly cached)
/// resets to the first rung; otherwise each wait climbs
/// one rung and stays at the top. Bounded — never a hot
/// loop, never an unbounded sleep.
fn shield_backoff_wait(ladder: usize, progress: bool) -> (u64, usize) {
    const BACKOFF_SECS: [u64; 4] = [60, 120, 300, 600];
    let rung = if progress { 0 } else { ladder.min(3) };
    (BACKOFF_SECS[rung], (rung + 1).min(3))
}

/// Shield filter-list status shared between the acquire
/// thread (writer) and the snapshot (reader): the
/// `shieldLists` contract the chrome renders —
/// state ready|partial|downloading|missing, coverage
/// counts, and a plain-words detail naming each list's
/// standing or exact failure.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShieldListsSnap {
    state: String,
    have: usize,
    total: usize,
    detail: String,
}

impl Default for ShieldListsSnap {
    fn default() -> Self {
        Self {
            state: "missing".to_string(),
            have: 0,
            total: 4,
            detail: "Filter lists not downloaded yet".to_string(),
        }
    }
}

type ShieldListsCell = Arc<Mutex<ShieldListsSnap>>;

fn set_shield_lists(
    cell: &ShieldListsCell,
    state: &str,
    have: usize,
    total: usize,
    detail: String,
) {
    let mut g = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.state = state.to_string();
    g.have = have;
    g.total = total;
    g.detail = detail;
}

struct ShieldWake {
    gen: Mutex<u64>,
    cv: std::sync::Condvar,
}

impl ShieldWake {
    fn new() -> Self {
        Self {
            gen: Mutex::new(0),
            cv: std::sync::Condvar::new(),
        }
    }
    #[allow(dead_code)]
    fn generation(&self) -> u64 {
        *self
            .gen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn signal(&self) {
        {
            let mut g = self
                .gen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *g += 1;
        }
        self.cv.notify_all();
    }
    /// Park until the generation differs from `seen` or
    /// `timeout` elapses (`None` = park indefinitely).
    /// Returns the generation observed on waking.
    #[allow(dead_code)]
    fn wait_change(&self, seen: u64, timeout: Option<Duration>) -> u64 {
        let guard = self
            .gen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard != seen {
            return *guard;
        }
        match timeout {
            None => {
                let guard = self
                    .cv
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard
            }
            Some(d) => {
                let (guard, _) = self
                    .cv
                    .wait_timeout(guard, d)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard
            }
        }
    }
}

/// The nav store's save-failure log: the same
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

/// The favicon store's refusal/failure log: the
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

/// (`stats_now_ms` is a monotonic process clock — right for
/// durations, wrong for persisted visit times.)
use pico_core::core::now_ms as wall_now_ms;

// ---------------------------------------------------------------------------
// Embedded pages (pico:// protocol)
// ---------------------------------------------------------------------------

/// State shared with the protocol handlers (start page initial render).
#[derive(Default)]
struct SharedData {
    services: Vec<Service>,
    /// Listeners that were seen but did not qualify as dev servers:
    /// rendered as one aggregate line, never as cards.
    other_listeners: usize,
    recents: Vec<String>,
    /// The start page's Recents section starts collapsed.
    recents_hidden: bool,
    theme: String,
    /// The active palette id, mirrored for start renders.
    palette: String,
    /// The savings band's figures, mirrored for start
    /// renders (live updates ride `__picoSetStats`).
    stats: pico_core::core::stats::StatsView,
    /// The Downloads page's init JSON (the one page-data shape
    /// from the contract), mirrored for downloads renders.
    downloads_init: String,
    /// The start page's Downloads card model (the
    /// coordinator snapshot's `card`,
    /// `pico_core::core::dlcoord::DlCardView`),
    /// mirrored whenever the app pushes state, so
    /// `render_start`'s INIT JSON carries the live card.
    /// Live updates ride `__picoSetDownloadsCard` pushes
    /// from `push_state`.
    downloads_card: pico_core::core::dlcoord::DlCardView,
    /// The start page's Bookmarks section data,
    /// mirrored for start renders (live updates ride
    /// `__picoSetBookmarks`).
    nav_bookmarks: Vec<navstore::Bookmark>,
    /// The start page's Recent section data (the
    /// newest few history entries), mirrored for start
    /// renders (live updates ride `__picoSetRecentHistory`).
    nav_recent: Vec<navstore::HistoryEntry>,
    /// The History page's init JSON (`{entries}`),
    /// mirrored for history renders; `push_history_page`
    /// refreshes it whenever it rebuilds the JSON, like
    /// `downloads_init`. Carries NO theme —
    /// `render_history` bakes it in at serve time.
    history_init: String,
    /// Whether `history_init` holds a built payload yet: the full
    /// history JSON is built lazily — at startup it is an empty
    /// placeholder and the first history serve / push builds the
    /// real one.
    history_init_ready: bool,
    /// The full history entries, mirrored as plain data
    /// (a clone, no JSON) so `render_history` can build the
    /// init payload on first serve without the app.
    nav_history: Vec<navstore::HistoryEntry>,
    /// The favicon cache's positive entries (host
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
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The nav payloads arrive pre-serialized from the core
    // builders (direct serialization, no Value tree) and
    // splice into INIT as raw JSON; the other fields
    // serialize individually. Key order matches the old
    // `json!` map's sorted output.
    fn field<T: serde::Serialize>(v: &T) -> String {
        serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
    }
    let init_json = format!(
        "{{\"bookmarks\":{},\"downloads\":{},\"otherListeners\":{},\"palette\":{},\"recentHistory\":{},\"recents\":{},\"recentsHidden\":{},\"services\":{},\"stats\":{},\"theme\":{}}}",
        navstore::bookmarks_payload_json(&data.nav_bookmarks, &data.icon_uris),
        field(&data.downloads_card),
        data.other_listeners,
        field(&data.palette),
        navstore::recent_payload_json(&data.nav_recent, &data.icon_uris),
        field(&data.recents),
        data.recents_hidden,
        field(&data.services),
        field(&data.stats),
        field(&data.theme),
    );
    assets::assemble_start_html(&init_json)
}

/// The Downloads page's initial render: mirrors
/// `render_start` — the shared init JSON (already the one
/// page-data shape) is assembled into the page document.
/// The CURRENT theme/palette are merged into the
/// INIT here, at assembly time, from the shared mirror
/// (`sync_shared` keeps them current) — exactly like
/// `render_start` bakes them. This serve-time bake and
/// the live `__picoTheme` push are the ONLY two theme
/// inputs an internal page has; the stored init JSON and
/// every data push carry no theme at all. A stored init
/// that fails to parse is served raw (never a panic).
/// The History page's initial render: mirrors
/// `render_downloads` exactly — the shared init JSON is
/// assembled into the page document, with the CURRENT
/// theme/palette merged in at assembly time from the
/// shared mirror (the page's two theme inputs are this
/// bake and the live `__picoTheme` push, nothing else).
fn render_history(shared: &Shared) -> String {
    let data = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Deferred history payload: until the
    // first real build, serve from the plain-data mirror —
    // this serve IS the history surface opening, so the
    // build cost lands here, never at startup.
    let stored_init;
    let stored_ref = if data.history_init_ready {
        &data.history_init
    } else {
        stored_init = navstore::history_payload_json(&data.nav_history, &data.icon_uris, None);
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
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
/// page, the Downloads page and the History page. The documents
/// embed the user's history, bookmarks, recents and downloads,
/// so every response carries frame protection: a web page must
/// never display one inside an iframe. Main-frame navigation to
/// them from web content is denied by the navigation handler,
/// and their IPC verbs are gated on shell-tracked tab kind.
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
            .header("X-Frame-Options", "DENY")
            .header("Content-Security-Policy", "frame-ancestors 'none'")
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
    // Delegate to the core classifier. The core classifier is
    // the same one the new-window router uses; the URL here is
    // already normalized, and the core function normalizes
    // idempotently.
    pico_core::core::action::is_action_url(u)
}

fn is_web_url(u: &str) -> bool {
    web_origin(u).is_some()
}

/// Is this URL the start page? The action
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
/// moved: wry forwards WM_MOVE to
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

/// The controller Stop() for one view — WebView2's own
/// load-stop, the same call the runtime's stop button would
/// make. Best-effort like every view call.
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

/// Was this page-initiated window request a modified click?
/// Poll the Ctrl / middle-button state the same way the
/// accelerator handler polls Ctrl — WebView2's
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

/// Wry already wraps the `ICoreWebView2_19` setter. Best-effort
/// by design (the level is a hint; scripts keep running at Low)
/// and failures are swallowed: a view that stays at Normal
/// costs memory, never correctness. TrySuspend is deliberately
/// NOT used: Microsoft says to pick one system, and suspension
/// pauses scripts — a direct threat to Pico's
/// live-reload/dev-page use case.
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

// `SetIsVisible(false)` stops the controller rendering and lets WebView2
// purge caches, so the next show can present nothing for a beat; `ShowWindow`
// alone merely removes the HWND from DWM composition while the controller's
// surface stays alive. Tab visibility therefore runs on the HWND half only,
// and the controller half is touched at exactly three moments: set TRUE once
// at build (so a view composes its first frame while its HWND is still
// hidden), set FALSE by the delayed real hide for tabs that STAY hidden
// (`core::visibility::REAL_HIDE_DELAY`), and toggled once by the gate's #1077
// re-assert. The helpers below are the ONLY call sites of either half for
// content views.
// ---------------------------------------------------------------------------

/// Every WebView container HWND presents its own never-painted
/// redirection surface in the interval between `ShowWindow` and
/// the WebView compositor's first commit into it — that surface
/// is what flashed pure black. The subclass proc below paints
/// it with this colour instead, so the interval shows the theme
/// surface. Set at startup from the persisted theme and on
/// every theme change, alongside the existing window/controller
/// re-tints.
static CONTAINER_BG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Convert one theme surface colour (themes::surface_rgba)
/// to a Win32 COLORREF (0x00BBGGRR).
fn surface_colorref(palette_id: &str, mode: &str) -> u32 {
    let (r, g, b, _a) = pico_core::core::themes::surface_rgba(palette_id, mode == "dark");
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// Publish the current theme surface as the container
/// erase-background colour (see [`CONTAINER_BG`]).
fn set_container_bg(palette_id: &str, mode: &str) {
    CONTAINER_BG.store(
        surface_colorref(palette_id, mode),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// `None` when the read fails; every caller treats that as
/// "cannot do the HWND half" and falls back to wry's coupled
/// `set_visible`, which is always correct, merely flash-prone.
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

/// Falls back to wry's coupled `set_visible` when the container
/// handle cannot be read (correct, merely flash-prone).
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

/// Installed once per container at build
/// ([`install_container_paint`]); removed by the system when
/// the HWND is destroyed.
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
/// HWND. Called once per view at build (content
/// views and the chrome alike — the chrome's container has
/// the same pre-commit exposure during watchdog
/// recreation. A failed install leaves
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

/// Set the process AppUserModelID:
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

// ---------------------------------------------------------------------------
// Startup preflight: runtime presence, data-folder writability,
// migration exclusion, software-rendering fallback.
// ---------------------------------------------------------------------------

/// Set once when the first chrome WebView creation fails and the
/// retry runs with GPU acceleration disabled. A broken GPU driver
/// must not be a dead browser: software rendering is slower, but
/// it starts. Read by `browser_args` for every later WebView so
/// all views over the one user-data folder agree on options.
static SOFTWARE_RENDERING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Graphics-preference outcome from startup registration
/// (see `register_graphics_preference`), encoded for an
/// atomic: 0 registered, 1 already high performance,
/// 2 respected power saving, 3 failed, 4 not applicable.
/// Read by the diagnostics report.
static GPU_PREFERENCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(4);

fn gpu_preference_state() -> pico_core::core::gpupref::GpuPrefState {
    use pico_core::core::gpupref::GpuPrefState as G;
    match GPU_PREFERENCE.load(std::sync::atomic::Ordering::Relaxed) {
        0 => G::Registered,
        1 => G::AlreadyHighPerformance,
        2 => G::RespectedPowerSaving,
        3 => G::Failed,
        _ => G::NotApplicable,
    }
}

/// Scan the graphics-preference key for a power-saving
/// choice recorded under an OLDER `Pico.exe` path (an
/// upgrade or move landing at a new path — see
/// `core::gpupref::sibling_verdict`). Only names and
/// short string values are read; entries whose leaf is
/// not `Pico.exe` are skipped without reading their
/// data at all. Bounded: at most 512 entries, name and
/// data buffers capped — anything past a cap, or an
/// enumeration error other than the normal end, is
/// `Unknown` (it may hide the choice), never silently
/// "no sibling".
#[cfg(windows)]
fn scan_sibling_gpu_prefs(
    key: windows_sys::Win32::System::Registry::HKEY,
    current_path: &str,
) -> pico_core::core::gpupref::SiblingPref {
    use pico_core::core::gpupref::{sibling_verdict, sibling_verdict_scan};
    use windows_sys::Win32::System::Registry::{RegEnumValueW, REG_SZ};
    const ERROR_NO_MORE_ITEMS: u32 = 259;
    const ERROR_MORE_DATA: u32 = 234;
    let mut entries: Vec<(String, Option<String>)> = Vec::new();
    // SAFETY: the key is open for the whole scan; every
    // buffer is sized through its in/out length cell on
    // each call, and lengths returned by the OS are
    // clamped to the buffer before any slice.
    unsafe {
        for index in 0..512u32 {
            // First pass for this index: name, type and
            // data size only (null data buffer).
            let mut name_buf = vec![0u16; 1024];
            let (name, kind, data_len) = loop {
                let mut name_len = name_buf.len() as u32;
                let mut kind = 0u32;
                let mut data_len = 0u32;
                let code = RegEnumValueW(
                    key,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut data_len,
                );
                match code {
                    0 => {
                        let units = &name_buf[..(name_len as usize).min(name_buf.len())];
                        break (String::from_utf16_lossy(units), kind, data_len);
                    }
                    ERROR_NO_MORE_ITEMS => {
                        return sibling_verdict(current_path, &entries);
                    }
                    ERROR_MORE_DATA if name_buf.len() < 32768 => {
                        // name_len now holds the required
                        // size (chars, without the NUL).
                        let want = (name_len as usize).saturating_add(1);
                        if want <= name_buf.len() {
                            return sibling_verdict_scan(current_path, &entries, false);
                        }
                        name_buf = vec![0u16; want.min(32768)];
                    }
                    _ => return sibling_verdict_scan(current_path, &entries, false),
                }
            };
            let leaf = name.rsplit(['\\', '/']).next().unwrap_or(&name);
            if !leaf.eq_ignore_ascii_case("Pico.exe") || name.eq_ignore_ascii_case(current_path) {
                continue;
            }
            if kind != REG_SZ || data_len > 8192 {
                entries.push((name, None));
                continue;
            }
            // Second pass at the same index, data now.
            // The registry could change between passes;
            // the name is re-checked so a shifted index
            // cannot lend another entry's value.
            let mut name2 = vec![0u16; name.encode_utf16().count() + 1];
            let mut name2_len = name2.len() as u32;
            let mut kind2 = 0u32;
            let mut buf = vec![0u8; (data_len as usize).max(2)];
            let mut len = buf.len() as u32;
            let code = RegEnumValueW(
                key,
                index,
                name2.as_mut_ptr(),
                &mut name2_len,
                std::ptr::null(),
                &mut kind2,
                buf.as_mut_ptr(),
                &mut len,
            );
            let name2 = String::from_utf16_lossy(&name2[..(name2_len as usize).min(name2.len())]);
            if code != 0 || kind2 != REG_SZ || !name2.eq_ignore_ascii_case(&name) {
                entries.push((name, None));
                continue;
            }
            let units: Vec<u16> = buf[..(len as usize).min(buf.len())]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|unit| *unit != 0)
                .collect();
            entries.push((name, Some(String::from_utf16_lossy(&units))));
        }
    }
    // 512 entries without reaching the end: the choice
    // could sit past the cap — but a definite choice
    // already gathered stands (sibling_verdict_scan).
    sibling_verdict_scan(current_path, &entries, false)
}

/// Ask Windows to render Pico on the discrete
/// high-performance GPU on hybrid-graphics laptops.
///
/// Without a per-app graphics preference the OS leaves
/// browser-class apps on the integrated GPU, so GPU
/// acceleration runs — but on the weak GPU. The
/// preference lives under
/// `HKCU\Software\Microsoft\DirectX\UserGpuPreferences`,
/// one string value per exe path (`GpuPreference=2;`
/// is high performance). Pico is portable, so the
/// current exe path is registered on every launch; an
/// explicit power-saving choice for that path is the
/// user's and is kept, and one recorded for an older
/// `Pico.exe` path is carried to this path instead of
/// being undone by an upgrade's new folder (see
/// `core::gpupref::decide_read_with_sibling`).
/// Runs before any window or WebView exists; the OS
/// reads the preference at process start, so a value
/// written this launch takes full effect from the next
/// launch. Returns a log line (outcome only, never the
/// exe path).
#[cfg(windows)]
fn register_graphics_preference() -> &'static str {
    use pico_core::core::gpupref::{
        decide_read_with_sibling, existing_from_read, ExistingPref, GpuPrefAction, SiblingPref,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        REG_SZ,
    };
    let fail = |why: &'static str| {
        GPU_PREFERENCE.store(3, std::sync::atomic::Ordering::Relaxed);
        why
    };
    let Ok(exe) = std::env::current_exe() else {
        return fail("graphics preference: could not resolve the exe path; OS default GPU");
    };
    let exe_name: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let subkey: Vec<u16> = "Software\\Microsoft\\DirectX\\UserGpuPreferences"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: NUL-terminated buffers outlive the calls;
    // the key is closed on every path that opened it.
    unsafe {
        // RegCreateKeyW opens-or-creates with full
        // access to this per-user key.
        if RegCreateKeyW(HKEY_CURRENT_USER, subkey.as_ptr(), &mut key) != 0 {
            return fail("graphics preference: registry key unavailable; OS default GPU");
        }
        // Read the existing value, if any. Values are
        // short `key=value;` strings; the cap only
        // guards against a planted giant value.
        let mut buf = vec![0u8; 4096];
        let mut len = buf.len() as u32;
        let mut kind = 0u32;
        let read = RegQueryValueExW(
            key,
            exe_name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr(),
            &mut len,
        );
        // Only a positive not-found is absence. A read
        // error, a non-REG_SZ value, or an oversize value
        // (ERROR_MORE_DATA — `len` then exceeds the buffer
        // and must not be sliced) is UNKNOWN: it may hold
        // a power-saving choice, and overwriting it blind
        // would silently override the user.
        let value = if read == 0 && kind == REG_SZ {
            let units: Vec<u16> = buf[..(len as usize).min(buf.len())]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|unit| *unit != 0)
                .collect();
            Some(String::from_utf16_lossy(&units))
        } else {
            None
        };
        let existing = existing_from_read(read as i32, kind == REG_SZ, value);
        // No value at THIS path yet: check whether an
        // older Pico.exe path carries the user's
        // power-saving choice before registering high
        // performance over it.
        let sibling = if existing == ExistingPref::Absent {
            scan_sibling_gpu_prefs(key, &exe.to_string_lossy())
        } else {
            SiblingPref::None
        };
        let action = decide_read_with_sibling(&existing, sibling);
        let carried_power_saving = matches!(action, GpuPrefAction::WritePowerSaving(_));
        let outcome = match action {
            GpuPrefAction::AlreadyHighPerformance => {
                GPU_PREFERENCE.store(1, std::sync::atomic::Ordering::Relaxed);
                "graphics preference: high-performance GPU already set for this exe"
            }
            GpuPrefAction::RespectPowerSaving => {
                GPU_PREFERENCE.store(2, std::sync::atomic::Ordering::Relaxed);
                "graphics preference: power-saving choice kept (set in Windows graphics settings)"
            }
            GpuPrefAction::LeaveUnknown => {
                fail("graphics preference: existing value could not be read; left unchanged, OS default GPU")
            }
            GpuPrefAction::Write(value) | GpuPrefAction::WritePowerSaving(value) => {
                let bytes: Vec<u8> = value
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect();
                if RegSetValueExW(
                    key,
                    exe_name.as_ptr(),
                    0,
                    REG_SZ,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                ) == 0
                {
                    if carried_power_saving {
                        GPU_PREFERENCE.store(2, std::sync::atomic::Ordering::Relaxed);
                        "graphics preference: power-saving choice carried to this exe path (set for an older Pico location)"
                    } else {
                        GPU_PREFERENCE.store(0, std::sync::atomic::Ordering::Relaxed);
                        "graphics preference: high-performance GPU registered for this exe (full effect from next launch)"
                    }
                } else if carried_power_saving {
                    // The carry write failed, but the
                    // choice is still the user's: report
                    // respected (force switch withheld),
                    // never registered.
                    GPU_PREFERENCE.store(2, std::sync::atomic::Ordering::Relaxed);
                    "graphics preference: power-saving choice kept for this launch (could not record it for this exe path)"
                } else {
                    fail("graphics preference: registry write failed; OS default GPU")
                }
            }
        };
        RegCloseKey(key);
        outcome
    }
}

#[cfg(not(windows))]
fn register_graphics_preference() -> &'static str {
    "graphics preference: not applicable (non-Windows)"
}

/// The live zoom map from its persisted permille form
/// (startup seeding and merge resync share this).
fn zoom_map_from_persist(zoom: &[(String, u32)]) -> std::collections::HashMap<String, f64> {
    zoom.iter()
        .map(|(o, permille)| (o.clone(), f64::from(*permille) / 1000.0))
        .collect()
}

/// Why serving `folder` as a root deserves a heads-up,
/// when it does: the whole folder tree becomes reachable
/// under the root-token URL, so opening one file from a
/// sensitive folder silently serves its neighbours too.
/// Pure over the paths; the shell supplies home / data /
/// Windows dirs. `None` for an ordinary project folder.
fn sensitive_root_reason(
    folder: &Path,
    home: Option<&Path>,
    pico_dir: &Path,
    windows_dir: Option<&Path>,
) -> Option<&'static str> {
    fn norm(p: &Path) -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect()
    }
    fn is_prefix(prefix: &[String], path: &[String]) -> bool {
        prefix.len() <= path.len() && prefix.iter().zip(path).all(|(a, b)| a == b)
    }
    let f = norm(folder);
    if folder.parent().is_none() {
        return Some("a whole drive");
    }
    if let Some(home) = home {
        if is_prefix(&f, &norm(home)) {
            return Some("your home folder");
        }
    }
    let pico = norm(pico_dir);
    if is_prefix(&f, &pico) || is_prefix(&pico, &f) {
        return Some("Pico's own data folder");
    }
    if let Some(win) = windows_dir {
        if is_prefix(&f, &norm(win)) {
            return Some("the Windows folder");
        }
    }
    // Credential stores anywhere in the path, and the
    // AppData roots themselves (a project folder deeper
    // inside AppData is ordinary and stays silent).
    if f.iter()
        .any(|c| matches!(c.as_str(), ".ssh" | ".gnupg" | ".aws" | ".azure" | ".kube"))
    {
        return Some("a folder holding credentials");
    }
    let last = f.last().map(String::as_str).unwrap_or("");
    let parent_last = f.iter().rev().nth(1).map(String::as_str).unwrap_or("");
    if last == "appdata" || parent_last == "appdata" {
        return Some("your AppData folder");
    }
    None
}

/// May the parked spare be adopted as a real tab?
/// Adoption increments the real-tab count, so it is
/// allowed only below the cap — the same bound
/// `add_tab` enforces on creation.
fn spare_adoption_allowed(real_tabs: usize, max_tabs: usize) -> bool {
    real_tabs < max_tabs
}

/// The pinned browser arguments, plus `--disable-gpu` after a
/// software-rendering fallback. The pinned set itself never
/// changes (media law); the fallback flag is the one deliberate,
/// logged degradation.
fn browser_args() -> String {
    // An explicit power-saving choice kept at startup
    // also drops the force-high-performance switch, so
    // the choice holds in the GPU child process too —
    // and so does an UNREADABLE existing value: the
    // switch must never override a choice we could not
    // see (core::gpupref::force_high_performance).
    let force = pico_core::core::gpupref::force_high_performance(gpu_preference_state());
    pico_core::core::media::browser_args(
        force,
        SOFTWARE_RENDERING.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Is the WebView2 Runtime installed? The documented registry
/// witness: the EdgeUpdate client key for the runtime carries a
/// `pv` version value under HKLM (WOW6432Node on 64-bit Windows)
/// or HKCU for a per-user install. `None` means the check itself
/// could not run — startup proceeds and lets WebView creation
/// give the real verdict (fail open, never block on a guess).
#[cfg(windows)]
fn webview2_runtime_present() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_SZ,
    };
    const CLIENT: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    let subkeys = [
        format!("SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{CLIENT}"),
        format!("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{CLIENT}"),
    ];
    // Fail-open contract: `Some(false)` only on POSITIVE
    // absence (every witness location positively missing
    // or carrying an empty/zero version). Any check that
    // itself fails — access denied, an unreadable or
    // oversize `pv`, a non-string type — is unknown and
    // returns `None`: startup proceeds and WebView
    // creation gives the real verdict. (The old code
    // returned Some(false) on both branches, so None was
    // unreachable and a failed check blocked startup.)
    let mut saw_unknown = false;
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for sub in &subkeys {
            let wide: Vec<u16> = sub.encode_utf16().chain(std::iter::once(0)).collect();
            let mut key: HKEY = std::ptr::null_mut();
            // SAFETY: wide is NUL-terminated and outlives the
            // call; key receives the handle only on success and
            // is closed before every continue.
            let opened = unsafe { RegOpenKeyExW(root, wide.as_ptr(), 0, KEY_READ, &mut key) };
            if opened != 0 {
                // ERROR_FILE_NOT_FOUND (2) is positive
                // absence; anything else means this witness
                // could not be checked at all.
                if opened != 2 {
                    saw_unknown = true;
                }
                continue;
            }
            let value_name: Vec<u16> = "pv".encode_utf16().chain(std::iter::once(0)).collect();
            let mut buf = [0u8; 128];
            let mut len = buf.len() as u32;
            let mut kind = 0u32;
            // SAFETY: key is open; buf/len bound the write; kind
            // receives the value type.
            let queried = unsafe {
                RegQueryValueExW(
                    key,
                    value_name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    buf.as_mut_ptr(),
                    &mut len,
                )
            };
            // SAFETY: key came from a successful open above.
            unsafe { RegCloseKey(key) };
            // `pv` type/length tolerant: REG_SZ or
            // REG_EXPAND_SZ (2), with or without the NUL,
            // any length that fits — a version string is a
            // version string. An empty/all-zero value is
            // positive absence for this location; a query
            // failure (other than not-found) or a
            // non-string type is unknown.
            if queried == 0 && (kind == REG_SZ || kind == 2) {
                let units: Vec<u16> = buf[..(len as usize).min(buf.len())]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|u| *u != 0)
                    .collect();
                let version = String::from_utf16_lossy(&units);
                if pv_means_present(&version) {
                    return Some(true);
                }
            } else if queried != 2 {
                saw_unknown = true;
            }
        }
    }
    if saw_unknown {
        None
    } else {
        // Every witness positively absent/empty: the
        // runtime is not installed.
        Some(false)
    }
}

/// Does a `pv` version string witness an installed
/// runtime? Any non-empty version that is not all
/// zeros/dots (`0.0.0.0` is EdgeUpdate's not-installed
/// placeholder).
fn pv_means_present(version: &str) -> bool {
    let v = version.trim().trim_matches('\0').trim();
    !v.is_empty() && !v.chars().all(|c| c == '0' || c == '.')
}

#[cfg(not(windows))]
fn webview2_runtime_present() -> Option<bool> {
    None
}

/// A path's leaf name for log lines: identifies the folder
/// or file without printing the user's home path. A root
/// path has no leaf and says so (the downloads backend's
/// treatment, shared by every log line that names a path).
fn leaf_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || "(root)".to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// "1 bookmark" / "2 bookmarks": count + noun with the
/// singular form exactly when the count is one.
fn count_label(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

/// The bookmark-import notice: what landed, plus what was
/// skipped (duplicates, screened entries, the bookmark
/// cap) whenever anything was — an import that silently
/// drops entries reads as data loss.
fn bookmark_import_notice(added: usize, skipped: usize) -> String {
    let base = format!("Imported {}", count_label(added, "bookmark", "bookmarks"));
    if skipped == 0 {
        base
    } else {
        format!(
            "{base}, {} skipped (duplicate, screened, or over the limit)",
            count_label(skipped, "entry", "entries")
        )
    }
}

/// Probe that the data folder can actually be written. A profile
/// folder Pico cannot write means silent loss of history,
/// bookmarks, settings and downloads state — startup stops with
/// the real cause named instead.
fn probe_data_dir_writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create the folder: {e}"))?;
    let probe = dir.join(".pico-write-probe");
    std::fs::write(&probe, b"pico").map_err(|e| format!("cannot write in the folder: {e}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Migration exclusion: two Pico processes launched together must
/// not migrate the same legacy folder at once (one deleting the
/// source under the other). The migrator holds `migration.lock`
/// (pid + process start time); a second process waits while that
/// holder is alive, then proceeds — by then migration is done and
/// its own check finds nothing to do. A dead holder's lock is
/// broken, as is a lock whose pid was recycled (the recorded
/// start time no longer matches the live process wearing that
/// pid). An empty or unreadable lock that is still FRESH counts
/// as held — the holder may be between creating the file and
/// writing its pid, and deleting it then would let both migrate.
/// The wait is bounded (~30 s): migration is a folder copy, and
/// a recycled pid or a wedged holder must never hang startup
/// pre-UI for minutes; past the bound the launch proceeds
/// unlocked and the migration's own verified-copy rules keep it
/// safe.
struct MigrationLock {
    path: PathBuf,
    held: bool,
}

impl Drop for MigrationLock {
    fn drop(&mut self) {
        if self.held {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// How long a second launch waits on a live migration holder
/// before proceeding unlocked.
const MIGRATION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// An empty/unreadable lock younger than this is a holder
/// mid-write, not a crashed holder's leftover.
const MIGRATION_LOCK_FRESH_MS: u128 = 5_000;

#[derive(Debug, PartialEq, Eq)]
enum MigrationLockVerdict {
    /// A live holder (or a fresh, still-unwritten lock): wait.
    Held,
    /// A dead/recycled holder or a stale unreadable lock:
    /// delete it and claim.
    Break,
    /// This very process already holds it: proceed, and do
    /// not delete the file on drop.
    AlreadyOurs,
}

/// The lock decision, pure over the facts the caller read:
/// the file's contents, its age, our pid + start time, and
/// the recorded holder's liveness + start time.
fn migration_lock_verdict(
    content: Option<&str>,
    age_ms: u128,
    self_pid: u32,
    self_start: Option<u64>,
    holder_alive: bool,
    holder_start: Option<u64>,
) -> MigrationLockVerdict {
    let parsed = content.and_then(|c| {
        let mut parts = c.split_whitespace();
        let pid = parts.next()?.parse::<u32>().ok()?;
        let start = parts.next().and_then(|v| v.parse::<u64>().ok());
        Some((pid, start))
    });
    let Some((pid, recorded_start)) = parsed else {
        // Empty or unreadable: fresh means the holder has
        // not finished writing its pid yet.
        return if age_ms < MIGRATION_LOCK_FRESH_MS {
            MigrationLockVerdict::Held
        } else {
            MigrationLockVerdict::Break
        };
    };
    if pid == self_pid {
        // Our own lock (a second acquire in this process), or
        // a previous process whose pid was recycled to us —
        // the start time tells them apart when both are known.
        return match (recorded_start, self_start) {
            (Some(recorded), Some(ours)) if recorded != ours => MigrationLockVerdict::Break,
            _ => MigrationLockVerdict::AlreadyOurs,
        };
    }
    if !holder_alive {
        return MigrationLockVerdict::Break;
    }
    // Alive, but is it the process that wrote the lock? A
    // start-time mismatch means the pid was recycled and the
    // real holder is gone.
    if let (Some(recorded), Some(live)) = (recorded_start, holder_start) {
        if recorded != live {
            return MigrationLockVerdict::Break;
        }
    }
    MigrationLockVerdict::Held
}

fn acquire_migration_lock(dir: &Path) -> MigrationLock {
    let path = dir.join("migration.lock");
    let deadline = Instant::now() + MIGRATION_LOCK_WAIT;
    let self_pid = std::process::id();
    let self_start = process_start_time(self_pid);
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write;
                match self_start {
                    Some(start) => {
                        let _ = writeln!(f, "{self_pid} {start}");
                    }
                    None => {
                        let _ = writeln!(f, "{self_pid}");
                    }
                }
                return MigrationLock { path, held: true };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let content = std::fs::read_to_string(&path).ok();
                let age_ms = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map_or(u128::MAX, |d| d.as_millis());
                let holder_pid = content
                    .as_deref()
                    .and_then(|c| c.split_whitespace().next())
                    .and_then(|v| v.parse::<u32>().ok());
                let (holder_alive, holder_start) = match holder_pid {
                    Some(pid) if pid != self_pid => {
                        (process_is_alive(pid), process_start_time(pid))
                    }
                    _ => (false, None),
                };
                match migration_lock_verdict(
                    content.as_deref(),
                    age_ms,
                    self_pid,
                    self_start,
                    holder_alive,
                    holder_start,
                ) {
                    MigrationLockVerdict::Break => {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    MigrationLockVerdict::AlreadyOurs => {
                        return MigrationLock { path, held: false };
                    }
                    MigrationLockVerdict::Held => {}
                }
                if Instant::now() >= deadline {
                    // Beyond any honest migration; proceed
                    // unlocked rather than hang startup.
                    log::error("migration: lock holder still present after 30s; proceeding");
                    return MigrationLock { path, held: false };
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err(_) => return MigrationLock { path, held: false },
        }
    }
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is checked non-null and closed on every
    // path; GetExitCodeProcess writes one u32.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
        ok != 0 && code == 259 // STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

/// A process's creation time as a raw FILETIME: pid + start
/// time identifies one process across pid recycling. `None`
/// when the process is gone or the query fails (the lock
/// then falls back to pid-only liveness).
#[cfg(windows)]
fn process_start_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return None;
    }
    // SAFETY: the handle is checked non-null and closed on
    // every path; GetProcessTimes writes four FILETIMEs.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
    }
}

#[cfg(not(windows))]
fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

/// The origin key for per-site settings: scheme + host +
/// non-default port, lowercased. Only http/https pages have
/// one; internal and file pages return None.
///
/// Delegates to `core::addr::origin_key`, the ONE canonical
/// origin spelling: default ports drop (`:443` on https, `:80`
/// on http), the host lowercases, IPv6 brackets. The local
/// copy that used to live here kept the authority verbatim,
/// so `https://example.com:443/` and `https://example.com/`
/// produced two different keys — a per-site zoom, Shield/Lite
/// exemption or permission answer set on one spelling never
/// matched the other. Every per-site map now keys on the same
/// canonical string.
fn origin_of(url: &str) -> Option<String> {
    pico_core::core::addr::origin_key(url)
}

#[cfg(windows)]
fn open_external_protocol(url: &str) {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: both buffers are NUL-terminated and outlive the
    // call; the URL passed the exact mailto:/tel: allowlist.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        log::error(&format!(
            "external protocol handoff failed: {}",
            redact_url(url)
        ));
    } else {
        log::info(&format!("external protocol opened: {}", redact_url(url)));
    }
}

#[cfg(not(windows))]
fn open_external_protocol(_url: &str) {}

/// Resolve the persisted theme mode to the effective
/// light/dark: "system" follows the Windows app theme.
fn effective_theme(mode: &str) -> &'static str {
    match mode {
        "dark" => "dark",
        "system" if system_prefers_dark() => "dark",
        "system" => "light",
        _ => "light",
    }
}

#[cfg(windows)]
fn system_prefers_dark() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: NUL-terminated buffers outlive the calls; the
    // key is closed on every path that opened it.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return false;
        }
        let name: Vec<u16> = "AppsUseLightTheme"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut value: u32 = 1;
        let mut len = 4u32;
        let ok = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut value as *mut u32 as *mut u8,
            &mut len,
        ) == 0;
        RegCloseKey(key);
        ok && value == 0
    }
}

#[cfg(not(windows))]
fn system_prefers_dark() -> bool {
    false
}

/// Address-bar security state for the site indicator.
fn security_state(url: &str, internal: bool) -> &'static str {
    if internal || url.starts_with("pico://") {
        return "internal";
    }
    if url.starts_with("https://") {
        "secure"
    } else if url.starts_with("http://") {
        let host = pico_core::core::shield::host_of(url).unwrap_or_default();
        if host == "localhost" || host == "127.0.0.1" || host == "::1" {
            "local"
        } else {
            "insecure"
        }
    } else if url.starts_with("file://") {
        "local"
    } else {
        "internal"
    }
}

/// The zoom ladder: standard steps, dir +1/-1 moves one
/// rung, 0 resets. Off-ladder values (a stored factor from
/// an older build) snap to the nearest rung first.
fn zoom_step(current: f64, dir: i32) -> f64 {
    const LADDER: &[f64] = &[
        0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
    ];
    if dir == 0 {
        return 1.0;
    }
    let mut idx = 0usize;
    let mut best = f64::MAX;
    for (i, rung) in LADDER.iter().enumerate() {
        let d = (rung - current).abs();
        if d < best {
            best = d;
            idx = i;
        }
    }
    let next = (idx as i32 + dir.signum()).clamp(0, LADDER.len() as i32 - 1);
    LADDER[next as usize]
}

// ---------------------------------------------------------------------------
// Permissions: remembered per origin, prompt for the sensitive
// kinds, deny the rest. The memory + pending deferral live in
// thread-locals: the request handler and the user's answer both
// run on the UI thread, and COM objects never cross threads.
// ---------------------------------------------------------------------------

use pico_core::core::state::PermissionDecision;

thread_local! {
    static PERMISSION_MEMORY: std::cell::RefCell<std::collections::HashMap<(String, &'static str), bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn permission_decision(kind: i32, origin: &str) -> PermissionDecision {
    // The decision itself is pure core logic (host-tested
    // in core::state); this wrapper only supplies the
    // remembered answer for this origin + kind. A prompt
    // with no origin (a local file page asking to read
    // the clipboard) is remembered for the session only
    // and the prompt names "This page" instead.
    let remembered = pico_core::core::state::permission_label(kind).and_then(|label| {
        PERMISSION_MEMORY.with(|m| m.borrow().get(&(origin.to_string(), label)).copied())
    });
    pico_core::core::state::permission_decision(kind, origin, remembered)
}

fn remember_permission(origin: &str, label: &'static str, allow: bool) {
    PERMISSION_MEMORY.with(|m| {
        m.borrow_mut().insert((origin.to_string(), label), allow);
    });
}

/// Drop every remembered permission answer for one origin
/// (Clear site data): the site asks again next time, like
/// its cookies and storage are gone. Returns how many
/// answers were dropped.
fn forget_permissions_for_origin(origin: &str) -> usize {
    PERMISSION_MEMORY.with(|m| {
        let mut map = m.borrow_mut();
        let before = map.len();
        map.retain(|(o, _), _| o != origin);
        before - map.len()
    })
}

fn permission_memory_snapshot() -> Vec<(String, String, bool)> {
    PERMISSION_MEMORY.with(|m| {
        let mut out: Vec<(String, String, bool)> = m
            .borrow()
            .iter()
            .map(|((o, k), v)| (o.clone(), k.to_string(), *v))
            .collect();
        out.sort();
        out
    })
}

fn permission_memory_load(answers: &[(String, String, bool)]) {
    PERMISSION_MEMORY.with(|m| {
        let mut map = m.borrow_mut();
        // Replace, never merge into: after a two-process
        // state merge this reloads the merged answers, and
        // an answer the peer REMOVED must not survive in
        // the live map to be written back next save.
        map.clear();
        for (origin, kind, allow) in answers {
            if let Some(label) = pico_core::core::state::PERMISSION_LABELS
                .into_iter()
                .find(|l| l == kind)
            {
                map.insert((origin.clone(), label), *allow);
            }
        }
    });
}

#[cfg(windows)]
thread_local! {
    static PENDING_PERMISSION: std::cell::RefCell<Option<(
        u64,
        webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2PermissionRequestedEventArgs,
        webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Deferral,
    )>> = const { std::cell::RefCell::new(None) };
    static PERMISSION_TOKEN_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
fn stash_pending_permission(
    args: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2PermissionRequestedEventArgs,
    deferral: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Deferral,
) -> u64 {
    // A second prompt while one is pending: deny the older
    // (its page gets an answer) and take the newer.
    complete_pending_permission(false);
    let token = PERMISSION_TOKEN_SEQ.with(|s| {
        let next = s.get() + 1;
        s.set(next);
        next
    });
    PENDING_PERMISSION.with(|p| {
        *p.borrow_mut() = Some((token, args, deferral));
    });
    token
}

#[cfg(windows)]
fn complete_pending_permission(allow: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_STATE_ALLOW, COREWEBVIEW2_PERMISSION_STATE_DENY,
    };
    let pending = PENDING_PERMISSION.with(|p| p.borrow_mut().take());
    if let Some((_token, args, deferral)) = pending {
        // SAFETY: both objects were stashed on this thread by
        // the request handler; SetState then Complete is the
        // documented deferral sequence.
        unsafe {
            let _ = args.SetState(if allow {
                COREWEBVIEW2_PERMISSION_STATE_ALLOW
            } else {
                COREWEBVIEW2_PERMISSION_STATE_DENY
            });
            let _ = deferral.Complete();
        }
    }
}

#[cfg(not(windows))]
fn complete_pending_permission(_allow: bool) {}

/// Complete the pending deferral ONLY when `token` is the
/// one it was stashed under: a stale answer (the user
/// clicked Allow on a prompt a newer request has since
/// replaced) must never grant the newer request.
#[cfg(windows)]
fn complete_pending_permission_token(token: u64, allow: bool) -> bool {
    let matched = PENDING_PERMISSION.with(|p| {
        p.borrow()
            .as_ref()
            .is_some_and(|(pending_token, _, _)| *pending_token == token)
    });
    if matched {
        complete_pending_permission(allow);
    }
    matched
}

#[cfg(not(windows))]
fn complete_pending_permission_token(_token: u64, _allow: bool) -> bool {
    true
}

/// Answer the showing permission prompt. The answer carries
/// the prompt's token (the snapshot ships it, the chrome
/// echoes it back); an answer whose token does not match
/// the current prompt is stale — it named an older request
/// — and completes nothing.
fn answer_pending_permission(app: &mut App, allow: bool, token: Option<u64>) {
    let Some(prompt_token) = app.permission_prompt.as_ref().map(|p| p.3) else {
        return;
    };
    if token != Some(prompt_token) {
        log::info("permission answer ignored (stale prompt token)");
        return;
    }
    let Some((_tab, origin, kind, _token)) = app.permission_prompt.take() else {
        return;
    };
    if let Some(label) = pico_core::core::state::PERMISSION_LABELS
        .into_iter()
        .find(|l| *l == kind)
    {
        remember_permission(&origin, label, allow);
    }
    complete_pending_permission_token(prompt_token, allow);
    log::info(&format!(
        "permission {kind} for {}: {}",
        redact_url(&origin),
        if allow { "allowed" } else { "denied" }
    ));
    app.layout();
    app.push_state(true);
}

// ---------------------------------------------------------------------------
// Find / print / screenshot / reader / site data / exemptions.
// Windows implementations ride the raw COM seams; non-Windows
// twins keep the host build honest.
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn active_find(
    app: &App,
) -> Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Find> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_28;
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    let view = app.active_tab()?.view()?;
    // SAFETY: cast + getter on the live core.
    unsafe {
        let core28: ICoreWebView2_28 = view.webview().cast().ok()?;
        core28.Find().ok()
    }
}

#[cfg(windows)]
fn start_find_in_active(app: &mut App, query: &str) {
    use webview2_com::FindStartCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment15;
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    let Some(view) = app.active_tab().and_then(|t| t.view()) else {
        return;
    };
    let Some(find) = active_find(app) else {
        // Older runtime: page-script fallback.
        js_find(app, query, 0);
        return;
    };
    // SAFETY: environment cast + options creation on live
    // objects; the completion handler only logs.
    unsafe {
        let env15: Result<ICoreWebView2Environment15, _> = view.environment().cast();
        let Ok(env15) = env15 else {
            js_find(app, query, 0);
            return;
        };
        let Ok(options) = env15.CreateFindOptions() else {
            js_find(app, query, 0);
            return;
        };
        let wide: Vec<u16> = query.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = options.SetFindTerm(windows_core::PCWSTR(wide.as_ptr()));
        let _ = options.SetIsCaseSensitive(app.find_case);
        let _ = options.SetShouldHighlightAllMatches(true);
        let _ = options.SetSuppressDefaultFindDialog(true);
        let handler = FindStartCompletedHandler::create(Box::new(|_hr| Ok(())));
        if find.Start(&options, &handler).is_err() {
            js_find(app, query, 0);
        }
    }
}

#[cfg(not(windows))]
fn start_find_in_active(_app: &mut App, _query: &str) {}

#[cfg(windows)]
fn step_find_in_active(app: &mut App, dir: i32) {
    if let Some(find) = active_find(app) {
        // SAFETY: plain calls on the live Find object.
        unsafe {
            if dir >= 0 {
                let _ = find.FindNext();
            } else {
                let _ = find.FindPrevious();
            }
        }
    } else {
        let query = app.find_query.clone();
        js_find(app, &query, dir);
    }
}

#[cfg(not(windows))]
fn step_find_in_active(_app: &mut App, _dir: i32) {}

#[cfg(windows)]
fn stop_find_in_active(app: &App) {
    if let Some(find) = active_find(app) {
        // SAFETY: plain call on the live Find object.
        unsafe {
            let _ = find.Stop();
        }
    }
}

#[cfg(not(windows))]
fn stop_find_in_active(_app: &App) {}

/// Page-script find fallback for runtimes without the native
/// Find API: window.find with direction; the count stays
/// unknown (-1) and the bar says so honestly.
#[cfg(windows)]
fn js_find(app: &App, query: &str, dir: i32) {
    let Some(view) = app.active_tab().and_then(|t| t.view()) else {
        return;
    };
    let quoted = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_string());
    let backwards = if dir < 0 { "true" } else { "false" };
    let case = if app.find_case { "true" } else { "false" };
    let _ = view.evaluate_script(&format!(
        "window.find({quoted}, {case}, {backwards}, true, false, true, false)"
    ));
}

#[cfg(windows)]
fn print_active_view(app: &mut App) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_16, COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER,
    };
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    let Some(view) = app.active_tab().and_then(|t| t.view()) else {
        return;
    };
    // SAFETY: cast + call on the live core.
    let shown = unsafe {
        match view.webview().cast::<ICoreWebView2_16>() {
            Ok(core16) => core16
                .ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER)
                .is_ok(),
            Err(_) => false,
        }
    };
    if !shown {
        // Older runtime: the page's own print path.
        let _ = view.evaluate_script("window.print()");
    }
}

#[cfg(not(windows))]
fn print_active_view(_app: &mut App) {}

/// Screenshot the active page's viewport as PNG into the
/// Downloads folder. CapturePreview writes into a memory
/// stream; the completion handler reads it back through the
/// IStream vtable (the typed stream type is unnameable from
/// here — the neutered-response seam's pattern) and writes
/// the file, then reports through the event loop.
#[cfg(windows)]
fn screenshot_active_view(app: &mut App) {
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let Some(tab) = app.active_tab() else { return };
    let Some(view) = tab.view() else { return };
    let host = pico_core::core::shield::host_of(&tab.url).unwrap_or_else(|| "page".to_string());
    let dir = pstore::user_downloads_dir().unwrap_or_else(pstore::pico_dir);
    let proxy = app.proxy.clone();
    // SAFETY: the stream is a fresh COM object whose
    // reference we own; CapturePreview AddRefs what it keeps
    // and the completion handler owns the read-back.
    unsafe {
        let raw = windows_sys::Win32::UI::Shell::SHCreateMemStream(std::ptr::null(), 0);
        if raw.is_null() {
            log::error("screenshot: SHCreateMemStream failed");
            app.set_shell_notice("screenshot", "Screenshot failed");
            return;
        }
        let stream_owner = windows_core::IUnknown::from_raw(raw);
        let stream_ptr = stream_owner.as_raw() as usize;
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
            let name = if hr.is_ok() {
                read_stream_bytes(stream_ptr as *mut core::ffi::c_void)
                    .and_then(|bytes| write_screenshot_file(&dir, &host, &bytes))
            } else {
                // The capture failed: our stream reference
                // still has to be released, or every failed
                // screenshot leaks one COM object.
                release_stream(stream_ptr as *mut core::ffi::c_void);
                None
            };
            let _ = proxy.send_event(UserEvent::ScreenshotDone { name });
            Ok(())
        }));
        let core = view.webview();
        let hr = (windows_core::Interface::vtable(&core).CapturePreview)(
            windows_core::Interface::as_raw(&core),
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            stream_owner.as_raw(),
            windows_core::Interface::as_raw(&handler),
        );
        // Keep our reference until the completion fires: the
        // handler reads through the raw pointer, so ownership
        // transfers to a leaked-until-completion box the
        // handler drops. (CapturePreview also holds its own
        // reference; ours keeps the object alive for the
        // read-back even if it releases early.)
        if hr.is_err() {
            // A synchronous refusal means the completion
            // handler will not fire, so the reference is
            // still ours to drop — forgetting it here would
            // leak the stream on every refused capture.
            drop(stream_owner);
            log::error("screenshot: CapturePreview refused");
            app.set_shell_notice("screenshot", "Screenshot failed");
            return;
        }
        std::mem::forget(stream_owner);
    }
}

#[cfg(not(windows))]
fn screenshot_active_view(_app: &mut App) {}

/// Release one IStream reference through its vtable (the
/// screenshot seam's ownership ends here on the paths that
/// never read the stream back).
#[cfg(windows)]
fn release_stream(stream: *mut core::ffi::c_void) {
    type ReleaseFn = unsafe extern "system" fn(*mut core::ffi::c_void) -> u32;
    if stream.is_null() {
        return;
    }
    // SAFETY: stream is the live IStream from the screenshot
    // seam; slot 2 of the vtable is IUnknown::Release.
    unsafe {
        let vtbl = *(stream as *const *const usize);
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        release(stream);
    }
}

/// Read an IStream's full contents through its vtable:
/// Seek to end for the size, Seek back, Read in chunks.
/// Releases the stream afterwards (the screenshot seam's
/// ownership transfer ends here).
#[cfg(windows)]
fn read_stream_bytes(stream: *mut core::ffi::c_void) -> Option<Vec<u8>> {
    // IStream vtable after IUnknown's three slots:
    // Read, Write, Seek, SetSize, CopyTo, Commit, Revert,
    // LockRegion, UnlockRegion, Stat, Clone.
    type ReadFn = unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
        u32,
        *mut u32,
    ) -> windows_core::HRESULT;
    type SeekFn = unsafe extern "system" fn(
        *mut core::ffi::c_void,
        i64,
        u32,
        *mut u64,
    ) -> windows_core::HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut core::ffi::c_void) -> u32;
    if stream.is_null() {
        return None;
    }
    // SAFETY: stream is the live IStream from the screenshot
    // seam; vtable slots follow the documented IStream
    // layout; buffers are sized from the Seek-reported
    // length and clamped.
    unsafe {
        let vtbl = *(stream as *const *const usize);
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        let read: ReadFn = std::mem::transmute(*vtbl.add(3));
        let seek: SeekFn = std::mem::transmute(*vtbl.add(5));
        let mut size: u64 = 0;
        // STREAM_SEEK_END = 2, STREAM_SEEK_SET = 0.
        let ok = seek(stream, 0, 2, &mut size).is_ok()
            && seek(stream, 0, 0, std::ptr::null_mut()).is_ok();
        let mut out = Vec::new();
        if ok && size > 0 && size <= 64 * 1024 * 1024 {
            out.reserve(size as usize);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let mut got: u32 = 0;
                let hr = read(
                    stream,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    buf.len() as u32,
                    &mut got,
                );
                if hr.is_err() || got == 0 {
                    break;
                }
                // Never trust the reported count past the
                // buffer or the Seek-reported size: a
                // broken stream must not slice or grow
                // past either bound.
                let take = (got as usize)
                    .min(buf.len())
                    .min((size - out.len() as u64) as usize);
                out.extend_from_slice(&buf[..take]);
                if out.len() as u64 >= size {
                    break;
                }
            }
        }
        release(stream);
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

fn write_screenshot_file(dir: &Path, host: &str, bytes: &[u8]) -> Option<String> {
    let stamp = screenshot_stamp(wall_now_ms());
    let safe_host: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    for n in 0..100 {
        let name = if n == 0 {
            format!("pico-{safe_host}-{stamp}.png")
        } else {
            format!("pico-{safe_host}-{stamp}-{n}.png")
        };
        let path = dir.join(&name);
        if path.exists() {
            continue;
        }
        match std::fs::write(&path, bytes) {
            Ok(()) => return Some(name),
            Err(_) => return None,
        }
    }
    None
}

/// YYYYMMDD-HHMMSS in UTC from unix milliseconds (civil-date
/// conversion, no dependency).
fn screenshot_stamp(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Reader mode: a page-script overlay that lifts the main
/// article text into a clean column. Toggling again (or
/// Esc, or the close pill) removes it. Colors come from
/// the active palette's derived tokens (core::themes) so
/// the overlay wears Pico's own design — raised card on
/// the surface, --r-xl radius, dual shadow, accent links,
/// Segoe UI stack — in whichever palette + mode is live.
/// Inline styles only: this is injected into a web page.
fn reader_toggle_active(app: &mut App) {
    let Some(tab) = app.active_tab() else { return };
    if tab.is_start || tab.is_downloads || tab.is_history {
        app.set_shell_notice("reader", "Reader works on web pages");
        return;
    }
    let Some(view) = tab.view() else { return };
    let dark = effective_theme(&app.persist.theme) == "dark";
    let palette = pico_core::core::themes::palette_by_id(&app.persist.theme_id)
        .unwrap_or(&pico_core::core::themes::PALETTES[0]);
    let tokens = pico_core::core::themes::derive(palette, dark);
    let tok = |name: &str, fallback: &str| {
        pico_core::core::themes::token(&tokens, name)
            .unwrap_or(fallback)
            .to_string()
    };
    let bg = tok("--bg", "#14181d");
    let raised = tok("--raised", "#1d232b");
    let text = tok("--text", "#e8e6e1");
    let muted = tok("--muted", "#9aa3ad");
    let accent = tok("--accent", "#7fb069");
    let shadow_dark = tok("--shadow-dark", "rgba(0,0,0,0.5)");
    let shadow_light = tok("--shadow-light", "rgba(255,255,255,0.08)");
    let inset = tok("--inset-line", "rgba(255,255,255,0.12)");
    let script = format!(
        r#"(function() {{
  var old = document.getElementById('pico-reader');
  if (old) {{ old.remove(); return; }}
  var src = document.querySelector('article') || document.querySelector('main') || document.body;
  if (!src) return;
  var clone = src.cloneNode(true);
  clone.querySelectorAll('script,style,nav,aside,footer,header,form,iframe,video,button,input,select,textarea,svg,noscript').forEach(function(n) {{ n.remove(); }});
  var wrap = document.createElement('div');
  wrap.id = 'pico-reader';
  wrap.setAttribute('style', 'position:fixed;inset:0;z-index:2147483647;overflow:auto;background:{bg};color:{text};font-family:"Segoe UI Variable Text","Segoe UI",system-ui,sans-serif;');
  var col = document.createElement('div');
  col.setAttribute('style', 'max-width:760px;margin:40px auto 72px;padding:44px 52px 56px;background:{raised};border:1px solid {inset};border-radius:18px;box-shadow:0 18px 50px {shadow_dark},0 2px 10px {shadow_dark},inset 0 1px 0 {shadow_light};font-size:17.5px;line-height:1.7;');
  var meta = document.createElement('div');
  meta.textContent = location.hostname;
  meta.setAttribute('style', 'color:{accent};font-size:12.5px;font-weight:600;letter-spacing:0.08em;text-transform:uppercase;margin-bottom:14px;');
  var title = document.createElement('h1');
  title.textContent = document.title || '';
  title.setAttribute('style', 'font-size:31px;line-height:1.22;font-weight:650;letter-spacing:-0.01em;margin:0 0 26px;color:{text};');
  col.appendChild(meta);
  col.appendChild(title);
  var body = document.createElement('div');
  body.innerHTML = clone.innerHTML;
  body.querySelectorAll('*').forEach(function(n) {{
    n.removeAttribute('style'); n.removeAttribute('class'); n.removeAttribute('id');
    var t = n.tagName;
    if (t === 'IMG') {{ n.setAttribute('style', 'max-width:100%;height:auto;border-radius:14px;margin:14px 0;'); }}
    else if (t === 'A') {{ n.setAttribute('style', 'color:{accent};text-decoration:none;border-bottom:1px solid {inset};'); }}
    else if (t === 'H1' || t === 'H2') {{ n.setAttribute('style', 'font-size:23px;line-height:1.3;font-weight:650;margin:34px 0 12px;color:{text};'); }}
    else if (t === 'H3' || t === 'H4') {{ n.setAttribute('style', 'font-size:18.5px;line-height:1.35;font-weight:650;margin:26px 0 10px;color:{text};'); }}
    else if (t === 'P') {{ n.setAttribute('style', 'margin:0 0 16px;'); }}
    else if (t === 'BLOCKQUOTE') {{ n.setAttribute('style', 'margin:20px 0;padding:4px 0 4px 18px;border-left:3px solid {accent};color:{muted};'); }}
    else if (t === 'CODE') {{ n.setAttribute('style', 'font-family:Consolas,"Cascadia Mono",monospace;font-size:0.88em;background:{bg};border:1px solid {inset};border-radius:6px;padding:1px 5px;'); }}
    else if (t === 'PRE') {{ n.setAttribute('style', 'font-family:Consolas,"Cascadia Mono",monospace;font-size:13.5px;line-height:1.55;background:{bg};border:1px solid {inset};border-radius:14px;padding:16px 18px;overflow:auto;margin:18px 0;'); }}
    else if (t === 'TABLE') {{ n.setAttribute('style', 'border-collapse:collapse;width:100%;margin:18px 0;font-size:15px;'); }}
    else if (t === 'TH' || t === 'TD') {{ n.setAttribute('style', 'border:1px solid {inset};padding:8px 12px;text-align:left;'); }}
    else if (t === 'HR') {{ n.setAttribute('style', 'border:none;border-top:1px solid {inset};margin:30px 0;'); }}
    else if (t === 'FIGCAPTION' || t === 'SMALL') {{ n.setAttribute('style', 'color:{muted};font-size:13.5px;'); }}
    else if (t === 'LI') {{ n.setAttribute('style', 'margin:0 0 8px;'); }}
  }});
  col.appendChild(body);
  var hint = document.createElement('div');
  hint.textContent = 'Reader · Esc or Ctrl+Shift+R to close';
  hint.setAttribute('style', 'margin-top:38px;padding-top:16px;border-top:1px solid {inset};color:{muted};font-size:12.5px;');
  col.appendChild(hint);
  var close = document.createElement('button');
  close.textContent = '✕';
  close.setAttribute('aria-label', 'Close reader');
  close.setAttribute('style', 'position:fixed;top:18px;right:22px;width:36px;height:36px;border-radius:999px;border:1px solid {inset};background:{raised};color:{muted};font-size:15px;cursor:pointer;box-shadow:0 6px 18px {shadow_dark};');
  close.onclick = function() {{ wrap.remove(); }};
  wrap.appendChild(col);
  wrap.appendChild(close);
  document.documentElement.appendChild(wrap);
  wrap.scrollTop = 0;
  var onKey = function(e) {{
    if (e.key === 'Escape') {{ wrap.remove(); document.removeEventListener('keydown', onKey, true); }}
  }};
  document.addEventListener('keydown', onKey, true);
}})()"#
    );
    let _ = view.evaluate_script(&script);
}

/// Clear cookies + web storage for the active origin only.
/// The vendored SDK has no per-site browsing-data API, so
/// this deletes the origin's cookies through the cookie
/// manager (GetCookies → DeleteCookie each) and clears
/// local/session storage in the page. IndexedDB and cache
/// storage are not reachable per-site here — the notice
/// says what was cleared, honestly.
#[cfg(windows)]
fn clear_active_site_data(app: &mut App) {
    use webview2_com::GetCookiesCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile5, ICoreWebView2_13};
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    let Some(tab) = app.active_tab() else { return };
    let Some(origin) = origin_of(&tab.url) else {
        app.set_shell_notice("site", "No site data for this page");
        return;
    };
    let Some(view) = tab.view() else { return };
    let _ = view.evaluate_script(
        "try{localStorage.clear()}catch(e){} try{sessionStorage.clear()}catch(e){}",
    );
    // SAFETY: profile/cookie-manager getters on live objects
    // (the download-cookie seam's chain); the completion
    // handler deletes each listed cookie.
    let started = unsafe {
        let chain = (|| -> Result<_, String> {
            let core13 = view
                .webview()
                .cast::<ICoreWebView2_13>()
                .map_err(|e| e.to_string())?;
            let profile = core13.Profile().map_err(|e| e.to_string())?;
            let profile5 = profile
                .cast::<ICoreWebView2Profile5>()
                .map_err(|e| e.to_string())?;
            profile5.CookieManager().map_err(|e| e.to_string())
        })();
        match chain {
            Ok(manager) => {
                let manager2 = manager.clone();
                let handler =
                    GetCookiesCompletedHandler::create(Box::new(move |error_code, cookies| {
                        if error_code.is_ok() {
                            if let Some(list) = cookies {
                                // SAFETY: list + entries valid
                                // for this callback (the outer
                                // unsafe block covers this).
                                let mut count: u32 = 0;
                                if list.Count(&mut count).is_ok() {
                                    for i in 0..count {
                                        if let Ok(cookie) = list.GetValueAtIndex(i) {
                                            let _ = manager2.DeleteCookie(&cookie);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(())
                    }));
                let wide: Vec<u16> = origin.encode_utf16().chain(std::iter::once(0)).collect();
                manager
                    .GetCookies(windows_core::PCWSTR(wide.as_ptr()), &handler)
                    .is_ok()
            }
            Err(_) => false,
        }
    };
    if started {
        // Remembered permission answers for the origin go
        // too, and the removal persists through the ordinary
        // state save (which snapshots the permission memory).
        let forgotten = forget_permissions_for_origin(&origin);
        if forgotten > 0 {
            app.save_state();
        }
        log::info(&format!(
            "site cookies + storage cleared for {} ({forgotten} permission answers forgotten)",
            redact_url(&origin)
        ));
        app.set_shell_notice_success(
            "site",
            "Cookies, local/session storage and permission answers cleared; \
             IndexedDB and cache untouched",
        );
    } else {
        app.set_shell_notice("site", "Could not clear site data");
    }
}

#[cfg(not(windows))]
fn clear_active_site_data(_app: &mut App) {}

/// Per-site Shield/Lite exemption toggle for the active
/// origin. The exemption sets live on the runtimes (the
/// request handler consults them per request) and persist
/// in state.json.
#[cfg(windows)]
fn set_tab_muted(app: &App, tab_id: u64, muted: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    let Some(view) = app
        .tabs
        .iter()
        .find(|t| t.id == tab_id)
        .and_then(|t| t.view())
    else {
        return;
    };
    // SAFETY: cast + call on the live core.
    unsafe {
        if let Ok(core8) = view.webview().cast::<ICoreWebView2_8>() {
            let _ = core8.SetIsMuted(muted);
        }
    }
}

#[cfg(not(windows))]
fn set_tab_muted(_app: &App, _tab_id: u64, _muted: bool) {}

/// Mute one view directly (the graveyard's closed view
/// is no longer in the tab vec `set_tab_muted` searches).
#[cfg(windows)]
fn mute_view(view: &WebView, muted: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
    use windows_core::Interface;
    use wry::WebViewExtWindows;
    // SAFETY: cast + call on the live core.
    unsafe {
        if let Ok(core8) = view.webview().cast::<ICoreWebView2_8>() {
            let _ = core8.SetIsMuted(muted);
        }
    }
}

#[cfg(not(windows))]
fn mute_view(_view: &WebView, _muted: bool) {}

/// Silence a closing tab's view the moment it enters
/// the graveyard: mute, stop the load, and pause every
/// media element. The parked view may stay alive (and
/// even shown, as the presentation cover) until the
/// gate releases — a closed tab must not keep playing
/// audio from beyond the grave in the meantime. None
/// of this blanks the cover frame.
fn silence_view(view: &WebView) {
    mute_view(view, true);
    stop_view_load(view);
    let _ = view.evaluate_script(
        "document.querySelectorAll('video,audio').forEach(function(m){try{m.pause()}catch(_){}})",
    );
}

fn toggle_site_exemption(app: &mut App, shield: bool) {
    let Some(tab) = app.active_tab() else { return };
    let Some(origin) = origin_of(&tab.url) else {
        app.set_shell_notice("site", "Per-site toggles work on web pages");
        return;
    };
    let now_off = if shield {
        app.shield.toggle_site_exemption(&origin)
    } else {
        app.lite.toggle_site_exemption(&origin)
    };
    log::info(&format!(
        "{} {} for {}",
        if shield { "shield" } else { "lite" },
        if now_off { "off" } else { "on" },
        redact_url(&origin)
    ));
    app.save_state();
    app.push_state(true);
}

/// Set the system clipboard's Unicode text: the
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

/// Read the system clipboard's Unicode text: the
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

/// The cursor's position in window DIP: the ground truth
/// `core::ctxmenu::resolve_anchor` resolves the WebView2
/// location against. `None` on any failure (no cursor read, no
/// window position, a degenerate scale): the anchor resolution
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
        f64::from(pt.x - origin.x) / scale,
        f64::from(pt.y - origin.y) / scale,
    ))
}

#[cfg(not(windows))]
fn cursor_client_dip(_window: &Window, _scale: f64) -> Option<(f64, f64)> {
    None
}

/// The chain is the profile route — `view.webview()` →
/// `ICoreWebView2_13::Profile()` →
/// `ICoreWebView2Profile5::CookieManager()` → `GetCookies` —
/// with webview2-com's own `GetCookiesCompletedHandler` wrapper
/// (the crate ships one, so no hand-rolled `implement` is
/// needed). The handler normalizes each cookie into a core
/// `CookiePair` (domain: leading `.` stripped, lowercased;
/// cookies with an empty name skipped) and posts it back as
/// [`UserEvent::DownloadCookies`], carrying the capture `token`
/// the coordinator minted and the source `tab` (the landing
/// revalidation needs the tab's current facts). `host_only` is
/// derived from the RAW domain: WebView2 exposes no host-only
/// getter, and a domain cookie is the one whose raw domain
/// carries the leading dot (a domain cookie is sent to
/// subdomains; a host-only cookie's domain is the bare host).
/// Cookie VALUES never touch the log — this function's errors
/// name only the failed step.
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
                            // The expiry rides along (OLE DATE →
                            // unix ms in core) so an
                            // already-deleted cookie (Expires in
                            // the past is how servers delete) is
                            // never replayed by the download
                            // engine.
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
/// `core::dlcmd::parse_dl_body`. ONE transport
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
/// parser expects exactly it since the integration
/// settlement) — no field renaming happens here.
fn normalize_dl_body(raw: &str) -> String {
    // A duplicated top-level key is refused here — the empty
    // object denies cleanly at every strict parser.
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
    // The envelope identity now goes through core's strict
    // check — protocol version and boot bounds included.
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    pico_core::core::ipc::strict_envelope_id(&v)
}

/// Open the downloads FOLDER in Explorer: ShellExecuteW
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
    // directory override.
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

/// Open one completed download FILE: ShellExecuteW with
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
/// `GetAvailableCoreWebView2BrowserVersionString`.
#[cfg(windows)]
fn webview_runtime_version() -> Option<String> {
    wry::webview_version().ok().filter(|v| !v.trim().is_empty())
}

#[cfg(not(windows))]
fn webview_runtime_version() -> Option<String> {
    None
}

/// The process-wide monotonic clock for the savings ledger:
/// one epoch, millisecond resolution, shared by the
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
/// Measured on the shipped lists: the generic set
/// alone serializes to ~237 KB, so the generic-first policy
/// needs the ceiling here to also carry the top host sets.
/// Raised from 280,000 — with the flag-host JSON honestly
/// counted, the full 358-host payload measures
/// ~288 KB, and the ceiling governs a governor's approximation,
/// not a hard cap.
/// (the value lives in core::shield —
/// one definition for app, example and tests.)
const COSMETIC_SCRIPT_BUDGET: usize = pico_core::core::shield::COSMETIC_SCRIPT_BUDGET;

/// Byte ceiling for the scriptlet payload: the full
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
/// WinHTTP error code -> plain words for the log and the
/// Shield status detail. Codes are the documented
/// ERROR_WINHTTP_* values; anything unmapped keeps its
/// number so a report is still diagnosable.
#[cfg_attr(not(windows), allow(dead_code))]
fn winhttp_error_words(code: u32) -> String {
    let words = match code {
        12002 => "timed out",
        12005 => "invalid URL",
        12007 => "could not resolve host name",
        12017 => "request cancelled",
        12029 => "could not connect",
        12030 => "connection error",
        12031 => "connection reset",
        12152 => "invalid server response",
        12175 => "TLS/certificate error",
        _ => return format!("network error {code}"),
    };
    format!("{words} (winhttp error {code})")
}

/// The list-download GET with a bytes-so-far progress callback
/// (called as body chunks land), so a multi-megabyte list
/// on a ~300 kbps link shows movement instead of looking
/// stuck for minutes.
#[cfg(not(windows))]
fn winhttp_get_progress(
    _url: &str,
    _max_bytes: usize,
    _on_progress: &dyn Fn(u64),
) -> Result<Vec<u8>, String> {
    Err("list download is Windows-only".to_string())
}

#[cfg(windows)]
fn winhttp_get_progress(
    url: &str,
    max_bytes: usize,
    on_progress: &dyn Fn(u64),
) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        let (host, port, path) =
            split_https_url(&current).ok_or_else(|| format!("not an https URL: {current}"))?;
        // Stage + host + plain words: "receiving from
        // raw.githubusercontent.com: timed out (winhttp
        // error 12002)" — the exact failure, readable in
        // pico.log and the Shield tooltip. GetLastError is
        // a thread-local read with no preconditions; it is
        // called immediately after the failed WinHTTP call.
        let last_err = |stage: &str| -> String {
            let code = unsafe { GetLastError() };
            format!("{stage} {host}: {}", winhttp_error_words(code))
        };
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
            // AUTOMATIC_PROXY (WinHTTP on Windows 8.1+)
            // honors the user's Windows Settings (WinINET)
            // proxy + WPAD — the proxy a VPN/filtering app
            // actually sets. DEFAULT_PROXY reads only the
            // separate WinHTTP registry config, so a user
            // behind a system proxy got direct connections
            // that simply failed. Fall back to
            // DEFAULT_PROXY if AUTOMATIC will not open.
            let mut session = WinHttpHandle(WinHttpOpen(
                ua_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            ));
            if session.0.is_null() {
                session = WinHttpHandle(WinHttpOpen(
                    ua_w.as_ptr(),
                    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                ));
            }
            if session.0.is_null() {
                return Err(last_err("opening session for"));
            }
            // Stall-based timeouts, generous on purpose:
            // the lists are multi-megabyte and a ~300 kbps
            // or filtered connection delivers them slowly
            // but alive. WinHTTP's receive timeout is a
            // per-wait stall limit, not a total budget, so
            // 60 s only kills a transfer that has truly
            // stopped; resolve/connect get 30 s for slow
            // DNS and filtered routes. (The old 10/10/15/15
            // killed slow-but-alive downloads.)
            if WinHttpSetTimeouts(session.0, 30_000, 30_000, 30_000, 60_000) == 0 {
                return Err(last_err("setting timeouts for"));
            }
            // Setting the decompression option makes
            // WinHTTP send Accept-Encoding: gzip, deflate
            // and transparently inflate — on a slow link
            // the lists arrive at a fraction of raw size.
            // TLS is SChannel's defaults, left alone.
            let decomp: u32 = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
            if WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_DECOMPRESSION,
                &decomp as *const u32 as *const std::ffi::c_void,
                4,
            ) == 0
            {
                return Err(last_err("setting decompression for"));
            }
            let connect = WinHttpHandle(WinHttpConnect(session.0, host_w.as_ptr(), port, 0));
            if connect.0.is_null() {
                return Err(last_err("connecting to"));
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
                return Err(last_err("opening request to"));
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
                return Err(last_err("setting redirect policy for"));
            }
            if WinHttpSendRequest(request.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
                return Err(last_err("sending request to"));
            }
            if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
                return Err(last_err("waiting for response from"));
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
                return Err(last_err("reading status from"));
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
                    return Err(last_err("reading redirect from"));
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
                        return Err(last_err("receiving from"));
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
                        return Err(last_err("receiving from"));
                    }
                    if read == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..(read as usize).min(want as usize)]);
                    on_progress(body.len() as u64);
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

/// Enumerate this PC's unicast IPv4 addresses for Teleport:
/// `GetAdaptersAddresses` with the two-call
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
            u32::from(AF_INET),
            GAA_SKIP_ANYCAST_MULTICAST_DNS,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut size,
        );
        if first != ERROR_BUFFER_OVERFLOW || size == 0 {
            return out;
        }
        // The adapter set can GROW between the sizing call and
        // the fill call (a VPN connects, a dock wakes), making
        // the fill itself return ERROR_BUFFER_OVERFLOW with a
        // fresh required size in `size`. Retry the fill with
        // the updated size, at most 3 attempts. u64 backing
        // store keeps the buffer 8-byte aligned for the
        // adapter structs.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let mut head: *mut IP_ADAPTER_ADDRESSES_LH = std::ptr::null_mut();
        let mut filled = false;
        for _attempt in 0..3 {
            head = buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            let rc = GetAdaptersAddresses(
                u32::from(AF_INET),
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
                                                 // The adapter kind rides along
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
/// sibling z-order. The feather only works if the chrome
/// *composites over* the content in the 12-DIP overlap rows: the
/// content's own top rows are opaque page, so a content HWND
/// sitting above the chrome would paint straight over the gradient
/// and the blend would silently vanish. Sibling HWNDs are z-ordered
/// by creation (later = higher), the chrome is created *first*, and
/// every new tab would land on top of it — so each layout pass
/// re-asserts the chrome's place.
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

/// The modal-guard verdict, pure for tests: any modal
/// open blocks every forwarded shell chord, except F1
/// closing the help card when help is the ONLY modal
/// (the chrome guard's exact exception).
fn modal_blocks_shortcut(
    permission: bool,
    help: bool,
    update: bool,
    is_help_shortcut: bool,
) -> bool {
    if !(permission || help || update) {
        return false;
    }
    !(is_help_shortcut && help && !permission && !update)
}

enum UserEvent {
    /// Raw JSON command string from the chrome page.
    ChromeCmd(String),
    /// SPA navigation note from a content page's observer script.
    NavNote {
        tab: u64,
        note: NavNote,
    },
    /// SourceChanged: the WebView's live
    /// Source property, read by the platform handler at fire
    /// time. This is the authoritative URL signal the shell
    /// never wired — it is what makes the address bar follow
    /// pushState/replaceState navigations.
    SourceChanged {
        tab: u64,
        url: String,
    },
    /// HistoryChanged: the page's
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
    /// handler itself decides nothing: the event
    /// carries the target to the event loop, where the pure
    /// routing decision in `core::addr::route_new_window` is taken
    /// and logged.
    NewWindow {
        tab: u64,
        url: String,
        user_initiated: bool,
    },
    /// Decided centrally by `pico_core::core::action::dispatch`
    /// in `on_start_action` — the handlers that produce this
    /// event make no decisions.
    StartAction {
        tab: u64,
        source: ActionSource,
    },
    /// Decided centrally by `core::dlcmd::parse_dl_body` + the
    /// coordinator in `on_downloads_page_body` — the handler
    /// that produces this event makes no decisions.
    DownloadsAction {
        tab: u64,
        body: String,
    },
    /// A nav-command body from a CONTENT view —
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
    /// focus, or a page-link navigation named the
    /// history page (the start page's History link, a
    /// downloads link's sibling funnel): sent by the
    /// AcceleratorKeyPressed registration (the Ctrl+J
    /// choke point) or the navigation handler. The arm
    /// opens the managed history page through
    /// `App::open_history_page`.
    HistoryPageShortcut,
    /// Alt+Left / Alt+Right / Alt+Home forwarded from a
    /// content view (the chrome document handles the same
    /// chords when IT has focus).
    AltNavShortcut {
        dir: i32,
    },
    AltHomeShortcut,
    /// Ctrl+D was pressed while a CONTENT webview held
    /// focus: the accelerator registration
    /// forwards it; the arm toggles the ACTIVE tab's
    /// bookmark, exactly like the chrome's star.
    BookmarkShortcut,
    /// A content webview's navigation COMPLETED: sent by the
    /// raw NavigationCompleted registration in
    /// `attach_nav_settled` — the one place the navigation's
    /// verdict survives, since wry's page-load events discard
    /// it.
    NavigationSettled {
        tab: u64,
        nav_id: u64,
        success: bool,
        http_status: i32,
    },
    /// A content webview's navigation started loading
    /// its committed document: sent by the raw
    /// ContentLoading registration in
    /// `attach_nav_candidate`, carrying the navigation's
    /// own id and the URL read from the core's Source
    /// INSIDE that dispatch (the loading document's
    /// final URL, before any later navigation can
    /// advance Source). The arm queues the pair as a
    /// pending history candidate in the tab's
    /// `PendingVisit`; the matching
    /// [`UserEvent::NavigationSettled`] verdict decides
    /// it by id.
    NavCandidate {
        tab: u64,
        nav_id: u64,
        url: String,
    },
    /// A tab's page icon arrived: sent by the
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
    MoveTabShortcut {
        dir: i32,
    },
    DownloadBlocked {
        uri: String,
    },
    /// A content tab asked WebView2 to download: the wry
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
    /// A content webview gained focus: the user
    /// clicked (or tabbed) into the page — every chrome
    /// panel closes. Sent by the GotFocus registration in
    /// build_content_view; the arm is the panel law's
    /// outside-interaction funnel.
    ContentFocus {
        tab: u64,
    },
    /// The arm opens the downloads page through the same
    /// `App::open_downloads_page` the coordinator's
    /// OpenDownloadsPage effect uses. The navigation handler's
    /// managed-page funnel sends this same event for a
    /// page-link navigation naming the Downloads page.
    DownloadsPageShortcut,
    /// A content page raised WebView2's context-menu request:
    /// the registration handler already suppressed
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
    /// Whichever of this and
    /// [`UserEvent::DownloadCookiesTimeout`] arrives first
    /// lands the capture in the coordinator; the loser is
    /// logged and ignored there. `tab` rides along because the
    /// coordinator's landing revalidation needs the tab's
    /// CURRENT facts (alive / navigation epoch / only-tab),
    /// which only the app can supply.
    DownloadCookies {
        tab: u64,
        token: u64,
        cookies: Vec<pico_core::core::download::CookiePair>,
    },
    DownloadCookiesTimeout {
        tab: u64,
        token: u64,
    },
    /// The download manager's visible state changed:
    /// emitted by the manager on every transition and (throttled)
    /// on progress; the arm only re-pushes the snapshot — the
    /// signature gate decides whether anything is sent.
    DownloadsChanged,
    /// The layout witness's trailing flush timer: fired by
    /// the one-shot thread `layout` arms when it
    /// rate-limits a witness line, carrying the arm's
    /// sequence — a superseded arm logs nothing.
    LayoutWitnessFlush {
        seq: u64,
    },
    /// Carries the notice's sequence number — a newer notice is
    /// never retired by an older notice's timer (the
    /// coordinator checks).
    DownloadNoticeExpired {
        seq: u64,
    },
    /// A coalesced state.json save is due: the one-shot timer
    /// armed by `App::save_state` fired, so the pending write
    /// lands even if the user went idle and no further shell
    /// beat arrives. Carries the arm's sequence so a superseded
    /// timer is a no-op.
    StateSaveDue {
        seq: u64,
    },
    /// The nav store's coalesced-save idle flush, the
    /// `StateSaveDue` shape: without it a dirty nav store
    /// waited for the next shell beat (or clean exit) to
    /// land, so an idle-then-crash lost the window.
    NavSaveDue {
        seq: u64,
    },
    /// The session snapshot's coalesced-save idle flush,
    /// same shape and reason as `NavSaveDue`.
    SessionSaveDue {
        seq: u64,
    },
    DroppedPaths(Vec<PathBuf>),
    ServicesUpdated(ScanOutcome),
    /// A view's presentation proof arrived: the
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
    /// The presentation gate's timer fired: armed
    /// at `core::visibility::GATE_TIMEOUT` on every gated
    /// show, and at the floor after an early ack. Carries
    /// the gate epoch; a superseded epoch does nothing.
    /// The arm is the gate's bound — proof or timeout, the
    /// retire it releases is logged either way.
    GateTimer {
        epoch: u64,
    },
    /// The delayed real hide's timer fired: a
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
    /// Warm the spare pool: posted after startup's
    /// first reveal and after every adoption. The arm is
    /// idempotent and single-flight — a spare that exists
    /// or is already warming makes it a no-op. The spare is
    /// built on THIS turn, never inside a click's turn.
    WarmSpare,
    /// Destroy one graveyard entry on this later turn:
    /// posted by `close_tab` when the parked
    /// view was already HWND-hidden with its handover
    /// settled (a background close, or an immediate-retire
    /// close). The arm re-checks `graveyard_destroy_due`
    /// before dropping anything.
    DestroyDying {
        id: u64,
    },
    /// A WebView2 process failed: sent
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
    /// The shared environment's browser process exited:
    /// sent by the registration in
    /// `attach_browser_process_exited`. Log-only — the
    /// per-view [`UserEvent::ProcessFailed`] events drive
    /// recovery; this is the environment-level witness
    /// that the whole process group went down.
    BrowserProcessExited {
        kind: i32,
        process_id: u32,
    },
    RevealWatchdog {
        tab: u64,
        seq: u64,
    },
    /// Ctrl+Shift+T was pressed while a CONTENT webview
    /// held focus: the accelerator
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
    /// Find-in-page counts changed on a tab (native Find
    /// events): the arm mirrors them into the find bar when
    /// the tab is active and the bar is open.
    FindCounts {
        tab: u64,
        count: i64,
        active: i64,
    },
    /// A permission request arrived (camera/microphone/
    /// geolocation/notifications/clipboard): the deferral is held in
    /// the shared pending slot; the arm shows the prompt.
    PermissionRequested {
        tab: u64,
        origin: String,
        kind: String,
        token: u64,
    },
    /// HTML5 element fullscreen changed on a tab.
    ElementFullscreen {
        tab: u64,
        on: bool,
    },
    /// Screenshot capture finished: the arm shows the
    /// notice (name only, never a full path in the log).
    ScreenshotDone {
        name: Option<String>,
    },
    /// Shell chords forwarded from content focus (the chrome
    /// document handles the same chords when it has focus).
    FindShortcut,
    /// F5 / Ctrl+R from content focus. Forwarded (instead
    /// of WebView2's native reload) so the modal guard
    /// can hold it behind a permission prompt / update
    /// dialog / help card, and so a failed tab retries
    /// creation like the toolbar reload does.
    ReloadShortcut,
    ZoomShortcut {
        dir: i32,
    },
    FullscreenShortcut,
    TabSearchShortcut,
    HelpShortcut,
    PrintShortcut,
    ScreenshotShortcut,
    SwitchTabIndex {
        index: usize,
    },
    CycleTabPage {
        dir: i32,
    },
    NewWindowShortcut,
    CloseWindowShortcut,
    ReaderShortcut,
    /// Alt+Shift+D was pressed while a CONTENT webview held
    /// focus: the accelerator registration forwards it; the
    /// arm duplicates the ACTIVE tab through the same tab
    /// command the tab menu's Duplicate row runs.
    DuplicateTabShortcut,
    /// Ctrl+U was pressed while a CONTENT webview held
    /// focus: the accelerator registration forwards it;
    /// the arm opens the active page's source in a new
    /// tab, the context menu's View Page Source action.
    ViewSourceShortcut,
    OpenFileShortcut,
    BookmarksShortcut,
    /// Context-menu Search Selection: the selected text
    /// arrived from the page; the arm searches it in a new
    /// tab.
    SearchSelection {
        text: String,
    },
    /// Chrome handshake watchdog: fired ~2.5 s after a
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
    /// background thread: the engine is installed in
    /// the shared runtime and already deciding requests; this
    /// event only lets the app push the cosmetic script into
    /// pages that loaded before it existed and refresh the shell.
    ShieldReady,
    /// The acquire thread moved the shieldLists status
    /// (downloading progress, partial install, per-list
    /// failure): refresh the shell snapshot.
    ShieldListsChanged,
    /// One request was blocked: the counters already
    /// moved in the shared runtime; this only refreshes the
    /// shell's chip (signature-gated, so floods cost nothing).
    ShieldBlocked,
    /// One request was Lite-blocked: same deal — counters
    /// moved in the Lite runtime; refresh the shell's Lite chip.
    LiteBlocked,
    /// The scriptlet payload in one tab reported prune counts:
    /// a diagnostic hint from page context — the
    /// items feed capped sample log lines only, never counters.
    ShieldPrune {
        tab: u64,
        items: Vec<PruneItem>,
    },
    /// A tab's Lite gate designated its chosen video:
    /// a payload-free hint from page context. The
    /// handler validates the sender (a live, public, non-start
    /// content tab with Lite on) before the tab's chosen flag
    /// is set in the Lite runtime; the flag's only effect is
    /// as a `filterpipe` fact.
    LiteChosen {
        tab: u64,
    },
    /// A tab's Lite gate released a STALE chosen designation
    /// (the chosen element left the document). Payload-free
    /// twin of `LiteChosen`; the handler applies the same
    /// sender discipline, then clears the tab's chosen flag
    /// so its Media exemption drops.
    LiteUnchosen {
        tab: u64,
    },
    /// The scriptlet payload in one tab reported MEASURED
    /// pruned payload: exact serialized bytes of ad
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
    /// An update check finished on its background thread.
    /// `gen` is the check's generation: a superseded check
    /// (a newer one started since) is ignored.
    UpdateCheckDone {
        gen: u64,
        result: Result<pico_core::core::update::Release, String>,
    },
    /// Update download progress, already coalesced to
    /// whole percent by the download thread.
    UpdateProgress {
        gen: u64,
        progress: crate::updater::Progress,
    },
    /// An update download finished (staged, failed, or
    /// cancelled) on its background thread.
    UpdateDownloadDone {
        gen: u64,
        result: Result<crate::updater::Staged, String>,
    },
}

/// Where the update flow stands. The release behind
/// `Available` is mirrored into `App::update_release` so
/// its notes and version survive the download states,
/// whose payloads stay exactly the progress and the
/// staged file.
enum UpdateStatus {
    Idle,
    Checking,
    Available(pico_core::core::update::Release),
    Downloading { done: u64, total: u64 },
    Verifying,
    Staged(crate::updater::Staged),
    Failed(String),
    UpToDate,
}

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

struct Tab {
    id: u64,
    /// The tab's WebView. `None` when creation failed:
    /// the tab exists in the strip with its failure reason and can be
    /// retried via Reload or closed — the rest of the app lives on.
    view: Option<WebView>,
    /// Creation failure reason, when `view` is `None`.
    failed: Option<String>,
    /// This tab's process failed and recovery was spent
    /// (budget-exhausted) or a background death was recovered
    /// — a per-tab signal the snapshot carries so a dead
    /// background tab is not invisible. Cleared on the next
    /// successful load of the tab.
    proc_failed: bool,
    /// The view's controller is Closed (browser-process
    /// exit with the recovery budget spent): the view
    /// object exists but every call on it is a no-op, so
    /// a manual reload must RECREATE the view instead of
    /// reloading the dead controller. Cleared when a
    /// fresh view is built or a load succeeds.
    view_closed: bool,
    is_start: bool,
    /// True when this tab is the Downloads page:
    /// `pico://downloads`, classified live through
    /// `live_downloads_tabs` like `is_start` is through its
    /// set.
    is_downloads: bool,
    /// True when this tab is the History page:
    /// `pico://history`, classified live through
    /// `live_history_tabs` like `is_downloads` is through
    /// its set.
    is_history: bool,
    /// The tab's navigation epoch: the count of real page
    /// commits this tab has applied, bumped ONLY at the single
    /// commit point in `apply_url_event` (`HistEffect::Commit`)
    /// — never for a swallowed download finish, which returns
    /// before the reducer runs. A download capture records the
    /// epoch at capture time; the coordinator revalidates the
    /// tab's fate against it at landing — a tab whose epoch
    /// moved has committed a real page since and is the user's
    /// tab now.
    nav_epoch: u64,
    /// The tab's current URL — a MIRROR of `urlstate`'s live
    /// value. Every write goes through
    /// the reducer (`App::apply_url_event`); the snapshot and
    /// Teleport read this field, the reducer owns it.
    url: String,
    /// The URL state machine: the single
    /// source of truth for this tab's URL. Commits, SourceChanged
    /// events and observer notes all feed it, in arrival order.
    urlstate: UrlState,
    title: String,
    loading: bool,
    /// Static-server root currently shown, if any (live-reload scope).
    root_id: Option<u64>,
    /// True when this tab *holds* a reference on `root_id` (it opened
    /// the folder); false when it merely borrowed the root by
    /// navigating to a served URL.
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
    /// The Shield document-script generation this view
    /// carries at document start (0 = none). Registration is
    /// permanent and async, so this is the dedupe record:
    /// when a newer generation installs (partial lists
    /// completing), views still on an older one get the new
    /// script registered too, and its generation wrapper
    /// disarms the older payload in each future document.
    /// `doc_start_script` keeps governing the load-finish
    /// push, which stays as the belt to registration's braces.
    shield_doc_start_gen: u64,
    /// True when this view carries the Lite play gate as a
    /// document-start script — built with Lite on, or
    /// registered late when Lite was toggled on. Dedupes the
    /// permanent registration; the load-finish gate push runs
    /// regardless (it is the re-arm/heal path).
    lite_doc_start_script: bool,
    /// Whether a CommitStart has been applied for the document
    /// currently loading.
    commit_started: bool,
    /// True when this tab was opened by a PAGE (the
    /// new-window/popup adoption path), not by the user.
    /// Runtime-only: tabs are rebuilt every
    /// session, nothing persists it. Cleared the moment
    /// the tab commits a real page of its own — from then
    /// on it is a normal tab.
    adopted: bool,
    /// Candidates and verdicts pair BY NAVIGATION ID — the
    /// ContentLoading registration queues `(nav_id, url)` here
    /// and the NavigationSettled arm decides the candidate
    /// carrying ITS nav_id (see
    /// `core::navstore::PendingVisit`). Runtime-only, like the
    /// rest of the tab's navigation state.
    pending_visit: navstore::PendingVisit,
    /// Link clicks, reloads and page-initiated navigations
    /// never set it.
    typed_next: bool,
    /// Maintained in `apply_url_event` (see its chain block for
    /// the event-by-event rule): a CommitStart RESETS it to
    /// that Start's URL, a Source URL observed while loading
    /// APPENDS (consecutive duplicates deduped), and a real
    /// CommitFinish CLEARS it — the navigation settled into a
    /// page, so the record must hold nothing from it for the
    /// next navigation.
    pending_chain: Vec<String>,
    /// A real Commit CLEARS `adopted`, so a captured navigation
    /// whose own Finished landed BEFORE the capture (the
    /// WebView2Feedback-#5172 shape) has already cleared the
    /// live flag when the capture reads its facts — this
    /// snapshot is where `on_download_starting` recovers the
    /// origin the navigation actually started with. A
    /// CommitFinish clears `pending_chain` but deliberately NOT
    /// this snapshot: it still describes the navigation that
    /// just settled, which is exactly the one a just-late
    /// capture belongs to. The next navigation's start
    /// overwrites it.
    pending_adopted: bool,
    /// True while this tab's view is FRESH: built (by `add_tab`
    /// or `retry_tab_view`) but its first load has not started,
    /// so its controller has never composed a frame and showing
    /// it would flash the themed background while it catches
    /// up. The flag clears at that reveal, when the tab's load
    /// starts in the background, and when another tab is
    /// activated (the pending tab is then an ordinary
    /// background tab). A tab with no view never carries it.
    /// See `core::visibility`.
    reveal_pending: bool,
    /// True while this record is the parked SPARE:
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
    /// shown: the shell's own record of the HWND
    /// half of visibility, maintained by the show/hide
    /// primitives (the controller half is deliberately not
    /// mirrored — it stays TRUE for every live view until
    /// the delayed real hide). The graveyard's destroy
    /// verdict and the real-hide arm read it: a view whose
    /// HWND is shown is presenting (or covered by one that
    /// is) and must never be destroyed or really hidden.
    hwnd_shown: bool,
    /// Whether this tab's view has EVER proven presentation:
    /// set when a gate ack names this tab. The
    /// gate's timeout action reads it — a never-presented
    /// view earns the one-shot #1077 visibility re-assert,
    /// a proven one does not (`core::visibility::
    /// gate_timeout_action`).
    presented_once: bool,
    /// The tab's visibility sequence: bumped on
    /// every HWND show and hide of this tab's view. The
    /// delayed real hide arms with the sequence at hide
    /// time; any later show or hide supersedes the arm.
    vis_seq: u64,
    /// Pinned tabs sit at the strip's left, compact, and
    /// survive close-others; they restore with the session.
    pinned: bool,
    /// This tab's audio is muted (the tab menu's toggle,
    /// applied through the WebView2 mute control).
    muted: bool,
}

impl Tab {
    fn view(&self) -> Option<&WebView> {
        self.view.as_ref()
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

#[cfg(windows)]
type SharedEnv = Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment>;
#[cfg(not(windows))]
type SharedEnv = Option<()>;

/// The shell's pending presentation gate: the record
/// `core::visibility`'s verdicts judge. Installed by a gated
/// show, released by the target's paint ack (or the bounded
/// timeout), and cleared — never released — by any newer
/// activation plan, whose own gate (if any) replaces it.
struct PendingGateState {
    gate: visibility::PendingGate,
    shown_at: Instant,
    acked: bool,
    ack_at: Option<Instant>,
    /// The gate already spent its one #1077 re-assert
    /// (see `core::visibility::gate_timeout_action`).
    reasserted: bool,
}

/// One parked closed tab: the whole Tab record, view included,
/// moved out of the tab vec by `close_tab` instead of being
/// dropped in the close turn. The view is destroyed only when
/// `core::visibility:: graveyard_destroy_due` holds for it.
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
    /// The close graveyard: closed tabs whose
    /// views still exist, awaiting their destroy verdict.
    /// Declared AFTER `tabs` so it drops AFTER them at
    /// shutdown (fields drop in declaration order — first
    /// declared, first dropped — so the graveyard's views
    /// are destroyed after the tab views, last of all, when
    /// nothing is presenting anyway;.
    graveyard: Vec<DyingTab>,
    active: u64,
    next_tab_id: u64,
    server: FileServer,
    persist: PersistState,
    /// The state this process loaded at startup: the
    /// baseline `save_state`'s two-process merge compares
    /// against, so a field this process never changed can
    /// take the other process's newer on-disk value
    /// instead of rewinding it. Updated to the merged
    /// value after every save.
    persist_baseline: PersistState,
    shared: Shared,
    proxy: EventLoopProxy<UserEvent>,
    watchers: HashMap<u64, notify::RecommendedWatcher>,
    watch_tx: std::sync::mpsc::SyncSender<(u64, Vec<PathBuf>)>,
    dedupe: Dedupe,
    services_count: usize,
    /// Non-qualifying local listeners.
    others_count: usize,
    /// The downloads coordinator: the pure core state machine
    /// that owns downloads coordination — capture triage and
    /// tab fate, the cookie race, the notice machine, command
    /// dispatch — over the real manager through the `dlbackend`
    /// adapter. Constructed once at startup with the resolved
    /// downloads folder (inside the manager) and the persisted
    /// downloads settings.
    dl: Coordinator<crate::dlbackend::ManagerBackend>,
    /// Whether the Downloads panel is open: same overlay
    /// mechanics as Teleport's and the picker's panels, and
    /// mutually exclusive with them — opening one closes the
    /// others. App-owned UI state; the coordinator only
    /// REQUESTS opens/closes through its effects.
    downloads_panel_open: bool,
    /// The coordinator notice sequence the app last armed an
    /// expiry timer for: a notice is armed exactly
    /// once per sequence, when it is first seen open after
    /// executing effects — an older timer can never retire
    /// a newer notice because the coordinator seq-checks
    /// expiry itself.
    dl_notice_armed_seq: u64,
    /// Signature of the last Downloads-page push: (snapshot
    /// version, settings tuple) hashed — a gated-out push costs
    /// one hash, like the chrome snapshot's.
    last_dl_page_sig: u64,
    /// Signature of the last Downloads-card push to the
    /// start tabs: a hash of the serialized card
    /// JSON, so `push_state` re-sends the card only when
    /// the card itself changed — speed ticks move it at
    /// the popover's cadence, idle pushes cost one hash.
    last_dl_card_sig: u64,
    last_snap_sig: u64,
    /// Whether the current chrome generation has received the
    /// picker catalogue: the catalogue is
    /// a process constant, so it rides only the FIRST snapshot
    /// of each chrome generation; later snapshots omit the
    /// field and the chrome keeps the catalogue it has.
    themes_sent: bool,
    /// Chrome shell health: generation of the current
    /// chrome WebView (incremented on recreation), whether its
    /// `ready` handshake arrived, whether the first snapshot push was
    /// logged, and whether the single recreation has been spent.
    chrome_gen: u64,
    chrome_ready: bool,
    chrome_snapshot_logged: bool,
    chrome_recreated: bool,
    /// The dead-chrome dialog has been shown for the
    /// current chrome generation (see
    /// `ProcRecovery::EscalateChrome`); reset by a
    /// successful chrome recreation.
    chrome_failure_escalated: bool,
    /// The explicit user agent set on every content WebView:
    /// composed once at startup
    /// from the installed WebView2 runtime's version
    /// (`core::media::compose_user_agent`).
    user_agent: String,
    /// Per-tab media-probe log budgets, shared with
    /// every content WebView's response-received handler.
    probe_budget: Arc<Mutex<MediaProbeBudget>>,
    /// The Shield runtime: shared with every content
    /// WebView's request handler. The engine is installed by the
    /// background compile thread; until then (and whenever the
    /// Shield is off) requests pass untouched.
    shield: Arc<ShieldRuntime>,
    shield_wake: Arc<ShieldWake>,
    /// The savings book: exact blocked counts, calibrated
    /// byte/time credits, the response ledger and the Shield's
    /// exact pruned-payload figures, shared with every content
    /// WebView's request handler and response observer.
    stats: Arc<pico_core::core::stats::StatsBook>,
    /// Signature of the last stats view pushed to the start
    /// tabs: the band re-renders only when a figure
    /// actually moved, so block floods cost one hash.
    last_stats_sig: u64,
    /// Lite Mode runtime: shared with every content
    /// WebView's request handler, consulted strictly after the
    /// Shield's decision.
    lite: Arc<LiteRuntime>,
    /// The latest Teleport resolution for the active tab,
    /// computed on demand by the chrome's `teleport` command and
    /// cleared whenever the active tab changes. Rides the
    /// snapshot; the chrome renders the panel from it.
    teleport: Option<TeleportSnap>,
    /// Whether the Teleport panel is open: while true the
    /// chrome rect grows by the panel height (an overlay — the
    /// content rect never moves; see core::layout).
    teleport_panel_open: bool,
    /// Monotonic counter bumped at every `teleport` assignment:
    /// the snapshot signature folds this in
    /// instead of hashing/cloning the QR matrix per push.
    teleport_version: u64,
    /// Whether the theme picker panel is open: same
    /// overlay mechanics as Teleport's panel, and mutually
    /// exclusive with it — opening one closes the other.
    palette_panel_open: bool,
    /// Pico's own context menu: the one open menu's
    /// stored state, or None. An overlay like the panels —
    /// while it is open the chrome rect grows to contain the
    /// card (see chrome_phys) — and mutually exclusive with
    /// them: opening it closes every panel through the one
    /// funnel, and opening any panel clears it.
    context_menu: Option<CtxMenuState>,
    /// The tab strip's context menu: the one open
    /// tab menu's stored state, or None. An overlay like
    /// the content menu's — while it is open the chrome
    /// rect grows to contain the card (see chrome_phys) —
    /// and mutually exclusive with the panels and the
    /// content menu through the one funnel.
    tab_menu: Option<TabMenuState>,
    /// The COM reference each view holds keeps its environment
    /// alive, so a chrome recreation never strands existing
    /// content views — they keep the (still live) environment
    /// they were built on, and only NEW views adopt the
    /// replacement. The type is a WebView2 COM interface on
    /// Windows and a unit placeholder elsewhere (see
    /// `SharedEnv` below), so the field itself needs no cfg.
    shared_env: SharedEnv,
    /// The closed-tab stack: the last few closed tabs (URL +
    /// title + strip index), in-memory only, recorded by
    /// `close_tab` under the new-Pico credential screen
    /// (`core::tabcmd`), and consumed by the reopen paths
    /// (Ctrl+Shift+T, the tab menu's Reopen Closed Tab row).
    /// The shell notice — a one-line user message riding
    /// the snapshot to the chrome's existing toast pill
    /// (the downloads toast element), for refusals and
    /// confirmations that otherwise change nothing visible
    /// (tab cap, bookmark cap, an answer copied).
    /// (seq, kind, text, success): kind distinguishes the
    /// message ("tab-cap" / "bookmark-cap" / …) and
    /// `success` keeps confirmations from wearing the
    /// warning face refusals get.
    shell_notice: Option<(u64, String, String, bool)>,
    shell_notice_seq: u64,
    /// Whether a Shield engine is actually installed (lists
    /// compiled). The snapshot carries it so the chrome can
    /// say "lists missing — not protecting" instead of
    /// claiming ON. Updated by the Shield thread's
    /// ShieldReady events (sent only on an actual install —
    /// and re-sent by the retry loop when one lands).
    shield_available: bool,
    /// Shared shieldLists status cell (acquire thread
    /// writes, snapshot reads).
    shield_lists: ShieldListsCell,
    closed_tabs: tabcmd::ClosedTabStack,
    /// Stable ids for the closed-tab stack's entries,
    /// oldest first — parallel to the stack (same length,
    /// same order). Tab search's rows name an entry by id,
    /// so a click reopens the row that was clicked, never
    /// whatever sits on top of the stack by then.
    closed_tab_ids: Vec<u64>,
    next_closed_tab_id: u64,
    /// The Shield document script currently installed: a
    /// content hash + the generation counter that bumps
    /// whenever the hash changes (a partial engine's script
    /// giving way to the full set's). Views record the
    /// generation they carry (`Tab::shield_doc_start_gen`).
    shield_script_hash: u64,
    shield_script_gen: u64,
    /// The script allocation the hash above was computed
    /// from, kept alive so pointer identity is a sound
    /// cache key: the same Arc is the same bytes, so a
    /// repeat call skips re-hashing ~half a megabyte on
    /// every tab creation.
    shield_script_arc: Option<std::sync::Arc<String>>,
    /// One-shot suppression of the closed-tab record:
    /// set by `open_tab_in_new_pico`
    /// immediately before its MoveAndClose `close_tab` —
    /// a tab that MOVED to a new Pico was not "closed"
    /// and must not land in the undo stack. Consumed
    /// (read and cleared) at the top of `close_tab`.
    suppress_closed_record: bool,
    reveal_watchdog_seq: u64,
    /// The pending presentation gate: at most
    /// one is ever live — a gated show installs it, a
    /// newer activation plan clears it. While it is
    /// pending, NO view is hidden and NO graveyard view
    /// is destroyed on its account: the gate is the only
    /// road to a retire.
    pending_gate: Option<PendingGateState>,
    /// The gate epoch counter: bumped on every
    /// gated show; the correlation token the paint ack
    /// and the gate timer carry back.
    gate_epoch: u64,
    /// The spare pool's single-flight flag: a
    /// warm is in progress (its build is synchronous, so
    /// this only ever spans one event-loop turn — the
    /// flag makes the deferred WarmSpare arm idempotent
    /// even when several posts queue up).
    spare_warming: bool,
    /// Every failure counts (even LogOnly ones — the
    /// unresponsive policy strikes on them). Bounds recovery so
    /// a crash-looping page cannot spin reloads forever.
    proc_recovery: HashMap<u64, (u32, Instant)>,
    /// One-shot address-focus hint: set
    /// when a fresh tab is created via the new-tab paths (the +
    /// button, Ctrl+T, the startup tab, a chrome (re)creation
    /// landing on a start tab); the next snapshot carries it as
    /// `focus_addr` and the chrome focuses + selects the address
    /// input. Consumed by push_state so it fires exactly once.
    pending_focus_addr: bool,
    /// The live set of start-tab ids, shared with the WebView
    /// navigation handlers so their start-tab classification
    /// follows CONVERSION: when a start tab converts in place it
    /// leaves this set, and its handler stops treating it as a
    /// start tab from that moment.
    live_start_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// The live set of Downloads-page tab ids: the
    /// mirror of `live_start_tabs` for `pico://downloads`,
    /// shared with the WebView navigation / IPC handlers so
    /// their downloads classification is live, not the
    /// build-time flag.
    live_downloads_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// The bookmarks+history store: the user's
    /// navigation record, owned by `core::navstore`,
    /// loaded at startup from `nav.json` in the Pico home
    /// and saved through `save_nav` on every mutation.
    nav: NavStore,
    /// The favicon cache: one icon per web host
    /// under `<Pico home>/icons/`, owned by `core::icons`;
    /// the payload builders read its URI map and the
    /// `FaviconReceived` arm stores through it.
    icons: IconCache,
    /// The live set of History-page tab ids: the
    /// mirror of `live_downloads_tabs` for `pico://history`.
    live_history_tabs: std::sync::Arc<Mutex<std::collections::HashSet<u64>>>,
    /// Whether the address-bar suggestions dropdown is
    /// open: app-owned like the panels' state —
    /// the chrome paints the dropdown from the answer push,
    /// and while this is set the chrome rect grows by
    /// `layout::suggestions_h()` to contain it. Set when a
    /// `suggestions-query` is answered; cleared by the
    /// chrome's `suggest_close`, by navigation, and by tab
    /// switches.
    suggest_open: bool,
    last_nav_sig: u64,
    /// Signature of the last History-page push:
    /// the same packed pair as `last_nav_sig`.
    last_hist_page_sig: u64,
    /// Nav-store revision: bumped at EVERY shell mutation of
    /// the nav store. The census is small and complete — the
    /// store's only mutators are record_visit, note_title,
    /// toggle_bookmark, remove_bookmark, remove_history and
    /// clear_history; every shell call site observes the change
    /// (five branch on the returned bool; toggle_bookmark's one
    /// no-mutation path — an unrecordable URL — is unreachable
    /// from its sole caller, which refuses those first; clear
    /// runs only on a non-empty store); the shell never writes
    /// the store's fields directly and never replaces the store
    /// after startup.
    nav_rev: u64,
    /// Coalesced nav saves: `save_nav` marks the store dirty
    /// and writes at most once per [`NAV_SAVE_COALESCE_MS`];
    /// `nav_dirty` is the pending-write flag and
    /// `nav_last_save_ms` the wall time of the last completed
    /// write. Flush points (tab close, app close, the coalesce
    /// window expiring on any later shell beat) call
    /// `flush_nav_save`, so a clean exit never loses a record;
    /// a crash inside the window loses at most the last second
    /// of visits — the bounded, standard batching cost both
    /// reference browsers also pay.
    nav_dirty: bool,
    nav_last_save_ms: u64,
    /// The armed `NavSaveDue` one-shot's sequence
    /// (0 = none armed), mirroring `state_save_arm_seq`.
    nav_save_arm_seq: u64,
    /// The shared start-page mirror (`shared.nav_bookmarks`
    /// / `nav_recent`) is stale — set when
    /// `push_nav_to_start_tabs` early-outs because no live
    /// start tab exists, cleared when the mirror is rebuilt
    /// (a start tab appearing, activating, or a forced
    /// push). While set, no JSON is built for start tabs
    /// that do not exist.
    nav_mirror_dirty: bool,
    /// The downloads status signature (task ids +
    /// statuses + unseen-failed + notice) at the last
    /// executed DownloadsChanged push, and the wall time
    /// of the last progress-only push — the 1 Hz
    /// coalesce clock for progress ticks when no
    /// downloads surface is visible.
    dl_status_sig: u64,
    dl_last_progress_push_ms: u64,
    /// Layout-witness rate limiting — the wall time of the
    /// last witness line actually logged, the newest
    /// suppressed signature waiting for the trailing
    /// flush, and the flush timer's sequence (a superseded
    /// timer is a no-op, like the reveal watchdog's).
    layout_witness_last_ms: u64,
    layout_witness_pending: Option<String>,
    layout_witness_seq: u64,
    layout_witness_armed: bool,
    /// Icon-cache revision: bumped when a
    /// favicon is freshly stored, so the nav payloads
    /// (which inline icon data URIs) re-push. Packed
    /// with `nav_rev` by `nav_push_sig`.
    icon_rev: u64,
    /// Last layout signature logged: the
    /// layout witness line is written when the computed geometry
    /// changes, so pico.log can answer "what rects did the shell
    /// actually apply" without logging every pass.
    last_layout_sig: String,
    /// A same-tab navigation to a credentialed (userinfo) URL
    /// is allowed only when it matches this exactly; the
    /// expectation is consumed by the first navigation event
    /// for that tab, matched or not. Page-initiated
    /// credentialed navigations never set it, so they never
    /// match — typed credentialed URLs stay allowed as the
    /// user's own act, page-minted ones are denied. Shared
    /// (like `live_start_tabs`) because the synchronous
    /// navigation handlers — not the event loop — consume it.
    expected_nav: std::sync::Arc<Mutex<std::collections::HashMap<u64, String>>>,
    /// Credentialed-URL ADOPTION markers: `tab_id → exact URL` set by the navigation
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
    /// Find-in-page state: the bar's open flag, the current
    /// query, and the last match count the engine reported
    /// (-1 = unknown yet). The bar is a chrome overlay like
    /// the panels; closing it stops the find session.
    find_open: bool,
    find_query: String,
    find_case: bool,
    find_count: i64,
    find_active: i64,
    /// Per-origin zoom factors (origin → factor), persisted
    /// in state.json; 1.0 entries are never stored.
    zoom_by_origin: std::collections::HashMap<String, f64>,
    /// Tab search overlay (Ctrl+Shift+A) open flag.
    tab_search_open: bool,
    /// Shortcuts help overlay (F1) open flag.
    help_open: bool,
    /// Update flow state (see [`UpdateStatus`]) and the
    /// release it is about, mirrored so notes/version
    /// survive downloading and failure. `update_open` is
    /// the dialog's app-owned open flag, like help's.
    /// `update_manual` records whether the showing offer
    /// came from a manual check (the banner policy and
    /// the blocked-version rule both read it).
    /// `update_gen` supersedes stale background results;
    /// `update_cancel` stops a download; `update_installing`
    /// covers the synchronous swap on restart;
    /// `update_confirmed` makes the first chrome Ready
    /// the one that confirms health and schedules the
    /// automatic check. `update_notes` caches the parsed
    /// notes blocks for the snapshot, rebuilt only when
    /// the release changes.
    update_status: UpdateStatus,
    update_release: Option<pico_core::core::update::Release>,
    update_notes: Vec<NoteBlockSnap>,
    update_open: bool,
    update_manual: bool,
    update_gen: u64,
    update_cancel: Arc<AtomicBool>,
    update_installing: bool,
    update_confirmed: bool,
    /// Site panel (the address-bar site indicator's popover)
    /// open flag.
    site_panel_open: bool,
    /// A pending permission prompt: (tab, origin, kind
    /// label, deferral token). One at a time; a second
    /// request while one shows is denied by default.
    permission_prompt: Option<(u64, String, String, u64)>,
    /// The window is in F11 fullscreen: geometry capture is
    /// suspended so the fullscreen rect never becomes the
    /// restored window size.
    fullscreen: bool,
    /// Session snapshot save coalescing: dirty flag + last
    /// write time (the nav store's pattern).
    session_dirty: bool,
    session_last_save_ms: u64,
    /// The armed `SessionSaveDue` one-shot's sequence
    /// (0 = none armed), mirroring `state_save_arm_seq`.
    session_save_arm_seq: u64,
    /// Coalesced state.json saves: `save_state` marks the
    /// store dirty and writes at most once per
    /// [`STATE_SAVE_COALESCE_MS`]; `state_dirty` is the
    /// pending-write flag and `state_last_save_ms` the wall
    /// time of the last completed write. A full state save is
    /// a load-merge-write with an fsync and a durable replace,
    /// so calling it on every keystroke of a zoom ladder (or
    /// every recents push) was a disk round-trip per step.
    /// Flush points: the coalesce window expiring on any later
    /// shell beat, and the clean-exit paths (which force
    /// the write via `flush_state_save_forced`, so mutations
    /// that never mark dirty — geometry, permission answers,
    /// stats — still reach disk).
    state_dirty: bool,
    state_last_save_ms: u64,
    /// The sequence of the armed `StateSaveDue` one-shot timer
    /// (0 = none armed). A timer whose sequence no longer
    /// matches is a superseded arm and does nothing.
    state_save_arm_seq: u64,
    /// The last blocked popup's URL, openable from the
    /// notice click.
    blocked_popup_url: Option<String>,
    /// Window fullscreen is owned by an HTML5 element
    /// (video), not F11.
    element_fullscreen: bool,
}

/// The Teleport payload as the chrome consumes it: the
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
    /// A process failure hit this tab (see
    /// `Tab::proc_failed`); the chrome reuses the failed-tab
    /// visual language for it.
    proc_failed: bool,
    pinned: bool,
    muted: bool,
}

/// One palette as the chrome's picker consumes it: the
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
                slots: p
                    .slots
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect(),
            })
            .collect()
    })
}

/// Pico's own context menu state: the ONE open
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

/// App-owned UI state like the content menu's: it lives in
/// exactly one place, closes through the one panel funnel, and
/// its picks cross back as `core::tabcmd` bodies, never as
/// `ctx_pick` (that whitelist is the content menu's).
struct TabMenuState {
    tab: u64,
    x: f64,
    y: f64,
    items: Vec<pico_core::core::ctxmenu::CtxItem>,
}

/// The context menu as the chrome consumes it: the
/// card's window-DIP position plus the item rows — the
/// chrome draws exactly this and reports picks back by id.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CtxMenuSnap {
    x: f64,
    y: f64,
    items: Vec<CtxItemSnap>,
}

/// One context-menu row as the chrome consumes it:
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

/// The context menu card's height for a stored item vec:
/// item rows and separator rows counted separately
/// — core::layout prices them differently.
fn ctx_menu_h_for(items: &[pico_core::core::ctxmenu::CtxItem]) -> f64 {
    let rows = items.iter().filter(|i| !i.sep).count();
    let seps = items.iter().filter(|i| i.sep).count();
    layout::ctx_menu_h(rows, seps)
}

/// One shell notice as the chrome consumes it — rendered
/// into the existing downloads toast pill. `success`
/// confirmations render with a check, never the warning
/// triangle refusals get.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ShellNoticeSnap {
    seq: u64,
    kind: String,
    text: String,
    success: bool,
}

/// One parsed release-notes block as the chrome consumes
/// it: a kind label plus styled spans. The chrome builds
/// DOM nodes from these and sets text only — release text
/// never becomes markup.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NoteBlockSnap {
    kind: &'static str,
    spans: Vec<NoteSpanSnap>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NoteSpanSnap {
    text: String,
    bold: bool,
    code: bool,
}

/// The update flow as the chrome consumes it: one field
/// drives the help panel's Updates row, the dialog and
/// the notice pill. No URL or hash rides it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateSnap {
    state: &'static str,
    open: bool,
    version: String,
    current_version: &'static str,
    notes_blocks: Vec<NoteBlockSnap>,
    progress_pct: u32,
    auto_check: bool,
    dismissed: bool,
    banner: bool,
    error: String,
    /// Managed install (WinGet / Program Files): checks
    /// stay, the Install action is replaced by
    /// `managed_message` and a copy of
    /// `install_command`. Both empty for a portable
    /// copy. No path rides the snapshot.
    managed: bool,
    managed_message: String,
    install_command: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snap {
    tabs: Vec<TabSnap>,
    active: u64,
    theme: String,
    /// The stored theme preference ("light" / "dark" /
    /// "system"), beside the effective `theme`: the theme
    /// button's tooltip names the state a click actually
    /// moves to, which the effective mode alone cannot say.
    theme_pref: String,
    /// The active palette id + the picker catalogue and
    /// the picker's open state.
    palette: String,
    /// Sent only on a chrome generation's first snapshot —
    /// `None` serializes as an absent field and the chrome's
    /// renderPicker keeps the catalogue it already holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    themes: Option<&'static Vec<ThemeSnap>>,
    palette_open: bool,
    teleport_open: bool,
    address: String,
    can_back: bool,
    can_forward: bool,
    services: usize,
    /// Plus the panel's open state, which stays app-owned like
    /// the other panels'.
    downloads: pico_core::core::dlcoord::DlSnapshot,
    downloads_open: bool,
    /// Whether the ACTIVE tab's URL is bookmarked:
    /// the star's filled state, recomputed from
    /// the store on every snapshot.
    bookmarked: bool,
    /// Pico's own context menu, when one is open:
    /// the chrome draws the card from this and reports picks
    /// back as ctx_pick / ctx_close commands.
    context_menu: Option<CtxMenuSnap>,
    /// The tab strip's context menu, when one is
    /// open: the same card shape as the content menu's —
    /// the chrome draws it into its own element and
    /// reports picks back as `core::tabcmd` bodies.
    tab_context_menu: Option<CtxMenuSnap>,
    active_error: String,
    /// Shield state: on/off, requests blocked this
    /// session, and the active tab's own count.
    shield_on: bool,
    /// A Shield engine is actually installed (partial
    /// coverage included).
    shield_available: bool,
    /// Filter-list coverage: {state, have, total, detail}.
    shield_lists: ShieldListsSnap,
    /// The shell notice (see `App::shell_notice`), when one
    /// is showing.
    shell_notice: Option<ShellNoticeSnap>,
    blocked_total: u64,
    blocked_tab: u64,
    /// Lite Mode state: on/off and this session's count.
    lite_on: bool,
    lite_blocked: u64,
    /// Teleport payload when the chrome asked for one.
    teleport: Option<TeleportSnap>,
    /// Address-focus hint: true on the
    /// one snapshot that follows a fresh tab's creation — the
    /// chrome focuses the address input and selects its text.
    focus_addr: bool,
    version: &'static str,
    /// Find bar state.
    find_open: bool,
    find_case: bool,
    find_count: i64,
    find_active: i64,
    /// Active tab zoom factor (1.0 = 100%).
    zoom: f64,
    tab_search_open: bool,
    help_open: bool,
    /// Recently closed tabs for tab search (title + url).
    closed_tabs: Vec<ClosedTabSnap>,
    site_panel_open: bool,
    /// Site panel facts for the active origin.
    site: Option<SiteSnap>,
    /// Pending permission prompt (origin + kind label).
    permission: Option<PermissionSnap>,
    /// Address-bar security state: "secure" | "insecure" |
    /// "local" | "internal".
    security: &'static str,
    fullscreen: bool,
    /// Window maximized: lets the chrome name the
    /// maximize/restore control truthfully for AT
    /// instead of one static label for both states.
    maximized: bool,
    update: UpdateSnap,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ClosedTabSnap {
    /// The entry's stable id: a tab-search row click sends
    /// it back (`reopen_closed_at`) and reopens THIS entry.
    id: u64,
    title: String,
    url: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SiteSnap {
    origin: String,
    shield_off: bool,
    lite_off: bool,
    /// Honest Lite video state for the active tab, in plain
    /// words ("" = Lite off/exempt here, the static hint
    /// stands): the site panel shows whether this page's
    /// video bytes are allowed or previews are blocked.
    lite_video: &'static str,
    zoom: f64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PermissionSnap {
    origin: String,
    kind: String,
    /// The prompt's token: the chrome echoes it with its
    /// answer, and only a matching token completes the
    /// pending request.
    token: u64,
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
/// exists. The spare is always the LAST record;
/// the search is by flag, not position, so a broken
/// invariant degrades to "no spare" instead of corrupting
/// a real tab.
/// FNV-1a over the Shield document script: the identity a
/// generation is keyed on. (Not a security hash — it only
/// has to notice that a newly installed engine's script
/// differs from the one views already carry.)
fn shield_script_hash(script: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in script.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Wrap one generation of the Shield document script. A
/// view can carry several generations at document start
/// (registration is permanent; a partial engine's script
/// cannot be unregistered when the full set installs), and
/// they run in registration order — oldest first. The
/// wrapper makes the newest win: an older generation
/// arriving after a newer one has run stands down, and a
/// newer generation resets the cosmetic/scriptlet install
/// guards the older payload set, so its own (fuller) data
/// installs instead of no-oping behind them. The collapse
/// layer's guard is deliberately NOT reset — that runtime
/// is the same constant in every generation. Same
/// generation re-runs pass through: the inner guards
/// decide, which is what the Shield toggle's re-arm
/// (cosmetic flag reset by the off path) relies on.
fn wrapped_shield_script(gen: u64, script: &str) -> String {
    format!(
        "(function(){{var g=window.__picoShieldGen||0;if(g>{gen})return;         if(g<{gen}){{window.__picoShieldGen={gen};         window.__picoShieldCosmetic=0;window.__picoShieldScriptlets=0;}}\n{script}\n}})();"
    )
}

/// The generation of `script` against the stored hash:
/// a changed script bumps the generation, an identical one
/// keeps it. Free-standing so callers holding a disjoint
/// field borrow (the web-context builder, a tab) can still
/// ask.
fn shield_generation(
    stored_hash: &mut u64,
    stored_gen: &mut u64,
    stored_arc: &mut Option<std::sync::Arc<String>>,
    script: &std::sync::Arc<String>,
) -> u64 {
    if stored_arc
        .as_ref()
        .is_some_and(|held| std::sync::Arc::ptr_eq(held, script))
    {
        return *stored_gen;
    }
    let hash = shield_script_hash(script);
    if hash != *stored_hash {
        *stored_hash = hash;
        *stored_gen += 1;
    }
    *stored_arc = Some(script.clone());
    *stored_gen
}

fn parked_index(tabs: &[Tab]) -> Option<usize> {
    tabs.iter().position(|t| t.parked)
}

impl App {
    /// Show a one-line shell notice through the chrome's
    /// existing toast pill and force the push (a refusal
    /// changes nothing else in the snapshot, so an unforced
    /// push would be signature-gated away — the stale-gate
    /// mechanism itself).
    fn set_shell_notice(&mut self, kind: &str, text: &str) {
        self.set_shell_notice_toned(kind, text, false);
    }

    /// The confirmation twin: same pill, success face (a
    /// check, no warning triangle).
    fn set_shell_notice_success(&mut self, kind: &str, text: &str) {
        self.set_shell_notice_toned(kind, text, true);
    }

    fn set_shell_notice_toned(&mut self, kind: &str, text: &str, success: bool) {
        self.shell_notice_seq += 1;
        self.shell_notice = Some((
            self.shell_notice_seq,
            kind.to_string(),
            text.to_string(),
            success,
        ));
        self.push_state(true);
    }

    /// The generation of `script`, bumping the counter when
    /// its content differs from the last script seen: a
    /// partial engine's document script and the full set's
    /// are different generations, and views still carrying
    /// the older one are owed the newer registration.
    fn shield_generation(&mut self, script: &std::sync::Arc<String>) -> u64 {
        shield_generation(
            &mut self.shield_script_hash,
            &mut self.shield_script_gen,
            &mut self.shield_script_arc,
            script,
        )
    }

    /// The dismiss verb's handler; the kind-scoped variant
    /// below is for success paths. Clearing only mutates — the
    /// caller pushes (the dismiss handler forces a push;
    /// success paths already push as part of their own state
    /// change, and the notice's seq is in the snapshot
    /// signature so an unforced push still lands).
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

    /// Focus the revealed tab's view (focus follows
    /// reveal) — used by `reveal_pending_tab` when the
    /// revealed tab was the activation target.
    fn focus_tab_view(&mut self, id: u64) {
        if let Some(v) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.view()) {
            let _ = v.focus();
        }
    }

    /// Stop the ACTIVE tab's load through the
    /// controller's Stop().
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

    /// The single tiling computation: device-pixel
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

    /// Whether the coordinator's current download notice is
    /// open: the toast's open state lives in the
    /// coordinator's snapshot now — this is its one reader
    /// for the layout/geometry paths.
    fn dl_notice_open(&self) -> bool {
        self.dl.snapshot().notice.as_ref().is_some_and(|n| n.open)
    }

    /// Genuine exits keep the coordinator's hard retire and
    /// never come through here: the notice click and the
    /// `DismissNotice` dispatch (`notice_clicked` /
    /// `Coordinator::dispatch`), the downloads panel opening
    /// (`panel_opened`), the downloads page visit
    /// (`page_visited`) and expiry (`notice_expired`).
    fn retire_notice_unless_failed(&mut self) {
        let effects = self.dl.retire_notice_unless_failed();
        self.exec_dl_effects(effects);
    }

    /// Close every chrome overlay: the one funnel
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
        // The suggestions dropdown rides the same
        // funnel: focus leaving the chrome retires it.
        if self.suggest_open {
            self.suggest_open = false;
            changed = true;
        }
        // Pico's own context menu rides the same
        // funnel: a click into the page or a window focus
        // loss dismisses it with the panels.
        if self.context_menu.take().is_some() {
            changed = true;
        }
        // The tab strip's menu rides it too.
        if self.tab_menu.take().is_some() {
            changed = true;
        }
        if self.tab_search_open {
            self.tab_search_open = false;
            changed = true;
        }
        if self.help_open {
            self.help_open = false;
            changed = true;
        }
        // The update dialog rides the funnel like help,
        // except while a download is running: closing it
        // then would strand the progress and the Cancel
        // with no way back, so a busy dialog stays.
        if self.update_open && !self.update_busy() {
            self.update_open = false;
            changed = true;
        }
        if self.site_panel_open {
            self.site_panel_open = false;
            changed = true;
        }
        // The find bar and permission prompt do NOT ride
        // the funnel: find survives page clicks (the user
        // steps matches while reading), and a permission
        // prompt must be answered, not clicked away.
        let notice_open = self.dl_notice_open();
        if changed {
            self.layout();
        }
        self.retire_notice_unless_failed();
        if changed || notice_open {
            self.push_state(false);
        }
    }

    // -----------------------------------------------------------------
    // Shell verbs: find, zoom, fullscreen, print, screenshot,
    // reader, permissions, site data, address answers.
    // -----------------------------------------------------------------

    fn open_find(&mut self) {
        self.close_all_panels();
        self.find_open = true;
        // Reopening with a retained query re-runs it: the
        // bar must never show a query whose search was
        // stopped when the bar last closed (or whose counts
        // belong to another tab or page).
        if !self.find_query.is_empty() {
            self.find_count = -1;
            self.find_active = -1;
            let query = self.find_query.clone();
            start_find_in_active(self, &query);
        }
        self.layout();
        self.push_state(true);
        let _ = self.chrome.focus();
    }

    /// Reset the find counts and, when the bar is open with
    /// a retained query, re-run it against the now-active
    /// page: counts from another tab or document must never
    /// sit beside the query as if they were current.
    fn refresh_find_for_active(&mut self) {
        self.find_count = -1;
        self.find_active = -1;
        if self.find_open && !self.find_query.is_empty() {
            let query = self.find_query.clone();
            start_find_in_active(self, &query);
        }
    }

    fn close_find(&mut self) {
        if self.find_open {
            self.find_open = false;
            self.find_count = -1;
            self.find_active = -1;
            stop_find_in_active(self);
            self.layout();
            self.push_state(true);
            self.focus_active_view();
        }
    }

    /// Flip match-case and re-run the retained query: the
    /// option only takes effect on a fresh Start, and the
    /// old counts belong to the old matching rule.
    fn toggle_find_case(&mut self) {
        self.find_case = !self.find_case;
        self.find_count = -1;
        self.find_active = -1;
        if self.find_open && !self.find_query.is_empty() {
            let query = self.find_query.clone();
            start_find_in_active(self, &query);
        }
        self.push_state(true);
    }

    fn run_find(&mut self, text: &str) {
        let query: String = text.chars().take(512).collect();
        if query != self.find_query {
            // A new query starts with no counts: the old
            // query's matches are not this query's.
            self.find_count = -1;
            self.find_active = -1;
        }
        self.find_query = query;
        if self.find_query.is_empty() {
            self.find_count = -1;
            self.find_active = -1;
            stop_find_in_active(self);
            self.push_state(true);
            return;
        }
        start_find_in_active(self, &self.find_query.clone());
        self.push_state(true);
    }

    fn step_find(&mut self, dir: i32) {
        if self.find_query.is_empty() {
            return;
        }
        step_find_in_active(self, dir);
    }

    fn zoom_active(&mut self, dir: i32) {
        let Some(tab) = self.active_tab() else { return };
        // Zoom is recorded per origin; a page with no origin
        // (internal, file) has nowhere to record it, and
        // zooming the view anyway left it zoomed forever
        // while the indicator read 100%. Refuse, visibly.
        let Some(origin) = origin_of(&tab.url) else {
            self.set_shell_notice("zoom", "Zoom works on web pages");
            return;
        };
        let current = self.zoom_by_origin.get(&origin).copied().unwrap_or(1.0);
        let next = zoom_step(current, dir);
        if (next - 1.0).abs() < f64::EPSILON {
            self.zoom_by_origin.remove(&origin);
        } else {
            self.zoom_by_origin.insert(origin, next);
        }
        self.persist_zoom();
        if let Some(view) = self.active_tab().and_then(|t| t.view()) {
            let _ = view.zoom(next);
        }
        self.push_state(true);
    }

    /// The active tab's effective zoom (for the indicator).
    fn active_zoom(&self) -> f64 {
        self.active_tab()
            .and_then(|t| origin_of(&t.url))
            .and_then(|o| self.zoom_by_origin.get(&o).copied())
            .unwrap_or(1.0)
    }

    /// Apply the stored zoom for a tab's current origin.
    /// Called on activation and after commits, so a tab
    /// navigating to a zoomed origin lands zoomed.
    fn apply_zoom_for_tab(&self, tab_id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let factor = origin_of(&tab.url)
            .and_then(|o| self.zoom_by_origin.get(&o).copied())
            .unwrap_or(1.0);
        if let Some(view) = tab.view() {
            let _ = view.zoom(factor);
        }
    }

    fn persist_zoom(&mut self) {
        self.save_state();
    }

    fn toggle_fullscreen(&mut self) {
        use tao::window::Fullscreen;
        if self.fullscreen {
            self.window.set_fullscreen(None);
            self.fullscreen = false;
        } else {
            // Capture the windowed geometry first; while
            // fullscreen, capture_geometry is suspended so
            // the fullscreen rect never becomes the restore
            // size.
            self.capture_geometry();
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(None)));
            self.fullscreen = true;
        }
        self.layout();
        self.push_state(true);
    }

    fn print_active(&mut self) {
        print_active_view(self);
    }

    fn screenshot_active(&mut self) {
        screenshot_active_view(self);
    }

    fn toggle_site_shield(&mut self) {
        toggle_site_exemption(self, true);
    }

    fn toggle_site_lite(&mut self) {
        toggle_site_exemption(self, false);
    }

    fn toggle_reader(&mut self) {
        reader_toggle_active(self);
    }

    fn answer_permission(&mut self, allow: bool, token: Option<u64>) {
        answer_pending_permission(self, allow, token);
    }

    /// View Page Source for the active tab (Ctrl+U in both
    /// focus worlds, the context menu's row): the source
    /// opens in a new tab, web pages only.
    fn view_source_active(&mut self) {
        let Some(tab) = self.active_tab() else { return };
        let url = tab.url.clone();
        if is_web_url(&url) {
            self.open_new_tab(Some(&format!("view-source:{url}")));
        } else {
            self.set_shell_notice("source", "View source works on web pages");
        }
    }

    /// The one clean-exit flush every exit arm runs (the
    /// window close button, Ctrl+Shift+W, the OS close
    /// request): pause downloads and persist their progress,
    /// capture geometry, record visits still pending their
    /// verdict, then write session, state and nav — nothing
    /// a clean exit can lose, in one place so the arms
    /// cannot drift apart again.
    fn exit_flush(&mut self) {
        self.dl.backend().0.pause_all_and_persist();
        self.exit_flush_rest();
        // A clean exit proves this copy runs: an unconfirmed
        // update's attempt count resets, so quick open/close
        // cycles before first Ready never roll back a healthy
        // update. Pending state and the rollback copy stay.
        crate::updater::note_clean_exit();
    }

    /// `exit_flush` minus the download shutdown: session,
    /// state, nav, geometry, pending visits. The update
    /// restart runs this BEFORE the install swap, so a
    /// failed install leaves downloads running untouched
    /// (there is no revive API — `pause_all_and_persist`
    /// sets `shutting_down`, releases every claim, and
    /// parks every task; only a process restart undoes
    /// it). The download pause itself runs after a
    /// successful swap, immediately before relaunch.
    fn exit_flush_rest(&mut self) {
        self.capture_geometry();
        for idx in 0..self.tabs.len() {
            for rec in self.tabs[idx].pending_visit.flush_all() {
                self.record_visit_and_title(idx, &rec.url, rec.typed, None);
            }
        }
        self.save_session_now();
        self.flush_state_save_forced();
        self.flush_nav_save();
    }

    fn clear_site_data(&mut self) {
        clear_active_site_data(self);
    }

    fn copy_answer(&mut self, query: &str) {
        // Recompute from the query: the chrome names the
        // question, never the clipboard text.
        if let Some(answer) = pico_core::core::answer::local_answer(query) {
            match clipboard_set_text(&answer.text) {
                Ok(()) => self.set_shell_notice_success("answer", "Answer copied"),
                Err(why) => {
                    log::error(&format!("answer copy failed: {why}"));
                    self.set_shell_notice("answer", "Could not copy the answer");
                }
            }
        }
    }

    /// Copy the support report: assembled here from live
    /// state (the chrome named no payload), counts only
    /// for the stores, the log's redacted tail as the
    /// only free text. The user pastes it where they
    /// choose; Pico sends nothing.
    fn copy_diagnostics(&mut self) {
        let lists = self
            .shield_lists
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let inner = self.window.inner_size();
        let stats = self.stats.view();
        let report =
            pico_core::core::diagnostics::render(&pico_core::core::diagnostics::Diagnostics {
                version: pico_core::core::DISPLAY_VERSION.to_string(),
                webview_runtime: webview_runtime_version(),
                arch: std::env::consts::ARCH.to_string(),
                window_width: inner.width,
                window_height: inner.height,
                display_scale_percent: (self.window.scale_factor() * 100.0).round() as u32,
                theme_mode: self.persist.theme.clone(),
                palette: self.persist.theme_id.clone(),
                shield_on: self.shield.on.load(std::sync::atomic::Ordering::Relaxed),
                shield_available: self.shield_available,
                shield_lists_state: lists.state,
                shield_lists_have: lists.have,
                shield_lists_total: lists.total,
                lite_on: self.lite.on.load(std::sync::atomic::Ordering::Relaxed),
                software_rendering: SOFTWARE_RENDERING.load(std::sync::atomic::Ordering::Relaxed),
                gpu_preference: gpu_preference_state(),
                shield_blocked_session: stats.shield.session_blocked,
                lite_blocked_session: stats.lite.session_blocked,
                tabs: self.tabs.iter().filter(|t| !t.parked).count(),
                pinned_tabs: self.tabs.iter().filter(|t| !t.parked && t.pinned).count(),
                bookmarks: self.nav.bookmarks.len(),
                history_entries: self.nav.history.len(),
                downloads_active: self.dl.snapshot().active_count,
                update_auto_check: self.persist.update_auto_check,
                update_state: if self.update_installing {
                    "installing".to_string()
                } else {
                    match self.update_status {
                        UpdateStatus::Idle | UpdateStatus::UpToDate => "idle",
                        UpdateStatus::Checking => "checking",
                        UpdateStatus::Available(_) => "available",
                        UpdateStatus::Downloading { .. } | UpdateStatus::Verifying => "downloading",
                        UpdateStatus::Staged(_) => "ready",
                        UpdateStatus::Failed(_) => "failed",
                    }
                    .to_string()
                },
                update_pending_attempts: crate::updater::pending_attempts(),
                install_kind: crate::updater::install_kind(),
                log_text: std::fs::read_to_string(log::log_path()).unwrap_or_default(),
            });
        match clipboard_set_text(&report) {
            Ok(()) => self.set_shell_notice_success(
                "diagnostics",
                "Diagnostics copied — paste it to @AskKawaBot",
            ),
            Err(why) => {
                log::error(&format!("diagnostics copy failed: {why}"));
                self.set_shell_notice("diagnostics", "Could not copy diagnostics");
            }
        }
    }

    // -----------------------------------------------------------------
    // Updates: check, download, stage, restart. The pure
    // decisions live in core::update, the network and file
    // work in crate::updater; this is the wiring and the
    // one state machine the chrome renders.
    // -----------------------------------------------------------------

    /// A modal surface owns the keyboard: the permission
    /// prompt (a decision), the help card and the update
    /// dialog (both aria-modal in the chrome). Mirrors
    /// the chrome document's modal guard for the chords
    /// the CONTENT accelerator forwards — without it,
    /// clicking the page then pressing Ctrl+W closed the
    /// tab behind the prompt. Text-editing chords are
    /// never forwarded by the accelerator, so they stay
    /// the page's/input's untouched.
    fn shortcut_blocked_by_modal(&self, event: &UserEvent) -> bool {
        modal_blocks_shortcut(
            self.permission_prompt.is_some(),
            self.help_open,
            self.update_open,
            matches!(event, UserEvent::HelpShortcut),
        )
    }

    /// A download, its verification, or the restart swap
    /// is running: the dialog stays, quit waits.
    fn update_busy(&self) -> bool {
        self.update_installing
            || matches!(
                self.update_status,
                UpdateStatus::Downloading { .. } | UpdateStatus::Verifying
            )
    }

    /// Quit gate: while an update is downloading or
    /// installing, a quit gets a plain notice instead of
    /// an exit. A merely staged update does not block.
    fn update_blocks_quit(&mut self) -> bool {
        if !self.update_busy() {
            return false;
        }
        self.set_shell_notice(
            "update",
            "An update is in progress — wait for it to finish, or cancel it first",
        );
        true
    }

    fn update_version(&self) -> String {
        if let UpdateStatus::Staged(staged) = &self.update_status {
            return staged.version.clone();
        }
        if let UpdateStatus::Available(release) = &self.update_status {
            return release.version.clone();
        }
        self.update_release
            .as_ref()
            .map(|r| r.version.clone())
            .unwrap_or_default()
    }

    /// Whether the notice pill shows: an available or
    /// staged update the banner policy still allows,
    /// with the dialog closed. Dismissing a version
    /// silences its pill only, never the dialog: a manual
    /// check or the F1 panel can still show it.
    fn update_banner_visible_now(&self) -> bool {
        if self.update_open
            || !matches!(
                self.update_status,
                UpdateStatus::Available(_) | UpdateStatus::Staged(_)
            )
        {
            return false;
        }
        let version = self.update_version();
        pico_core::core::update::update_banner_visible(
            (!version.is_empty()).then_some(version.as_str()),
            &self.persist.update_dismissed_version,
            self.persist.update_auto_check,
            self.update_manual,
        )
    }

    /// Adopt (or clear) the release the flow is about,
    /// rebuilding the cached notes blocks for the
    /// snapshot. Notes are capped here so a long
    /// changelog cannot bloat every snapshot push.
    fn set_update_release(&mut self, release: Option<pico_core::core::update::Release>) {
        self.update_notes = match &release {
            Some(release) => {
                use pico_core::core::update::NoteBlock;
                let mut blocks = Vec::new();
                let mut chars = 0usize;
                for block in pico_core::core::update::parse_notes(&release.notes) {
                    if blocks.len() >= 160 || chars >= 8000 {
                        break;
                    }
                    let (kind, spans) = match block {
                        NoteBlock::Heading(text) => (
                            "heading",
                            vec![pico_core::core::update::NoteSpan {
                                text,
                                bold: false,
                                code: false,
                            }],
                        ),
                        NoteBlock::Section(text) => (
                            "section",
                            vec![pico_core::core::update::NoteSpan {
                                text,
                                bold: false,
                                code: false,
                            }],
                        ),
                        NoteBlock::Bullet(spans) => ("bullet", spans),
                        NoteBlock::Para(spans) => ("para", spans),
                    };
                    let mut snap_spans = Vec::new();
                    for span in spans {
                        if chars >= 8000 {
                            break;
                        }
                        let text: String = span.text.chars().take(8000 - chars).collect();
                        chars += text.chars().count();
                        snap_spans.push(NoteSpanSnap {
                            text,
                            bold: span.bold,
                            code: span.code,
                        });
                    }
                    blocks.push(NoteBlockSnap {
                        kind,
                        spans: snap_spans,
                    });
                }
                blocks
            }
            None => Vec::new(),
        };
        self.update_release = release;
    }

    fn update_snap(&self) -> UpdateSnap {
        let (state, progress_pct, error) = match &self.update_status {
            UpdateStatus::Idle => ("idle", 0, String::new()),
            UpdateStatus::Checking => ("checking", 0, String::new()),
            UpdateStatus::Available(_) => ("available", 0, String::new()),
            UpdateStatus::Downloading { done, total } => {
                let pct = if *total > 0 {
                    u32::try_from((done.saturating_mul(100) / total).min(100)).unwrap_or(100)
                } else {
                    0
                };
                ("downloading", pct, String::new())
            }
            UpdateStatus::Verifying => ("verifying", 100, String::new()),
            UpdateStatus::Staged(_) => ("staged", 100, String::new()),
            UpdateStatus::Failed(why) => ("failed", 0, why.clone()),
            UpdateStatus::UpToDate => ("up_to_date", 0, String::new()),
        };
        let version = self.update_version();
        let kind = crate::updater::install_kind();
        UpdateSnap {
            state,
            open: self.update_open,
            dismissed: !version.is_empty()
                && pico_core::core::update::versions_equal(
                    &version,
                    &self.persist.update_dismissed_version,
                ),
            version,
            current_version: crate::updater::current_version(),
            notes_blocks: self.update_notes.clone(),
            progress_pct,
            auto_check: self.persist.update_auto_check,
            banner: self.update_banner_visible_now(),
            error,
            managed: kind.managed(),
            managed_message: pico_core::core::install::current_block_reason().unwrap_or_default(),
            install_command: if kind.managed() {
                pico_core::core::install::WINGET_UPGRADE_COMMAND
            } else {
                ""
            },
        }
    }

    /// The automatic check, scheduled once from the first
    /// chrome Ready: only when the setting is on and a
    /// check is due (six hours since the last one; a
    /// last-check stamp more than a day in the future —
    /// clock skew — counts as due instead of suppressing
    /// checks). Failure is silent (the done handler logs
    /// and stays idle).
    fn maybe_schedule_auto_update_check(&mut self) {
        const SIX_HOURS_MS: u64 = 6 * 60 * 60 * 1000;
        if self.persist.update_auto_check
            && pico_core::core::update::auto_check_due(
                wall_now_ms(),
                self.persist.update_last_check_ms,
                SIX_HOURS_MS,
            )
        {
            self.start_update_check(false);
        }
    }

    /// Start a check on a named background thread. A
    /// manual check while one is already running adopts
    /// it: the result then answers out loud (dialog or
    /// failure) instead of staying silent. A check never
    /// discards a staged or downloading update.
    fn start_update_check(&mut self, manual: bool) {
        match self.update_status {
            UpdateStatus::Checking => {
                if manual {
                    self.update_manual = true;
                    self.push_state(true);
                }
                return;
            }
            UpdateStatus::Downloading { .. }
            | UpdateStatus::Verifying
            | UpdateStatus::Staged(_) => return,
            _ => {}
        }
        if self.update_installing {
            return;
        }
        self.update_manual = manual;
        self.update_status = UpdateStatus::Checking;
        self.update_gen += 1;
        let gen = self.update_gen;
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("pico-update-check".to_string())
            .spawn(move || {
                let result = std::panic::catch_unwind(crate::updater::check_latest)
                    .unwrap_or_else(|_| Err("The update check did not finish".to_string()));
                let _ = proxy.send_event(UserEvent::UpdateCheckDone { gen, result });
            });
        if let Err(e) = spawned {
            log::error(&format!("update: could not start the check thread: {e}"));
            self.update_status = if manual {
                UpdateStatus::Failed("The update check could not start".to_string())
            } else {
                UpdateStatus::Idle
            };
        }
        self.push_state(true);
    }

    fn on_update_check_done(
        &mut self,
        gen: u64,
        result: Result<pico_core::core::update::Release, String>,
    ) {
        if gen != self.update_gen || !matches!(self.update_status, UpdateStatus::Checking) {
            return;
        }
        // Every completed check moves the six-hour clock,
        // manual or automatic, success or failure.
        self.persist.update_last_check_ms = wall_now_ms();
        self.save_state();
        let manual = self.update_manual;
        match result {
            Ok(release) => {
                let current = crate::updater::current_version();
                if !pico_core::core::update::update_offered(&release, current) {
                    self.set_update_release(None);
                    self.update_status = UpdateStatus::UpToDate;
                    log::info("update: Pico is up to date");
                } else if !manual
                    && crate::updater::blocked_version().is_some_and(|blocked| {
                        pico_core::core::update::versions_equal(&blocked, &release.version)
                    })
                {
                    // This version was rolled back from
                    // before: never offer it automatically
                    // again. A manual check may still show
                    // it, but installing it is refused
                    // everywhere (the staged-install guard),
                    // manual or not.
                    log::info(&format!(
                        "update: {} was rolled back before; not offering it automatically",
                        release.version
                    ));
                    self.set_update_release(None);
                    self.update_status = UpdateStatus::Idle;
                } else {
                    log::info(&format!("update: Pico {} is available", release.version));
                    self.set_update_release(Some(release.clone()));
                    self.update_status = UpdateStatus::Available(release);
                    if manual {
                        self.open_update_dialog();
                        return;
                    }
                    // Automatic find: the pill asks, the
                    // dialog waits for the click. The pill
                    // needs its chrome-rect claim.
                    self.layout();
                }
            }
            Err(why) => {
                let why = truncate_chars(&redact_url(&why), 240);
                log::info(&format!("update: check failed: {why}"));
                if manual {
                    self.set_update_release(None);
                    self.update_status = UpdateStatus::Failed(why);
                } else {
                    // Silent: no dialog, no pill, no notice.
                    self.update_status = UpdateStatus::Idle;
                }
            }
        }
        self.push_state(true);
    }

    /// Open the dialog over whatever panel is showing.
    /// Nothing to show while idle or up to date.
    fn open_update_dialog(&mut self) {
        if matches!(
            self.update_status,
            UpdateStatus::Idle | UpdateStatus::UpToDate
        ) {
            return;
        }
        if !self.update_open {
            self.close_all_panels();
            self.update_open = true;
            self.layout();
        }
        self.push_state(true);
        let _ = self.chrome.focus();
    }

    fn close_update_dialog(&mut self) {
        if self.update_busy() || !self.update_open {
            return;
        }
        self.update_open = false;
        self.layout();
        self.push_state(true);
    }

    /// Dismiss: remember this version as dismissed (its
    /// pill stays silent; a manual check or the F1 help
    /// row still offers it) and close the dialog.
    fn dismiss_update(&mut self) {
        if self.update_busy() {
            return;
        }
        let version = self.update_version();
        if !version.is_empty() {
            self.persist.update_dismissed_version = version;
            self.save_state();
        }
        self.update_open = false;
        self.layout();
        self.push_state(true);
    }

    fn toggle_update_auto(&mut self) {
        self.persist.update_auto_check = !self.persist.update_auto_check;
        self.save_state();
        self.push_state(true);
    }

    /// View release: the release page in a new tab. The
    /// URL is chosen here, never by the chrome; anything
    /// off the release host falls back to the index.
    fn view_update_release(&mut self) {
        let url = self
            .update_release
            .as_ref()
            .map(|r| r.html_url.clone())
            .filter(|u| u.starts_with("https://github.com/"))
            .unwrap_or_else(|| pico_core::core::update::RELEASES_PAGE.to_string());
        self.update_open = false;
        self.layout();
        self.open_new_tab(Some(&url));
        self.push_state(true);
    }

    /// Install: download and stage on a named background
    /// thread; the dialog then shows Restart. Downloads
    /// already running are not blocked — the dialog warns
    /// that the restart pauses them, and the session is
    /// preserved by the exit flush before the swap.
    fn start_update_install(&mut self) {
        if self.update_busy() || matches!(self.update_status, UpdateStatus::Checking) {
            return;
        }
        let Some(release) = self.update_release.clone() else {
            return;
        };
        if !matches!(
            self.update_status,
            UpdateStatus::Available(_) | UpdateStatus::Failed(_)
        ) {
            return;
        }
        // Managed copies check only: the dialog's action
        // is the copyable upgrade command, and a stray
        // install verb changes nothing — no download, no
        // staging beside the exe, status stays offered.
        if let Some(why) = pico_core::core::install::current_block_reason() {
            log::info("update: managed install — install refused, upgrade command shown");
            self.update_open = true;
            self.set_shell_notice("update", &why);
            self.layout();
            self.push_state(true);
            return;
        }
        if let Err(why) =
            pico_core::core::update::install_guard(&release, crate::updater::current_version())
        {
            self.update_status = UpdateStatus::Failed(truncate_chars(&redact_url(&why), 240));
            self.update_open = true;
            self.layout();
            self.push_state(true);
            return;
        }
        self.update_cancel.store(false, Ordering::Relaxed);
        let total = release.asset.as_ref().map_or(0, |a| a.size);
        self.update_status = UpdateStatus::Downloading { done: 0, total };
        self.update_open = true;
        self.update_gen += 1;
        let gen = self.update_gen;
        let cancel = self.update_cancel.clone();
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("pico-update-download".to_string())
            .spawn(move || {
                // Progress ticks coalesce to whole percent
                // here, so the event loop and the snapshot
                // signature see at most 101 download ticks.
                let mut last_pct: Option<u32> = None;
                let mut last_stage = "";
                let mut progress = |p: crate::updater::Progress| {
                    let send = match &p {
                        crate::updater::Progress::Downloading { done, total } => {
                            let pct = if *total > 0 {
                                u32::try_from((done.saturating_mul(100) / total).min(100))
                                    .unwrap_or(100)
                            } else {
                                0
                            };
                            let fresh = last_pct != Some(pct);
                            last_pct = Some(pct);
                            fresh
                        }
                        crate::updater::Progress::Verifying => {
                            let fresh = last_stage != "verifying";
                            last_stage = "verifying";
                            fresh
                        }
                        crate::updater::Progress::Staged => {
                            let fresh = last_stage != "staged";
                            last_stage = "staged";
                            fresh
                        }
                    };
                    if send {
                        let _ = proxy.send_event(UserEvent::UpdateProgress { gen, progress: p });
                    }
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::updater::download_and_stage(&release, &cancel, &mut progress)
                }))
                .unwrap_or_else(|_| Err("The update download did not finish".to_string()));
                let _ = proxy.send_event(UserEvent::UpdateDownloadDone { gen, result });
            });
        if let Err(e) = spawned {
            log::error(&format!("update: could not start the download thread: {e}"));
            self.update_status =
                UpdateStatus::Failed("The update download could not start".to_string());
        }
        self.layout();
        self.push_state(true);
    }

    fn on_update_progress(&mut self, gen: u64, progress: crate::updater::Progress) {
        if gen != self.update_gen {
            return;
        }
        match progress {
            crate::updater::Progress::Downloading { done, total } => {
                if matches!(self.update_status, UpdateStatus::Downloading { .. }) {
                    self.update_status = UpdateStatus::Downloading { done, total };
                    self.push_state(false);
                }
            }
            crate::updater::Progress::Verifying => {
                if matches!(self.update_status, UpdateStatus::Downloading { .. }) {
                    self.update_status = UpdateStatus::Verifying;
                    self.push_state(true);
                }
            }
            // The staged file itself arrives with the done
            // event; this tick only says verification passed.
            crate::updater::Progress::Staged => {}
        }
    }

    fn on_update_download_done(
        &mut self,
        gen: u64,
        result: Result<crate::updater::Staged, String>,
    ) {
        if gen != self.update_gen {
            return;
        }
        match result {
            Ok(staged) => {
                log::info(&format!(
                    "update: Pico {} downloaded and staged; restart to finish",
                    staged.version
                ));
                self.update_status = UpdateStatus::Staged(staged);
                // The dialog shows Restart.
                if !self.update_open {
                    self.close_all_panels();
                    self.update_open = true;
                }
                self.layout();
            }
            Err(why) => {
                if self.update_cancel.load(Ordering::Relaxed) {
                    // The user cancelled: back to the offer,
                    // no failure face.
                    log::info("update: download cancelled");
                    if let Some(release) = self.update_release.clone() {
                        self.update_status = UpdateStatus::Available(release);
                    } else {
                        self.update_status = UpdateStatus::Idle;
                    }
                } else {
                    let why = truncate_chars(&redact_url(&why), 240);
                    log::error(&format!("update: download failed: {why}"));
                    self.update_status = UpdateStatus::Failed(why);
                    self.update_open = true;
                    self.layout();
                }
            }
        }
        self.push_state(true);
    }

    fn cancel_update(&mut self) {
        if matches!(self.update_status, UpdateStatus::Downloading { .. }) {
            self.update_cancel.store(true, Ordering::Relaxed);
            log::info("update: download cancel requested");
            self.push_state(true);
        }
    }

    /// Restart to update: flush the session/state/nav,
    /// swap the staged exe in, THEN pause downloads,
    /// relaunch, exit. The order is the fix for a failed
    /// install leaving downloads shut down for the rest
    /// of the session: the download manager has no revive
    /// path, so its shutdown is the last step before
    /// relaunch, after every fallible install step has
    /// succeeded. An "installed:" error means the swap
    /// landed but its marker did not — reopen only, never
    /// swap twice. Any other failure keeps this copy
    /// running, downloads untouched, staged update still
    /// offered.
    fn restart_for_update(&mut self, control_flow: &mut ControlFlow) {
        if self.update_installing {
            return;
        }
        // A managed copy never staged anything; a stray
        // restart verb must not flush or swap.
        if let Some(why) = pico_core::core::install::current_block_reason() {
            log::info("update: managed install — restart-to-update refused");
            self.set_shell_notice("update", &why);
            self.push_state(true);
            return;
        }
        let UpdateStatus::Staged(staged) = &self.update_status else {
            return;
        };
        let staged = staged.clone();
        self.update_installing = true;
        self.exit_flush_rest();
        let exe = match crate::updater::install_staged(&staged) {
            Ok(exe) => Some(exe),
            Err(why) if why.starts_with("installed:") => {
                log::error(&format!(
                    "update: installed, but its marker failed; reopening only: {}",
                    truncate_chars(&redact_url(&why), 240)
                ));
                std::env::current_exe().ok()
            }
            Err(why) => {
                let why = truncate_chars(&redact_url(&why), 240);
                log::error(&format!("update: install failed: {why}"));
                self.update_installing = false;
                self.set_shell_notice("update", &format!("The update did not install: {why}"));
                self.push_state(true);
                return;
            }
        };
        let Some(exe) = exe.filter(|e| e.is_file()) else {
            // Swap landed but no relaunch target: downloads
            // were never paused, so this copy keeps running
            // whole until the user restarts it by hand.
            self.update_installing = false;
            self.set_shell_notice(
                "update",
                "The update is installed — close Pico and open it again to finish",
            );
            self.push_state(true);
            return;
        };
        // Point of no return: pause + persist downloads
        // (claims released for the new copy), then relaunch.
        self.dl.backend().0.pause_all_and_persist();
        match crate::updater::relaunch(&exe) {
            Ok(()) => {
                log::info(&format!("update: reopening Pico {}", staged.version));
                *control_flow = ControlFlow::Exit;
            }
            Err(why) => {
                let why = truncate_chars(&redact_url(&why), 240);
                log::error(&format!("update: reopen failed: {why}"));
                self.update_installing = false;
                self.set_shell_notice(
                    "update",
                    "The update is installed — close Pico and open it again to finish",
                );
                self.push_state(true);
            }
        }
    }

    fn focus_active_view(&self) {
        if let Some(view) = self.active_tab().and_then(|t| t.view()) {
            let _ = view.focus();
        }
    }

    /// Ctrl+1..8 jump to that tab; Ctrl+9 is the last tab
    /// (the standard convention).
    fn switch_tab_index(&mut self, index: usize) {
        let ids = self.real_tab_ids();
        if ids.is_empty() {
            return;
        }
        let pos = if index >= 8 {
            ids.len() - 1
        } else {
            index.min(ids.len() - 1)
        };
        let id = ids[pos];
        self.activate(id, true);
    }

    /// Ctrl+N: a new Pico window (a new process, like Move
    /// to New Window — one window per process by design).
    fn open_new_window(&mut self) {
        match std::env::current_exe() {
            Ok(exe) => match std::process::Command::new(&exe).spawn() {
                Ok(_child) => log::info("new window spawned"),
                Err(e) => {
                    log::error(&format!("new window spawn failed: {e}"));
                    self.set_shell_notice("window", "Could not open a new window");
                }
            },
            Err(e) => log::error(&format!("new window: current_exe failed: {e}")),
        }
    }

    /// Ctrl+Shift+O: bookmarks live on the start page; open
    /// (or focus) a start tab.
    fn open_bookmarks(&mut self) {
        self.go_home();
    }

    /// Persist the open-tab session snapshot now (clean
    /// exit + coalesced saves). Secret-screened by the
    /// session model; atomic write.
    fn save_session_now(&mut self) {
        // Pico's own file-server pages carry a per-session
        // port + root token: a restored copy would be a dead
        // 127.0.0.1 token tab next launch, so they are
        // excluded here exactly as history and bookmarks
        // exclude them. The active marker lands on the
        // nearest kept tab before an excluded active tab.
        let mut tabs: Vec<(String, String, bool)> = Vec::new();
        let mut active_pos = 0usize;
        let mut kept_before_active = 0usize;
        let mut seen_active = false;
        let mut active_kept = false;
        for t in self.tabs.iter().filter(|t| !t.parked) {
            if t.id == self.active {
                seen_active = true;
            }
            let served = !t.is_start
                && (self.server.root_id_for_url(&t.url).is_some()
                    || pico_core::core::server::is_served_url(&t.url, self.server.port()));
            if served {
                continue;
            }
            if !seen_active {
                kept_before_active += 1;
            }
            if t.id == self.active {
                active_pos = tabs.len();
                active_kept = true;
            }
            tabs.push((
                if t.is_start {
                    START_URL.to_string()
                } else {
                    t.url.clone()
                },
                t.title.clone(),
                t.pinned,
            ));
        }
        if seen_active && !active_kept {
            active_pos = kept_before_active.saturating_sub(1);
        }
        let snapshot =
            pico_core::core::session::screened_snapshot(&tabs, active_pos, wall_now_ms());
        let path = pico_core::core::session::session_path();
        match pico_core::core::session::save_session(&path, &snapshot) {
            Ok(()) => {
                self.session_dirty = false;
                self.session_save_arm_seq = 0;
            }
            Err(e) => {
                // Stay dirty so the coalesced cadence
                // retries: a transient failure (disk full,
                // scanner lock) must not silently lose tab
                // restore until the next tab mutation. The
                // idle timer is the retry even if the user
                // goes idle.
                log::error(&format!("session save failed: {e}"));
                self.session_save_arm_seq = 0;
                self.arm_session_save_timer();
            }
        }
        self.session_last_save_ms = wall_now_ms();
    }

    /// Mark the session dirty; push_state's cadence writes
    /// it, and the armed one-shot idle timer lands it
    /// even if no further shell beat arrives (the state
    /// store's pattern).
    fn mark_session_dirty(&mut self) {
        self.session_dirty = true;
        self.arm_session_save_timer();
    }

    /// Arm the one-shot `SessionSaveDue` timer if none
    /// is armed (the `arm_state_save_timer` shape).
    fn arm_session_save_timer(&mut self) {
        if self.session_save_arm_seq != 0 {
            return;
        }
        self.session_save_arm_seq += 1;
        let seq = self.session_save_arm_seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            let _ = proxy.send_event(UserEvent::SessionSaveDue { seq });
        });
    }

    /// Arm the one-shot `NavSaveDue` timer if none is
    /// armed (the `arm_state_save_timer` shape).
    fn arm_nav_save_timer(&mut self) {
        if self.nav_save_arm_seq != 0 {
            return;
        }
        self.nav_save_arm_seq += 1;
        let seq = self.nav_save_arm_seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(NAV_SAVE_COALESCE_MS));
            let _ = proxy.send_event(UserEvent::NavSaveDue { seq });
        });
    }

    /// A content page's context-menu request arrived:
    /// the stock menu is already suppressed by the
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
            (f64::from(location.0), f64::from(location.1)),
            scale,
            layout::SOLID_H,
            cursor,
        );
        let items = pico_core::core::ctxmenu::menu_items(&target, can_back, can_forward);
        let menu_h = ctx_menu_h_for(&items);
        let inner = self.window.inner_size();
        let (x, y) = layout::ctx_menu_pos(
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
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

    /// Execute one context-menu pick: the menu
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
        // A pick may only name an item this menu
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
            "copy_clean_link" => {
                if let Some(u) = &state.target.link_url {
                    let _ = clipboard_set_text(&pico_core::core::ctxmenu::clean_link(u));
                }
            }
            "copy_image" => {
                if let Some(u) = &state.target.source_url {
                    let _ = clipboard_set_text(u);
                }
            }
            "download_link" => {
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
            "open_link_background" => {
                if let Some(u) = &state.target.link_url {
                    if is_web_url(u) {
                        let u = u.clone();
                        self.open_new_tab_mode(Some(&u), true);
                    }
                }
            }
            "bookmark_link" => {
                if let Some(u) = state.target.link_url.clone() {
                    if is_web_url(&u) && !self.nav.is_bookmarked(&u) {
                        self.nav.toggle_bookmark(&u, "", wall_now_ms());
                        self.nav_rev += 1;
                        self.save_nav();
                        self.push_nav_to_start_tabs(false);
                        self.set_shell_notice_success("bookmark", "Link bookmarked");
                    }
                }
            }
            "search_selection" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    let proxy = self.proxy.clone();
                    let _ = v.evaluate_script_with_callback(
                        "String(window.getSelection ? window.getSelection().toString() : '').slice(0, 512)",
                        move |result| {
                            if let Ok(text) = serde_json::from_str::<String>(&result) {
                                let text = text.trim().to_string();
                                if !text.is_empty() {
                                    let _ = proxy.send_event(UserEvent::SearchSelection { text });
                                }
                            }
                        },
                    );
                }
            }
            "media_play_pause" | "media_mute" | "media_loop" | "media_pip" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    let script = match id {
                        "media_play_pause" => {
                            "(function(){var m=document.querySelector('video,audio');if(m){m.paused?m.play():m.pause();}})()"
                        }
                        "media_mute" => {
                            "(function(){var m=document.querySelector('video,audio');if(m){m.muted=!m.muted;}})()"
                        }
                        "media_loop" => {
                            "(function(){var m=document.querySelector('video,audio');if(m){m.loop=!m.loop;}})()"
                        }
                        _ => {
                            "(function(){var m=document.querySelector('video');if(m&&m.requestPictureInPicture){m.requestPictureInPicture().catch(function(){});}})()"
                        }
                    };
                    let _ = v.evaluate_script(script);
                }
            }
            "save_media" => {
                if let Some(u) = state.target.source_url.clone() {
                    self.on_download_starting(state.tab, u, String::new(), true);
                }
            }
            "copy_page_url" => {
                let _ = clipboard_set_text(&state.target.page_url);
            }
            "copy_clean_page_url" => {
                let _ = clipboard_set_text(&pico_core::core::ctxmenu::clean_link(
                    &state.target.page_url,
                ));
            }
            "view_source" => {
                let url = state.target.page_url.clone();
                if is_web_url(&url) {
                    self.open_new_tab(Some(&format!("view-source:{url}")));
                }
            }
            // (Ctrl+U reaches the same open through
            // `view_source_active`.)
            "print_page" => self.print_active(),
            "screenshot_page" => self.screenshot_active(),
            "reader_mode" => self.toggle_reader(),
            "inspect" => {
                if let Some(v) = find_view(&self.tabs, stored_tab) {
                    v.open_devtools();
                }
            }
            _ => {
                log::info(&format!("context menu: unknown pick id ignored: {id}"));
            }
        }
        if self.active == stored_tab && self.tab_index(stored_tab).is_some() {
            self.focus_tab_view(stored_tab);
        }
        self.push_state(false);
    }

    /// The chrome rect in device pixels: the max extension
    /// over every active overlay claim (see inside).
    fn chrome_phys(&self) -> layout::PhysRect {
        let size = self.window.inner_size();
        let scale = self.window.scale_factor();
        // Every active overlay claims its extension and the
        // MAX wins (layout::max_extra_claim). The old
        // else-if chain priced only the first active claim,
        // so simultaneous overlays clipped the taller one:
        // permission+help, find+notice, menu+permission.
        // Menus price from their stored position (the card
        // hangs from it; the extension is what its bottom
        // needs past the chrome's own height). The update
        // pill rides the toast element in its shell-notice
        // shape (two wrapped lines), so it prices at
        // shell_notice_h, not the one-line toast height.
        // Teleport/palette keep the fixed panel extension;
        // the downloads popover sizes from the live task
        // count instead of the fixed panel extension. No claims = the
        // plain tiling (extra 0).
        let menu_claim = |menu: Option<(f64, &[pico_core::core::ctxmenu::CtxItem])>| {
            menu.map_or(0.0, |(y, items)| {
                layout::ctx_menu_extra(y, ctx_menu_h_for(items))
            })
        };
        let claims = [
            menu_claim(
                self.context_menu
                    .as_ref()
                    .map(|state| (state.y, state.items.as_slice())),
            ),
            menu_claim(
                self.tab_menu
                    .as_ref()
                    .map(|state| (state.y, state.items.as_slice())),
            ),
            if self.update_open {
                layout::update_dialog_h()
            } else {
                0.0
            },
            if self.permission_prompt.is_some() {
                layout::permission_h()
            } else {
                0.0
            },
            if self.help_open {
                layout::help_h()
            } else {
                0.0
            },
            if self.tab_search_open {
                layout::tab_search_h()
            } else {
                0.0
            },
            if self.site_panel_open {
                layout::site_panel_h()
            } else {
                0.0
            },
            if self.find_open {
                layout::find_bar_h()
            } else {
                0.0
            },
            if self.downloads_panel_open {
                self.dl_popover_h()
            } else {
                0.0
            },
            if self.suggest_open {
                layout::suggestions_h()
            } else {
                0.0
            },
            if self.teleport_panel_open || self.palette_panel_open {
                layout::TELEPORT_PANEL_H
            } else {
                0.0
            },
            if self.shell_notice.is_some() {
                layout::shell_notice_h()
            } else {
                0.0
            },
            // The error bar hangs at top 92, below the
            // 86-DIP chrome rect: without this claim it
            // painted entirely under the chrome HWND.
            if self.active_tab().is_some_and(|t| t.failed.is_some()) {
                layout::errbar_h()
            } else {
                0.0
            },
            if self.dl_notice_open() {
                layout::downloads_toast_h()
            } else {
                0.0
            },
            if self.update_banner_visible_now() {
                layout::shell_notice_h()
            } else {
                0.0
            },
        ];
        layout::chrome_rect_with_extra(
            size.width,
            size.height,
            scale,
            layout::max_extra_claim(&claims),
        )
    }

    fn chrome_rect(&self) -> Rect {
        phys_to_rect(self.chrome_phys())
    }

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
                } else if self.update_open {
                    "update"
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
                // The witness is now rate-limited to at most
                // one line per 500 ms; a suppressed signature
                // is remembered and a one-shot timer (the gate
                // timers' pattern) flushes the FINAL geometry
                // once the burst settles, so the log still
                // ends up holding the size the resize landed
                // on.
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

    /// The layout witness's trailing flush: the one-shot
    /// timer armed by a rate-limited witness lands here; a
    /// superseded sequence is a no-op, and a live one logs
    /// the newest suppressed signature — the final
    /// geometry of the resize burst — exactly once.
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
        // handler's start-tab classification is LIVE
        // (see live_start below), not this build-time fact.
        _is_start: bool,
    ) -> Result<WebView, String> {
        let proxy = self.proxy.clone();
        let nav_proxy = proxy.clone();
        let nav_shield = self.shield.clone();
        let load_proxy = proxy.clone();
        let title_proxy = proxy.clone();
        let drop_proxy = proxy.clone();
        let note_proxy = proxy.clone();
        let action_proxy = proxy.clone();
        let download_proxy = proxy;
        // The navigation handler classifies
        // "is this the start tab" LIVE from this set, not from
        // the build-time flag — a start tab that converts in
        // place leaves the set and its handler follows.
        let live_start = self.live_start_tabs.clone();
        // The same live classification for the
        // Downloads page (see `live_downloads_tabs` on App).
        let live_downloads = self.live_downloads_tabs.clone();
        // The same live classification for the
        // History page (see `live_history_tabs` on App).
        let live_history = self.live_history_tabs.clone();
        // The one-shot credentialed-nav
        // expectation, consumed by this handler (see the
        // `expected_nav` field on App).
        let expected_nav = self.expected_nav.clone();
        // The adoption marker this
        // handler sets when it allows a credentialed URL (see
        // the `userinfo_adopt` field on App).
        let userinfo_adopt = self.userinfo_adopt.clone();

        let rect = self.content_rect();
        let protocol = pico_protocol_handler(self.shared.clone());
        let builder = WebViewBuilder::new_with_web_context(&mut self.web_ctx)
            .with_url(url)
            .with_user_agent(self.user_agent.clone())
            // Explicit themed background: before the
            // page paints — and if it ever fails to — the surface is
            // the theme color, never unpainted black.
            .with_background_color(theme_bg_rgba(
                &self.persist.theme_id,
                effective_theme(&self.persist.theme),
            ))
            .with_custom_protocol("pico".to_string(), protocol)
            .with_initialization_script_for_main_only(NAV_OBSERVER_SCRIPT, true)
            .with_ipc_handler(move |request: Request<String>| {
                let body = request.body();
                // Drop oversize bodies HERE, like the chrome
                // handler does.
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
                if pico_core::core::dlcmd::looks_like_dl_body(body) {
                    let _ = action_proxy.send_event(UserEvent::DownloadsAction {
                        tab: id,
                        body: body.clone(),
                    });
                    return;
                }
                // Nav-command bodies share this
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
                // Paint acks share the channel too: the
                // presentation gate's proof reports — disjoint
                // by `kind`, one u64 of payload, validated in
                // core.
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
                        // The page released a stale (detached) chosen
                        // designation — the event arm drops the host
                        // mirror under the same sender discipline as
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
                // Measured prune reports share the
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
                let is_start = live_start.lock().is_ok_and(|set| set.contains(&id));
                let is_downloads = live_downloads.lock().is_ok_and(|set| set.contains(&id));
                let is_history = live_history.lock().is_ok_and(|set| set.contains(&id));
                // Shield page-state: WebView2 raises
                // NavigationStarting for the MAIN frame only, so
                // every URL seen here is a main-frame target —
                // record it for the request handler's main-frame
                // determination and party context.
                if url.starts_with("http://") || url.starts_with("https://") {
                    nav_shield.set_pending_main(id, &url);
                }
                // This handler only classifies: an action URL from
                // the start tab becomes a StartAction event; from
                // any other webview it is a flat denial —
                // privileged UI gestures are not web content's
                // business.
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
                    // Downloads page itself — the
                    // mirror of the start arm below. (Action
                    // URLs from a downloads tab already
                    // returned false above: `is_start` is
                    // false there, so they never dispatch.)
                    // The `https://pico.downloads` spellings
                    // are wry's unfolded rewrite of the custom
                    // scheme: `normalize_pico_url` does not
                    // fold the downloads host yet (flagged in
                    // the report), so they are admitted
                    // here by name rather than falling through
                    // to the web allowlist.
                    return url == DOWNLOADS_URL
                        || url == "pico://downloads/"
                        || url == "https://pico.downloads"
                        || url == "https://pico.downloads/";
                }
                if is_history {
                    // The History tab may (re)load only the
                    // History page itself — the
                    // mirror of the downloads arm above.
                    return url == navcmd::HISTORY_URL
                        || url == "pico://history/"
                        || url == "https://pico.history"
                        || url == "https://pico.history/";
                }
                // Managed-page links: a navigation naming the
                // Downloads or History page from any OTHER tab
                // (the start page's Downloads card and History
                // link are the real cases) never loads the
                // document into that tab — its command verbs
                // are gated on the managed tab kind, so a bare
                // load would strand the user on a dead page.
                // The navigation is refused and the managed
                // opener runs instead, through the same events
                // the Ctrl+J / Ctrl+H accelerators send. the
                // funnel is gated to MANAGED tabs. The
                // downloads and history tabs returned above,
                // so the start tab is the only managed tab
                // that can reach here — and the only one whose
                // links this funnel exists for. A web tab's
                // navigation naming a managed page is now
                // refused outright, like every other pico://
                // navigation from a web page.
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
                // Same-tab credentialed navigations. Now: the tab's
                // one-shot shell expectation is consumed by this
                // first navigation event (matched or not), and a
                // userinfo URL proceeds only on an exact match —
                // the URL the user themselves typed
                // (core::ipc::userinfo_nav_allowed holds the
                // decision table).
                let expected_for_tab = {
                    let mut slot = expected_nav
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                // tab may adopt: record the marker the
                // page-load gate checks.
                if url_has_userinfo(&url) {
                    let mut markers = userinfo_adopt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    markers.insert(id, url.clone());
                }
                // Everywhere else: the strict scheme allowlist.
                // javascript:, data:, file:, view-source:, res:, …
                // are all refused as document navigations. Local
                // files reach a tab only as static-server http URLs.
                is_allowed_navigation_url(&url) && !url.starts_with("pico://")
            })
            .with_download_started_handler(move |uri: String, path: &mut PathBuf| -> bool {
                // WebView2's own download never runs — the
                // attempt is cancelled here and routed to Pico's
                // download manager by the event arm, which owns
                // the URL validation, the cookie fetch and the
                // task creation. The suggested name is the path
                // argument's file name (lossy; empty when it has
                // none).
                let suggested = path
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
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
            // Sign-in flows and window.open ride the raw
            // NewWindowRequested registration
            // (attach_new_window), which also reads
            // IsUserInitiated for the popup policy. No wry
            // handler here: two handlers would race.
            .with_devtools(true)
            .with_bounds(rect)
            .with_visible(false);
        // Pin the WebView2 browser arguments. It must be set on
        // EVERY builder (chrome included): all WebViews share one
        // user-data folder, and environments over one folder must
        // agree on options.
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            builder.with_additional_browser_args(browser_args())
        };
        // Share ONE WebView2 environment across all views:
        // without this, wry mints a fresh
        // ICoreWebView2Environment object for every view —
        // same user-data folder and identical options, so the
        // same process group, but a full environment-creation
        // wait inside every tab build and a divergence from
        // Microsoft's stated tabbed-app pattern.
        #[cfg(windows)]
        let builder = match &self.shared_env {
            Some(env) => {
                use wry::WebViewBuilderExtWindows;
                builder.with_environment(env.clone())
            }
            None => builder,
        };
        // Shield document script:
        // when the compiled script exists and the Shield is on,
        // it rides as a document-start script on every frame of
        // this content view (never the chrome view). The script
        // itself no-ops on non-http(s) and loopback pages. Tabs
        // built before compilation finished get the same script
        // pushed on each load instead (see on_page_load).
        let builder = if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            match self.shield.document_script() {
                Some(script) => {
                    let gen = shield_generation(
                        &mut self.shield_script_hash,
                        &mut self.shield_script_gen,
                        &mut self.shield_script_arc,
                        &script,
                    );
                    builder.with_initialization_script_for_main_only(
                        wrapped_shield_script(gen, &script),
                        false,
                    )
                }
                None => builder,
            }
        } else {
            builder
        };
        // The runtime itself no-ops on non-http(s) and loopback
        // pages, so start tabs and dev pages are untouched.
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
        install_container_paint(&view);
        controller_set_visible(&view, true);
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
        attach_new_window(&view, id, self.proxy.clone());
        attach_find_counts(&view, id, self.proxy.clone());
        attach_permissions(&view, id, self.proxy.clone());
        attach_element_fullscreen(&view, id, self.proxy.clone());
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
        if self.tab_count_for_cap() >= MAX_TABS {
            log::error(&format!(
                "tab cap ({MAX_TABS}) reached; refusing to open {}",
                redact_url(url)
            ));
            // A refused open must be VISIBLE — the snapshot
            // otherwise does not change and the push is gated
            // away, so the refusal rides the shell notice
            // through the existing toast pill.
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
        // allowlist to learn it; see the report.)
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
        let shield_doc_start_gen = if doc_start_script {
            match self.shield.document_script() {
                Some(script) => self.shield_generation(&script),
                None => 0,
            }
        } else {
            0
        };
        // Same build-time fact for the Lite gate (same
        // predicate build_content_view applies).
        let lite_doc_start_script = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        // A new tab's initial load is
        // shell-initiated — record the expectation BEFORE the
        // view is built (the navigation handler fires for the
        // initial load during construction). Every caller of
        // add_tab is a shell/user-gesture path (typed input,
        // argv, gated start-page dispatch, constants); the one
        // page-initiated caller — the new-window event — is
        // pre-gated by route_new_window, which already denies
        // credentialed URLs, so this can never bless one.
        self.expect_nav(id, url);
        // A new start tab's view build serves the start page
        // from the shared mirror — rebuild the mirror FIRST
        // when it went stale while no start tab was live, so
        // the serve-time INIT bake is current, not just the
        // live push that follows.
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
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id);
        }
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
            shield_doc_start_gen,
            lite_doc_start_script,
            commit_started: false,
            adopted: false,
            pending_visit: navstore::PendingVisit::new(),
            typed_next: false,
            pending_chain: Vec::new(),
            pending_adopted: false,
            proc_failed: false,
            view_closed: false,
            reveal_pending: !failed_flag,
            parked: false,
            hwnd_shown: false,
            presented_once: false,
            vis_seq: 0,
            pinned: false,
            muted: false,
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
        // Its activation restores Normal through the plan's
        // ShowNow arm.
        if self.active != id {
            if let Some(v) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.view()) {
                set_view_memory_level(v, true);
            }
            // (The spare is exempted by the verdict itself.)
            self.arm_real_hide(id);
        }
        if !self.spare_warming {
            // A new real tab — background opens included:
            // the session snapshot must hold it even if
            // the user never activates it before a crash.
            self.mark_session_dirty();
        }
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
                // Computed before the tab borrow below.
                let shield_gen = if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
                    match self.shield.document_script() {
                        Some(script) => self.shield_generation(&script),
                        None => 0,
                    }
                } else {
                    0
                };
                let tab = &mut self.tabs[idx];
                tab.view = Some(v);
                tab.failed = None;
                tab.view_closed = false;
                // A rebuilt view is FRESH — its native history
                // has exactly one entry (the URL it was built
                // with). Reset the tab's TabHistory model to a
                // fresh single-entry model for it, so
                // Back/Forward stop claiming traversals the
                // new view cannot make. The first commit of
                // the rebuilt view seeds the entry through the
                // ordinary commit path.
                tab.hist = TabHistory::new();
                // A retry-built view is FRESH like a
                // new tab's — it has never composed a frame.
                // It reveals on its first page-load event
                // under the same rules (see reveal_pending_tab);
                // it is NOT shown synchronously below.
                tab.reveal_pending = true;
                tab.loading = true;
                tab.last_load_start = Some(Instant::now());
                tab.doc_start_script = self.shield.on.load(std::sync::atomic::Ordering::Relaxed)
                    && self.shield.document_script().is_some();
                // A rebuilt view is a new registration
                // surface: its document-start facts are the
                // build-time predicates, nothing carried over.
                tab.shield_doc_start_gen = if tab.doc_start_script { shield_gen } else { 0 };
                tab.lite_doc_start_script = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
                log::info(&format!("tab {id} webview created on retry"));
            }
            Err(why) => {
                log::error(&format!("tab {id} webview retry failed: {why}"));
                self.tabs[idx].failed = Some(why);
                if self.active == id {
                    self.retire_others_for_viewless_active();
                }
            }
        }
        // A rebuilt view starts unmuted at 100%: the tab's
        // recorded mute and its origin's zoom reapply, or
        // the rebuild silently un-mutes a muted tab and
        // drops its zoom while the strip still claims both.
        if self.tabs[idx].view.is_some() {
            let muted = self.tabs[idx].muted;
            set_tab_muted(self, id, muted);
            self.apply_zoom_for_tab(id);
        }
        let is_active = self.active == id;
        if is_active {
            // Bounds correct before presentation, and nothing
            // else — the fresh view stays hidden (the content
            // region keeps the themed window background, which
            // is the failed tab's surface already) until its
            // first load event reveals it.
            self.layout();
            self.arm_reveal_watchdog(id);
        } else {
            if let Some(v) = self.tabs[idx].view() {
                set_view_memory_level(v, true);
            }
            self.arm_real_hide(id);
        }
        self.push_state(false);
    }

    /// The new root is *borrowed* (reload scoping only) until
    /// explicitly held.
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
            // Never the root id itself: it IS the root
            // token, and pico.log is shareable.
            log::info("a served root was released by its last tab; watcher dropped");
        }
    }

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

    /// The real (non-parked) tab ids in vec order:
    /// the close-successor arithmetic's input —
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
        self.mark_session_dirty();
        self.apply_zoom_for_tab(id);
        // A Teleport payload belongs to the tab it was computed
        // for: switching tabs invalidates it, and the
        // chrome closes the panel on the active-tab change.
        if id != self.active {
            self.teleport = None;
            self.teleport_version += 1;
            self.teleport_panel_open = false;
            // The suggestions dropdown belongs to the tab
            // it was typed in: a switch retires
            // the app's rect claim (the chrome retires its
            // own painting on the same snapshot).
            self.suggest_open = false;
            // The picker closes on tab switches too: its
            // local UI dismisses on the active change, and the
            // app state must agree or the chrome rect would stay
            // extended under a closed panel.
            self.palette_panel_open = false;
            // A tab menu names ONE tab: a switch
            // retires it, like the panels above.
            self.tab_menu = None;
            // The CONTENT context menu retires on a switch too
            // — its Back/Forward/Reload picks run against the
            // ACTIVE tab, so a menu surviving a switch would
            // navigate the wrong tab.
            self.context_menu = None;
        }
        // Activating a DIFFERENT tab retires every
        // other tab's reveal-pending flag — a pending tab
        // the user switched away from is an ordinary
        // background tab from here (its view stays hidden;
        // its load, whenever it starts, finds the flag
        // already clear and changes nothing visible).
        for t in &mut self.tabs {
            if t.id != id && !t.parked {
                t.reveal_pending = false;
            }
        }
        let switched = id != self.active;
        self.active = id;
        if switched {
            // The find bar's counts belong to the tab being
            // left; the retained query re-runs on this one.
            self.refresh_find_for_active();
        }
        // Layout FIRST: the active view's bounds are
        // correct before anything is shown, so the frame the
        // compositor presents is already at its final rect.
        self.layout();
        // The visibility sequencing itself is core's pure plan
        // (core::visibility): a painted target shows now and
        // the others retire on a later event-loop turn; a
        // fresh target stays hidden (and the current view
        // stays up) until its first load reveals it; a failed
        // target retires the others at once.
        let plan = visibility::activation_plan(&self.view_facts(), id);
        let shown_now = plan.contains(&VisStep::ShowNow(id));
        self.exec_vis_plan(&plan, id);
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
        // The Downloads PAGE tab becoming the active page:
        // the user has SEEN the failed tasks — the
        // coordinator clears the unseen-failed count and any
        // open notice. Idempotent: a no-change visit returns
        // no effects; the activation's own snapshot push
        // below still runs either way.
        if self.tabs.iter().any(|t| t.id == id && t.is_downloads) {
            let effects = self.dl.page_visited();
            self.exec_dl_effects(effects);
        }
        self.push_state(false);
        // Perf: activation is the refresh guarantee for
        // surfaces whose live pushes are now active-only /
        // early-outed. A history tab that becomes active
        // is force-pushed the current history payload
        // here; a start tab whose shared mirror went stale
        // while no start tab was live is rebuilt and
        // pushed here.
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
        // — its picks name this tab and nothing else.
        if self.tab_menu.as_ref().map(|m| m.tab) == Some(id) {
            self.tab_menu = None;
        }
        // The content context menu dies with ANY close,
        // exactly like the tab menu — a surviving menu would
        // act on whatever tab becomes active.
        self.context_menu = None;
        // The screen is the tab's own new-Pico plan
        // (`core::tabcmd::closed_tab_recordable`): a URL that
        // may not cross to a new process (local-server token,
        // userinfo, query/fragment secret) is never recorded,
        // and an internal page has no openable URL to record.
        // The one-shot suppression is the new-Pico MOVE's:
        // that close is a handoff, not a close, and the flag
        // is consumed here whether or not the record would
        // have passed the screen.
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
        // A permission prompt raised by the dying tab dies
        // with it, denied: leaving it up would let an Allow
        // answer a request whose page no longer exists.
        if self.permission_prompt.as_ref().map(|p| p.0) == Some(id) {
            self.permission_prompt = None;
            complete_pending_permission(false);
            self.layout();
        }
        let was_active = self.active == id;
        self.shield.forget_tab(id);
        self.lite.clear_chosen(id);
        self.stats.forget_tab(id);
        // The download coordinator's capture records and
        // the process-recovery attempt record for this tab
        // die with it too — neither is reachable once the
        // tab is gone, and tab ids are never reused.
        self.dl.forget_tab(id);
        self.proc_recovery.remove(&id);
        for rec in self.tabs[idx].pending_visit.flush_all() {
            self.record_visit_and_title(idx, &rec.url, rec.typed, None);
        }
        self.flush_nav_save();
        // The media probe budget's per-tab
        // entry was the one per-tab map never forgotten here —
        // closed tab ids accumulated for the app's lifetime.
        self.probe_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_tab(id);
        // The per-tab navigation expectation and adoption
        // marker die with the tab.
        self.expected_nav
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        self.userinfo_adopt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        self.live_start_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        self.live_downloads_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        self.live_history_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if was_active && self.tabs.iter().filter(|t| !t.parked).count() > 1 {
            // Activate the successor FIRST, while the closing
            // tab (and its view) still exists — the successor
            // is shown under the new visibility rules and the
            // closing view is dropped only after.
            let ids: Vec<u64> = self.real_tab_ids();
            if let Some(next) = visibility::successor_after_close(&ids, id) {
                self.activate(next, true);
            }
        } else if was_active {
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
        self.mark_session_dirty();
        if let Some(entry) = closed_entry {
            self.closed_tabs.push(entry);
            self.closed_tab_ids.push(self.next_closed_tab_id);
            self.next_closed_tab_id += 1;
            // The stack evicts its oldest past the cap; the
            // id list evicts in step, staying parallel.
            while self.closed_tab_ids.len() > self.closed_tabs.len() {
                self.closed_tab_ids.remove(0);
            }
        }
        if removed.root_held {
            if let Some(r) = removed.root_id {
                self.server.release_root(r);
                self.note_root_maybe_gone(r);
            }
        }
        // The record moves to the graveyard instead; its view
        // is hidden and destroyed by `drain_graveyard` once
        // the successor's gate releases (or, for a background
        // close whose handover is already settled, on the next
        // turn via DestroyDying).
        let settled = !was_active;
        // When the successor has NO view (a failed tab), its
        // activation plan retires others immediately and no
        // presentation gate will ever fire for it — so nothing
        // would ever settle this handover. Treat the handover as
        // settled in that case too: the DestroyDying posted
        // below (after activation has settled, on the next turn)
        // destroys the parked closing view instead of leaking it
        // until an unrelated switch.
        let successor_has_no_view = self
            .tabs
            .iter()
            .find(|t| t.id == self.active)
            .is_some_and(|t| t.view.is_none());
        let settled = settled || (was_active && successor_has_no_view);
        // Silence first: the parked view outlives the
        // close (presentation cover / gate), and its
        // media must not keep playing while it does.
        if let Some(v) = removed.view() {
            silence_view(v);
        }
        self.graveyard.push(DyingTab {
            successor: self.active,
            handover_settled: settled,
            parked_at: Instant::now(),
            tab: removed,
        });
        // Always post the drain, settled or not: the
        // over-cap enforcement in `drain_graveyard` must
        // run on a later turn even when this entry's own
        // handover is still pending, or rapid closes pile
        // shown covers up without bound.
        let _ = self.proxy.send_event(UserEvent::DestroyDying { id });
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

    // -- The spare pool ---------------------------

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
        // The cap counts real tabs, and adoption turns
        // the spare into one: at the cap (reachable when
        // a direct open took the last slot beside a
        // warmed spare) adoption would make MAX_TABS+1
        // real tabs. Leave it parked; the caller's
        // create path refuses with the visible notice.
        if !spare_adoption_allowed(self.tab_count_for_cap(), MAX_TABS) {
            log::error(&format!(
                "spare: adoption refused at the tab cap ({MAX_TABS}); spare stays parked"
            ));
            return None;
        }
        if let Some(t) = self.tab_mut(id) {
            t.parked = false;
        }
        self.mark_session_dirty();
        log::info(&format!("spare: adopted tab={id} (painted start tab)"));
        let _ = self.proxy.send_event(UserEvent::WarmSpare);
        Some(id)
    }

    /// A plain open activates the adopted spare under the
    /// ordinary plan (it takes the Painted arm: open collapses
    /// into switch). A URL open adopts, activates, then
    /// converts the start tab onto the URL through the ordinary
    /// conversion — the spare's painted start frame covers the
    /// load under the presentation gate.
    fn open_new_tab(&mut self, url: Option<&str>) -> u64 {
        self.open_new_tab_mode(url, false)
    }

    /// The new-tab funnel with an open disposition.
    /// `background` = create + load, do NOT activate
    /// (Ctrl+click / middle-click semantics). A background
    /// plain open adopts the spare WITHOUT activating it
    /// (adoption is just un-parking); a background URL open
    /// takes the create path directly — spare conversion is
    /// activation-bound (it converts the ACTIVE start tab),
    /// so this is the pool-miss shape.
    fn open_new_tab_mode(&mut self, url: Option<&str>, background: bool) -> u64 {
        match url {
            None => {
                if let Some(id) = self.adopt_spare() {
                    if !background {
                        self.activate(id, true);
                    } else {
                        // Bump vis_seq (superseding any warm-time
                        // arm) and arm the real hide now, so the
                        // 45 s grace runs from adoption, not from
                        // warming.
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

    /// The WarmSpare arm: build the parked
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

    /// /A4: cycle relative to the FOCUSED tab (named by the
    /// strip's arrow-key handler), wrapping — the ARIA
    /// tablist pattern: arrows move focus, and the newly
    /// focused tab is the one activated by the strip.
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

    /// Apply ONE reorder of tab `id` to its final index
    /// (the shared tail of the drag and step paths): the
    /// Tab record — WebView, history, root, everything —
    /// moves as a unit, so the view follows its tab by
    /// construction. `self.active` is an ID, not an index,
    /// so the active tab stays active whichever way the
    /// vec turns, and no view's visibility changes (only
    /// the active view is visible, and it still is). Tab
    /// order lives in this vec and in the session
    /// snapshot, so a real move marks the session dirty.
    fn apply_tab_move(&mut self, id: u64, from: usize, fin: usize) {
        if fin == from {
            log::info(&format!("tab move: tab={id} at {from} (no-op)"));
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(fin, tab);
        self.mark_session_dirty();
        log::info(&format!("tab move: tab={id} from={from} to={fin}"));
        self.push_state(true);
    }

    /// The pure math (`final_from_neighbor`) converts (current
    /// ids, dragged id, neighbour id) to the final index
    /// against the CURRENT vec — the strip's own order is never
    /// trusted as state, and an id that names nothing in it
    /// denies the move.
    fn move_tab_before(&mut self, id: u64, before: Option<u64>) {
        let Some(from) = self.tab_index(id) else {
            log::error(&format!("tab move: tab={id} decision=deny reason=tab-gone"));
            return;
        };
        let ids: Vec<u64> = self.real_tab_ids();
        let Some(fin) = tabcmd::final_from_neighbor(&ids, id, before) else {
            log::error(&format!(
                "tab move: tab={id} before={before:?} decision=deny reason=neighbour-not-found"
            ));
            return;
        };
        self.apply_tab_move(id, from, fin);
    }

    /// One-step move: Ctrl+Shift+PageUp/PageDown
    /// (the active tab) and the tab menu's Move Left/Right
    /// rows. Clamped at the ends by `core::tabcmd::step_final`
    /// — a step at an edge is a logged no-op, never a wrap.
    fn move_tab_step(&mut self, id: u64, dir: i32) {
        let Some(from) = self.tab_index(id) else {
            log::error(&format!("tab move: tab={id} decision=deny reason=tab-gone"));
            return;
        };
        let real_len = self.tabs.iter().filter(|t| !t.parked).count();
        let Some(fin) = tabcmd::step_final(real_len, from, dir) else {
            log::error(&format!(
                "tab move: tab={id} dir={dir} decision=deny reason=bad-step"
            ));
            return;
        };
        self.apply_tab_move(id, from, fin);
    }

    /// The new-Pico facts for one tab, assembled from the
    /// shell's own records — the requesting body named
    /// only the tab id. The assembly itself is core's
    /// pure `new_pico_facts_for`: the
    /// shell only gathers the raw observations, including
    /// this server's port, so the parsed alias-aware
    /// served check (`server::is_served_url` — the one
    /// the Teleport path uses) classifies
    /// localhost-spelled local-server tabs too.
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

    /// Open the tab strip's context menu: a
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
        let items = tabcmd::tab_menu_items_full(
            idx,
            self.tabs.iter().filter(|t| !t.parked).count(),
            plan,
            !self.closed_tabs.is_empty(),
            self.tabs[idx].pinned,
            self.tabs[idx].muted,
        );
        let menu_h = ctx_menu_h_for(&items);
        let scale = self.window.scale_factor();
        let inner = self.window.inner_size();
        let (mx, my) = layout::ctx_menu_pos(
            f64::from(inner.width) / scale,
            f64::from(inner.height) / scale,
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

    /// The tab menu's new-window action: launch a NEW Pico
    /// process for this tab. THE ROUTE DECISION, from the code:
    /// Pico is single-window by construction — `App` owns
    /// exactly one `Rc<Window>`, one chrome WebView and one
    /// `WebContext`; the event loop matches `Event::WindowEvent
    /// { event, .. }` WITHOUT a window id, every content view
    /// is built as a child of the one window, and the downloads
    /// coordinator, the theme pushes and the panel funnel all
    /// assume that one window. A second in-process window would
    /// need window-id routing through all of it — a redesign,
    /// not a tab action. The plan (`core::tabcmd`) decides the
    /// argument and whether the original closes; the spawn's
    /// SUCCESS is the handoff point — a failed spawn keeps the
    /// original, always.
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
                    leaf_name(&exe)
                ));
                if plan == tabcmd::NewPicoPlan::MoveAndClose {
                    // The handoff landed: the original closes
                    // (close_tab picks the neighbour
                    // activation, and never leaves the window
                    // tab-less — it opens a start tab if this
                    // was the only one, which is the honest
                    // end state of "moved away").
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
            tabcmd::TabCommand::CloseOthers { tab } => {
                let keep = *tab;
                // A stale menu row naming a tab that already
                // closed must not widen into closing every
                // unpinned tab: unknown or parked keep-id is
                // a no-op, like every other tab verb.
                if !self.tabs.iter().any(|t| t.id == keep && !t.parked) {
                    log::error(&format!(
                        "tab close-others: tab={keep} decision=deny reason=tab-gone"
                    ));
                    return;
                }
                let ids: Vec<u64> = self
                    .tabs
                    .iter()
                    .filter(|t| !t.parked && t.id != keep && !t.pinned)
                    .map(|t| t.id)
                    .collect();
                for id in ids {
                    self.close_tab(id);
                }
            }
            tabcmd::TabCommand::CloseRight { tab } => {
                if let Some(idx) = self.tab_index(*tab) {
                    let ids: Vec<u64> = self.tabs[idx + 1..]
                        .iter()
                        .filter(|t| !t.parked && !t.pinned)
                        .map(|t| t.id)
                        .collect();
                    for id in ids {
                        self.close_tab(id);
                    }
                }
            }
            tabcmd::TabCommand::Duplicate { tab } => {
                if let Some(t) = self.tabs.iter().find(|t| t.id == *tab) {
                    let url = t.url.clone();
                    let (is_start, is_downloads, is_history) =
                        (t.is_start, t.is_downloads, t.is_history);
                    // Downloads/History are singleton managed
                    // pages: a bare duplicate load is denied
                    // by the navigation handler and strands a
                    // dead tab, so focus the existing page,
                    // exactly like Ctrl+J / Ctrl+H.
                    if is_downloads {
                        self.open_downloads_page();
                    } else if is_history {
                        self.open_history_page();
                    } else if is_start {
                        self.open_new_tab(None);
                    } else {
                        self.open_new_tab(Some(&url));
                    }
                }
            }
            tabcmd::TabCommand::ReloadTab { tab } => self.reload_tab(*tab),
            tabcmd::TabCommand::PinToggle { tab } => {
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == *tab) {
                    t.pinned = !t.pinned;
                }
                // Pinned tabs gather at the strip's left.
                self.tabs.sort_by_key(|t| (!t.pinned, t.parked));
                self.mark_session_dirty();
                self.push_state(true);
            }
            tabcmd::TabCommand::MuteToggle { tab } => {
                let mut muted = false;
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == *tab) {
                    t.muted = !t.muted;
                    muted = t.muted;
                }
                set_tab_muted(self, *tab, muted);
                self.push_state(true);
            }
            tabcmd::TabCommand::BookmarkTab { tab } => {
                if let Some(t) = self.tabs.iter().find(|t| t.id == *tab) {
                    let url = t.url.clone();
                    let title = t.title.clone();
                    if is_web_url(&url) && !self.nav.is_bookmarked(&url) {
                        self.nav.toggle_bookmark(&url, &title, wall_now_ms());
                        self.nav_rev += 1;
                        self.save_nav();
                        self.push_nav_to_start_tabs(false);
                        self.set_shell_notice_success("bookmark", "Tab bookmarked");
                    }
                }
            }
        }
    }

    /// Reopen the most recently closed tab (Ctrl+Shift+T,
    /// the tab menu's row). An empty stack is a logged
    /// no-op: nothing closed, nothing happens, and the log
    /// says why.
    fn reopen_closed_tab(&mut self) {
        let Some(entry) = self.closed_tabs.pop() else {
            log::info("tab reopen: closed-tab stack empty; nothing to reopen");
            return;
        };
        self.closed_tab_ids.pop();
        self.open_closed_entry(entry);
    }

    /// Reopen ONE closed entry named by its stable id (a
    /// tab-search row click): the clicked row's entry, not
    /// the stack top. The stack type only pops, so the
    /// entries above the target lift off and settle back in
    /// order (the stack is capped at ten; the lift is
    /// trivial) and the id list moves in step.
    fn reopen_closed_at(&mut self, id: u64) {
        let Some(pos) = self.closed_tab_ids.iter().position(|&x| x == id) else {
            log::info("tab reopen: closed entry gone; nothing to reopen");
            return;
        };
        let mut lifted: Vec<(u64, tabcmd::ClosedTabEntry)> = Vec::new();
        while self.closed_tab_ids.len() > pos + 1 {
            let (Some(entry), Some(entry_id)) = (self.closed_tabs.pop(), self.closed_tab_ids.pop())
            else {
                break;
            };
            lifted.push((entry_id, entry));
        }
        let target = match (self.closed_tabs.pop(), self.closed_tab_ids.pop()) {
            (Some(entry), Some(_)) => Some(entry),
            _ => None,
        };
        for (entry_id, entry) in lifted.into_iter().rev() {
            self.closed_tabs.push(entry);
            self.closed_tab_ids.push(entry_id);
        }
        if let Some(entry) = target {
            self.open_closed_entry(entry);
        }
    }

    /// Open one closed entry (the shared tail of both
    /// reopen paths): an ordinary `add_tab` — fresh-tab
    /// reveal rules, the tab cap, and the URL allowlist all
    /// apply as for any new tab; a refusal (the cap, above
    /// all) puts the entry BACK on the stack rather than
    /// losing it. The position restore rides the one
    /// reorder path (`apply_tab_move`), so the record —
    /// view, history, root — moves as a unit like every
    /// other reorder.
    fn open_closed_entry(&mut self, entry: tabcmd::ClosedTabEntry) {
        log::info(&format!(
            "tab reopen: {} (closed at index {})",
            redact_url(&entry.url),
            entry.index
        ));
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
            self.closed_tab_ids.push(self.next_closed_tab_id);
            self.next_closed_tab_id += 1;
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

    /// One tab body from the CHROME: tab bodies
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

    /// Push the UI state snapshot to the chrome page.
    ///
    /// The gate is now a cheap hash over the primitive fields,
    /// computed BEFORE any construction; the snapshot (and its
    /// clones) is built only when the push will actually be sent,
    /// when forced, or when the one-shot focus hint rides it.
    fn push_state(&mut self, force: bool) {
        if self.nav_dirty
            && wall_now_ms().saturating_sub(self.nav_last_save_ms) >= NAV_SAVE_COALESCE_MS
        {
            self.flush_nav_save();
        }
        if self.session_dirty && wall_now_ms().saturating_sub(self.session_last_save_ms) >= 1000 {
            self.save_session_now();
        }
        if self.state_dirty
            && wall_now_ms().saturating_sub(self.state_last_save_ms) >= STATE_SAVE_COALESCE_MS
        {
            self.flush_state_save();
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
        // The star's filled state: the ACTIVE
        // tab's URL against the bookmark store.
        let bookmarked = self
            .active_tab()
            .is_some_and(|t| self.nav.is_bookmarked(&t.url));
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
            t.parked.hash(&mut hasher);
            t.pinned.hash(&mut hasher);
            t.muted.hash(&mut hasher);
        }
        self.find_open.hash(&mut hasher);
        self.find_case.hash(&mut hasher);
        self.find_count.hash(&mut hasher);
        self.find_active.hash(&mut hasher);
        self.active_zoom().to_bits().hash(&mut hasher);
        self.tab_search_open.hash(&mut hasher);
        self.help_open.hash(&mut hasher);
        self.site_panel_open.hash(&mut hasher);
        self.permission_prompt
            .as_ref()
            .map(|p| p.3)
            .hash(&mut hasher);
        self.fullscreen.hash(&mut hasher);
        self.window.is_maximized().hash(&mut hasher);
        self.closed_tab_ids.hash(&mut hasher);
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
        // Notice changes and failed-badge clears always arrive
        // with a FORCED push from the coordinator's effects,
        // so they need no hash here.
        self.downloads_panel_open.hash(&mut hasher);
        // Context menu: its presence, its tab and
        // its item count. (An open always arrives with a
        // forced push from its event arm; this keeps a
        // later unforced push honest about a menu that
        // closed or changed without one.)
        self.context_menu.is_some().hash(&mut hasher);
        if let Some(m) = &self.context_menu {
            m.tab.hash(&mut hasher);
            m.items.len().hash(&mut hasher);
        }
        // Tab menu: same treatment — presence, its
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
        {
            let lists = self
                .shield_lists
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lists.state.hash(&mut hasher);
            lists.have.hash(&mut hasher);
            lists.detail.hash(&mut hasher);
        }
        // The shell notice's seq — a new notice always
        // moves the signature.
        self.shell_notice.as_ref().map(|n| n.0).hash(&mut hasher);
        blocked_total.hash(&mut hasher);
        blocked_tab.hash(&mut hasher);
        lite_on.hash(&mut hasher);
        lite_blocked.hash(&mut hasher);
        // The site panel's Lite video line (designation /
        // watch shape of the active tab).
        self.active_tab()
            .map(|t| self.lite_video_state(t))
            .hash(&mut hasher);
        bookmarked.hash(&mut hasher);
        self.suggest_open.hash(&mut hasher);
        // Update flow: state, version, whole-percent
        // progress (so download ticks push), dialog and
        // banner visibility, and the persisted settings
        // the help row renders.
        {
            // Primitives only, like the rest of the
            // signature: building the snapshot here would
            // clone the notes blocks on every gated push.
            let (state, pct, error) = match &self.update_status {
                UpdateStatus::Idle => ("idle", 0, ""),
                UpdateStatus::Checking => ("checking", 0, ""),
                UpdateStatus::Available(_) => ("available", 0, ""),
                UpdateStatus::Downloading { done, total } => (
                    "downloading",
                    if *total > 0 {
                        u32::try_from((done.saturating_mul(100) / total).min(100)).unwrap_or(100)
                    } else {
                        0
                    },
                    "",
                ),
                UpdateStatus::Verifying => ("verifying", 100, ""),
                UpdateStatus::Staged(_) => ("staged", 100, ""),
                UpdateStatus::Failed(why) => ("failed", 0, why.as_str()),
                UpdateStatus::UpToDate => ("up_to_date", 0, ""),
            };
            state.hash(&mut hasher);
            pct.hash(&mut hasher);
            error.hash(&mut hasher);
            self.update_open.hash(&mut hasher);
            self.update_version().hash(&mut hasher);
            crate::updater::install_kind().managed().hash(&mut hasher);
            self.persist.update_auto_check.hash(&mut hasher);
            self.persist.update_dismissed_version.hash(&mut hasher);
            self.update_banner_visible_now().hash(&mut hasher);
        }
        let sig = hasher.finish();
        let focus_hint = self.pending_focus_addr;
        if !force && !focus_hint && sig == self.last_snap_sig {
            return;
        }
        self.pending_focus_addr = false;
        self.last_snap_sig = sig;
        let dl_snapshot = self.dl.snapshot();
        let dl_card = dl_snapshot.card.clone();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            data.downloads_card = dl_snapshot.card.clone();
        }
        let snap = Snap {
            tabs: self
                .tabs
                .iter()
                .filter(|t| !t.parked)
                .map(|t| TabSnap {
                    id: t.id,
                    title: t.title.clone(),
                    url: t.url.clone(),
                    loading: t.loading,
                    start: t.is_start,
                    failed: t.failed.is_some(),
                    proc_failed: t.proc_failed,
                    pinned: t.pinned,
                    muted: t.muted,
                })
                .collect(),
            active: self.active,
            theme: effective_theme(&self.persist.theme).to_string(),
            theme_pref: self.persist.theme.clone(),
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
                        shortcut: i.shortcut.map(std::string::ToString::to_string),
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
                        shortcut: i.shortcut.map(std::string::ToString::to_string),
                        enabled: i.enabled,
                        sep: i.sep,
                    })
                    .collect(),
            }),
            active_error,
            shield_on,
            shield_available: self.shield_available,
            shield_lists: self
                .shield_lists
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            shell_notice: self
                .shell_notice
                .as_ref()
                .map(|(seq, kind, text, success)| ShellNoticeSnap {
                    seq: *seq,
                    kind: kind.clone(),
                    text: text.clone(),
                    success: *success,
                }),
            blocked_total,
            blocked_tab,
            lite_on,
            lite_blocked,
            teleport: self.teleport.clone(),
            focus_addr: focus_hint,
            version: DISPLAY_VERSION,
            find_open: self.find_open,
            find_case: self.find_case,
            find_count: self.find_count,
            find_active: self.find_active,
            zoom: self.active_zoom(),
            tab_search_open: self.tab_search_open,
            help_open: self.help_open,
            closed_tabs: self
                .closed_tabs
                .entries_newest_first()
                .into_iter()
                .zip(self.closed_tab_ids.iter().rev())
                .map(|(e, id)| ClosedTabSnap {
                    id: *id,
                    title: e.title,
                    url: e.url,
                })
                .collect(),
            site_panel_open: self.site_panel_open,
            site: self.active_tab().and_then(|t| {
                origin_of(&t.url).map(|origin| SiteSnap {
                    shield_off: self.shield.site_exempt(&origin),
                    lite_off: self.lite.site_exempt(&origin),
                    lite_video: self.lite_video_state(t),
                    zoom: self.active_zoom(),
                    origin,
                })
            }),
            permission: self
                .permission_prompt
                .as_ref()
                .map(|(_, origin, kind, token)| PermissionSnap {
                    origin: origin.clone(),
                    kind: kind.clone(),
                    token: *token,
                }),
            security: self
                .active_tab()
                .map(|t| security_state(&t.url, t.is_start || t.is_downloads || t.is_history))
                .unwrap_or("internal"),
            fullscreen: self.fullscreen || self.element_fullscreen,
            maximized: self.window.is_maximized(),
            update: self.update_snap(),
        };
        let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
        if snap.themes.is_some() {
            self.themes_sent = true;
        }
        let _ = self
            .chrome
            .evaluate_script(&format!("window.__pico&&window.__pico({json})"));
        // This sits in push_state's non-gated region (past the
        // signature early-return): the gate above hashes the
        // dl backend version, so download ticks — speed
        // changes included — pass it and the card updates at
        // the popover's cadence, while a fully idle push_state
        // never reaches here. The card JSON is never logged:
        // `newest_name` is the user's own download name on his
        // own start page — page content, not log content.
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
        // The start page's Bookmarks + Recent sections:
        // pushed live to every start tab, gated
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
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        data.theme = effective_theme(&self.persist.theme).to_string();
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
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    /// Push the "other listeners" aggregate to live start tabs:
    /// one muted count line, never per-port cards.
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

    /// Push the Recents section's visibility to live start tabs:
    /// the bool is a literal from our own state, safe to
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

    /// Push the savings band's figures to live start tabs.
    /// Signature-gated like the chrome snapshot: the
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
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    /// The ONE live theme channel: every internal page (start +
    /// downloads) receives theme changes ONLY through this push
    /// — the versioned payload
    /// `{"v":1,"mode":"dark"|"light","palette":"<id>"}` handed
    /// to `window.__picoTheme`.
    fn push_theme_to_internal_tabs(&mut self) {
        let theme = effective_theme(&self.persist.theme).to_string();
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

    /// The Downloads page's one data shape: the coordinator's
    /// snapshot JSON — the frozen `DlSnapshot` fields verbatim.
    /// One snapshot is also more correct: the signature and the
    /// payload now describe the same instant.
    fn downloads_snapshot_json_of(snap: &pico_core::core::dlcoord::DlSnapshot) -> String {
        serde_json::to_string(snap).unwrap_or_else(|_| "{}".to_string())
    }

    /// Signature-gated on (snapshot version, settings tuple)
    /// unless forced, like the start pages' pushes.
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
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    /// Open the Downloads page: focus its tab when one exists,
    /// otherwise create it.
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
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id);
                }
            }
        }
        self.push_downloads_page(true);
    }

    fn save_nav(&mut self) {
        self.nav_dirty = true;
        if wall_now_ms().saturating_sub(self.nav_last_save_ms) >= NAV_SAVE_COALESCE_MS {
            self.flush_nav_save();
        } else {
            // Idle flush: land the coalesced write even
            // if no further shell beat arrives.
            self.arm_nav_save_timer();
        }
    }

    /// Write the nav store NOW if a coalesced save is
    /// pending: the flush half of
    /// `save_nav`, called by the coalesce check itself,
    /// by `push_state` when the window has expired, and
    /// unconditionally at the clean-exit points (tab
    /// close, WinClose, CloseRequested) so a clean exit
    /// never loses a record.
    fn flush_nav_save(&mut self) {
        if !self.nav_dirty {
            return;
        }
        // The adopting save — on success
        // `self.nav` becomes the merged, sanitized store
        // that was written, which is what licenses the
        // stat-guard fast path's direct write next time
        // (see `core::navstore::save_merged_adopt`).
        // The dirty flag clears only on a landed write: a
        // failed save stays dirty so the next coalesce window
        // (and the clean-exit flush) retries it instead of
        // losing the records. The attempt time still stamps,
        // so a broken disk is retried at coalesce cadence,
        // never in a hot loop.
        self.nav_last_save_ms = wall_now_ms();
        match navstore::save_merged_adopt(&navstore::nav_path(), &mut self.nav, wall_now_ms()) {
            Ok(()) => {
                self.nav_dirty = false;
                self.nav_save_arm_seq = 0;
            }
            Err(e) => {
                log_nav_save_failure(&e);
                // Stay dirty AND re-arm: the retry must
                // not wait for an unrelated shell beat.
                self.nav_save_arm_seq = 0;
                self.arm_nav_save_timer();
            }
        }
    }

    /// The favicon URI map for the nav payloads:
    /// preload the cache for every bookmarked /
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

    /// The start surface's icon map:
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

    /// The History page's one data shape: the full entry list
    /// as `{entries: [...]}` — the page's stored init data and
    /// every full `__picoSetHistory` push.
    /// History payload + the icon map it was built with,
    /// so a push never builds the map twice (the map
    /// clones every icon data URI; at the cache cap that
    /// was the push's dominant cost, paid twice).
    fn history_init_json(&mut self) -> (String, std::collections::HashMap<String, String>) {
        let icon_map = self.nav_icon_map();
        let json = navstore::history_payload_json(&self.nav.history, &icon_map, None);
        (json, icon_map)
    }

    /// Push the History page's data to every live history tab.
    /// Signature-gated on the serialized payload unless forced,
    /// like the downloads page's push; whenever the JSON is
    /// rebuilt the shared init data is refreshed with it, so a
    /// fresh page load renders current data.
    fn nav_push_sig(&self) -> u64 {
        (self.nav_rev << 32) | self.icon_rev
    }

    fn push_history_page(&mut self, force: bool) {
        let sig = self.nav_push_sig();
        if !force && sig == self.last_hist_page_sig {
            return;
        }
        self.last_hist_page_sig = sig;
        let (json, icon_map) = self.history_init_json();
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            data.history_init = json.clone();
            data.history_init_ready = true;
            data.nav_history = self.nav.history.clone();
            data.icon_uris = icon_map;
        }
        let safe = json.replace("</", "<\\/");
        // Perf: only the ACTIVE history tab receives the
        // push. The shared init mirror above is refreshed
        // either way, so a fresh serve is current too.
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

    /// Open the History page: focus its tab when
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
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id);
                }
            }
        }
        self.push_history_page(true);
    }

    /// Push the start page's Bookmarks + Recent data to
    /// every live start tab, and refresh the
    /// shared mirrors `render_start` bakes into INIT.
    /// Signature-gated on the serialized payloads unless
    /// forced, like the Downloads-card push in
    /// `push_state`.
    fn push_nav_to_start_tabs(&mut self, force: bool) {
        let sig = self.nav_push_sig();
        if !force && sig == self.last_nav_sig {
            return;
        }
        // With no live start tab there is nobody to push to
        // — early-out BEFORE building any JSON or cloning
        // the bookmark/recent mirrors. The signature is NOT
        // consumed and the mirror is marked dirty: the
        // mirror is rebuilt when a start surface actually
        // appears — `add_tab` force-pushes before a new
        // start tab's view is built (so its serve-time INIT
        // bake reads the fresh mirror), `activate`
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
        let bookmarks = navstore::bookmarks_payload_json(&self.nav.bookmarks, &icon_map);
        let recent =
            navstore::recent_payload_json(self.nav.recent(navcmd::RECENT_TILES), &icon_map);
        {
            let mut data = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    /// store. Called through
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
        // Visits to Pico's own file-server pages
        // (per-session port + root token URLs) are not
        // history — the entry would be a dead link next
        // session, and the start page's Recent list must
        // not fill with them.
        if self.server.root_id_for_url(url).is_some()
            || pico_core::core::server::is_served_url(url, self.server.port())
        {
            return;
        }
        // Verdict-less flush records pass `None` and count as
        // proven, never hidden.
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
    /// already-settled title into the new entry:
    /// every `PendingVisit` record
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
    /// entry: called from the title channels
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

    /// Toggle the ACTIVE tab's bookmark: the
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
            // Other unrecordable shapes (internal pages, local
            // files) stay log-only.
            if url_has_userinfo(&url) || tabcmd::has_persisted_secret(&url) {
                self.set_shell_notice(
                    "bookmark-secret",
                    "The address carries a secret, so it isn't saved.",
                );
            }
            return;
        }
        // The doc above always promised a failed tab is a
        // logged no-op, but only the recordability check
        // ran — a failed tab (no view) bookmarked its
        // dead URL, and a tab still loading bookmarked
        // the PREVIOUS page's URL wearing the previous
        // page's title, which then stuck (titles only
        // update history entries, never bookmarks).
        if tab.view.is_none() || tab.loading {
            log::info(&format!(
                "nav command: action=bookmark-toggle decision=skip reason=not-settled url={}",
                redact_url(&url)
            ));
            return;
        }
        // Pico's own file- server pages carry a per-session
        // port + root token — a bookmark of one is a dead link
        // next session.
        if self.server.root_id_for_url(&url).is_some()
            || pico_core::core::server::is_served_url(&url, self.server.port())
        {
            log::info(&format!(
                "nav command: action=bookmark-toggle decision=skip reason=server-root url={}",
                redact_url(&url)
            ));
            return;
        }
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
            // Same notice as the secret-bearing early refusal
            // above.
            self.set_shell_notice(
                "bookmark-secret",
                "The address carries a secret, so it isn't saved.",
            );
        } else if outcome == navstore::BookmarkOutcome::Added {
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
                let payload = navstore::history_payload_json(&entries, &icon_map, Some(query));
                let safe = payload.replace("</", "<\\/");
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
                // The stack and pending-visit clears run even
                // when stored history is already empty: an
                // explicit clear must not leave Ctrl+Shift+T
                // able to resurrect pages the user just cleared.
                let had_history = !self.nav.history.is_empty();
                if had_history {
                    self.nav.clear_history(wall_now_ms());
                    self.nav_rev += 1;
                }
                // Clear History also clears the closed-tab
                // stack — the session's revisitable list of
                // closed pages must not survive an explicit
                // clear. Per-tab back/forward stacks STAY:
                // that is the mainstream convention (a clear
                // empties the stored history, not the live
                // session's traversal state) — recorded here
                // as a deliberate decision.
                self.closed_tabs.clear();
                self.closed_tab_ids.clear();
                // Visits still pending their verdict
                // at the clear belong to the cleared history —
                // drop every tab's pending candidates now, so
                // a later flush cannot record them past the
                // watermark.
                for t in &mut self.tabs {
                    let _ = t.pending_visit.flush_all();
                }
                if had_history {
                    self.save_nav();
                    self.push_history_page(true);
                    self.push_nav_to_start_tabs(false);
                }
            }
            C::SuggestionsQuery { query } => {
                let items = self
                    .nav
                    .suggestions(query, wall_now_ms(), navcmd::SUGGESTION_LIMIT);
                // Each row's favicon rides along as
                // its host's cached `data:` URI (or null —
                // the chrome keeps the kind glyph then).
                self.icons.preload(items.iter().map(|s| s.url.as_str()));
                // Local answer (calculator / units) and the
                // go-row verdict ride the same payload: the
                // chrome renders the answer row first and
                // labels the go row truthfully.
                let answer = pico_core::core::answer::local_answer(query);
                let go_kind = match parse_input(query) {
                    Some(Target::Url(_)) => "url",
                    Some(Target::File(_)) => "file",
                    None => "search",
                };
                let payload = serde_json::json!({
                    "query": query,
                    "answer": answer.as_ref().map(|a| serde_json::json!({
                        "text": a.text,
                        "detail": a.detail,
                    })),
                    "goKind": go_kind,
                    "items": items.iter().map(|s| serde_json::json!({
                        "url": s.url,
                        "title": s.title,
                        "kind": match s.kind {
                            navstore::SuggestionKind::Bookmark => "bookmark",
                            navstore::SuggestionKind::History => "history",
                        },
                        "icon": self.icons.cached_uri_for_url(&s.url)
                            .map_or(serde_json::Value::Null, serde_json::Value::String),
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
            C::BookmarksExport => {
                let marks: Vec<(String, String, u64)> = self
                    .nav
                    .bookmarks
                    .iter()
                    .map(|b| (b.url.clone(), b.title.clone(), b.added_at))
                    .collect();
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Export bookmarks")
                    .set_file_name("pico-bookmarks.html")
                    .add_filter("Bookmark file", &["html"])
                    .save_file()
                {
                    let html = pico_core::core::bookmarkio::export_bookmarks_html(&marks);
                    match std::fs::write(&path, html) {
                        Ok(()) => self.set_shell_notice_success(
                            "bookmark",
                            &format!(
                                "Exported {}",
                                count_label(marks.len(), "bookmark", "bookmarks")
                            ),
                        ),
                        Err(e) => {
                            log::error(&format!("bookmark export failed: {e}"));
                            self.set_shell_notice("bookmark", "Bookmark export failed");
                        }
                    }
                }
            }
            C::BookmarksImport => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Import bookmarks")
                    .add_filter("Bookmark file", &["html", "htm"])
                    .pick_file()
                {
                    let read = std::fs::metadata(&path)
                        .ok()
                        .filter(|m| m.len() <= pico_core::core::bookmarkio::MAX_IMPORT_BYTES as u64)
                        .and_then(|_| std::fs::read_to_string(&path).ok());
                    match read {
                        Some(html) => {
                            let incoming =
                                pico_core::core::bookmarkio::import_bookmarks_html(&html);
                            let incoming_len = incoming.len();
                            // One block import in file order
                            // (distinct stamps, screening,
                            // dedupe, cap, tombstone supersede
                            // inside NavStore); a per-entry
                            // toggle loop reversed the order.
                            let added = self.nav.import_bookmarks(&incoming, wall_now_ms());
                            if added > 0 {
                                self.nav_rev += 1;
                                self.save_nav();
                                self.push_nav_to_start_tabs(true);
                            }
                            self.set_shell_notice_success(
                                "bookmark",
                                &bookmark_import_notice(added, incoming_len - added),
                            );
                        }
                        None => {
                            self.set_shell_notice("bookmark", "Could not read that file");
                        }
                    }
                }
            }
            C::HistoryClearRange { range } => {
                let span_ms = match range.as_str() {
                    "hour" => 3_600_000u64,
                    "day" => 86_400_000,
                    "week" => 604_800_000,
                    _ => 2_592_000_000,
                };
                let now = wall_now_ms();
                let cutoff = now.saturating_sub(span_ms);
                let removed = self.nav.clear_history_range(cutoff, now);
                // Save unconditionally: the cleared-interval
                // record must reach disk even when nothing
                // was removed locally, or a stale second
                // window resurrects its copies on merge.
                self.nav_rev += 1;
                self.save_nav();
                if removed > 0 {
                    self.push_history_page(true);
                    self.push_nav_to_start_tabs(false);
                }
                self.set_shell_notice_success(
                    "history",
                    &format!(
                        "Cleared {}",
                        count_label(removed, "history entry", "history entries")
                    ),
                );
            }
        }
    }

    /// One nav body from the CHROME: nav bodies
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

    /// One nav body from a CONTENT page — the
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
    /// NOW: whether the capture's tab still exists,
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

    /// Execute the coordinator's effects: the ONE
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
                    self.teleport = None;
                    self.teleport_version += 1;
                    self.teleport_panel_open = false;
                    self.palette_panel_open = false;
                    // A panel opening supersedes the context
                    // menu, as the menu supersedes it.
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
        // Relayout when the price moved during this batch.
        if self.dl_notice_open() != notice_was_open
            || (self.downloads_panel_open && self.dl_popover_h() != popover_h_before)
        {
            self.layout();
        }
        self.arm_dl_notice_timer();
    }

    /// Execute ONE tab fate: the tab-side action a landed
    /// capture decided.
    fn exec_dl_fate(&mut self, tab_id: u64, fate: pico_core::core::dlcoord::TabFate) {
        use pico_core::core::dlcoord::TabFate;
        match fate {
            TabFate::None => {}
            TabFate::RestoreTo(url) => {
                // The fate log line sits AFTER this early
                // return, at the point of commitment below —
                // a missing tab restores nothing, so it must
                // not claim a restore. (fate_step already
                // revalidated the tab alive, so this path is
                // defensive only.)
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
                // Exactly one fate line per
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
                        // The fate line fires only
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
                // Exactly one fate line per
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

    /// Arm the notice expiry timer: after effects execute, if
    /// the coordinator's notice is open and no timer was armed
    /// for its sequence yet, spawn the one-shot sleep thread
    /// (the cookie timeout's pattern) that posts
    /// `DownloadNoticeExpired`.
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

    /// One downloads body from the CHROME: the dl
    /// bodies ride the chrome transport, so the (boot, req)
    /// dedupe guards them exactly like `Command` envelopes
    /// (a transport double-fire must not double-apply a
    /// downloads verb). Parse via the frozen dlcmd parser
    /// over the normalized body; a denial writes exactly
    /// one log line — no silent drop.
    fn on_chrome_dl_body(&mut self, raw: &str) {
        // The envelope is mandatory on this transport. Pico's
        // own chrome JS always sends a valid envelope
        // (`send()` sets v/boot/req after the payload merge),
        // so an envelope-less body is dropped like a parse
        // failure.
        let Some((boot, req)) = dl_envelope_id(raw) else {
            log::info("downloads command dropped (missing chrome envelope)");
            return;
        };
        {
            // The dedupe consults the command only for its
            // Ready-ness (boot adoption); a non-Ready placeholder
            // preserves the strict rule that a fresh boot's count
            // starts at its first Ready. The downloads PAGE
            // surface has no dedupe and kept working, which is why
            // the dead chrome surface shipped unnoticed.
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
                // The per-verb surface table is a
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
    /// Mark the state store dirty and write it at most once
    /// per [`STATE_SAVE_COALESCE_MS`]. The write itself is
    /// [`Self::flush_state_save`]; the clean-exit paths
    /// force that write so nothing is lost.
    fn save_state(&mut self) {
        self.state_dirty = true;
        // The in-memory shared mirror (theme, palette, recents,
        // stats) is cheap and must stay current for the start
        // page's next serve — only the DISK write is coalesced.
        // Before, `sync_shared` rode the write, so coalescing
        // would have delayed a theme or recents change until
        // the flush.
        self.sync_shared();
        if wall_now_ms().saturating_sub(self.state_last_save_ms) >= STATE_SAVE_COALESCE_MS {
            self.flush_state_save();
            return;
        }
        self.arm_state_save_timer();
    }

    /// Arm the one-shot `StateSaveDue` timer if none is armed.
    /// The sequence makes a superseded timer a no-op.
    fn arm_state_save_timer(&mut self) {
        if self.state_save_arm_seq != 0 {
            return;
        }
        self.state_save_arm_seq += 1;
        let seq = self.state_save_arm_seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(STATE_SAVE_COALESCE_MS));
            let _ = proxy.send_event(UserEvent::StateSaveDue { seq });
        });
    }

    /// Write `state.json` NOW whether or not a coalesced
    /// save is pending. The clean-exit paths call this:
    /// geometry, permission answers and lifetime stats
    /// mutate `persist` (or its live owners) without
    /// marking dirty, and the unconditional exit save is
    /// their only route to disk — a dirty-gated flush
    /// silently dropped them on every clean exit that
    /// followed no recent `save_state` action.
    fn flush_state_save_forced(&mut self) {
        self.state_dirty = true;
        self.flush_state_save();
    }

    /// Write `state.json` NOW if a coalesced save is pending.
    /// The full load-merge-write: re-read the on-disk state
    /// through the checked loader, merge against the startup
    /// baseline, save the merged value, and adopt it as both
    /// the in-memory state and the new baseline.
    fn flush_state_save(&mut self) {
        if !self.state_dirty {
            return;
        }
        self.state_last_save_ms = wall_now_ms();
        self.persist.shield_on = self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        self.persist.lite_on = self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        // Per-site settings ride every save from their live
        // owners (zoom map, runtime exemption sets,
        // permission memory).
        let mut zoom: Vec<(String, u32)> = self
            .zoom_by_origin
            .iter()
            .map(|(o, f)| (o.clone(), (f * 1000.0).round() as u32))
            .collect();
        zoom.sort();
        self.persist.zoom_by_origin = zoom;
        self.persist.shield_exempt_origins = self.shield.exempt_origins();
        self.persist.lite_exempt_origins = self.lite.exempt_origins();
        self.persist.permission_answers = permission_memory_snapshot();
        self.persist.stats = self.stats.lifetime();
        self.persist.blocked_total = self.persist.stats.shield.blocked;
        // Pre-merge snapshot: the merge may fold in a peer
        // process's stats increments, and the live book
        // (which the next save reads back) must adopt that
        // delta or the peer's counts vanish on the next
        // save. Applied below, only on a landed write.
        let stats_snapshot = self.persist.stats;
        let (merged, landed) = save_state_snapshot_merged(
            &pstore::state_path(),
            &self.persist_baseline,
            &self.persist,
        );
        self.persist = merged.clone();
        // Resync the LIVE owners from the merged persist:
        // the merge may have adopted a peer process's
        // shield/lite toggle, zoom, exemptions, or
        // permission answers, and the next save overwrites
        // those persist fields FROM the live owners — a
        // stale owner would silently revert the peer.
        self.resync_live_owners_from_persist();
        // The baseline advances only on a landed write: a
        // failed save must not mark unsaved values as the
        // merge baseline (the next save would then treat
        // them as already-on-disk and lose them). The dirty
        // flag clears only on a landed write, so a failed
        // save is retried at the coalesce cadence instead of
        // being silently dropped.
        if landed {
            self.stats.apply_merge_delta(&stats_snapshot, &merged.stats);
            self.persist_baseline = merged;
            self.state_dirty = false;
            self.state_save_arm_seq = 0;
        } else {
            // A failed write stays dirty and re-arms, so the
            // retry happens at the coalesce cadence instead of
            // stalling until some unrelated save_state call.
            self.state_save_arm_seq = 0;
            self.arm_state_save_timer();
        }
        self.sync_shared();
    }

    /// Reload every live owner that `flush_state_save`
    /// writes back into `persist` (zoom map, Shield/Lite
    /// exemption sets, permission memory, Shield/Lite
    /// on-flags) from the current `persist` — startup
    /// seeding's shape, run after a merge adoption.
    /// Identity when the merge changed nothing.
    fn resync_live_owners_from_persist(&mut self) {
        self.zoom_by_origin = zoom_map_from_persist(&self.persist.zoom_by_origin);
        self.shield
            .set_exempt_origins(self.persist.shield_exempt_origins.clone());
        self.lite
            .set_exempt_origins(self.persist.lite_exempt_origins.clone());
        permission_memory_load(&self.persist.permission_answers.clone());
        if self.persist.shield_on != self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            let on = self.persist.shield_on;
            self.apply_shield_on(on);
        }
        if self.persist.lite_on != self.lite.on.load(std::sync::atomic::Ordering::Relaxed) {
            let on = self.persist.lite_on;
            self.apply_lite_on(on);
        }
        // A peer's zoom change for the active origin
        // applies now, not on the next activation.
        self.apply_zoom_for_tab(self.active);
    }

    /// The Shield's lists finished compiling: pages
    /// that loaded before the cosmetic script existed get it
    /// pushed now (later loads of doc-start-less tabs are handled
    /// in on_page_load), and the shell learns the blocked counts.
    fn on_shield_ready(&mut self) {
        // ShieldReady is now sent ONLY when an engine
        // actually installed (the acquire thread's
        // contract) — so this log line is true, and the
        // snapshot's shield_available flips with it.
        self.shield_available = self.shield.engine_snapshot().is_some();
        if self.shield_available && self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            log::info("shield: engine active");
        } else if self.shield_available {
            log::info("shield: engine installed, Shield off");
        } else {
            log::error("shield: lists unavailable — Shield is NOT protecting this session yet");
        }
        if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(script) = self.shield.document_script() {
                let gen = self.shield_generation(&script);
                let wrapped = wrapped_shield_script(gen, &script);
                for t in &self.tabs {
                    // Tabs with no document script get it now;
                    // tabs carrying an OLDER generation (a
                    // partial engine's script) get the newer
                    // one pushed into the live document too —
                    // its wrapper disarms the older payload.
                    // Tabs already current need nothing.
                    if t.is_start || (t.doc_start_script && t.shield_doc_start_gen == gen) {
                        continue;
                    }
                    if let Some(v) = t.view() {
                        let _ = v.evaluate_script(&wrapped);
                    }
                }
                // Future documents of those tabs get the
                // script at document start, not load finish.
                self.register_shield_doc_start(&script);
            }
        }
        self.push_state(true);
    }

    /// Scriptlet prune reports: log a capped sample — `shield
    /// prune: host=<page host> path=<p> n=<count>` — so
    /// pico.log carries positive proof the scriptlet layer
    /// stripped ad data. It now carries the same sender
    /// discipline as `on_lite_chosen` / `on_shield_pruned`,
    /// verbatim in shape: the Shield engine on, a live content
    /// tab (never the start tab), currently on a PUBLIC origin.
    /// (The parse layer's credential-shaped-head drop is core's
    /// half of the gate; this gate is the shell's half.)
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

    /// A tab's Lite gate designated its chosen video.
    /// The report is a payload-free hint from page
    /// context — any page can post it — so it is honored only
    /// when the sender is exactly what the gate runs on: a live
    /// content tab (never the start tab, whose privileged
    /// channel this is not), currently on a PUBLIC origin, with
    /// Lite on. The flag's only effect is as a `filterpipe`
    /// fact; the first designation per document logs one line.
    /// The site panel's Lite video line for one tab: what
    /// Lite is actually doing to this page's video right now.
    fn lite_video_state(&self, tab: &Tab) -> &'static str {
        if !self.lite.on.load(std::sync::atomic::Ordering::Relaxed) {
            return "";
        }
        if let Some(origin) = origin_of(&tab.url) {
            if self.lite.site_exempt(&origin) {
                return "";
            }
        }
        if pico_core::core::filterpipe::classify_origin(&tab.url)
            != pico_core::core::filterpipe::OriginClass::Public
        {
            return "";
        }
        if self.lite.is_chosen(tab.id) || self.shield.page_watch_shaped(tab.id) {
            "Video allowed on this page"
        } else {
            "Previews blocked — tap a video to play it"
        }
    }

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
        // The site panel's Lite line reads the designation.
        self.push_state(false);
    }

    /// Same sender discipline as `on_lite_chosen`; the effect
    /// is only clearing the host mirror, so the tab's chosen
    /// Media exemption drops.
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
        self.push_state(false);
    }

    /// A measured prune report. The figures come from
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

    /// Convert a content tab into the start tab in place:
    /// the mirror image of `convert_start_tab`.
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
        self.set_tab_root(idx, None);
        // A downloads tab converting to start
        // leaves the downloads classification too.
        self.live_downloads_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tab_id);
        // Same for a history tab.
        self.live_history_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tab_id);
        // The tab's one-shot navigation expectation and
        // userinfo adoption marker die with the
        // conversion too — the start page this tab
        // becomes must not inherit a
        // credentialed-navigation blessing minted for the
        // page it was. Mirrors `close_tab`'s removals.
        self.expected_nav
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tab_id);
        self.userinfo_adopt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tab_id);
        self.live_start_tabs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        self.mark_session_dirty();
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
            // rebuild it for the start page.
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
    /// Register the Shield document script at document
    /// start on every view that does not carry THIS
    /// generation yet (built before the lists compiled,
    /// with the Shield off, or under a partial engine whose
    /// script the full set has since replaced).
    /// Registration is permanent — an older generation
    /// cannot be unregistered — so the script rides its
    /// generation wrapper, which disarms the older payload
    /// in every future document. The load-finish push stays
    /// for tabs whose `doc_start_script` is false.
    fn register_shield_doc_start(&mut self, script: &std::sync::Arc<String>) {
        let gen = self.shield_generation(script);
        let wrapped = wrapped_shield_script(gen, script);
        for t in &mut self.tabs {
            if t.shield_doc_start_gen == gen {
                continue;
            }
            if let Some(v) = t.view() {
                attach_doc_start_script(v, t.id, "shield", &wrapped);
                t.shield_doc_start_gen = gen;
                t.doc_start_script = true;
            }
        }
    }

    /// Register the Lite play gate at document start on
    /// every view built without it (Lite off at build), so
    /// future documents designate before the player's first
    /// segment fetch instead of at load finish. Once per
    /// view, like the Shield registration.
    fn register_lite_doc_start(&mut self) {
        for t in &mut self.tabs {
            if t.lite_doc_start_script {
                continue;
            }
            if let Some(v) = t.view() {
                attach_doc_start_script(
                    v,
                    t.id,
                    "lite-gate",
                    pico_core::core::filterpipe::LITE_GATE_RUNTIME,
                );
                t.lite_doc_start_script = true;
            }
        }
    }

    fn toggle_shield(&mut self) {
        let now = !self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        self.apply_shield_on(now);
        self.save_state();
    }

    /// Apply a Shield on/off value to every live surface
    /// WITHOUT persisting — the toggle's body, shared with
    /// the state-merge resync (which adopts a peer's
    /// toggle and must not re-enter the save path).
    fn apply_shield_on(&mut self, now: bool) {
        self.shield
            .on
            .store(now, std::sync::atomic::Ordering::Relaxed);
        self.shield_wake.signal();
        log::info(&format!("shield: {}", if now { "on" } else { "off" }));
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
            let gen = self.shield_generation(&script);
            let wrapped = wrapped_shield_script(gen, &script);
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script("window.__picoShieldOff=0;");
                    let _ = v.evaluate_script("window.__picoCollapseOff=0;");
                    let _ = v.evaluate_script(&wrapped);
                }
            }
            // Views built while the Shield was off carry no
            // document-start script; register it now so their
            // future documents are covered from the start.
            self.register_shield_doc_start(&script);
        }
    }

    /// Flip Lite Mode. The flag is read per request by
    /// the shared handler, so the network flip is immediate for
    /// every tab; already-loaded heavy resources are not
    /// retroactively removed (a reload shows the full effect).
    /// Persists via save_state, like the Shield's flag.
    ///
    /// Turning off sets the gate's disarm flag on live
    /// documents (the play() wrapper passes through untouched
    /// from that line on) and, when the Shield is off too,
    /// disarms the collapse layer.
    fn toggle_lite(&mut self) {
        let now = !self.lite.on.load(std::sync::atomic::Ordering::Relaxed);
        self.apply_lite_on(now);
        self.save_state();
    }

    /// Apply a Lite on/off value to every live surface
    /// WITHOUT persisting (see `apply_shield_on`).
    fn apply_lite_on(&mut self, now: bool) {
        self.lite
            .on
            .store(now, std::sync::atomic::Ordering::Relaxed);
        // Designations reset on Lite toggle — the
        // gate resets its own state on re-arm, and the app-side
        // flags clear in step, in both directions.
        self.lite.clear_all_chosen();
        let shield_on = self.shield.on.load(std::sync::atomic::Ordering::Relaxed);
        // The sync count names only the views the document
        // layers can actually arm — public content tabs.
        let syncable = |t: &Tab| {
            !t.is_start
                && pico_core::core::filterpipe::classify_origin(&t.url)
                    == pico_core::core::filterpipe::OriginClass::Public
        };
        let mut synced = 0usize;
        if now {
            // The reset marker is how the gate tells a toggle
            // re-arm (full designation reset, matching the
            // host clear above) from a load-finish re-push
            // (designation preserved). It is consumed by the
            // runtime on entry, install or re-arm alike.
            let script = format!(
                "window.__picoLiteGateReset=1;\n{}",
                pico_core::core::filterpipe::lite_document_script()
            );
            for t in &self.tabs {
                if let Some(v) = t.view() {
                    let _ = v.evaluate_script("window.__picoCollapseOff=0;");
                    let _ = v.evaluate_script(&script);
                    if syncable(t) {
                        synced += 1;
                    }
                }
            }
            // Views built with Lite off carry no gate at
            // document start; register it for their future
            // documents.
            self.register_lite_doc_start();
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
    }

    /// Phone Teleport: resolve the active tab's URL for the
    /// phone and stash the payload for the next snapshot. Pure
    /// resolution lives in `core::teleport`; this method only
    /// supplies the platform facts (the tab URL, whether Pico's
    /// own server serves it, the LAN candidates) and logs the
    /// single mandated line with the host redacted per log laws.
    fn request_teleport(&mut self) {
        use pico_core::core::teleport::{choose_lan_ip_with_egress, resolve};
        self.palette_panel_open = false;
        self.downloads_panel_open = false;
        let Some(tab) = self.active_tab() else {
            return;
        };
        let url = tab.url.clone();
        let is_start = tab.is_start;
        let is_pico_served = pico_core::core::server::is_served_url(&url, self.server.port());
        let lan_ip = if is_start {
            None
        } else {
            // If enumeration yields nothing usable, the (already
            // usability- filtered) egress is the fallback.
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
        // A URL beyond QR capacity keeps the panel honest: no
        // matrix, the note says why, the text stays copyable.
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
            url: resolved.url.unwrap_or_default(),
            note,
            matrix,
        });
        self.teleport_version += 1;
        // Grow the chrome overlay so the panel has somewhere to
        // paint (the content rect does not move).
        if !self.teleport_panel_open {
            // A panel opening supersedes the context menu,
            // as the menu supersedes it.
            self.context_menu = None;
            self.teleport_panel_open = true;
            self.layout();
        }
        self.push_state(true);
    }

    /// Record the current window geometry into the persisted state.
    /// Called on Resized (so the in-memory value is always
    /// fresh) and again before the state file is written on close.
    /// A maximized window does not overwrite the stored restore size —
    /// only the flag moves.
    fn capture_geometry(&mut self) {
        // Fullscreen (F11 or an HTML5 element) and minimized
        // rects are not the windowed geometry: capturing one
        // would make it the restored size. Resized fires for
        // all three, so the guard lives here, at the one
        // capture point.
        if self.fullscreen || self.element_fullscreen || self.window.is_minimized() {
            return;
        }
        if self.window.is_maximized() {
            if let Some(w) = self.persist.window.as_mut() {
                w.maximized = true;
            } else {
                // No restore rect exists yet; use the current size.
                let sf = self.window.scale_factor().max(0.25);
                let size = self.window.inner_size();
                let w = ((f64::from(size.width) / sf) as u32).max(760);
                let h = ((f64::from(size.height) / sf) as u32).max(500);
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
            x: (f64::from(pos.x) / sf).round() as i32,
            y: (f64::from(pos.y) / sf).round() as i32,
            w: (f64::from(size.width) / sf).round() as u32,
            h: (f64::from(size.height) / sf).round() as u32,
            maximized: false,
        });
    }

    /// Open a filesystem path (file or directory) in a tab. Directories
    /// resolve to index.html; HTML files are always served through the
    /// static server (never file://), so relative assets and live
    /// reload work. The opening tab holds the root reference.
    /// The sensitive-root heads-up: opening a file from
    /// a sensitive folder serves the whole folder under
    /// the root-token URL — say so once per open, never
    /// silently. Non-blocking; the open proceeds.
    fn note_sensitive_root(&mut self, folder: &Path) {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);
        let windows_dir = std::env::var_os("WINDIR").map(PathBuf::from);
        if let Some(reason) = sensitive_root_reason(
            folder,
            home.as_deref(),
            &pstore::pico_dir(),
            windows_dir.as_deref(),
        ) {
            log::info(&format!(
                "open_path: serving {} ({}) — sensitive root, user notified",
                leaf_name(folder),
                reason
            ));
            self.set_shell_notice(
                "sensitive-root",
                &format!(
                    "Serving {reason} locally: other files in {} are reachable from this tab while it is open.",
                    leaf_name(folder)
                ),
            );
        }
    }

    fn open_path(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(OpenResolveError::UnsafePath) => {
                log::error(&format!(
                    "open_path: refusing network/device path {}",
                    leaf_name(path)
                ));
                return;
            }
            Err(OpenResolveError::CannotResolve(why)) => {
                log::error(&format!(
                    "open_path: cannot resolve {}: {why}",
                    leaf_name(path)
                ));
                return;
            }
            Err(OpenResolveError::NoParent) => {
                log::error(&format!(
                    "open_path: no parent folder for {}",
                    leaf_name(path)
                ));
                return;
            }
            Err(OpenResolveError::MissingFile(target)) => {
                log::error(&format!("open_path: no file at {}", leaf_name(&target)));
                return;
            }
        };
        let folder = resolved.folder;
        let rel = resolved.rel;
        let canonical = resolved.file;
        if self.tab_count_for_cap() >= MAX_TABS {
            log::error(&format!(
                "open_path: tab cap ({MAX_TABS}) reached; refusing to open {}",
                leaf_name(&canonical)
            ));
            // Same visible refusal as add_tab's.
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
                    leaf_name(&folder)
                ));
                return;
            }
        };
        ensure_watch(&mut self.watchers, &self.watch_tx, &self.server, root_id);
        let url = self.server.url_for(root_id, &rel);
        let id = self.add_tab(&url, false, true);
        if id > 0 {
            self.note_sensitive_root(&folder);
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

    /// open_path's background twin — same resolution and
    /// root registration, but the tab is created WITHOUT
    /// activation (Ctrl/middle-click on a start-page
    /// recent).
    fn open_path_background(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(e) => {
                log::error(&format!(
                    "open_path_background: cannot resolve {}: {e:?}",
                    leaf_name(path)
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
                    leaf_name(&folder)
                ));
                return;
            }
        };
        ensure_watch(&mut self.watchers, &self.watch_tx, &self.server, root_id);
        let url = self.server.url_for(root_id, &rel);
        let id = self.add_tab(&url, false, false);
        if id > 0 {
            self.note_sensitive_root(&folder);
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

    /// Convert the ACTIVE start tab into a content tab in place:
    /// an address-bar submission on a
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        // The conversion load below is a
        // shell-initiated load of user-typed text.
        self.expect_nav(id, url);
        // The conversion retires any Teleport
        // payload/panel naming the start page, immediately — not
        // whenever a later URL event happens to land.
        self.teleport = None;
        self.teleport_version += 1;
        self.teleport_panel_open = false;
        // The theme picker panel retires on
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
        self.mark_session_dirty();
        self.shield.set_page_url(id, url);
        self.shield.set_pending_main(id, url);
        if let Some(v) = self.tabs[idx].view() {
            let _ = v.load_url(url);
            let _ = v.focus();
        } else {
            // A FAILED start tab converts
            // its record but has no view to load into — the
            // Retry existed only on the content-tab arm.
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

    /// The file-target half of the conversion:
    /// resolve + register exactly like `open_path`, then convert
    /// the start tab onto the served URL instead of opening a
    /// new tab.
    fn convert_start_tab_to_file(&mut self, path: &Path) {
        let resolved = match resolve_open_target(path) {
            Ok(r) => r,
            Err(e) => {
                log::error(&format!("convert: cannot open {}: {e:?}", leaf_name(path)));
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
                    leaf_name(&folder)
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
        self.note_sensitive_root(&folder);
        pstore::push_recent(&mut self.persist, &canonical.to_string_lossy());
        self.save_state();
        self.push_recents_to_start_tabs();
    }

    /// Record the one-shot navigation expectation for a
    /// shell-initiated load: the NEXT
    /// navigation event for `tab` — and only that one — may
    /// carry userinfo if it is exactly `url`. See the
    /// `expected_nav` field.
    fn expect_nav(&self, tab: u64, url: &str) {
        let mut slot = self
            .expected_nav
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.insert(tab, url.to_string());
    }

    fn navigate_active(&mut self, input: &str) {
        // Any address-bar submission retires the
        // suggestions dropdown: the chrome closes
        // its painting on blur, the app drops the rect
        // claim here so no route can strand it.
        if self.suggest_open {
            self.suggest_open = false;
            self.layout();
        }
        // The routing fix: a typed managed page —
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
        let active_is_start = self.active_tab().is_some_and(|t| t.is_start);
        // The start page's own URL typed into the address bar
        // means "home" — it must never enter the route table.
        // Home semantics already exist: go_home().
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
                            // User-typed text loaded in place —
                            // record the one-shot expectation
                            // before loading.
                            self.expect_nav(tab_id, &url);
                            if let Some(tab) = self.tab_mut(tab_id) {
                                tab.typed_next = true;
                            }
                            if let Some(tab) = self.tab_mut(tab_id) {
                                // A fresh navigation pre-empts any
                                // pending back/forward intent.
                                tab.hist.cancel_pending();
                            }
                            let has_view = self.tab_mut(tab_id).is_some_and(|t| t.view.is_some());
                            if has_view {
                                if let Some(tab) = self.tab_mut(tab_id) {
                                    if let Some(v) = tab.view() {
                                        let _ = v.load_url(&url);
                                        let _ = v.focus();
                                    }
                                }
                            } else {
                                // Retarget the tab record first (the same
                                // write convert_start_tab makes), then
                                // take Reload's retry path, which builds
                                // the view for the NEW URL.
                                if let Some(tab) = self.tab_mut(tab_id) {
                                    tab.urlstate = UrlState::with_url(&url);
                                    tab.url = url.clone();
                                    tab.title = String::new();
                                    tab.hist = TabHistory::new();
                                }
                                if self.teleport_panel_open {
                                    self.teleport = None;
                                    self.teleport_version += 1;
                                    self.teleport_panel_open = false;
                                    self.layout();
                                }
                                self.mark_session_dirty();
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
                // The refusal is visible and the typed text
                // survives: the chrome keeps the draft when
                // the snapshot address does not change, and
                // the notice says why nothing happened.
                self.set_shell_notice(
                    "address",
                    "That address can't be opened — check it and try again",
                );
            }
        }
    }

    fn go_home(&mut self) {
        // With no real start tab, Home goes through the
        // new-tab funnel, which ADOPTS the spare through the
        // front door.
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
        // Never stack a second intent on a pending one — the
        // single pending slot cannot represent both, and the
        // eventual landing would reconcile against the wrong
        // direction's branch. …unless the pending intent is
        // dead. Real landings arrive in the same event-loop
        // breath, so an intent older than INTENT_TTL_MS is
        // retired here — the user's re-click IS the expiry event
        // — and this click issues its own intent instead.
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
        if let Some(target) = &target_url {
            if url_has_userinfo(target) {
                self.expect_nav(id, target);
            }
        }
    }

    fn reload_active(&mut self) {
        let Some(tab) = self.active_tab() else { return };
        let id = tab.id;
        self.reload_tab(id);
    }

    /// Reload one tab by id, shared by the toolbar, F5 and
    /// the tab menu so all three behave the same: a failed
    /// (viewless) tab retries WebView creation instead of
    /// silently doing nothing, and a credentialed page
    /// re-arms the one-shot navigation expectation for its
    /// exact URL (see go()) — the navigation the reload
    /// triggers is the user's own act on their own typed URL.
    fn reload_tab(&mut self, id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id && !t.parked) else {
            return;
        };
        if pico_core::core::procfail::reload_must_recreate(tab.view.is_some(), tab.view_closed) {
            // A Closed controller reloads as a no-op; drop
            // the dead view and take the creation-retry
            // path, exactly like a viewless failed tab.
            if tab.view.is_some() {
                if let Some(t) = self.tab_mut(id) {
                    t.view = None;
                    t.view_closed = false;
                    t.failed = Some(
                        "the WebView2 browser process exited; the view was recreated".to_string(),
                    );
                }
            }
            self.retry_tab_view(id);
            return;
        }
        let current = tab.url.clone();
        if url_has_userinfo(&current) {
            self.expect_nav(id, &current);
        }
        if let Some(v) = self.tabs.iter().find(|t| t.id == id).and_then(|t| t.view()) {
            let _ = v.reload();
        }
    }

    /// Apply a palette chosen in the picker. Validated
    /// against the core table — an unknown id is logged and
    /// ignored, never persisted. The switch itself is the same
    /// discipline as the mode toggle: persist through the one
    /// save path, repaint every explicit background, push the
    /// theme to the internal tabs, and let the snapshot
    /// re-token the chrome. The theme law: internal
    /// pages (start + downloads) are themed live through the
    /// one `__picoTheme` channel; regular web pages are
    /// never touched.
    fn set_palette(&mut self, id: &str) {
        if !pico_core::core::themes::is_known_palette(id) {
            log::error(&format!("theme: unknown palette id refused: {id}"));
            return;
        }
        if self.persist.theme_id == id {
            self.push_theme_to_internal_tabs();
            self.push_state(true);
            return;
        }
        self.persist.theme_id = id.to_string();
        log::info(&format!("theme: palette set to {id}"));
        self.save_state();
        set_container_bg(&self.persist.theme_id, effective_theme(&self.persist.theme));
        let rgba = theme_bg_rgba(&self.persist.theme_id, effective_theme(&self.persist.theme));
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
        // Cycle: light → dark → follow system → light.
        self.persist.theme = match self.persist.theme.as_str() {
            "light" => "dark".to_string(),
            "dark" => "system".to_string(),
            _ => "light".to_string(),
        };
        let effective = effective_theme(&self.persist.theme);
        self.save_state();
        set_container_bg(&self.persist.theme_id, effective);
        let rgba = theme_bg_rgba(&self.persist.theme_id, effective);
        self.set_shell_notice_success(
            "theme",
            match self.persist.theme.as_str() {
                "dark" => "Dark theme",
                "system" => "Theme follows Windows",
                _ => "Light theme",
            },
        );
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
        // Entry cap, before any verb parse (the dl/nav/tab
        // prefilters and the shell-notice JSON reads below
        // all parse the body): no legitimate chrome body
        // exceeds it — dl/nav/tab bodies cap at 8 KiB in
        // their own parsers and the command parser's own
        // cap is this same 64 KiB — so nothing real is
        // lost, and an oversize body is refused on length
        // alone. The log line carries the length only,
        // never the body.
        if raw.len() > pico_core::core::ipc::MAX_COMMAND_BODY_BYTES {
            log::info(&format!(
                "ipc: rejected oversize chrome command ({} bytes)",
                raw.len()
            ));
            return;
        }
        // Route them to the coordinator before the command
        // parser sees the body; the dl handler applies the
        // envelope dedupe itself.
        if pico_core::core::dlcmd::looks_like_dl_body(raw) {
            self.on_chrome_dl_body(raw);
            self.push_state(false);
            return;
        }
        // Nav bodies ride the chrome transport the
        // same way — the canonical `{"kind":"nav", ...}`
        // shape is not a chrome `Command` either. Route
        // before the command parser; the nav handler
        // applies the envelope dedupe itself.
        if navcmd::looks_like_nav_body(raw) {
            self.on_chrome_nav_body(raw);
            self.push_state(false);
            return;
        }
        // Route before the command parser; the tab handler
        // applies the envelope dedupe itself.
        if tabcmd::looks_like_tab_body(raw) {
            self.on_chrome_tab_body(raw);
            self.push_state(false);
            return;
        }
        // Shell-notice verbs, split by intent: the pill's
        // click is `popup_open` when a blocked popup is
        // showing (open it) and `shell_notice_dismiss`
        // otherwise; the auto-expire timer and panel-open
        // retirement send dismiss ONLY. A dismiss must never
        // open the popup — expiry opening a page the user
        // never clicked was the bug this split exists for.
        // Idempotent: a duplicate delivery finds no notice
        // and does nothing.
        {
            let verb = serde_json::from_str::<serde_json::Value>(raw).ok();
            let verb_t = verb
                .as_ref()
                .and_then(|v| v.get("t"))
                .and_then(|t| t.as_str())
                .map(str::to_string);
            match verb_t.as_deref() {
                Some("shell_notice_dismiss") => {
                    if self
                        .shell_notice
                        .as_ref()
                        .is_some_and(|(_, kind, _, _)| kind == "popup")
                    {
                        self.blocked_popup_url = None;
                    }
                    self.clear_shell_notice();
                    self.push_state(true);
                    return;
                }
                Some("popup_open") => {
                    let popup = if self
                        .shell_notice
                        .as_ref()
                        .is_some_and(|(_, kind, _, _)| kind == "popup")
                    {
                        self.blocked_popup_url.take()
                    } else {
                        None
                    };
                    self.clear_shell_notice();
                    if let Some(url) = popup {
                        // A blocked mail/phone link opens in its
                        // app on this click — the click is the
                        // gesture the page never had.
                        if is_external_protocol(&url) {
                            open_external_protocol(&url);
                        } else {
                            self.open_new_tab_mode(Some(&url), false);
                        }
                    }
                    self.push_state(true);
                    return;
                }
                // The permission answer carries the prompt's
                // token (the core command shape has no token
                // field, so the verb is read here): only a
                // matching token completes the request.
                Some("permission_answer") => {
                    let allow = verb
                        .as_ref()
                        .and_then(|v| v.get("allow"))
                        .and_then(|a| a.as_bool())
                        .unwrap_or(false);
                    let token = verb
                        .as_ref()
                        .and_then(|v| v.get("token"))
                        .and_then(|t| t.as_u64());
                    self.answer_permission(allow, token);
                    return;
                }
                // A tab-search closed row names its entry by
                // stable id; reopen exactly that entry.
                Some("reopen_closed_at") => {
                    if let Some(id) = verb
                        .as_ref()
                        .and_then(|v| v.get("id"))
                        .and_then(|i| i.as_u64())
                    {
                        self.reopen_closed_at(id);
                    }
                    return;
                }
                // Ctrl+U from chrome focus.
                Some("view_source") => {
                    self.view_source_active();
                    return;
                }
                _ => {}
            }
        }
        // Manual Shield list retry: wakes the acquire
        // thread for an immediate attempt (even mid-
        // backoff). Only while Shield is on — with Shield
        // off it is ignored, never a stealth turn-on.
        if serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| {
                v.get("t")
                    .and_then(|t| t.as_str())
                    .map(|t| t == "shield_retry")
            })
            .unwrap_or(false)
        {
            if self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
                log::info("shield: manual list retry requested");
                self.shield_wake.signal();
            } else {
                log::info("shield: manual list retry ignored (Shield is off)");
            }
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
                // A chrome that handshakes again has
                // recovered: re-arm the dead-chrome dialog
                // for a future failure generation.
                self.chrome_failure_escalated = false;
                // Shell health bookkeeping: pico.log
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
                    // First Ready only: the chrome came up,
                    // so this copy is healthy (an update
                    // that just landed keeps its place),
                    // and the automatic update check may
                    // be due.
                    if !self.update_confirmed {
                        self.update_confirmed = true;
                        crate::updater::confirm_healthy();
                        self.maybe_schedule_auto_update_check();
                    }
                }
                // Landing on a start tab (first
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
                let id = self.open_new_tab(None);
                if id > 0 {
                    // The fresh tab's snapshot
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
                // opens, Teleport included — guarded: an
                // open Failed notice survives panel gestures.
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
                // Mutually exclusive with Teleport and
                // Downloads: the picker replaces them,
                // payload and all. The download toast retires
                // with the other panels' opening —
                // guarded, like Teleport's.
                self.retire_notice_unless_failed();
                self.teleport = None;
                self.teleport_version += 1;
                self.teleport_panel_open = false;
                self.downloads_panel_open = false;
                // A panel opening supersedes the context menu,
                // as the menu supersedes it.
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
                // Context menu dismissed without a pick:
                // drop the stored state and restore
                // the plain chrome bounds; a close with no
                // menu open is a no-op.
                if let Some(state) = self.context_menu.take() {
                    self.layout();
                    if self.active == state.tab {
                        self.focus_tab_view(state.tab);
                    }
                    self.push_state(false);
                }
            }
            Command::CtxPick { id } => self.on_ctx_pick(&id),
            Command::SuggestClose => {
                // The suggestions dropdown closed:
                // drop the chrome-rect extension claim.
                if self.suggest_open {
                    self.suggest_open = false;
                    self.layout();
                }
            }
            Command::HistoryPage => self.open_history_page(),
            Command::TabMenuOpen { tab, x, y } => {
                self.open_tab_menu(tab, f64::from(x), f64::from(y))
            }
            Command::TabMenuClose => {
                // Tab menu dismissed without a pick:
                // drop the stored state and
                // restore the plain chrome bounds; a close
                // with no menu open is a no-op.
                if self.tab_menu.take().is_some() {
                    self.layout();
                    self.push_state(false);
                }
            }
            Command::ThemeSet { id } => self.set_palette(&id),
            Command::FindOpen => self.open_find(),
            Command::FindQuery { text } => self.run_find(&text),
            Command::FindStep { dir } => self.step_find(dir),
            Command::FindClose => self.close_find(),
            Command::FindCaseToggle => self.toggle_find_case(),
            Command::Zoom { dir } => self.zoom_active(dir),
            Command::FullscreenToggle => self.toggle_fullscreen(),
            Command::TabSearchOpen => {
                self.close_all_panels();
                self.tab_search_open = true;
                self.layout();
                self.push_state(true);
                let _ = self.chrome.focus();
            }
            Command::TabSearchClose => {
                if self.tab_search_open {
                    self.tab_search_open = false;
                    self.layout();
                    self.push_state(true);
                }
            }
            Command::HelpOpen => {
                self.close_all_panels();
                self.help_open = true;
                self.layout();
                self.push_state(true);
                let _ = self.chrome.focus();
            }
            Command::HelpClose => {
                if self.help_open {
                    self.help_open = false;
                    self.layout();
                    self.push_state(true);
                }
            }
            Command::DiagnosticsCopy => self.copy_diagnostics(),
            Command::PrintPage => self.print_active(),
            Command::Screenshot => self.screenshot_active(),
            Command::SitePanelOpen => {
                self.close_all_panels();
                self.site_panel_open = true;
                self.layout();
                self.push_state(true);
                let _ = self.chrome.focus();
            }
            Command::SitePanelClose => {
                if self.site_panel_open {
                    self.site_panel_open = false;
                    self.layout();
                    self.push_state(true);
                }
            }
            Command::SiteShieldToggle => self.toggle_site_shield(),
            Command::SiteLiteToggle => self.toggle_site_lite(),
            Command::ReaderToggle => self.toggle_reader(),
            Command::PermissionAnswer { allow } => self.answer_permission(allow, None),
            Command::ClearSiteData => self.clear_site_data(),
            Command::AnswerCopy { text } => self.copy_answer(&text),
            Command::UpdateCheck => self.start_update_check(true),
            Command::UpdateInstall => self.start_update_install(),
            Command::UpdateRestart => self.restart_for_update(control_flow),
            Command::UpdateDismiss => self.dismiss_update(),
            Command::UpdateAutoToggle => self.toggle_update_auto(),
            Command::UpdateOpen => self.open_update_dialog(),
            Command::UpdateClose => self.close_update_dialog(),
            Command::UpdateCancel => self.cancel_update(),
            Command::UpdateViewRelease => self.view_update_release(),
            Command::NewWindow => self.open_new_window(),
            Command::OpenFile => self.open_file_dialog(),
            Command::Social { site } => self.open_social(site),
            Command::WinMin => self.window.set_minimized(true),
            Command::WinMax => self.window.set_maximized(!self.window.is_maximized()),
            Command::WinDrag => {
                let _ = self.window.drag_window();
            }
            Command::WinClose => {
                if !self.update_blocks_quit() {
                    self.exit_flush();
                    *control_flow = ControlFlow::Exit;
                }
            }
        }
        self.push_state(false);
    }

    /// Also (re)registers the environment's
    /// BrowserProcessExited log observer — the registration
    /// belongs to the environment object, so a replacement
    /// environment needs its own. Views built on a previous
    /// environment keep working: each holds its own COM
    /// reference to it.
    #[cfg(windows)]
    fn adopt_chrome_environment(&mut self) {
        use wry::WebViewExtWindows;
        let env = self.chrome.environment();
        attach_browser_process_exited(&env, self.proxy.clone());
        self.shared_env = Some(env);
    }

    #[cfg(not(windows))]
    fn adopt_chrome_environment(&mut self) {}

    /// Forward a parent-window move to the controllers that can
    /// composite against the parent right now: the tao `Moved`
    /// arm's body. Wry's own WM_MOVE forwarding subclass never
    /// attaches to child views, so the shell does it — but only
    /// for the chrome, the ACTIVE tab's view, and a
    /// reveal-pending gate target (a view about to be shown
    /// mid-drag).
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

    /// One WebView2 process failure:
    /// the event arm for [`UserEvent::ProcessFailed`].
    /// Core's pure policy (`core::procfail`) classifies
    /// the kind and picks the recovery against this view's
    /// attempt budget; the shell executes. Every failure
    /// is logged with its facts — through the these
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
        // (Reloading or recreating an invisible spare through
        // the user-facing recovery ladder would surface
        // failure UI for a tab the user never opened.)
        if let Some(tid) = tab {
            if let Some(pidx) = parked_index(&self.tabs).filter(|&p| self.tabs[p].id == tid) {
                if !procfail::spare_must_discard(kind) {
                    // GPU/utility/other exits are recreated
                    // by the runtime and leave the spare's
                    // painted start page intact: log only,
                    // never discard + re-warm (a GPU crash
                    // loop would spin the pool).
                    log::error(&format!(
                        "spare: parked tab={tid} process failed kind={kind:?};                          runtime recreates it, spare kept"
                    ));
                    return;
                }
                let dead = self.tabs.remove(pidx);
                log::error(&format!(
                    "spare: parked tab={tid} renderer failed kind={kind:?}; discarded, re-warming"
                ));
                drop(dead);
                let _ = self.proxy.send_event(UserEvent::WarmSpare);
                return;
            }
        }
        // A failure for a tab that is already gone (a
        // graveyard view draining, a closed tab's late
        // event) has nothing to recover: log it and stop,
        // instead of seeding a recovery-budget entry no
        // close will ever clean up.
        if let Some(tid) = tab {
            if self.tab_index(tid).is_none() {
                log::error(&format!(
                    "webview process failed: view=tab {tid} (already closed) kind={kind:?} reason={reason} exit_code={exit_code}"
                ));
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
             exit_code={exit_code} process={} recovery={recovery:?} \
             (failure {} in window)",
            tab.map_or_else(|| "chrome".to_string(), |t| format!("tab {t}")),
            // The runtime's process description is free
            // text: capped and redacted like every other
            // log value, never raw.
            redact_free_text(&description),
            attempts + 1
        ));
        // Only failures whose kind CONSUMES the budget count
        // toward the window (core::procfail::
        // consumes_budget). Unresponsive strikes still count —
        // their LogOnly strikes ARE the count the
        // reload-on-third-strike policy reads.
        if procfail::consumes_budget(kind) {
            if let Some(slot) = self.proc_recovery.get_mut(&key) {
                slot.0 += 1;
            }
        }
        if recovery == ProcRecovery::LogOnly {
            // A budget-exhausted failure (a real recovery kind
            // answered LogOnly because the budget is spent)
            // marks the tab — the user gets a per-tab signal
            // instead of a silent error page.
            if !matches!(kind, procfail::ProcKind::Other) {
                if let Some(id) = tab {
                    if attempts >= procfail::RECOVERY_BUDGET {
                        if let Some(t) = self.tab_mut(id) {
                            t.proc_failed = true;
                            // A browser-process exit closes
                            // the controller: mark it so a
                            // manual reload recreates the
                            // view instead of reloading the
                            // dead controller.
                            if kind == procfail::ProcKind::BrowserExited {
                                t.view_closed = true;
                            }
                        }
                        self.push_state(false);
                    }
                }
            }
            return;
        }
        // A recovered process death is still a signal
        // worth one snapshot flag (a background tab that
        // silently reloaded) — set it; the next successful
        // load clears it.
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
            ProcRecovery::EscalateChrome => {
                // Budget spent and the chrome controller is
                // Closed: never a silent dead shell. The
                // one-dialog-per-generation guard lives in
                // escalate_chrome_failure itself, so every
                // escalation path shares it.
                self.escalate_chrome_failure();
            }
            ProcRecovery::LogOnly => {}
        }
    }

    /// Rebuild the chrome view after its controller died:
    /// the watchdog recreation's shape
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
                self.chrome_failure_escalated = false;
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

    /// Arm the handshake watchdog for chrome generation `gen`:
    /// a one-shot timer thread that reports back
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
            // The destroyed generation must never speak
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
                    // A new generation re-arms the
                    // one-dialog guard, exactly as the
                    // process-failure recreation does.
                    self.chrome_failure_escalated = false;
                    harden_webview_profile(&self.chrome, "chrome");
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
    fn escalate_chrome_failure(&mut self) {
        // One dialog per dead generation, on EVERY path
        // that lands here (budget-spent process failure,
        // failed recreation, second watchdog miss): the
        // unresponsive event repeats every few seconds and
        // a modal dialog queues the rest behind it, so an
        // unguarded path stacks dialogs for the same
        // corpse. A successful recreation or a fresh
        // handshake re-arms.
        if self.chrome_failure_escalated {
            log::error(
                "chrome failure already escalated for this generation; not stacking another dialog",
            );
            return;
        }
        self.chrome_failure_escalated = true;
        let msg = format!(
            "Pico's browser chrome (the tab bar and address bar) failed to start.\n\n\
             The pages themselves are unaffected, but Pico cannot be controlled without its chrome. \
             Please restart Pico.\n\nDetails were written to the log:\n{}",
            crate::log::log_path().display()
        );
        log::error(&format!(
            "Pico's browser chrome failed to start; details in {}",
            leaf_name(&crate::log::log_path())
        ));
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
        // The click's open disposition, forwarded by
        // postAction (Ctrl/middle = background).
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
            is_internal_tab: tab.is_start || tab.is_history,
            current_url: tab.url.clone(),
        };
        match dispatch_action(&source, &requester, &self.persist.recents) {
            Decision::OpenRecent(path) => {
                let base = path
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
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
                // Dispatch range-checked idx against this same
                // list; the guard here keeps the arm total even
                // if that contract is ever revisited.
                if idx < self.persist.recents.len() {
                    let removed = self.persist.recents.remove(idx);
                    let base = Path::new(&removed)
                        .file_name()
                        .map_or_default(|n| n.to_string_lossy().into_owned());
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
                // Zero the whole book (lifetime, session,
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

    /// The destination comes from the [`SocialSite`] enum's constant
    /// mapping — no URL ever arrives from a page for this.
    fn open_social(&mut self, site: SocialSite) {
        let url = site.url();
        log::info(&format!("social link opened: {}", redact_url(url)));
        let id = self.open_new_tab(Some(url));
        if id > 0 {
            if let Some(v) = self.active_tab().and_then(|t| t.view()) {
                let _ = v.focus();
            }
        }
    }

    // -- user-event processing ----------------------------------------------

    /// Feed one URL event into a tab's state machine and apply
    /// the outcome: mirror the live URL
    /// into the tab record, record the history effect, keep the
    /// Shield's page state and the live-reload root scope keyed
    /// to the LIVE URL (never a stale commit), and close a
    /// Teleport panel whose payload the navigation just made
    /// stale. This is the ONLY writer of `Tab.url` besides tab
    /// creation/conversion.
    /// Returns whether the event was a refused (stale) observer
    /// note — the only outcome any caller acts on directly.
    fn apply_url_event(&mut self, idx: usize, ev: UrlEvent) -> bool {
        // The chosen-flag retirement
        // below judges the change from the URL being replaced
        // and the event's kind (a commit is a new document; a
        // Source/Note is the same document changing its URL) —
        // both must be captured before the reducer consumes
        // the event.
        let old_url = self.tabs[idx].url.clone();
        // Which commit event this is,
        // judged BEFORE the reducer consumes it — CommitStart
        // and CommitFinish now retire the Lite chosen flag
        // under different rules (see the adopted block below).
        let is_commit_start = matches!(ev, UrlEvent::CommitStart(_));
        let is_commit_finish = matches!(ev, UrlEvent::CommitFinish(_));
        let commit_start_url = match &ev {
            UrlEvent::CommitStart(u) => Some(u.clone()),
            _ => None,
        };
        // A new navigation starting flushes the tab's
        // pending history visit as a record — the page
        // committed and displayed, so it records rather
        // than being lost. candidates are queued by
        // navigation id (the ContentLoading
        // registration), so a verdict can legitimately
        // still be outstanding for an earlier navigation
        // when this Start runs; flushing records every
        // drained candidate, and a verdict that arrives
        // afterwards for a flushed id matches nothing and
        // decides nothing (`VerdictOutcome::NoMatch`).
        // Each record carries the tab's settled title —
        // at this point still the outgoing page's, which
        // is the point.
        if is_commit_start {
            for rec in self.tabs[idx].pending_visit.flush_all() {
                self.record_visit_and_title(idx, &rec.url, rec.typed, None);
            }
            // A permission prompt belongs to the document
            // that raised it: a new document committing in
            // that tab retires it, denied — an Allow must
            // never answer for a page that has navigated away.
            if self.permission_prompt.as_ref().map(|p| p.0) == Some(self.tabs[idx].id) {
                self.permission_prompt = None;
                complete_pending_permission(false);
                self.layout();
            }
            // The find counts belong to the outgoing
            // document; they reset at commit start and the
            // retained query re-runs at commit finish.
            if self.tabs[idx].id == self.active {
                self.find_count = -1;
                self.find_active = -1;
            }
        }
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
                    if tab.pending_chain.last().map(std::string::String::as_str) != Some(u.as_str())
                    {
                        tab.pending_chain.push(u.clone());
                    }
                }
            }
            UrlEvent::CommitFinish(_) => {
                self.tabs[idx].pending_chain.clear();
            }
            _ => {}
        }
        let pending = self.tabs[idx]
            .hist
            .pending_target()
            .map(std::string::ToString::to_string);
        // A commit start is a history-machine fact in its
        // own right — note it before the reducer runs, so
        // the machine can tell a traversal's commit from a
        // fresh navigation's.
        if let Some(u) = &commit_start_url {
            self.tabs[idx].hist.note_commit_start(u);
            self.tabs[idx].commit_started = true;
        }
        // For a Source event, does its URL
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
        // A CommitFinish consumes the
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
            // record_commit is the started-aware commit — it
            // consumes the note_commit_start recorded above,
            // so a load that started on a history entry under
            // a pending intent lands THERE (the finish URL
            // replacing that entry), never step-replaces the
            // intent's one-step neighbour.
            HistEffect::Commit => self.tabs[idx].hist.record_commit(&live),
            HistEffect::Push => self.tabs[idx].hist.record_push(&live),
            HistEffect::Replace => self.tabs[idx].hist.record_replace(&live),
            HistEffect::Pop => self.tabs[idx].hist.record_pop(&live),
            // A Traversal outcome is NOT a no-op —
            // the intent only recorded `pending`, so this signal
            // is what moves the history index and consumes it.
            HistEffect::Traversal => self.tabs[idx].hist.record_traversal(&live),
            HistEffect::None => {}
        }
        if matches!(outcome.hist, HistEffect::Commit) {
            // A real page landing in this tab's history makes
            // the tab its own — an adopted (site-opened) tab
            // that commits a page is a normal tab from then
            // on, and a later download capture in it must
            // never close it. the clear is gated on COMMIT
            // only. Nothing is lost by the narrower rule: a
            // same-document landing presupposes an earlier
            // Commit of that document, which already cleared
            // the flag. The same Commit also bumps the tab's
            // NAVIGATION EPOCH — the SINGLE point where the
            // epoch moves: a real commit landed. A swallowed
            // download finish returns before the reducer runs,
            // so it never reaches here; the coordinator's
            // capture revalidation reads the epoch as "has
            // this tab committed a real page since the
            // capture".
            self.tabs[idx].adopted = false;
            self.tabs[idx].nav_epoch += 1;
            // The same Commit was the history store's
            // recording point — one real page landing, one
            // visit. (Push/Replace outcomes are same-document
            // moves and never record; the store itself refuses
            // internal pages and every other unrecordable
            // URL.) The recording point moved OUT of this
            // Commit — see the commit block below. The commit
            // did not record at once — it stashed the URL as
            // the tab's pending visit for the completion
            // verdict to decide. the stash is GONE. The
            // candidate now arrives on its own channel — the
            // ContentLoading registration queues `(nav_id,
            // url)` in the tab's `PendingVisit` (see the
            // `NavCandidate` event arm), with the URL read
            // from Source inside that dispatch — and this
            // navigation's verdict, carrying the SAME nav_id,
            // decides exactly that candidate in the
            // NavigationSettled arm: a transport failure (no
            // response received) never enters the global
            // history, while every page that was actually
            // displayed does. This Commit point itself records
            // nothing and stashes nothing; it only moves the
            // epoch/adopted state above.
        }
        if let Some(new_url) = outcome.adopted {
            let id = self.tabs[idx].id;
            if new_url != old_url {
                // The session snapshot carries tab URLs:
                // a background tab's navigation counts too.
                self.mark_session_dirty();
            }
            self.tabs[idx].url = new_url.clone();
            // Retire the tab's chosen-video flag when the
            // designation does not survive this URL change. A
            // same-document change consults the survival matrix
            // in core::lite (the same-video bridge keeps it).
            let clear_for_commit = is_commit_start || finish_clears_chosen;
            if clear_for_commit
                || !pico_core::core::lite::chosen_survives_url_change(&old_url, &new_url)
            {
                self.lite.clear_chosen(id);
            }
            // The Shield's party/main-frame facts and the media
            // probe's context follow the live URL.
            self.shield.set_page_url(id, &new_url);
            let root = self.server.root_id_for_url(&new_url);
            self.set_tab_root(idx, root);
            // The origin may have changed under this tab
            // (commit or source change): its stored zoom
            // reapplies now, not only on activation — a tab
            // navigating to a zoomed origin lands zoomed, and
            // one leaving it returns to 100%.
            if origin_of(&old_url) != origin_of(&new_url) {
                self.apply_zoom_for_tab(id);
            }
            // The find bar's counts belong to the document
            // they were counted in: a source change (SPA
            // navigation) or a finished commit in the active
            // tab re-runs the retained query against the new
            // page. (Commit START only resets — see the top
            // of this function; the finish re-runs.)
            if id == self.active && (is_commit_finish || new_url != old_url) {
                self.refresh_find_for_active();
            }
            if id == self.active
                && (self.teleport_panel_open
                    || self.palette_panel_open
                    || self.downloads_panel_open)
            {
                // The downloads popover joins the same law — a
                // committed navigation in the active tab is a
                // content interaction and retires it too.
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

    /// SourceChanged: the platform's live URL for a tab.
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
        // SPA navigation: the Source moved without a load —
        // record it in global history like a real visit
        // (record_visit screens secrets itself). A loading
        // tab's Source move is the pending navigation's,
        // recorded by its verdict instead.
        let spa_visit = if !self.tabs[idx].loading
            && self.tabs[idx].url != url
            && origin_of(&self.tabs[idx].url) == origin_of(&url)
            && origin_of(&url).is_some()
        {
            Some((url.clone(), self.tabs[idx].title.clone()))
        } else {
            None
        };
        self.apply_url_event(idx, UrlEvent::Source(url));
        if let Some((visit_url, title)) = spa_visit {
            if self.nav.record_visit(&visit_url, &title, wall_now_ms()) {
                self.nav_rev += 1;
                self.save_nav();
            }
        }
        self.mark_session_dirty();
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
        // Observer notes are untrusted hints from page script:
        // the reducer owns acceptance now.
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
            self.mark_session_dirty();
            // The observer's title is a title
            // channel too — the history entry follows it.
            let url = self.tabs[idx].url.clone();
            let title = note.title;
            self.nav_follow_title(&url, &title);
        }
        self.push_state(false);
    }

    fn on_page_load(&mut self, tab_id: u64, finished: bool, url: String) {
        let Some(idx) = self.tab_index(tab_id) else {
            return;
        };
        // A reveal-pending tab's first page-load
        // event — Started or Finished, whichever arrives
        // first — is its reveal point (see
        // reveal_pending_tab). This runs before every branch
        // below, including the ones that refuse or swallow
        // this load, so a failed/refused first navigation
        // resolves the reveal in this same call instead of
        // stranding the previous view. (The reveal adds and
        // removes no tabs, so `idx` stays valid.)
        self.reveal_pending_tab(tab_id);
        // A captured download's navigation completion
        // (WebView2 reports it as a Finished load for the file
        // URL) is dropped whole: no CommitFinish (so no
        // navigation-epoch bump), no history record of the
        // file as a page, no error state, no Shield/Lite tail.
        // The coordinator owns the pending-swallow records
        // now; this asks it whether THIS finish is one.
        if finished && self.dl.navigation_finished(tab_id, &url) {
            // The download target never became the page: its
            // pending main-frame record stops being live, so
            // Lite's watch fact keeps reading the page the
            // tab is actually on.
            self.shield.settle_pending_main(tab_id);
            let tab = &mut self.tabs[idx];
            tab.loading = false;
            tab.commit_started = false;
            tab.pending_chain.clear();
            log::info(&format!("download finish swallowed: tab={tab_id}"));
            self.push_state(true);
            return;
        }
        let root_id = self.server.root_id_for_url(&url);
        let real = !url.is_empty() && url != "about:blank";
        let is_downloads_load =
            self.tabs[idx].is_downloads && (url == DOWNLOADS_URL || url == "pico://downloads/");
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
            // The same defense for credentialed URLs. The
            // layer above checks only the scheme, so a
            // userinfo URL that reached the load stage
            // without the navigation handler's expectation
            // match (e.g. adopted through a redirect) would
            // land in tab state as if typed. Adoption now
            // requires the exact marker the handler set when
            // it allowed the navigation; a plain
            // (non-credentialed) load retires the tab's
            // marker.
            if url_has_userinfo(&url) {
                let marker = {
                    let markers = self
                        .userinfo_adopt
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                markers.remove(&tab_id);
            }
        }
        if !finished {
            if real {
                self.lite.clear_chosen(tab_id);
            }
            {
                let tab = &mut self.tabs[idx];
                tab.loading = true;
                tab.last_load_start = Some(Instant::now());
                // A load that is not the pending traversal's target
                // pre-empts the intent (user clicked a link while a
                // back/forward was in flight) —:
                // UNLESS the load's start URL is itself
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
                // The commit feeds the reducer —
                // it adopts the URL (a redirect chain's final hop
                // wins) and re-arms note acceptance for the new
                // document.
                self.apply_url_event(idx, UrlEvent::CommitStart(url.clone()));
            }
        } else {
            {
                let tab = &mut self.tabs[idx];
                tab.loading = false;
                // A successful load clears the tab's
                // process-failure signal.
                if real {
                    tab.proc_failed = false;
                    tab.view_closed = false;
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
                self.mark_session_dirty();
                // The reducer records the history commit
                // — one writer for URL + history. (A
                // swallowed download finish never reaches here;
                // it returned at the top.)
                self.apply_url_event(idx, UrlEvent::CommitFinish(url.clone()));
            }
        }
        if real {
            self.set_tab_root(idx, root_id);
            // Shield page-state: the committed URL is
            // the party/`domain=` context for this tab's requests.
            self.shield.set_page_url(tab_id, &url);
            if !self.shield.on.load(std::sync::atomic::Ordering::Relaxed) {
                // Shield OFF: a view built while the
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
                // is accepted: no page script exists yet to observe it.
                if let Some(v) = self.tabs[idx].view() {
                    let _ = v.evaluate_script(
                        "window.__picoShieldOff=1;\
                         var e=document.getElementById('pico-shield-style');\
                         if(e)e.remove();window.__picoShieldCosmetic=0;",
                    );
                }
            }
            // The Shield-off eval above cannot express the Lite
            // dimension, so it is a separate line, evaluated at
            // every load boundary.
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
                    // maintained at the same boundary: a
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
                // With Lite on, the push is the COMBINED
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
                    let gen = self.shield_generation(&script);
                    if let Some(v) = self.tabs[idx].view() {
                        let _ = v.evaluate_script(&wrapped_shield_script(gen, &script));
                    }
                }
            }
        }
        if finished && self.tabs[idx].is_downloads {
            let effects = self.dl.page_visited();
            self.exec_dl_effects(effects);
            self.push_downloads_page(true);
        }
        // A history tab's own load finish pushes
        // the page data (forced, same reasoning as the
        // downloads arm above).
        if finished && self.tabs[idx].is_history {
            self.push_history_page(true);
        }
        // Heal on load: an internal page (start or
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
    let Some(root) = server.root_path(root_id) else {
        return;
    };
    if watchers.len() >= MAX_WATCHED_ROOTS {
        // Leaf name only — the root id is the root token
        // and never belongs in the log.
        log::error(&format!(
            "watcher cap ({MAX_WATCHED_ROOTS}) reached; {} will not live-reload",
            leaf_name(&root)
        ));
        return;
    }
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
                log::error(&format!("watch failed for {}", leaf_name(&root)));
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
/// directories (node_modules/.git) plus editor save artifacts.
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
/// between the two calls (a lost race would otherwise blank the
/// whole scan cycle).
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
            .map(std::string::ToString::to_string)
    }
}

// ---------------------------------------------------------------------------
// Fatal startup errors
// ---------------------------------------------------------------------------

/// Show a fatal-startup explanation and exit. These are the failures
/// where continuing is impossible (no window, no chrome WebView, no
/// file server port).
fn fatal_webview(context: &str, err: &str) -> ! {
    log::error(&format!("fatal: {context}: {err}"));
    let msg = format!(
        "Pico could not start: {context}.\n\n{err}\n\nPico needs the Microsoft Edge WebView2 Runtime (it ships with Windows 11 and recent Windows 10; the free installer is at microsoft.com/edge/webview2). Details were written to pico.log in Pico's data folder (%LOCALAPPDATA%\\Pico)."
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

/// Fatal startup failure with a fully caller-written message
/// (missing runtime, unwritable data folder): the real cause
/// named, never a generic WebView2 blame.
fn fatal_startup(msg: &str) -> ! {
    // First line only: the full message can carry the
    // data-folder path, which never belongs in the log.
    log::error(&format!(
        "fatal: {}",
        msg.lines().next().unwrap_or("startup failed")
    ));
    #[cfg(windows)]
    {
        show_native_dialog("Pico — cannot start", msg);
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
/// This is the single deliberate exception to the
/// explicit-background rule, and it is confined to the chrome: the
/// tao window behind it always carries the themed background color,
/// so an unpainted or failed chrome shows the theme surface — never
/// unpainted black. Nothing may call `set_background_color` on this
/// WebView afterwards (wry forces alpha to 255 there, which would
/// silently undo the transparency; see `toggle_theme`).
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
            // Drop oversize bodies HERE.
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
        // The chrome has no window.open surface by
        // design; deny explicitly instead of relying on wry/WebView2
        // defaults, so a future chrome-page change can never turn a
        // popup into a shell escape. Content views route popups to
        // new tabs through their own handler.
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
    // The same pinned browser arguments as every content WebView:
    // one user-data folder, one options set — see
    // build_content_view. (No user agent and no media probe here:
    // the chrome serves only Pico's internal pages.)
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_additional_browser_args(browser_args())
    };
    let view = builder
        .build_as_child(&**window)
        .map_err(|e| e.to_string())?;
    // (The chrome view itself is built visible and stays
    // visible; only its container background is painted, never
    // the view's own background colour — the feather law in
    // the visibility tests is untouched.)
    install_container_paint(&view);
    Ok(view)
}

/// Startup phase timings: millisecond
/// marks recorded by `run_with_server` (state loaded, nav
/// loaded, icons preloaded, window shown), read once at the
/// chrome handshake to emit ONE summary line. Durations
/// only — no URLs, no paths, nothing else ever rides this.
static STARTUP_MARKS: Mutex<[u128; 4]> = Mutex::new([0; 4]);
static STARTUP_T0: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn startup_mark(idx: usize, t0: std::time::Instant) {
    let mut marks = STARTUP_MARKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    marks[idx] = t0.elapsed().as_millis();
}

/// The one startup summary line: total
/// plus phase deltas, all durations in milliseconds.
fn log_startup_summary() {
    let (t0, marks) = {
        let t = STARTUP_T0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let m = STARTUP_MARKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    // AppUserModelID first: Microsoft's
    // rule is that the explicit ID is set during initial
    // startup BEFORE the application presents any UI —
    // this line precedes the event loop, the window, and
    // every WebView. The outcome is logged below, once
    // the log is open (the dpi outcome's pattern).
    let aumid_outcome = set_app_user_model_id();
    // Graphics preference before any window or WebView:
    // on hybrid-graphics laptops this is what puts
    // rendering on the discrete GPU instead of the
    // integrated one. Outcome logged below.
    let gpu_preference_outcome = register_graphics_preference();
    // Startup preflight, before anything can fail silently:
    // the WebView2 Runtime must exist (a missing runtime gets
    // an honest message with the installer address, not a
    // migration followed by a dead window), and the data
    // folder must be writable (an unwritable profile would
    // otherwise lose history, bookmarks, settings and
    // download state without a word).
    let home_dir = pstore::pico_dir();
    if webview2_runtime_present() == Some(false) {
        // The log comes up BEFORE the fatal, or the one
        // line explaining a dead startup is written to a
        // log that was never opened. (Normal startup keeps
        // its order — init after the preflight, before
        // migration — so the legacy-log carry is unchanged;
        // only the fatal paths init early.)
        log::init();
        fatal_startup(
            "Pico needs the Microsoft Edge WebView2 Runtime, which is not installed on this PC.\n\nIt ships with Windows 11 and recent Windows 10. The free installer is at microsoft.com/edge/webview2 — install it, then start Pico again.",
        );
    }
    if let Err(why) = probe_data_dir_writable(&home_dir) {
        log::init();
        fatal_startup(&format!(
            "Pico cannot write to its data folder:\n{}\n\n{why}\n\nHistory, bookmarks, settings and downloads would not be saved, so Pico will not start until the folder is writable. Check the folder's permissions and any security software blocking it.",
            home_dir.display()
        ));
    }
    // The log and panic hook come up BEFORE migration, so a
    // slow or failing carry is visible in pico.log while it
    // happens (the legacy log, if any, carries to an alternate
    // name when the new one already exists).
    log::init();
    // Update launch gate, before any window: if the last
    // update never proved healthy, the previous copy has
    // been restored — reopen it and leave without showing
    // a window. If the reopen fails, keep running this
    // copy rather than leaving the user with nothing.
    if let crate::updater::LaunchGate::RolledBack(exe) = crate::updater::launch_gate() {
        match crate::updater::relaunch(&exe) {
            Ok(()) => {
                log::info(
                    "update: the last update did not start cleanly; reopening the previous version",
                );
                std::process::exit(0);
            }
            Err(why) => {
                log::error(&format!(
                    "update: rollback reopen failed ({}); continuing with this copy",
                    truncate_chars(&redact_url(&why), 240)
                ));
            }
        }
    }
    log::install_panic_hook();
    log::info(&format!(
        "Pico {DISPLAY_VERSION} starting (pid {})",
        std::process::id()
    ));
    // Data relocation: ALL persistent state lives in
    // %LOCALAPPDATA%\Pico now — nothing beside the exe. The
    // beside-exe tree is removed after a VERIFIED copy; the
    // Roaming tree stays as the standing backup. The
    // migration lock keeps two simultaneous first launches
    // from carrying (and deleting) the same folder twice.
    // A managed copy (WinGet / Program Files) copies only:
    // the beside-exe tree is never deleted or moved, the
    // existing data home wins, and a failed copy leaves
    // the source exactly as it was while Pico runs fresh
    // from the data home — migration never blocks startup.
    let install_kind = crate::updater::install_kind();
    let _migration_lock = acquire_migration_lock(&home_dir);
    let exe = pstore::exe_dir();
    let legacy_exe = pstore::legacy_exe_data_dir(&exe);
    // The source choice is a fall-through, not an if/else on
    // existence. Now: the beside-exe tree goes first; if it
    // attempted nothing, the Roaming tree gets its turn; if
    // both held data and the beside-exe tree won, the shadowed
    // Roaming tree is named in the log.
    let mut migration_source: Option<PathBuf> = None;
    let mut migration = pstore::LegacyMigrationOutcome::default();
    let mut shadowed_source: Option<PathBuf> = None;
    if legacy_exe.is_dir() && legacy_exe != home_dir {
        migration = pstore::migrate_legacy_home(&legacy_exe, &home_dir, !install_kind.managed());
        migration_source = Some(legacy_exe);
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
    drop(_migration_lock);

    log::info(&format!("dpi awareness: {}", crate::dpi::outcome()));
    log::info(&format!("app user model id: {aumid_outcome}"));
    log::info(gpu_preference_outcome);
    // Say where everything lives: the AppData home,
    // and how it was resolved.
    {
        let choice = pstore::data_dir_choice();
        log::info(&format!(
            "data: appdata ({}) {}",
            choice.reason,
            leaf_name(&choice.dir)
        ));
        // The kind only, never the exe path: a managed
        // copy checks for updates but never replaces
        // itself or writes beside the exe.
        log::info(&format!(
            "install: {}",
            if install_kind.managed() {
                "managed (WinGet/Program Files); update checks only, nothing written beside the exe"
            } else {
                "portable"
            }
        ));
        // Say plainly when the home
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
        let source = migration_source.as_ref().map_or_default(|p| leaf_name(p));
        let report = &migration.report;
        // The itemized failures and pure skips log BEFORE
        // the summary line — relative paths only, never
        // contents, so the summary's counts are always
        // preceded by the items that make them up.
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
        if migration.source_had_log && !migration.log_carried {
            log::error(
                "data: migration could NOT carry the legacy pico.log — it exists only in the legacy folder",
            );
        }
        if migration.verified {
            if migration.source_removed {
                log::info("data: migration verified — legacy folder removed");
            } else if migration.removal_withheld_for_uncopied {
                log::error(
                    "data: migration verified but the legacy folder is KEPT — some entries were not copied and exist only there",
                );
            } else if migration.removal_withheld_for_log {
                log::error(
                    "data: migration verified but the legacy folder is KEPT — its pico.log could not be carried, and the folder holds the only copy",
                );
            } else if migration.remove_failed {
                match &migration.remove_leftover {
                    Some(leftover) => log::error(&format!(
                        "data: migration verified but the legacy folder could not be fully removed; its remains are at {}",
                        leaf_name(leftover)
                    )),
                    None => log::error(
                        "data: migration verified but the legacy folder could not be removed; it is left in place",
                    ),
                }
            } else if install_kind.managed() {
                log::info(
                    "data: migration verified — managed install copied only; legacy folder left in place beside the exe",
                );
            } else {
                log::info("data: migration verified — legacy folder kept as backup");
            }
        } else {
            log::error(&format!(
                "data: migration NOT VERIFIED ({} failed) — legacy folder left untouched at {source}; running from the migrated copies, will retry next start",
                report.failed
            ));
        }
    }
    if let Some(shadowed) = &shadowed_source {
        log::info(&format!(
            "data: note — a second legacy home at {} also holds data; the beside-exe tree was migrated, this one is left in place untouched",
            leaf_name(shadowed)
        ));
    }
    if migration.attempted && !home_dir.join("pico.log").exists() {
        // A managed copy's fallback record names no
        // paths; the portable record keeps its standing
        // shape.
        let record = if install_kind.managed() {
            format!(
                "Pico {DISPLAY_VERSION}: legacy migration attempted — {} files copied, {} failed, verified: {}. The data home could not hold the log; this record is the fallback.\n",
                migration.report.profile_files,
                migration.report.failed,
                migration.verified,
            )
        } else {
            format!(
                "Pico {DISPLAY_VERSION}: legacy migration attempted from {} — {} files copied, {} failed, verified: {}. The new data home at {} could not hold the log; this record is the fallback.\n",
                migration_source
                    .as_ref()
                    .map_or_default(|p| p.display().to_string()),
                migration.report.profile_files,
                migration.report.failed,
                migration.verified,
                home_dir.display(),
            )
        };
        if let Some(source) = &migration_source {
            // A managed copy writes nothing beside the
            // exe, not even this fallback record; the
            // temp copy below still lands.
            if !install_kind.managed() {
                let _ = std::fs::write(source.join("pico-migration-fallback.txt"), &record);
            }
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
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    if persist.theme_id_replaced {
        log::info("state: unknown palette id in state file; default palette applied");
        persist.theme_id_replaced = false;
    }
    // The user's order was "use this as the new theme" (Forest,
    // the first card of his set), so a migrated install lands
    // on Forest — Violet remains one picker click away. A fresh
    // install already defaults to Forest in
    // PersistState::default.
    if persist.theme_id.is_empty() {
        let baseline = persist.clone();
        persist.theme_id = pico_core::core::themes::DEFAULT_PALETTE_ID.to_string();
        if state_was_loaded {
            log::info(
                "theme: older state migrated to the forest palette (violet is in the theme picker)",
            );
            persist = save_state_snapshot_merged(&pstore::state_path(), &baseline, &persist).0;
        }
    }
    log::info(&format!(
        "theme: palette={} mode={}",
        persist.theme_id, persist.theme
    ));
    // (1) The container erase paint's colour, so the first
    // container ever created already erases in theme colour.
    // (2) The documented WEBVIEW2_DEFAULT_BACKGROUND_COLOR
    // environment variable — the runtime's own default surface
    // for a controller whose app has not set one yet; Pico
    // ALSO sets the controller background explicitly at build
    // (ControllerOptions3), so this is the belt to that
    // suspender: it covers any surface the explicit set cannot
    // reach. Format per Microsoft's doc: 8 hex digits, alpha
    // first (AARRGGBB).
    // The EFFECTIVE mode everywhere at startup: a "system"
    // preference must paint the erase/container/window
    // colors in the mode Windows is actually in, not the
    // light default the raw preference string falls to.
    set_container_bg(&persist.theme_id, effective_theme(&persist.theme));
    {
        let (r, g, b, a) = pico_core::core::themes::surface_rgba(
            &persist.theme_id,
            effective_theme(&persist.theme) == "dark",
        );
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

    // From here the book is the authority and `blocked_total`
    // is its mirror.
    let stats_book = Arc::new(pico_core::core::stats::StatsBook::new());
    stats_book.load(persist.stats);
    if persist.stats.shield.blocked == 0 && persist.blocked_total > 0 {
        if stats_book.seed_shield_blocked(persist.blocked_total) {
            log::info(&format!(
                "stats: older state seeded — shield lifetime count {} carried over (byte/time estimates start at zero)",
                persist.blocked_total
            ));
        } else {
            log::info(&format!(
                "stats: older seed NOT applied — the savings book already holds figures, so legacy count {} was left unseeded rather than merged",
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

    // The favicon cache: `<Pico home>/icons/`,
    // resolved here exactly like the nav file's home —
    // core never resolves the home itself. Preloaded for
    // the loaded store's hosts so the first start /
    // history renders already carry icons.
    let mut icons_cache = IconCache::new(pstore::pico_dir().join("icons"));
    {
        // Scoped preload: only what the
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
        leaf_name(icons_cache.dir())
    ));
    startup_mark(2, startup_t0);

    let shared: Shared = Arc::new(Mutex::new(SharedData {
        services: Vec::new(),
        other_listeners: 0,
        recents: persist.recents.clone(),
        recents_hidden: persist.recents_hidden,
        theme: effective_theme(&persist.theme).to_string(),
        palette: persist.theme_id.clone(),
        stats: stats_book.view(),
        nav_bookmarks: nav_store.bookmarks.clone(),
        nav_recent: nav_store.recent(navcmd::RECENT_TILES).to_vec(),
        // Deferred: an empty placeholder —
        // the full payload builds on the first history serve
        // (from the nav_history mirror) or the first history
        // push, never at startup.
        history_init: "{\"v\":2,\"entries\":[],\"icons\":{}}".to_string(),
        history_init_ready: false,
        nav_history: nav_store.history.clone(),
        icon_uris: startup_icon_map,
        // `push_downloads_page` refreshes it with live data on
        // the first push (which run() makes once the App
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

    // The runtime window icon: the Pico mark
    // resampled from the master artwork,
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

    // Restore the previous window geometry when we have a valid one;
    // tao clamps nothing itself, and WindowRect validation
    // at load keeps the values sane. The rect is also clamped
    // against the monitors that exist NOW: a window whose
    // monitor was unplugged must not restore off-screen.
    if let Some(rect) = &mut persist.window {
        let monitors: Vec<(i32, i32, u32, u32)> = event_loop
            .available_monitors()
            .map(|m| {
                let sf = m.scale_factor().max(0.25);
                let pos = m.position();
                let size = m.size();
                (
                    (f64::from(pos.x) / sf).round() as i32,
                    (f64::from(pos.y) / sf).round() as i32,
                    (f64::from(size.width) / sf).round() as u32,
                    (f64::from(size.height) / sf).round() as u32,
                )
            })
            .collect();
        let clamped = pico_core::core::layout::clamp_window_to_monitors(
            (rect.x, rect.y, rect.w, rect.h),
            &monitors,
        );
        if clamped != (rect.x, rect.y, rect.w, rect.h) {
            log::info("window: restored geometry was off-screen; recentered on a live monitor");
            (rect.x, rect.y, rect.w, rect.h) = clamped;
        }
    }
    let mut builder = WindowBuilder::new()
        .with_title("Pico")
        .with_window_icon(window_icon)
        .with_decorations(false)
        // No-flash startup: the window stays hidden
        // until the chrome and the first tab exist and are laid out,
        // so the user's first frame is the finished shell — never an
        // empty (black) window mid-construction.
        .with_visible(false)
        .with_min_inner_size(TaoLogicalSize::new(760.0, 500.0));
    let restore_maximized = match &persist.window {
        Some(rect) => {
            builder = builder
                .with_position(tao::dpi::LogicalPosition::new(
                    f64::from(rect.x),
                    f64::from(rect.y),
                ))
                .with_inner_size(TaoLogicalSize::new(f64::from(rect.w), f64::from(rect.h)));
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
    window.set_background_color(Some(theme_bg_rgba(
        &persist.theme_id,
        effective_theme(&persist.theme),
    )));
    if restore_maximized {
        window.set_maximized(true);
    }

    // Media environment diagnostics: the runtime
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
    // The profile folder: derived once in core,
    // the same on every launch, never deleted by anything in Pico.
    let data_dir = pstore::webview_data_dir();
    log::info(&format!("webview data dir: {}", leaf_name(&data_dir)));
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        log::error(&format!(
            "cannot create WebView2 data dir {}: {e}",
            leaf_name(&data_dir)
        ));
    }
    // The remember-me witness: the profile above is
    // the one pinned folder every launch reuses; whether a cookies
    // database already exists inside it is the ground truth for
    // "a previous session's sign-ins persisted". Existence only —
    // the database's contents are never read.
    log::info(&format!(
        "profile: persistent, cookies db present={}",
        pico_core::core::media::cookies_db_present(&data_dir)
    ));
    // THE explicit WebView2 user-data folder. Every
    // WebView in the app (the chrome, built by build_chrome,
    // and every content/internal view, built by
    // build_content_view) is created on this ONE context —
    // there is no other WebViewBuilder in the tree — so the
    // runtime never falls back to a default folder and no
    // `Pico.exe.WebView2` / `EBWebView` folder can appear
    // beside the exe. Pinned by a source-scan test in
    // tests/portable_data.rs.
    let mut web_ctx = WebContext::new(Some(data_dir.clone()));

    // The chrome is the app's only control surface; if it cannot be
    // created there is no app — per-tab resilience starts below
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
        Err(first_err) => {
            // One retry with GPU acceleration disabled: a
            // broken GPU driver must not be a dead browser.
            // Fresh context, because the failed environment
            // may be poisoned; every later WebView reads the
            // same flag through browser_args().
            log::error(&format!(
                "chrome creation failed ({first_err}); retrying with software rendering"
            ));
            SOFTWARE_RENDERING.store(true, std::sync::atomic::Ordering::Relaxed);
            // Bounded retries, not one: the first attempt
            // may have started the runtime's browser
            // process over this user-data folder before
            // failing, and WebView2 refuses a second
            // environment over the same folder with
            // different options while that process lives.
            // Dropping the failed context lets it exit,
            // but asynchronously — an immediate retry can
            // lose that race and report a dead browser
            // that a short wait would have saved.
            let mut last_err = String::new();
            let mut built = None;
            for attempt in 0..8 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                web_ctx = WebContext::new(Some(data_dir.clone()));
                match build_chrome(
                    &window,
                    &mut web_ctx,
                    &shared,
                    &proxy,
                    phys_to_rect(chrome_phys),
                ) {
                    Ok(v) => {
                        built = Some(v);
                        break;
                    }
                    Err(e) => last_err = e,
                }
            }
            match built {
                Some(v) => {
                    log::info("chrome created with software rendering (GPU disabled)");
                    v
                }
                None => fatal_webview(
                    "create the browser chrome (WebView2 runtime may be missing or damaged)",
                    &last_err,
                ),
            }
        }
    };
    harden_webview_profile(&chrome, "chrome");
    attach_process_failed(&chrome, None, proxy.clone());
    log::info("chrome webview created (generation 1); awaiting ready handshake");

    let (watch_tx, watch_rx) = std::sync::mpsc::sync_channel::<(u64, Vec<PathBuf>)>(256);

    // The Shield: the runtime exists from the first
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
    let shield_lists: ShieldListsCell = Arc::new(Mutex::new(ShieldListsSnap::default()));
    {
        let shield_bg = shield.clone();
        let shield_wake_bg = shield_wake.clone();
        let shield_lists_bg = shield_lists.clone();
        let proxy_bg = proxy.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            // Public build: no list content ships in the
            // binary. Lists come from the data/lists cache
            // or a download (core::lists owns the policy —
            // per-list independence, mirrors, validation;
            // winhttp_get_progress is the transport). Each list is
            // cached as soon as it validates and partial
            // coverage installs immediately; missing lists
            // keep retrying on a backoff (60 s, 2 m, 5 m,
            // then every 10 m, ladder reset whenever a list
            // newly caches) until the set is complete. The
            // fail-open law throughout. No fetch attempt
            // starts while Shield is off — the thread parks
            // on the wake Condvar; toggling ON or a manual
            // shield_retry wakes it for an immediate attempt.
            // An in-flight fetch may finish and install
            // (harmless — decide() reads the toggle), but no
            // NEW attempt starts while off.
            use pico_core::core::lists::{AcquireEvent, AcquireOutcome};
            let cache_dir = pico_core::core::lists::lists_dir(&pstore::pico_dir());
            // Coverage of the engine currently installed by
            // this thread; never replace it with a thinner
            // one (e.g. cache files corrupted mid-session).
            let installed_have = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let install_engine =
                |engine: pico_core::core::shield::ShieldEngine,
                 have: usize,
                 total: usize,
                 shield_bg: &Arc<ShieldRuntime>,
                 proxy_bg: &EventLoopProxy<UserEvent>| {
                    if have < installed_have.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    installed_have.store(have, std::sync::atomic::Ordering::Relaxed);
                    let report = engine.report().clone();
                    let (script, info) = engine.build_document_script(
                        engine.derived_cosmetic_budget().max(COSMETIC_SCRIPT_BUDGET),
                        engine
                            .derived_scriptlet_budget()
                            .max(SCRIPTLET_SCRIPT_BUDGET),
                    );
                    log::info(&format!(
                    "shield: lists compiled ({have}/{total} lists) — {} network, {} cosmetic ({} generic + {} specific on {} hosts), {} scriptlets ({} entries on {} hosts), {} skipped — in {}ms; document script {} bytes ({} cosmetic hosts, {} scriptlet hosts)",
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
                    let _ = proxy_bg.send_event(UserEvent::ShieldReady);
                };
            // Whatever is already cached protects from the
            // first second, partial included; the acquire
            // loop below refreshes/completes it.
            if let Some((engine, have)) = pico_core::core::lists::compile_from_cache(&cache_dir) {
                let total = pico_core::core::lists::LIST_SOURCES.len();
                set_shield_lists(
                    &shield_lists_bg,
                    if have >= total { "ready" } else { "partial" },
                    have,
                    total,
                    format!("{have} of {total} filter lists ready (from cache)"),
                );
                log::info(&format!(
                    "shield: engine installed from standing cache ({have}/{total} lists; refresh follows)"
                ));
                install_engine(engine, have, total, &shield_bg, &proxy_bg);
            }
            // Transport with byte progress into the status
            // cell (throttled to 128 KiB steps): a slow
            // multi-megabyte download shows movement.
            let fetch = {
                let cell = shield_lists_bg.clone();
                let proxy = proxy_bg.clone();
                let last_kb = Arc::new(std::sync::atomic::AtomicU64::new(0));
                move |url: &str, max_bytes: usize| {
                    let host = pico_core::core::lists::url_host(url).to_string();
                    let file = url.rsplit('/').next().unwrap_or("list").to_string();
                    let cell2 = cell.clone();
                    let proxy2 = proxy.clone();
                    let last_kb2 = last_kb.clone();
                    last_kb.store(0, std::sync::atomic::Ordering::Relaxed);
                    winhttp_get_progress(url, max_bytes, &move |bytes| {
                        let kb = bytes / 1024;
                        let prev = last_kb2.load(std::sync::atomic::Ordering::Relaxed);
                        if kb >= prev + 128 {
                            last_kb2.store(kb, std::sync::atomic::Ordering::Relaxed);
                            let (have, total) = {
                                let g = cell2
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                (g.have, g.total)
                            };
                            set_shield_lists(
                                &cell2,
                                "downloading",
                                have,
                                total,
                                format!("Downloading {file} from {host} — {kb} KB so far"),
                            );
                            let _ = proxy2.send_event(UserEvent::ShieldListsChanged);
                        }
                    })
                }
            };
            let mut ladder = 0usize;
            'acquire: loop {
                // Park until Shield is toggled on.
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
                let observer = {
                    let cell = shield_lists_bg.clone();
                    let proxy = proxy_bg.clone();
                    let shield_bg2 = shield_bg.clone();
                    let installed_have2 = installed_have.clone();
                    move |ev: AcquireEvent| match ev {
                        AcquireEvent::Fetching {
                            label,
                            host,
                            index,
                            total,
                        } => {
                            let (have, lists_total) = {
                                let g = cell
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                (g.have, g.total)
                            };
                            set_shield_lists(
                                &cell,
                                "downloading",
                                have,
                                lists_total,
                                format!(
                                    "Downloading {label} from {host} ({index} of {total} to fetch)"
                                ),
                            );
                            let _ = proxy.send_event(UserEvent::ShieldListsChanged);
                        }
                        AcquireEvent::Installed {
                            engine,
                            have,
                            total,
                        } => {
                            // Partial coverage goes live the
                            // moment it compiles.
                            if have >= installed_have2.load(std::sync::atomic::Ordering::Relaxed) {
                                installed_have2.store(have, std::sync::atomic::Ordering::Relaxed);
                                let (script, _info) = engine.build_document_script(
                                    engine.derived_cosmetic_budget().max(COSMETIC_SCRIPT_BUDGET),
                                    engine
                                        .derived_scriptlet_budget()
                                        .max(SCRIPTLET_SCRIPT_BUDGET),
                                );
                                log::info(&format!(
                                    "shield: partial engine installed ({have}/{total} lists)"
                                ));
                                shield_bg2.install(*engine, script);
                                let _ = proxy.send_event(UserEvent::ShieldReady);
                            }
                        }
                    }
                };
                let report =
                    pico_core::core::lists::acquire_lists_observed(&cache_dir, &fetch, &observer);
                for w in &report.warnings {
                    log::info(w);
                }
                let complete = report.complete();
                let detail = report.detail();
                match report.outcome {
                    AcquireOutcome::Ready(engine) => {
                        set_shield_lists(
                            &shield_lists_bg,
                            if complete { "ready" } else { "partial" },
                            report.have,
                            report.total,
                            detail.clone(),
                        );
                        let _ = proxy_bg.send_event(UserEvent::ShieldListsChanged);
                        install_engine(*engine, report.have, report.total, &shield_bg, &proxy_bg);
                        if complete {
                            log::info(&format!("shield: filter lists complete — {detail}"));
                            break 'acquire;
                        }
                        log::error(&format!(
                            "shield: partial coverage ({}/{} lists) — {detail}; retrying missing lists",
                            report.have, report.total
                        ));
                    }
                    AcquireOutcome::Unavailable(why) => {
                        set_shield_lists(
                            &shield_lists_bg,
                            "missing",
                            report.have,
                            report.total,
                            detail.clone(),
                        );
                        let _ = proxy_bg.send_event(UserEvent::ShieldListsChanged);
                        log::error(&format!(
                            "shield: lists unavailable — {why}; Shield is NOT protecting yet"
                        ));
                    }
                }
                let (wait, next) = shield_backoff_wait(ladder, report.newly_cached > 0);
                ladder = next;
                log::info(&format!("shield: retrying list download in {wait}s"));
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
        });
    }

    // Task state lives under the data dir's `downloads`
    // folder. The folder and its files are never moved,
    // copied, or rewritten, and task records are never
    // rewritten. A fresh install (no such folder) leaves the
    // field unset forever.
    // A managed copy never adopts a Downloads folder
    // beside its exe: new downloads land in the user's
    // Downloads folder (or the data home), and a legacy
    // folder recorded inside a managed tree is not
    // handed to the download manager, so no part file
    // is ever written beside a managed exe. The
    // persisted field itself is left alone — a portable
    // copy sharing this data home may still use it.
    let managed_install = crate::updater::install_kind().managed();
    {
        let current_for_legacy = pico_core::core::download::resolve_downloads_dir(
            None,
            pstore::user_downloads_dir().as_deref(),
            &pstore::pico_dir(),
        );
        if let Some(candidate) = (!managed_install)
            .then(|| pstore::legacy_downloads_candidate(&pstore::exe_dir(), &current_for_legacy))
            .flatten()
        {
            let candidate_text = candidate.to_string_lossy().into_owned();
            if persist.legacy_downloads_dir.as_deref() != Some(candidate_text.as_str()) {
                let baseline = persist.clone();
                persist.legacy_downloads_dir = Some(candidate_text);
                persist = save_state_snapshot_merged(&pstore::state_path(), &baseline, &persist).0;
            }
        }
        if let Some(legacy) = &persist.legacy_downloads_dir {
            log::info(&format!(
                "downloads: legacy folder {} (fallback for older task files)",
                leaf_name(Path::new(legacy))
            ));
        }
    }
    // Judged after the candidate recording above, so a
    // portable copy's newly recorded legacy folder is
    // handed over on this same launch, as before.
    let legacy_downloads_usable = persist.legacy_downloads_dir.clone().filter(|legacy| {
        !(managed_install && pico_core::core::install::classify_path(legacy).managed())
    });
    if managed_install
        && persist.legacy_downloads_dir.is_some()
        && legacy_downloads_usable.is_none()
    {
        log::info(
            "downloads: legacy folder inside the managed install tree is not used; nothing is written beside the exe",
        );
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
                leaf_name(&dir)
            ));
        } else {
            log::info(&format!("downloads: folder {}", leaf_name(&dir)));
        }
        // `UserEvent` is private to this module, so the
        // manager takes the proxy through its generic
        // `new_with_proxy` adapter with the event factory —
        // one indirection removed from app types.
        let manager = crate::downloads::DownloadManager::new_with_proxy(
            proxy.clone(),
            || UserEvent::DownloadsChanged,
            dir,
            pstore::pico_dir().join("downloads"),
            persist.download_connections,
            persist.downloads_max_concurrent,
            persist.downloads_speed_limit_kbps,
        );
        manager.set_legacy_downloads_dir(
            legacy_downloads_usable
                .as_ref()
                .map(std::path::PathBuf::from),
        );
        // The coordinator owns the manager from here,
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
        watch_tx,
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
        chrome_failure_escalated: false,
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
        shield_lists,
        closed_tabs: tabcmd::ClosedTabStack::new(),
        closed_tab_ids: Vec::new(),
        next_closed_tab_id: 1,
        shield_script_hash: 0,
        shield_script_gen: 0,
        shield_script_arc: None,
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
        nav_save_arm_seq: 0,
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
        find_open: false,
        find_query: String::new(),
        find_case: false,
        find_count: -1,
        find_active: -1,
        zoom_by_origin: std::collections::HashMap::new(),
        tab_search_open: false,
        help_open: false,
        update_status: UpdateStatus::Idle,
        update_release: None,
        update_notes: Vec::new(),
        update_open: false,
        update_manual: false,
        update_gen: 0,
        update_cancel: Arc::new(AtomicBool::new(false)),
        update_installing: false,
        update_confirmed: false,
        site_panel_open: false,
        permission_prompt: None,
        fullscreen: false,
        session_dirty: false,
        // Stamped at construction, not 0: the first
        // push_state beats (session restore adding tabs
        // one by one) must not flush a PARTIAL restored
        // session over the snapshot being restored. The
        // armed idle timer lands the full set ~1 s later.
        session_last_save_ms: wall_now_ms(),
        session_save_arm_seq: 0,
        state_dirty: false,
        state_last_save_ms: 0,
        state_save_arm_seq: 0,
        blocked_popup_url: None,
        element_fullscreen: false,
    };

    // Per-site settings from state.json into their live
    // owners: zoom map, Shield/Lite exemptions, remembered
    // permission answers.
    app.zoom_by_origin = zoom_map_from_persist(&app.persist.zoom_by_origin);
    app.shield
        .set_exempt_origins(app.persist.shield_exempt_origins.clone());
    app.lite
        .set_exempt_origins(app.persist.lite_exempt_origins.clone());
    permission_memory_load(&app.persist.permission_answers.clone());

    // Also registers the environment's BrowserProcessExited
    // log observer.
    app.adopt_chrome_environment();

    // Seed the shared Downloads-page init data with the
    // coordinator's REAL snapshot (restored tasks included)
    // before any tab can render the page.
    app.push_downloads_page(true);
    // History init data is NOT seeded here: the payload
    // is deferred until the history
    // surface is actually opened — `open_history_page`
    // forces the push, and `render_history` builds from
    // the mirror on a first serve that beats it.

    // The updated marker is ours, never a page to open:
    // strip it before URL handling.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .filter(|a| a != pico_core::core::update::UPDATED_ARG)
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
            // The raw argument went to the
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
        // Session restore: reopen the tabs the last session
        // held (crash or clean exit alike). Startup
        // arguments win over restore — an explicit open
        // request is the user's intent for this launch.
        let restored =
            pico_core::core::session::load_session(&pico_core::core::session::session_path())
                .filter(|s| !s.tabs.is_empty());
        match restored {
            Some(snapshot) => {
                let count = snapshot.tabs.len();
                let mut active_id = 0u64;
                let mut opened = 0usize;
                for (i, tab) in snapshot.tabs.iter().enumerate() {
                    let is_start = tab.url == START_URL;
                    let id = app.add_tab(&tab.url, is_start, false);
                    if id == 0 {
                        // The tab was refused (a `file://` URL the
                        // navigation allowlist does not admit, or
                        // the tab cap). Skip it rather than
                        // counting a tab that never opened.
                        continue;
                    }
                    opened += 1;
                    if let Some(record) = app.tabs.iter_mut().find(|t| t.id == id) {
                        record.pinned = tab.pinned;
                        if !tab.title.is_empty() {
                            record.title = tab.title.clone();
                        }
                    }
                    if i == snapshot.active {
                        active_id = id;
                    }
                }
                if opened == 0 {
                    // Every restored tab was refused — never leave
                    // the window with no tab at all.
                    app.add_tab(START_URL, true, true);
                    app.pending_focus_addr = true;
                    log::info(&format!(
                        "session restore opened no tabs of {count}; start tab opened"
                    ));
                } else {
                    if active_id == 0 {
                        // The active tab itself was refused; land on
                        // the first tab that did open.
                        active_id = app
                            .tabs
                            .iter()
                            .find(|t| !t.parked)
                            .map(|t| t.id)
                            .unwrap_or(0);
                    }
                    if active_id != 0 {
                        app.activate(active_id, true);
                    }
                    log::info(&format!("session restored: {opened} tabs"));
                    app.set_shell_notice_success(
                        "session",
                        &format!("Restored {opened} tabs from your last session"),
                    );
                }
            }
            None => {
                app.add_tab(START_URL, true, true);
                // Startup lands on a fresh start tab —
                // the address bar takes focus for immediate typing.
                app.pending_focus_addr = true;
                log::info("no openable startup arguments; start tab opened");
            }
        }
    }
    app.layout();

    // Shell complete: show the window and arm the chrome handshake
    // watchdog. Log order is deliberate — pico.log
    // can reconstruct the whole startup sequence from these lines.
    window.set_visible(true);
    startup_mark(3, startup_t0);
    log::info("window shown (chrome + initial tab created and laid out)");
    // The merged compact header with the feather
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
    // (node_modules/.git), skip roots that already left the server,
    // and fire the per-root SSE broadcast immediately;
    // the UI thread then runs its fallback for tabs that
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
            // Sliding quiet period (~200 ms of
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
                // Modal guard: forwarded shell chords (the
                // content accelerator's whole vocabulary,
                // F1/F5/F11 included) do not act behind a
                // permission prompt, the help card or the
                // update dialog. Dropped, not queued.
                ev @ (UserEvent::DownloadsPageShortcut
                | UserEvent::AltNavShortcut { .. }
                | UserEvent::AltHomeShortcut
                | UserEvent::HistoryPageShortcut
                | UserEvent::BookmarkShortcut
                | UserEvent::MoveTabShortcut { .. }
                | UserEvent::ReopenClosedTab
                | UserEvent::NewTabShortcut
                | UserEvent::CloseTabShortcut
                | UserEvent::CycleTabShortcut { .. }
                | UserEvent::FocusAddressShortcut
                | UserEvent::FindShortcut
                | UserEvent::ReloadShortcut
                | UserEvent::ZoomShortcut { .. }
                | UserEvent::FullscreenShortcut
                | UserEvent::TabSearchShortcut
                | UserEvent::HelpShortcut
                | UserEvent::PrintShortcut
                | UserEvent::ScreenshotShortcut
                | UserEvent::SwitchTabIndex { .. }
                | UserEvent::CycleTabPage { .. }
                | UserEvent::NewWindowShortcut
                | UserEvent::CloseWindowShortcut
                | UserEvent::ReaderShortcut
                | UserEvent::DuplicateTabShortcut
                | UserEvent::ViewSourceShortcut
                | UserEvent::OpenFileShortcut
                | UserEvent::BookmarksShortcut)
                    if app.shortcut_blocked_by_modal(&ev) =>
                {
                    log::info("shell shortcut held behind a modal surface");
                }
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
                                follow = Some((t.url.clone(), clean));
                            }
                        }
                        // The page's reported title
                        // settles into its history entry —
                        // and into the session snapshot.
                        if let Some((url, title)) = follow {
                            app.mark_session_dirty();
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
                UserEvent::NewWindow {
                    tab,
                    url: raw_url,
                    user_initiated,
                } => {
                    // Popup policy: a request without a user
                    // gesture is blocked with a notice (one
                    // click opens it); gesture popups and
                    // target=_blank clicks open normally.
                    // External protocols (mailto:/tel:) hand
                    // off to the OS instead of dying silently —
                    // but only on a user gesture; without one
                    // they are blocked like any other popup,
                    // with the same one-click way to open.
                    if !user_initiated
                        && (raw_url.starts_with("http://")
                            || raw_url.starts_with("https://")
                            || is_external_protocol(&raw_url))
                    {
                        log::info(&format!(
                            "new-window: popup blocked (no gesture): {}",
                            redact_url(&raw_url)
                        ));
                        app.blocked_popup_url = Some(raw_url.clone());
                        // The pill names where the popup would
                        // GO (the destination origin — the
                        // source is the page already on
                        // screen): "Popup blocked" alone does
                        // not say what a click would open, and
                        // "from" would imply the destination
                        // sent it.
                        let popup_origin = origin_of(&raw_url)
                            .and_then(|o| pico_core::core::shield::host_of(&o))
                            .unwrap_or_else(|| "this page".to_string());
                        app.set_shell_notice(
                            "popup",
                            &format!("Popup blocked to {popup_origin} — click to open it"),
                        );
                    } else if external_protocol_allowed(&raw_url, user_initiated) {
                        open_external_protocol(&raw_url);
                    } else if app.tab_index(tab).is_none() {
                        log::info(&format!(
                            "new-window: dropped (source tab {tab} closed): {}",
                            redact_url(&raw_url)
                        ));
                    } else {
                        // The routing decision is core's pure function:
                        // allowlisted http/https
                        // opens a new tab (add_tab enforces the 30-tab
                        // cap and logs its own refusal); internal
                        // action URLs and every other scheme are denied
                        // with their reason. One pico.log line per
                        // decision either way, so a popup that "does
                        // nothing" is always explainable from the log.
                        match route_new_window(&raw_url) {
                            NewWindowRoute::OpenTab(url) => {
                                let is_start = url == START_URL;
                                // Ctrl+click / middle-click on a page link
                                // opens a BACKGROUND tab — poll the modifier
                                // state here, in the NewWindow path, and
                                // thread it through the funnel.
                                let background = new_window_background_requested();
                                let new_id = if is_start {
                                    app.open_new_tab_mode(None, background)
                                } else {
                                    app.open_new_tab_mode(Some(&url), background)
                                };
                                if new_id > 0 {
                                    // A tab a PAGE opened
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
                    // The ONLY place start-page actions are decided:
                    // both transports land here and
                    // go through core::action::dispatch.
                    app.on_start_action(tab, source);
                }
                UserEvent::DownloadBlocked { uri } => {
                    // The chrome webview's downloads stay denied:
                    // the line is the whole handling —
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
                    // page: open the managed page.
                    log::info("history page opened (shortcut or page link)");
                    app.open_history_page();
                }
                UserEvent::BookmarkShortcut => {
                    // Ctrl+D from content focus:
                    // the star's keyboard twin.
                    app.toggle_active_bookmark();
                }
                UserEvent::NavCandidate { tab, nav_id, url } => {
                    // A navigation's committed document started
                    // loading — queue its (nav_id, url) candidate
                    // in the tab's PendingVisit. A candidate
                    // evicted by the bounded queue records at once
                    // (the lost-verdict doctrine), with the tab's
                    // settled title. A candidate for a gone tab
                    // has nowhere to queue and is dropped silently
                    // — the tab's close flush already ran.
                    if let Some(idx) = app.tab_index(tab) {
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
                    // A verdict whose id matches nothing
                    // (NoMatch — the candidate was already
                    // flushed or evicted, or the navigation
                    // never produced a candidate) decides
                    // nothing, silently. The verdict is ALSO
                    // the reveal resolution for a navigation
                    // refused at NavigationStarting — such a
                    // navigation produces no page-load event,
                    // so without this a fresh tab refused that
                    // way would strand the previous view
                    // visible under its own tab strip entry
                    // forever.
                    app.reveal_pending_tab(tab);
                    if !success {
                        // A failed/refused navigation never
                        // committed: its pending target stops
                        // being live (Lite's watch fact must
                        // not exempt the page that stayed).
                        // Only the live flag settles — the
                        // target URL remains for the
                        // main-frame determination, and a
                        // superseding navigation re-arms
                        // liveness at its own start.
                        app.shield.settle_pending_main(tab);
                    }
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
                    // A refusal degrades to the letter tile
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
                    // content focus: move the
                    // ACTIVE tab one position.
                    let active = app.active;
                    log::info(&format!("tab move shortcut: dir={dir} (ctrl+shift+page)"));
                    app.move_tab_step(active, dir);
                }
                UserEvent::NavAction { tab, body } => {
                    // The ONLY place start/history-page nav
                    // bodies are decided: the IPC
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
                    // Pico's own context menu: the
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
                    // The manager's state moved: the
                    // coordinator diffs task statuses into
                    // transition notices itself; its effects
                    // re-push the surfaces through the
                    // signature gates.
                    let effects = app.dl.backend_changed();
                    // Progress-only ticks coalesce to ~1 Hz when
                    // neither the downloads popover nor a
                    // downloads page is the visible surface. A
                    // dropped tick's effects are only the two
                    // snapshot pushes, and the next executed tick
                    // pushes the then-current snapshot, so nothing
                    // goes stale; the chrome badge rides those
                    // pushes and stays fresh at the 1 Hz cadence.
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
                    app.on_downloads_page_body(tab, &body);
                }
                UserEvent::DownloadNoticeExpired { seq } => {
                    let effects = app.dl.notice_expired(seq);
                    app.exec_dl_effects(effects);
                }
                UserEvent::StateSaveDue { seq } => {
                    if seq == app.state_save_arm_seq {
                        app.state_save_arm_seq = 0;
                        app.flush_state_save();
                    }
                }
                UserEvent::NavSaveDue { seq } => {
                    if seq == app.nav_save_arm_seq {
                        app.nav_save_arm_seq = 0;
                        app.flush_nav_save();
                    }
                }
                UserEvent::SessionSaveDue { seq } => {
                    if seq == app.session_save_arm_seq {
                        app.session_save_arm_seq = 0;
                        if app.session_dirty {
                            app.save_session_now();
                        }
                    }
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
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                    app.on_process_failed(tab, kind, reason, exit_code, description);
                }
                UserEvent::BrowserProcessExited { kind, process_id } => {
                    // Log-only: the per-view ProcessFailed
                    // events drive recovery.
                    log::error(&format!(
                        "webview browser process exited: kind={kind} pid={process_id}"
                    ));
                }
                UserEvent::RevealWatchdog { tab, seq } => {
                    app.on_reveal_watchdog(tab, seq);
                }
                UserEvent::ReopenClosedTab => {
                    // Ctrl+Shift+T from content focus.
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
                UserEvent::FindCounts { tab, count, active } => {
                    if app.find_open && tab == app.active {
                        app.find_count = count;
                        app.find_active = active;
                        app.push_state(true);
                    }
                }
                UserEvent::PermissionRequested {
                    tab,
                    origin,
                    kind,
                    token,
                } => {
                    app.permission_prompt = Some((tab, origin, kind, token));
                    app.layout();
                    app.push_state(true);
                    let _ = app.chrome.focus();
                }
                UserEvent::ElementFullscreen { tab, on } => {
                    if tab == app.active {
                        use tao::window::Fullscreen;
                        if on && !app.fullscreen {
                            app.capture_geometry();
                            app.window
                                .set_fullscreen(Some(Fullscreen::Borderless(None)));
                            app.element_fullscreen = true;
                        } else if !on && app.element_fullscreen {
                            app.window.set_fullscreen(None);
                            app.element_fullscreen = false;
                        }
                        app.layout();
                    }
                }
                UserEvent::FindShortcut => app.open_find(),
                UserEvent::ReloadShortcut => app.reload_active(),
                UserEvent::ZoomShortcut { dir } => app.zoom_active(dir),
                UserEvent::FullscreenShortcut => app.toggle_fullscreen(),
                UserEvent::TabSearchShortcut => {
                    app.close_all_panels();
                    app.tab_search_open = true;
                    app.layout();
                    app.push_state(true);
                    let _ = app.chrome.focus();
                }
                UserEvent::HelpShortcut => {
                    if app.help_open {
                        app.help_open = false;
                    } else {
                        app.close_all_panels();
                        app.help_open = true;
                    }
                    app.layout();
                    app.push_state(true);
                    let _ = app.chrome.focus();
                }
                UserEvent::PrintShortcut => app.print_active(),
                UserEvent::ScreenshotShortcut => app.screenshot_active(),
                UserEvent::SwitchTabIndex { index } => app.switch_tab_index(index),
                UserEvent::CycleTabPage { dir } => app.cycle_tab(dir),
                UserEvent::NewWindowShortcut => app.open_new_window(),
                UserEvent::CloseWindowShortcut => {
                    if !app.update_blocks_quit() {
                        app.exit_flush();
                        *control_flow = ControlFlow::Exit;
                    }
                }
                UserEvent::ReaderShortcut => app.toggle_reader(),
                UserEvent::DuplicateTabShortcut => {
                    let active = app.active;
                    app.exec_tab(&tabcmd::TabCommand::Duplicate { tab: active });
                }
                UserEvent::ViewSourceShortcut => app.view_source_active(),
                UserEvent::OpenFileShortcut => app.open_file_dialog(),
                UserEvent::BookmarksShortcut => app.open_bookmarks(),
                UserEvent::SearchSelection { text } => {
                    let id = app.open_new_tab(None);
                    if id > 0 {
                        app.navigate_active(&text);
                    }
                }
                UserEvent::ScreenshotDone { name } => match name {
                    Some(name) => {
                        log::info("screenshot saved to Downloads");
                        app.set_shell_notice_success(
                            "screenshot",
                            &format!("Screenshot saved: {name}"),
                        );
                    }
                    None => {
                        log::error("screenshot failed");
                        app.set_shell_notice("screenshot", "Screenshot failed");
                    }
                },
                UserEvent::ShieldReady => {
                    app.on_shield_ready();
                }
                UserEvent::ShieldListsChanged => {
                    app.shield_available = app.shield.engine_snapshot().is_some();
                    app.push_state(false);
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
                UserEvent::UpdateCheckDone { gen, result } => {
                    app.on_update_check_done(gen, result);
                }
                UserEvent::UpdateProgress { gen, progress } => {
                    app.on_update_progress(gen, progress);
                }
                UserEvent::UpdateDownloadDone { gen, result } => {
                    app.on_update_download_done(gen, result);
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
                        let in_root = t.root_id.is_some_and(|r| roots.contains(&r));
                        if !in_root || t.view.is_none() {
                            continue;
                        }
                        if t.last_load_start.is_some_and(|s| s > broadcast_at) {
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
                    app.notify_parent_moved();
                }
                WindowEvent::Resized(_) => {
                    app.layout();
                    app.capture_geometry();
                    app.push_state(false);
                }
                WindowEvent::ScaleFactorChanged { .. } => {
                    // Re-capture geometry at the new scale so a
                    // crash after a DPI change does not restore
                    // stale-scale coordinates.
                    app.capture_geometry();
                    app.layout();
                    app.push_state(false);
                }
                WindowEvent::CloseRequested => {
                    if !app.update_blocks_quit() {
                        app.exit_flush();
                        *control_flow = ControlFlow::Exit;
                    }
                }
                WindowEvent::Focused(false) => {
                    // The user left the window entirely:
                    // panels close, same law as a
                    // click into the page.
                    app.close_all_panels();
                }
                _ => {}
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod shield_fetch_tests {
    use super::{shield_backoff_wait, winhttp_error_words};

    #[test]
    fn winhttp_errors_read_as_plain_words() {
        assert!(winhttp_error_words(12002).contains("timed out"));
        assert!(winhttp_error_words(12007).contains("could not resolve host name"));
        assert!(winhttp_error_words(12029).contains("could not connect"));
        assert!(winhttp_error_words(12175).contains("TLS/certificate error"));
        assert!(winhttp_error_words(12030).contains("connection error"));
        assert!(winhttp_error_words(12152).contains("invalid server response"));
        // Unmapped codes keep their number for diagnosis.
        assert_eq!(winhttp_error_words(99999), "network error 99999");
    }

    #[test]
    fn migration_lock_verdict_covers_fresh_dead_and_recycled_holders() {
        use super::{migration_lock_verdict, MigrationLockVerdict as V};
        // Empty/unreadable but fresh: a holder mid-write.
        assert_eq!(
            migration_lock_verdict(Some(""), 100, 10, Some(5), false, None),
            V::Held
        );
        assert_eq!(
            migration_lock_verdict(None, 100, 10, Some(5), false, None),
            V::Held
        );
        // Empty and stale: a crashed holder's leftover.
        assert_eq!(
            migration_lock_verdict(Some(""), 60_000, 10, Some(5), false, None),
            V::Break
        );
        // Dead holder.
        assert_eq!(
            migration_lock_verdict(Some("42 7"), 60_000, 10, Some(5), false, None),
            V::Break
        );
        // Alive holder, start times agree: held.
        assert_eq!(
            migration_lock_verdict(Some("42 7"), 60_000, 10, Some(5), true, Some(7)),
            V::Held
        );
        // Alive pid, different start: recycled, real holder gone.
        assert_eq!(
            migration_lock_verdict(Some("42 7"), 60_000, 10, Some(5), true, Some(9)),
            V::Break
        );
        // Our own lock, and a pid recycled to us.
        assert_eq!(
            migration_lock_verdict(Some("10 5"), 100, 10, Some(5), true, Some(5)),
            V::AlreadyOurs
        );
        assert_eq!(
            migration_lock_verdict(Some("10 3"), 60_000, 10, Some(5), true, Some(5)),
            V::Break
        );
    }

    #[test]
    fn count_labels_and_import_notice_use_singular_forms() {
        use super::{bookmark_import_notice, count_label};
        assert_eq!(count_label(1, "bookmark", "bookmarks"), "1 bookmark");
        assert_eq!(count_label(2, "bookmark", "bookmarks"), "2 bookmarks");
        assert_eq!(count_label(0, "entry", "entries"), "0 entries");
        assert_eq!(bookmark_import_notice(1, 0), "Imported 1 bookmark");
        assert_eq!(
            bookmark_import_notice(1, 1),
            "Imported 1 bookmark, 1 entry skipped (duplicate, screened, or over the limit)"
        );
        assert_eq!(
            bookmark_import_notice(3, 2),
            "Imported 3 bookmarks, 2 entries skipped (duplicate, screened, or over the limit)"
        );
    }

    #[test]
    fn leaf_name_redacts_parent_paths() {
        use super::leaf_name;
        use std::path::Path;
        assert_eq!(leaf_name(Path::new("/home/someone/AppData/Pico")), "Pico");
        assert_eq!(leaf_name(Path::new("pico.log")), "pico.log");
        assert_eq!(leaf_name(Path::new("/")), "(root)");
    }

    #[test]
    fn shield_generations_hash_apart_and_wrap_with_the_guard() {
        use super::{shield_script_hash, wrapped_shield_script};
        assert_ne!(shield_script_hash("partial"), shield_script_hash("full"));
        assert_eq!(shield_script_hash("same"), shield_script_hash("same"));
        let wrapped = wrapped_shield_script(3, "PAYLOAD");
        assert!(wrapped.contains("__picoShieldGen"));
        assert!(wrapped.contains("if(g>3)return;"));
        assert!(wrapped.contains("__picoShieldCosmetic=0"));
        assert!(wrapped.contains("__picoShieldScriptlets=0"));
        assert!(!wrapped.contains("__picoCollapse=0"));
        assert!(wrapped.contains("PAYLOAD"));
    }

    #[test]
    fn forgetting_permissions_only_drops_the_named_origin() {
        use super::{forget_permissions_for_origin, remember_permission};
        remember_permission("https://forget-me.example", "camera", true);
        remember_permission("https://forget-me.example", "microphone", false);
        remember_permission("https://keep-me.example", "camera", true);
        assert_eq!(
            forget_permissions_for_origin("https://forget-me.example"),
            2
        );
        assert_eq!(
            forget_permissions_for_origin("https://forget-me.example"),
            0
        );
        assert_eq!(forget_permissions_for_origin("https://keep-me.example"), 1);
    }

    #[test]
    fn spare_adoption_respects_the_tab_cap() {
        use super::spare_adoption_allowed;
        assert!(spare_adoption_allowed(0, 30));
        assert!(spare_adoption_allowed(29, 30));
        // 30 real tabs beside a warmed spare: adoption
        // would make 31.
        assert!(!spare_adoption_allowed(30, 30));
        assert!(!spare_adoption_allowed(31, 30));
    }

    #[test]
    fn pv_version_witnesses_presence() {
        use super::pv_means_present;
        assert!(pv_means_present("151.0.4129.78"));
        assert!(pv_means_present(" 1 "));
        assert!(!pv_means_present(""));
        assert!(!pv_means_present("0.0.0.0"));
        assert!(!pv_means_present("0"));
    }

    #[test]
    fn sensitive_roots_are_named_ordinary_folders_are_not() {
        use super::sensitive_root_reason;
        use std::path::Path;
        let home = Path::new("/home/user");
        let pico = Path::new("/home/user/AppData/Local/Pico");
        let win = Path::new("/Windows");
        let reason = |f: &str| sensitive_root_reason(Path::new(f), Some(home), pico, Some(win));
        assert_eq!(reason("/"), Some("a whole drive"));
        assert_eq!(reason("/home/user"), Some("your home folder"));
        assert_eq!(reason("/home"), Some("your home folder"));
        assert_eq!(
            reason("/home/user/.ssh"),
            Some("a folder holding credentials")
        );
        assert_eq!(
            reason("/home/user/AppData/Local/Pico"),
            Some("Pico's own data folder")
        );
        assert_eq!(reason("/Windows"), Some("the Windows folder"));
        assert_eq!(reason("/home/user/AppData"), Some("your AppData folder"));
        // Ordinary project folders stay silent, including
        // one nested under home or deep inside AppData.
        assert_eq!(reason("/home/user/projects/site"), None);
        assert_eq!(reason("/home/user/AppData/Local/Temp/site"), None);
        assert_eq!(reason("/srv/site"), None);
    }

    #[test]
    fn zoom_map_round_trips_permille() {
        use super::zoom_map_from_persist;
        let map = zoom_map_from_persist(&[
            ("https://a.example".to_string(), 1250),
            ("https://b.example".to_string(), 800),
        ]);
        assert_eq!(map["https://a.example"], 1.25);
        assert_eq!(map["https://b.example"], 0.8);
        assert!(zoom_map_from_persist(&[]).is_empty());
    }

    #[test]
    fn permission_memory_load_replaces_never_merges() {
        use super::{permission_memory_load, permission_memory_snapshot};
        permission_memory_load(&[(
            "https://gone.example".to_string(),
            "camera".to_string(),
            true,
        )]);
        assert_eq!(permission_memory_snapshot().len(), 1);
        // A peer removed the answer: the reload must drop
        // it, not keep it alive for the next save.
        permission_memory_load(&[]);
        assert!(permission_memory_snapshot().is_empty());
    }

    #[test]
    fn modal_guard_blocks_chords_except_f1_closing_help() {
        use super::modal_blocks_shortcut;
        // No modal: nothing blocked.
        assert!(!modal_blocks_shortcut(false, false, false, false));
        assert!(!modal_blocks_shortcut(false, false, false, true));
        // Each modal alone blocks ordinary chords.
        assert!(modal_blocks_shortcut(true, false, false, false));
        assert!(modal_blocks_shortcut(false, true, false, false));
        assert!(modal_blocks_shortcut(false, false, true, false));
        // F1 closes help only when help is the sole modal.
        assert!(!modal_blocks_shortcut(false, true, false, true));
        assert!(modal_blocks_shortcut(true, true, false, true));
        assert!(modal_blocks_shortcut(false, true, true, true));
        assert!(modal_blocks_shortcut(true, false, false, true));
    }

    #[test]
    fn backoff_ladder_climbs_caps_and_resets_on_progress() {
        assert_eq!(shield_backoff_wait(0, false), (60, 1));
        assert_eq!(shield_backoff_wait(1, false), (120, 2));
        assert_eq!(shield_backoff_wait(2, false), (300, 3));
        assert_eq!(shield_backoff_wait(3, false), (600, 3));
        assert_eq!(shield_backoff_wait(99, false), (600, 3));
        assert_eq!(shield_backoff_wait(3, true), (60, 1));
    }
}
