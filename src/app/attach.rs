//! WebView event attachment (split out of `app.rs`, pure
//! move): the `attach_*` handler wirings, each in a real
//! form and a non-Windows stub form.

use super::*;

/// This is the one signal that can see that click: the panels
/// live in the CHROME webview's DOM, a plain click into the
/// page goes to the CONTENT webview (a separate HWND) and
/// produces no navigation, so no chrome-DOM handler or
/// navigation event ever observes it. The handler only forwards
/// the fact as [`UserEvent::ContentFocus`]; the event arm is
/// the funnel. Failures are logged, never fatal (the media
/// probe's outcome style): an older runtime may lack the event,
/// and the browser must not die for a panel law.
#[cfg(windows)]
pub(super) fn attach_panel_focus_close(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::FocusChangedEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let controller = view.controller();
        let handler = FocusChangedEventHandler::create(Box::new(move |_controller, _args| {
            let _ = proxy.send_event(UserEvent::ContentFocus { tab });
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the controller's event table
        // once registered; the token cell is a plain local.
        unsafe {
            controller
                .add_GotFocus(&handler, &mut token)
                .map_err(|e| format!("GotFocus registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "panel focus close unavailable for tab {tab}: {why}"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_panel_focus_close(
    _view: &WebView,
    _tab: u64,
    _proxy: EventLoopProxy<UserEvent>,
) {
}

/// The PageUp/PageDown pair is free: no existing binding in the tree
/// names either key (the chrome's Ctrl+Shift+Tab cycle is a different
/// chord, and plain/Ctrl PageUp stay the page's own scrolling).
/// Registered ONLY on content views (build_content_view) — the chrome
/// keeps its own handler, so no chord can double-fire. Failures are
/// logged, never fatal (the focus-close attach's outcome style): an
/// older runtime may lack the event, and the browser must not die for
/// a shortcut.
#[cfg(windows)]
pub(super) fn attach_downloads_shortcut(view: &WebView, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::AcceleratorKeyPressedEventHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
    };
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let controller = view.controller();
        let handler =
            AcceleratorKeyPressedEventHandler::create(Box::new(move |_controller, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                // SAFETY: the event args are valid for the
                // duration of this synchronous callback; every
                // call below is a documented getter/setter on
                // them, and a failed read simply leaves the key
                // untouched — the page keeps every chord this
                // handler does not positively identify as
                // Ctrl+J.
                unsafe {
                    let _ = (|| -> Result<(), String> {
                        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND(0);
                        args.KeyEventKind(&mut kind)
                            .map_err(|e| format!("KeyEventKind(): {e}"))?;
                        if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                            return Ok(()); // key-up / system-key: not ours
                        }
                        let mut vk: u32 = 0;
                        args.VirtualKey(&mut vk)
                            .map_err(|e| format!("VirtualKey(): {e}"))?;
                        // The Alt family first — Alt+Left/Right are
                        // Back/ Forward and Alt+Home is Home, from
                        // content focus exactly as from chrome focus.
                        // Ctrl must NOT be down (a Ctrl+Alt chord is
                        // the page's).
                        if GetKeyState(i32::from(VK_MENU)) < 0
                            && GetKeyState(i32::from(VK_CONTROL)) >= 0
                            && GetKeyState(i32::from(VK_SHIFT)) >= 0
                        {
                            let event = match vk {
                                0x25 => UserEvent::AltNavShortcut { dir: -1 }, // VK_LEFT
                                0x27 => UserEvent::AltNavShortcut { dir: 1 },  // VK_RIGHT
                                0x24 => UserEvent::AltHomeShortcut,            // VK_HOME
                                _ => return Ok(()),
                            };
                            args.SetHandled(true)
                                .map_err(|e| format!("SetHandled(): {e}"))?;
                            let _ = proxy.send_event(event);
                            return Ok(());
                        }
                        // Ctrl held reads as a negative i16 (the
                        // high bit is the "down" bit).
                        // F11 needs no Ctrl: the fullscreen
                        // chord is the bare key, exact (no
                        // Shift/Alt/Ctrl).
                        if vk == 0x7A
                            && GetKeyState(i32::from(VK_CONTROL)) >= 0
                            && GetKeyState(i32::from(VK_SHIFT)) >= 0
                            && GetKeyState(i32::from(VK_MENU)) >= 0
                        {
                            args.SetHandled(true)
                                .map_err(|e| format!("SetHandled(): {e}"))?;
                            let _ = proxy.send_event(UserEvent::FullscreenShortcut);
                            return Ok(());
                        }
                        // F1 is the bare shortcuts-help chord,
                        // exact like F11: any modifier makes it
                        // the page's key again.
                        if vk == 0x70
                            && GetKeyState(i32::from(VK_CONTROL)) >= 0
                            && GetKeyState(i32::from(VK_SHIFT)) >= 0
                            && GetKeyState(i32::from(VK_MENU)) >= 0
                        {
                            args.SetHandled(true)
                                .map_err(|e| format!("SetHandled(): {e}"))?;
                            let _ = proxy.send_event(UserEvent::HelpShortcut);
                            return Ok(());
                        }
                        // F5 reloads, Ctrl or not (the chrome
                        // guard's exact shape: Shift/Alt veto).
                        // Forwarded instead of left to the
                        // native accelerator so the modal
                        // guard can hold it and a failed tab
                        // retries creation.
                        if vk == 0x74
                            && GetKeyState(i32::from(VK_SHIFT)) >= 0
                            && GetKeyState(i32::from(VK_MENU)) >= 0
                        {
                            args.SetHandled(true)
                                .map_err(|e| format!("SetHandled(): {e}"))?;
                            let _ = proxy.send_event(UserEvent::ReloadShortcut);
                            return Ok(());
                        }
                        // Alt+Shift+D duplicates the active tab.
                        // Exact like the Ctrl chords: Alt and
                        // Shift both down, Ctrl up — Alt+D alone
                        // and Ctrl+Alt+Shift+D stay the page's.
                        if vk == 0x44
                            && GetKeyState(i32::from(VK_MENU)) < 0
                            && GetKeyState(i32::from(VK_SHIFT)) < 0
                            && GetKeyState(i32::from(VK_CONTROL)) >= 0
                        {
                            args.SetHandled(true)
                                .map_err(|e| format!("SetHandled(): {e}"))?;
                            let _ = proxy.send_event(UserEvent::DuplicateTabShortcut);
                            return Ok(());
                        }
                        if GetKeyState(i32::from(VK_CONTROL)) >= 0 {
                            return Ok(());
                        }
                        // The chord is exact — with Shift or Alt
                        // also down it is a different chord (a
                        // page or DevTools shortcut) and stays the
                        // page's. The tab-move pair INVERTS the
                        // Shift half of that rule — its chord IS
                        // Ctrl+Shift+PageUp/PageDown — while Alt
                        // still vetoes every chord. The tab cycle
                        // chord reads Shift the same way the
                        // chrome document does: Shift does not
                        // veto it, it selects the direction
                        // (Ctrl+Tab forward, Ctrl+Shift+Tab back).
                        // VK_T splits on Shift the same way: with
                        // Shift it is the reopen chord above,
                        // without it the new-tab chord.
                        let shift_down = GetKeyState(i32::from(VK_SHIFT)) < 0;
                        if GetKeyState(i32::from(VK_MENU)) < 0 {
                            return Ok(());
                        }
                        let event = match vk {
                            0x4A if !shift_down => UserEvent::DownloadsPageShortcut, // VK_J
                            0x48 if !shift_down => UserEvent::HistoryPageShortcut,   // VK_H
                            0x44 if !shift_down => UserEvent::BookmarkShortcut,      // VK_D
                            0x21 if shift_down => UserEvent::MoveTabShortcut { dir: -1 }, // VK_PRIOR (PageUp)
                            0x22 if shift_down => UserEvent::MoveTabShortcut { dir: 1 }, // VK_NEXT (PageDown)
                            0x21 if !shift_down => UserEvent::CycleTabPage { dir: -1 },
                            0x22 if !shift_down => UserEvent::CycleTabPage { dir: 1 },
                            0x54 if shift_down => UserEvent::ReopenClosedTab, // VK_T (Ctrl+Shift+T)
                            0x54 => UserEvent::NewTabShortcut,                // VK_T (Ctrl+T)
                            0x57 if shift_down => UserEvent::CloseWindowShortcut, // Ctrl+Shift+W
                            0x57 => UserEvent::CloseTabShortcut,              // VK_W
                            0x4C if !shift_down => UserEvent::FocusAddressShortcut, // VK_L
                            0x46 if !shift_down => UserEvent::FindShortcut,   // VK_F
                            0x50 if !shift_down => UserEvent::PrintShortcut,  // VK_P
                            0x53 if shift_down => UserEvent::ScreenshotShortcut, // Ctrl+Shift+S
                            0x41 if shift_down => UserEvent::TabSearchShortcut, // Ctrl+Shift+A
                            0x4E if !shift_down => UserEvent::NewWindowShortcut, // VK_N
                            0x4F if shift_down => UserEvent::BookmarksShortcut, // Ctrl+Shift+O
                            0x4F if !shift_down => UserEvent::OpenFileShortcut, // VK_O
                            0x52 if shift_down => UserEvent::ReaderShortcut,  // Ctrl+Shift+R
                            0x52 => UserEvent::ReloadShortcut,                // Ctrl+R
                            // VK_OEM_PLUS accepts Shift: on a US
                            // layout Ctrl+Plus IS Ctrl+Shift+=,
                            // and vetoing Shift let WebView2's
                            // native accelerator zoom the view
                            // behind the per-site record's back.
                            // OEM_MINUS and 0 keep the veto:
                            // Shift+- is "_" and Shift+0 is ")",
                            // neither is a zoom chord.
                            0xBB | 0x6B => UserEvent::ZoomShortcut { dir: 1 }, // VK_OEM_PLUS / NUMPAD+
                            0xBD | 0x6D if !shift_down => UserEvent::ZoomShortcut { dir: -1 }, // VK_OEM_MINUS / NUMPAD-
                            0x30 | 0x60 if !shift_down => UserEvent::ZoomShortcut { dir: 0 }, // 0 / NUMPAD0
                            0x55 if !shift_down => UserEvent::ViewSourceShortcut, // VK_U
                            0x31..=0x39 if !shift_down => UserEvent::SwitchTabIndex {
                                index: (vk - 0x31) as usize,
                            },
                            0x09 => UserEvent::CycleTabShortcut {
                                dir: if shift_down { -1 } else { 1 },
                            }, // VK_TAB
                            _ => return Ok(()), // not one of the forwarded chords
                        };
                        args.SetHandled(true)
                            .map_err(|e| format!("SetHandled(): {e}"))?;
                        let _ = proxy.send_event(event);
                        Ok(())
                    })();
                }
                Ok(())
            }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the controller's event table
        // once registered; the token cell is a plain local.
        unsafe {
            controller
                .add_AcceleratorKeyPressed(&handler, &mut token)
                .map_err(|e| format!("AcceleratorKeyPressed registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("page shortcuts unavailable: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_downloads_shortcut(_view: &WebView, _proxy: EventLoopProxy<UserEvent>) {}

/// The handler reads the verdict from THIS navigation's own
/// args — IsSuccess plus HttpStatusCode via
/// `ICoreWebView2NavigationCompletedEventArgs2` (0 when no
/// response was received, and 0 when the Args2 cast is
/// unavailable: successes still record on IsSuccess alone) —
/// plus the navigation's own `NavigationId` from the base args
/// (0 when that read fails), and forwards all of it as
/// [`UserEvent::NavigationSettled`]; the event arm pairs the
/// verdict with its pending history candidate BY THAT ID
/// (`core::navstore::PendingVisit`), never by whatever URL a
/// live Source read would name at dispatch time. The form still
/// read its candidate URL from the Finished event, whose URL
/// wry likewise derives from live Source, so the supersede
/// interleave could pair a verdict with the next navigation's
/// URL; id pairing is the fix.
#[cfg(windows)]
pub(super) fn attach_nav_settled(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2NavigationCompletedEventArgs2;
    use webview2_com::NavigationCompletedEventHandler;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    // An Args2 cast / HttpStatusCode
    // read failure silently defaulting the status to 0
    // would make every HTTP error page look like a
    // transport failure — log it ONCE per session (the
    // favicon-runtime warning's AtomicBool pattern).
    static ARGS2_STATUS_WARNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    let outcome = (|| -> Result<(), String> {
        let controller = view.controller();
        // SAFETY: the controller outlives this call; the
        // core it returns is the view's own WebView2.
        let core =
            unsafe { controller.CoreWebView2() }.map_err(|e| format!("CoreWebView2(): {e}"))?;
        let handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: the args are valid for this
            // synchronous callback; the getters are
            // documented, and a failed read simply
            // forwards nothing — the pending visit then
            // flushes as a record later (see the doc
            // above), never a silent loss.
            unsafe {
                let _ = (|| -> Result<(), String> {
                    let mut success = windows_core::BOOL::default();
                    args.IsSuccess(&mut success)
                        .map_err(|e| format!("IsSuccess(): {e}"))?;
                    // The verdict's identity — the base
                    // args expose the navigation's own id;
                    // 0 when the read fails (a 0 verdict
                    // matches no candidate and decides
                    // nothing).
                    let mut nav_id: u64 = 0;
                    let _ = args.NavigationId(&mut nav_id);
                    let http_status = match args
                        .cast::<ICoreWebView2NavigationCompletedEventArgs2>()
                    {
                        Ok(args2) => {
                            let mut status: i32 = 0;
                            match args2.HttpStatusCode(&mut status) {
                                Ok(()) => status,
                                Err(_) => {
                                    if !ARGS2_STATUS_WARNED
                                        .swap(true, std::sync::atomic::Ordering::Relaxed)
                                    {
                                        log::info(
                                            "nav-settled: HttpStatusCode read failed; \
                                             http status defaults to 0 \
                                             (logged once per session)",
                                        );
                                    }
                                    0
                                }
                            }
                        }
                        Err(_) => {
                            if !ARGS2_STATUS_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
                            {
                                log::info(
                                    "nav-settled: cast to \
                                     ICoreWebView2NavigationCompletedEventArgs2 failed; \
                                     http status defaults to 0 \
                                     (logged once per session)",
                                );
                            }
                            0
                        }
                    };
                    let _ = proxy.send_event(UserEvent::NavigationSettled {
                        tab,
                        nav_id,
                        success: success.as_bool(),
                        http_status,
                    });
                    Ok(())
                })();
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the core's event table
        // once registered; the token cell is a plain local.
        unsafe {
            core.add_NavigationCompleted(&handler, &mut token)
                .map_err(|e| format!("NavigationCompleted registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("nav-settled observer unavailable: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_nav_settled(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// Register the raw ContentLoading observer on one
/// content view: the candidate
/// half of the id-paired history recording whose verdict
/// half is `attach_nav_settled`. ContentLoading fires
/// when a navigation has committed and its document is
/// about to load — at THAT dispatch the core's `Source`
/// is the loading document's final URL, so the handler
/// reads it synchronously inside the callback (wry's
/// `url_from_webview` pattern: `Source` + `take_pwstr`),
/// before any later navigation can advance it, and pairs
/// it with the navigation's own `NavigationId` from the
/// event args (0 when that read fails). The pair rides
/// [`UserEvent::NavCandidate`] to the event loop, which
/// queues it in the tab's `PendingVisit` BY ID. Empty and
/// `about:blank` Sources name no page and are skipped
/// here. Attached at the same place and with the same
/// lifetime as `attach_nav_settled` (in
/// `build_content_view`, which the retry path also runs),
/// synchronously after the view is built and before the
/// event loop pumps — the same argument every `attach_*`
/// handler relies on for a fresh tab's initial navigation:
/// registration lands before any event for that view can
/// be dispatched to the loop.
/// Registration failure is logged, never fatal (the
/// nav-settled attach's outcome style): without it, no
/// candidates arrive and no visits record from verdicts;
/// pending candidates still flush as records at tab/app
/// close.
#[cfg(windows)]
pub(super) fn attach_nav_candidate(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::ContentLoadingEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let controller = view.controller();
        // SAFETY: the controller outlives this call; the
        // core it returns is the view's own WebView2.
        let core =
            unsafe { controller.CoreWebView2() }.map_err(|e| format!("CoreWebView2(): {e}"))?;
        let handler = ContentLoadingEventHandler::create(Box::new(move |sender, args| {
            let Some(sender) = sender else {
                return Ok(());
            };
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: the sender and args are valid for
            // this synchronous callback; the Source getter
            // follows wry's `url_from_webview` pattern
            // (`take_pwstr` takes ownership of the
            // CoTaskMem string), read HERE, inside the
            // dispatch, while Source still names THIS
            // loading document. A failed read forwards
            // nothing — no candidate, no record from this
            // navigation's verdict.
            unsafe {
                let _ = (|| -> Result<(), String> {
                    let mut nav_id: u64 = 0;
                    let _ = args.NavigationId(&mut nav_id);
                    let mut ptr = windows_core::PWSTR::null();
                    let url = if sender.Source(&mut ptr).is_ok() && !ptr.is_null() {
                        webview2_com::take_pwstr(ptr)
                    } else {
                        String::new()
                    };
                    if url.is_empty() || url == "about:blank" {
                        return Ok(());
                    }
                    let _ = proxy.send_event(UserEvent::NavCandidate { tab, nav_id, url });
                    Ok(())
                })();
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the core's event table
        // once registered; the token cell is a plain local.
        unsafe {
            core.add_ContentLoading(&handler, &mut token)
                .map_err(|e| format!("ContentLoading registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("nav-candidate observer unavailable: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_nav_candidate(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// Register the raw ProcessFailed observer on one view:
/// Microsoft's process-events contract
/// makes this the diagnostics AND recovery signal for a
/// browser-process exit, a renderer exit, and renderer
/// unresponsiveness — through the Pico registered
/// none of it, so a dead browser process left dead tabs
/// with no recovery path short of restarting Pico. The
/// handler reads only compact facts from THIS event's own
/// args — the kind from the base args; reason, exit code
/// and process description from the Args2 cast when the
/// runtime offers it (0 / empty when it does not) — and
/// forwards them as [`UserEvent::ProcessFailed`]; the
/// recovery policy is core's pure `core::procfail` and
/// the recovery itself runs in the event arm, NEVER in
/// this handler (Microsoft's sample schedules recovery
/// outside the handler the same way). `tab` is `None` for
/// the chrome view. Registration failure is logged, never
/// fatal (the nav-settled attach's outcome style).
#[cfg(windows)]
pub(super) fn attach_process_failed(
    view: &WebView,
    tab: Option<u64>,
    proxy: EventLoopProxy<UserEvent>,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2ProcessFailedEventArgs2, COREWEBVIEW2_PROCESS_FAILED_KIND,
        COREWEBVIEW2_PROCESS_FAILED_REASON,
    };
    use webview2_com::ProcessFailedEventHandler;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let controller = view.controller();
        // SAFETY: the controller outlives this call; the
        // core it returns is the view's own WebView2.
        let core =
            unsafe { controller.CoreWebView2() }.map_err(|e| format!("CoreWebView2(): {e}"))?;
        let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            unsafe {
                let _ = (|| -> Result<(), String> {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(0);
                    args.ProcessFailedKind(&mut kind)
                        .map_err(|e| format!("ProcessFailedKind(): {e}"))?;
                    let mut reason = 0i32;
                    let mut exit_code = 0i32;
                    let mut description = String::new();
                    if let Ok(args2) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                        let mut r = COREWEBVIEW2_PROCESS_FAILED_REASON(0);
                        if args2.Reason(&mut r).is_ok() {
                            reason = r.0;
                        }
                        let _ = args2.ExitCode(&mut exit_code);
                        let mut ptr = windows_core::PWSTR::null();
                        if args2.ProcessDescription(&mut ptr).is_ok() && !ptr.is_null() {
                            description = webview2_com::take_pwstr(ptr);
                        }
                    }
                    let _ = proxy.send_event(UserEvent::ProcessFailed {
                        tab,
                        kind: kind.0,
                        reason,
                        exit_code,
                        description,
                    });
                    Ok(())
                })();
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the core's event table
        // once registered; the token cell is a plain local.
        unsafe {
            core.add_ProcessFailed(&handler, &mut token)
                .map_err(|e| format!("ProcessFailed registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("process-failed observer unavailable: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_process_failed(
    _view: &WebView,
    _tab: Option<u64>,
    _proxy: EventLoopProxy<UserEvent>,
) {
}

/// Register the BrowserProcessExited observer on the one
/// shared WebView2 environment: the
/// environment-level twin of `attach_process_failed`'s
/// browser-exit kind — on a browser-process crash both
/// fire, in no guaranteed order. This registration only
/// LOGS (through [`UserEvent::BrowserProcessExited`]):
/// recovery is driven by the per-view ProcessFailed
/// events, which name the view that must be recreated.
/// Because the environment is shared,
/// one registration covers every view and the exit is
/// logged exactly once. Registration failure is logged,
/// never fatal.
#[cfg(windows)]
pub(super) fn attach_browser_process_exited(
    env: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
    proxy: EventLoopProxy<UserEvent>,
) {
    use webview2_com::BrowserProcessExitedEventHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Environment5, COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND,
    };
    use windows_core::Interface;

    let outcome = (|| -> Result<(), String> {
        let handler = BrowserProcessExitedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: the args are valid for this
            // synchronous callback; both getters are
            // documented, and a failed read forwards
            // nothing (the per-view ProcessFailed events
            // still drive recovery).
            unsafe {
                let mut kind = COREWEBVIEW2_BROWSER_PROCESS_EXIT_KIND(0);
                let mut process_id: u32 = 0;
                if args.BrowserProcessExitKind(&mut kind).is_ok()
                    && args.BrowserProcessId(&mut process_id).is_ok()
                {
                    let _ = proxy.send_event(UserEvent::BrowserProcessExited {
                        kind: kind.0,
                        process_id,
                    });
                }
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the environment's event
        // table once registered; the token cell is a
        // plain local.
        // `add_BrowserProcessExited` lives on
        // ICoreWebView2Environment5, not the base
        // environment interface.
        let env5 = env
            .cast::<ICoreWebView2Environment5>()
            .map_err(|e| format!("BrowserProcessExited environment cast: {e}"))?;
        unsafe {
            env5.add_BrowserProcessExited(&handler, &mut token)
                .map_err(|e| format!("BrowserProcessExited registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "browser-process-exited observer unavailable: {why}"
        ));
    }
}

/// Register the favicon pipeline on one content view: a
/// `FaviconChanged` registration on the view's
/// `ICoreWebView2_15`. When the page's icon changes, the
/// handler reads the core's current Source, derives the icon
/// host key in core (`core::icons` — a non-recordable/internal
/// source ends the pipeline silently), and asks the SAME core
/// for the icon bytes with `GetFavicon` in PNG form: the
/// browser fetched the page's declared icon from the page's own
/// origin, so no extra fetch and no third-party service exists
/// anywhere in this path.
///
/// Degradation: the `ICoreWebView2_15` cast is the one
/// hard requirement — an older WebView2 runtime does
/// not have the interface. That failure is logged ONCE
/// per session and the browser simply keeps the letter
/// tiles it has always had; every other failure is
/// logged per attach and is likewise never fatal (the
/// nav-settled attach's outcome style).
#[cfg(windows)]
pub(super) fn attach_favicon(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_15, COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
    };
    use webview2_com::{FaviconChangedEventHandler, GetFaviconCompletedHandler};
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    static FAVICON_UNAVAILABLE_WARNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    let core = match view.webview().cast::<ICoreWebView2_15>() {
        Ok(core) => core,
        Err(e) => {
            if !FAVICON_UNAVAILABLE_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::info(&format!(
                    "favicon unavailable (cast to ICoreWebView2_15: {e}); \
                     letter tiles remain (logged once per session)"
                ));
            }
            return;
        }
    };
    let outcome = (|| -> Result<(), String> {
        let handler = FaviconChangedEventHandler::create(Box::new(move |sender, _args| {
            let Some(sender) = sender else {
                return Ok(());
            };
            // SAFETY: sender is valid for the duration of
            // this synchronous callback; the Source getter
            // follows the established PWSTR pattern
            // (`take_pwstr` takes ownership of the
            // CoTaskMem string), and a failed read simply
            // forwards nothing — the tab keeps its letter
            // tile until the next change.
            unsafe {
                let _ = (|| -> Result<(), String> {
                    let mut ptr = windows_core::PWSTR::null();
                    let source = if sender.Source(&mut ptr).is_ok() {
                        webview2_com::take_pwstr(ptr)
                    } else {
                        String::new()
                    };
                    // The key derivation is core's gate:
                    // credentialed, internal and non-web
                    // sources have no key and end here.
                    let Some(host_key) = icons::icon_host_key(&source) else {
                        return Ok(());
                    };
                    let core15 = sender
                        .cast::<ICoreWebView2_15>()
                        .map_err(|e| format!("cast sender to ICoreWebView2_15: {e}"))?;
                    let completed_proxy = proxy.clone();
                    // The completion runs asynchronously,
                    // after the page may have navigated —
                    // it re-reads the webview's CURRENT
                    // Source from this clone of the sender
                    // and re-derives the host key before
                    // storing anything.
                    let completed_sender = sender.clone();
                    let completed =
                        GetFaviconCompletedHandler::create(Box::new(move |error_code, stream| {
                            if error_code.is_ok() {
                                if let Some(stream) = stream {
                                    // SAFETY: the stream is
                                    // valid for this
                                    // synchronous completion;
                                    // reads are bounded
                                    // chunk-by-chunk and the
                                    // running total is capped
                                    // at the core icon cap —
                                    // an oversize icon is
                                    // dropped whole, never
                                    // forwarded truncated.
                                    // The sender clone is
                                    // likewise valid for this
                                    // synchronous completion;
                                    // its Source read follows
                                    // the same PWSTR pattern
                                    // as the capture-time read.
                                    let bytes = {
                                        let mut out: Vec<u8> = Vec::new();
                                        let mut buf = [0u8; 8192];
                                        loop {
                                            let mut read: u32 = 0;
                                            let hr = stream.Read(
                                                buf.as_mut_ptr() as *mut core::ffi::c_void,
                                                buf.len() as u32,
                                                Some(&mut read),
                                            );
                                            if hr.is_err() {
                                                // A read error is a FAILED fetch — forward
                                                // nothing, never the partial bytes, mirroring
                                                // the oversize arm.
                                                out.clear();
                                                break;
                                            }
                                            if read == 0 {
                                                break;
                                            }
                                            out.extend_from_slice(
                                                &buf[..(read as usize).min(buf.len())],
                                            );
                                            if out.len() > icons::MAX_ICON_BYTES {
                                                out.clear();
                                                break;
                                            }
                                        }
                                        out
                                    };
                                    if !bytes.is_empty() {
                                        // The bytes were
                                        // fetched for the host
                                        // key captured at
                                        // FaviconChanged time;
                                        // if the webview's
                                        // CURRENT source now
                                        // derives a different
                                        // key (or none), the
                                        // icon belongs to a
                                        // page the tab has
                                        // left — drop it, do
                                        // not store it under
                                        // either key.
                                        let current_key = {
                                            let mut ptr = windows_core::PWSTR::null();
                                            let current_source =
                                                if completed_sender.Source(&mut ptr).is_ok()
                                                    && !ptr.is_null()
                                                {
                                                    webview2_com::take_pwstr(ptr)
                                                } else {
                                                    String::new()
                                                };
                                            icons::icon_host_key(&current_source)
                                        };
                                        if current_key.as_deref() != Some(host_key.as_str()) {
                                            log::info(&format!(
                                                "favicon dropped for tab {tab}: host key \
                                                 changed between FaviconChanged and \
                                                 GetFavicon completion (captured {host_key})"
                                            ));
                                            return Ok(());
                                        }
                                        let _ = completed_proxy.send_event(
                                            UserEvent::FaviconReceived {
                                                tab,
                                                host_key: host_key.clone(),
                                                bytes,
                                            },
                                        );
                                    }
                                }
                            }
                            Ok(())
                        }));
                    core15
                        .GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &completed)
                        .map_err(|e| format!("GetFavicon: {e}"))?;
                    Ok(())
                })();
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback
        // object kept alive by the core's event table
        // once registered; the token cell is a plain local.
        unsafe {
            core.add_FaviconChanged(&handler, &mut token)
                .map_err(|e| format!("FaviconChanged registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "favicon observer unavailable for tab {tab}: {why}"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_favicon(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// Register Pico's own context menu on one content view:
/// WebView2's `ContextMenuRequested` is intercepted
/// and the stock menu is ALWAYS suppressed (`SetHandled`
/// first, unconditionally — even a failed fact read must
/// never fall back to the unthemed stock menu with its
/// "Save as" / "Print" verbs). The handler only reads the
/// target facts (kind, page/link/source URLs, selection,
/// editable, clipboard-text presence) and forwards them as
/// [`UserEvent::ContextMenu`]; the event loop owns the menu
/// (core::ctxmenu decides the items, the chrome draws them,
/// picks return as `ctx_pick` commands). Failures are
/// logged, never fatal (the focus-close attach's outcome
/// style): an older runtime may lack the event, and the
/// browser must not die for a menu.
#[cfg(windows)]
pub(super) fn attach_context_menu(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use pico_core::core::ctxmenu::{CtxKind, CtxTarget};
    use webview2_com::ContextMenuRequestedEventHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_11, COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND,
    };
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        // The ContextMenuRequested event hangs off
        // ICoreWebView2_11 (not the base interface) in the
        // WebView2 API.
        let core = view
            .webview()
            .cast::<ICoreWebView2_11>()
            .map_err(|e| format!("cast to ICoreWebView2_11: {e}"))?;
        let handler = ContextMenuRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: the event args and the target object they
            // hand out are valid for the duration of this
            // synchronous callback; every PWSTR getter follows
            // the established pattern (`take_pwstr` takes
            // ownership of the CoTaskMem string), and a failed
            // read degrades to an empty/absent fact rather than
            // an error — the stock menu stays handled no matter
            // what happens after it.
            unsafe {
                // FIRST, unconditionally: the stock menu must
                // never render, even if every read below fails.
                let _ = args.SetHandled(true);
                let _ = (|| -> Result<(), String> {
                    let target = args
                        .ContextMenuTarget()
                        .map_err(|e| format!("ContextMenuTarget(): {e}"))?;
                    let mut kind_raw = COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND(0);
                    target
                        .Kind(&mut kind_raw)
                        .map_err(|e| format!("Kind(): {e}"))?;
                    // One PWSTR getter, the established pattern
                    // (see fetch_download_cookies): a failed/null
                    // read is an empty string, never fatal.
                    macro_rules! target_str {
                        ($getter:ident) => {{
                            let mut ptr = windows_core::PWSTR::null();
                            match target.$getter(&mut ptr) {
                                Ok(()) if !ptr.is_null() => webview2_com::take_pwstr(ptr),
                                _ => String::new(),
                            }
                        }};
                    }
                    // One BOOL getter, same discipline: a failed
                    // read is false.
                    macro_rules! target_bool {
                        ($getter:ident) => {{
                            let mut v = windows_core::BOOL::default();
                            match target.$getter(&mut v) {
                                Ok(()) => v.as_bool(),
                                Err(_) => false,
                            }
                        }};
                    }
                    let has_link = target_bool!(HasLinkUri);
                    let has_source = target_bool!(HasSourceUri);
                    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
                    // The Location out-pointer is typed in the
                    // `windows` crate's POINT; the windows-sys
                    // POINT above is the same repr(C) {x, y} pair,
                    // so the cast only reinterprets that layout.
                    args.Location((&mut pt as *mut windows_sys::Win32::Foundation::POINT).cast())
                        .map_err(|e| format!("Location(): {e}"))?;
                    let facts = CtxTarget {
                        kind: CtxKind::from_webview2(kind_raw.0),
                        page_url: target_str!(PageUri),
                        link_url: if has_link {
                            Some(target_str!(LinkUri))
                        } else {
                            None
                        },
                        source_url: if has_source {
                            Some(target_str!(SourceUri))
                        } else {
                            None
                        },
                        has_selection: target_bool!(HasSelection),
                        is_editable: target_bool!(IsEditable),
                        has_clipboard_text:
                            windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable(
                                13, // CF_UNICODETEXT
                            ) != 0,
                    };
                    let _ = proxy.send_event(UserEvent::ContextMenu {
                        tab,
                        target: facts,
                        location: (pt.x, pt.y),
                    });
                    Ok(())
                })();
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: the handler is a webview2-com callback object
        // kept alive by the core's event table once registered;
        // the token cell is a plain local.
        unsafe {
            core.add_ContextMenuRequested(&handler, &mut token)
                .map_err(|e| format!("ContextMenuRequested registration: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("context menu unavailable for tab {tab}: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_context_menu(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// Register the response observer on one content WebView: one
/// `WebResourceResponseReceived` handler carrying two pure
/// observation duties.
///
/// 1. The media probe: for media-stream requests
///    only (`core::media::probe_target`: googlevideo.com
///    hosts, or a `/videoplayback` path anywhere), log the
///    host + HTTP status + classification. Never the URL
///    (signed media URLs carry access tokens in the query),
///    and at most `MEDIA_PROBE_LOG_LIMIT_PER_TAB` lines per
///    tab per session.
/// 2. The savings ledger: for PUBLIC responses only,
///    feed `core::stats` one sample — the `Content-Length`
///    header value (raw; the core parser decides what is
///    usable) and the `Content-Type`, keyed by the request
///    object's identity token so the core can correlate the
///    response with the dispatch time the request handler
///    noted. The token is the request interface's raw pointer
///    — WebView2 hands the SAME request object to both
///    events; when correlation misses (the object differs, or
///    the entry expired), the core still calibrates bytes by
///    Content-Type and simply records no duration.
///
/// The handler is pure observation of responses the engine
/// has already received — it runs after the fact and cannot
/// delay, alter, or block any request. Pico's own neutered
/// responses cannot poison the ledger: they are delivered
/// for requests the handler never noted (blocked requests are
/// not noted), and they carry no `Content-Length` header at
/// all. Failures to register are logged, never fatal (an
/// older runtime may lack the event; the browser must not die
/// for a statistic).
#[cfg(windows)]
pub(super) fn attach_media_probe(
    view: &WebView,
    tab: u64,
    budget: Arc<Mutex<MediaProbeBudget>>,
    stats: Arc<pico_core::core::stats::StatsBook>,
) {
    use pico_core::core::media::{classify_media_status, probe_target};
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use webview2_com::WebResourceResponseReceivedEventHandler;
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        // The response-received event hangs off ICoreWebView2_2
        // (not the base interface) in the WebView2 API.
        let core = view
            .webview()
            .cast::<ICoreWebView2_2>()
            .map_err(|e| format!("cast to ICoreWebView2_2: {e}"))?;
        let handler =
            WebResourceResponseReceivedEventHandler::create(Box::new(move |_webview, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                // SAFETY: the event args and the request/response
                // views they hand out are valid for the duration of
                // this synchronous callback; every call below is a
                // documented getter on those objects, and the PWSTR
                // returned by `Uri` is CoTaskMem-allocated (freed by
                // `webview2_com::take_pwstr`).
                unsafe {
                    let request = args.Request()?;
                    // The request object's identity token for
                    // the ledger's duration correlation:
                    // the raw interface pointer, whose pointee
                    // the event args keep alive for this call.
                    let req_token = windows_core::Interface::as_raw(&request) as usize as u64;
                    let mut uri_ptr = windows_core::PWSTR::null();
                    request.Uri(&mut uri_ptr)?;
                    let uri = webview2_com::take_pwstr(uri_ptr);
                    if let Some(target) = probe_target(&uri) {
                        let response = args.Response()?;
                        let mut code: i32 = 0;
                        response.StatusCode(&mut code)?;
                        let allowed = budget.lock().is_ok_and(|mut b| b.should_log(tab));
                        if allowed {
                            crate::log::info(&format!(
                                "media probe: tab={tab} host={} status={code} class={}",
                                target.host,
                                classify_media_status(Some(code)).label()
                            ));
                        }
                    }
                    // The ledger sample. Public responses
                    // only — the same origin law the pipeline
                    // enforces for blocks (core::stats).
                    if pico_core::core::stats::is_samplable(
                        pico_core::core::filterpipe::classify_origin(&uri),
                    ) {
                        if let Ok(response) = args.Response() {
                            let read_header = |name: &str| -> Option<String> {
                                let headers = response.Headers().ok()?;
                                let wide: Vec<u16> =
                                    name.encode_utf16().chain(std::iter::once(0)).collect();
                                let mut ptr = windows_core::PWSTR::null();
                                headers
                                    .GetHeader(windows_core::PCWSTR(wide.as_ptr()), &mut ptr)
                                    .ok()?;
                                if ptr.is_null() {
                                    return None;
                                }
                                Some(webview2_com::take_pwstr(ptr))
                            };
                            let content_length = pico_core::core::stats::parse_content_length(
                                read_header("Content-Length").as_deref(),
                            );
                            let content_type = read_header("Content-Type");
                            stats.note_response(
                                req_token,
                                content_length,
                                content_type.as_deref(),
                                stats_now_ms(),
                            );
                        }
                    }
                }
                Ok(())
            }));
        let mut token: i64 = 0;
        unsafe {
            core.add_WebResourceResponseReceived(&handler, &mut token)
                .map_err(|e| format!("add_WebResourceResponseReceived: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("media probe unavailable for tab {tab}: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_media_probe(
    _view: &WebView,
    _tab: u64,
    _budget: Arc<Mutex<MediaProbeBudget>>,
    _stats: Arc<pico_core::core::stats::StatsBook>,
) {
}

/// Register the Shield's network layer on one content WebView:
/// a `WebResourceRequested` handler for all resource contexts
/// on all URLs. Blocked requests get the type-appropriate
/// neutered response, synchronously; no deferral is taken.
#[cfg(windows)]
pub(super) fn attach_shield(
    view: &WebView,
    tab: u64,
    runtime: Arc<ShieldRuntime>,
    lite: Arc<LiteRuntime>,
    stats: Arc<pico_core::core::stats::StatsBook>,
    proxy: EventLoopProxy<UserEvent>,
) {
    use pico_core::core::shield::{
        host_of, resource_type_from_context, urls_equivalent, ResourceType,
    };
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
    use webview2_com::WebResourceRequestedEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        let env = view.environment();
        // SAFETY: registration calls on the view's live core and
        // environment; the filter is a static wide string; the
        // token cell is a plain local.
        unsafe {
            core.AddWebResourceRequestedFilter(
                windows_core::w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            )
            .map_err(|e| format!("AddWebResourceRequestedFilter: {e}"))?;
        }
        // The navigation-state handlers ride
        // the same registration as the resource handler (this
        // function is the per-view wiring point for everything
        // WebView2 tells us about a content view).
        let src_proxy = proxy.clone();
        let src_runtime = runtime.clone();
        let hist_proxy = proxy.clone();
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: the args and their request view are valid
            // for this synchronous callback; every getter follows
            // the media probe's established pattern, and every
            // error path returns Ok without touching the request
            // (fail open). The response we build is a fresh COM
            // object owned by the event args once set.
            unsafe {
                let _ = (|| -> Result<(), String> {
                    let request = args.Request().map_err(|e| e.to_string())?;
                    // The request object's identity token for
                    // the savings ledger's duration correlation:
                    // the raw interface pointer. The
                    // response observer receives the same object
                    // for this request and completes the entry.
                    let req_token = windows_core::Interface::as_raw(&request) as usize as u64;
                    let mut uri_ptr = windows_core::PWSTR::null();
                    request.Uri(&mut uri_ptr).map_err(|e| e.to_string())?;
                    let uri = webview2_com::take_pwstr(uri_ptr);
                    // The HTTP method, for `$method=` rules.
                    // A failed read is not fatal:
                    // None means "unknown", and method-scoped
                    // rules fail open on unknown.
                    let method = {
                        let mut method_ptr = windows_core::PWSTR::null();
                        match request.Method(&mut method_ptr) {
                            Ok(()) => Some(webview2_com::take_pwstr(method_ptr)),
                            Err(_) => None,
                        }
                    };
                    let mut ctx =
                        webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT(0);
                    args.ResourceContext(&mut ctx).map_err(|e| e.to_string())?;
                    let (committed, pending) = runtime.page_state(tab);
                    // Main-frame determination: a DOCUMENT-context
                    // request whose URL is the tab's recorded
                    // main-frame target (NavigationStarting) or
                    // its committed URL. Anything else document-
                    // shaped is an iframe (Subdocument). The bias
                    // is deliberate: ties protect the document
                    // (safety law 1).
                    let main_frame = if resource_type_from_context(ctx.0) == ResourceType::Document
                    {
                        urls_equivalent(&uri, &pending) || urls_equivalent(&uri, &committed)
                    } else {
                        false
                    };
                    // ONE decision for both
                    // filters — the unified pipeline in
                    // core::filterpipe. Both toggle flags are
                    // snapshotted ONCE, so the verdict always
                    // describes one real instant of the toggles
                    // (the toggle-race pin). The verdict carries
                    // its attribution: exactly one counter moves.
                    enum Hit {
                        Shield(ResourceType),
                        Lite(ResourceType),
                    }
                    let page_url = if committed.is_empty() {
                        pending
                    } else {
                        committed
                    };
                    let rtype = pico_core::core::shield::effective_rtype(ctx.0, main_frame);
                    // Watch intent reads committed OR live
                    // pending (the navigation target recorded
                    // synchronously at NavigationStarting):
                    // segment fetches race ahead of the event
                    // loop's commit adoption, and the pending
                    // half is settled/synced the moment the
                    // tab leaves, so no stale exemption
                    // outlives the dying page.
                    let page_watch_shaped = runtime.page_watch_shaped(tab);
                    let tab_chosen = lite.is_chosen(tab);
                    let facts = pico_core::core::filterpipe::RequestFacts {
                        url: uri.clone(),
                        page_url,
                        rtype,
                        method,
                        page_watch_shaped,
                        tab_chosen,
                    };
                    let page_origin = super::origin_of(&facts.page_url).unwrap_or_default();
                    let filter_state = pico_core::core::filterpipe::FilterState {
                        shield_on: runtime.on.load(std::sync::atomic::Ordering::Relaxed),
                        lite_on: lite.on.load(std::sync::atomic::Ordering::Relaxed),
                        shield_site_off: runtime.site_exempt(&page_origin),
                        lite_site_off: lite.site_exempt(&page_origin),
                    };
                    let engine = runtime.engine_snapshot();
                    let hit = match pico_core::core::filterpipe::decide(
                        &facts,
                        filter_state,
                        engine.as_deref(),
                    ) {
                        pico_core::core::filterpipe::Verdict::Allow => {
                            // An allowed PUBLIC request
                            // (public page, public target — the
                            // ledger's sampling law) starts a
                            // timing entry the response observer
                            // completes. Blocked requests are
                            // never noted: they have no response
                            // to time, and Pico's neutered
                            // response must never be mistaken for
                            // a real sample.
                            if pico_core::core::stats::is_samplable(
                                pico_core::core::filterpipe::classify_origin(&facts.url),
                            ) && pico_core::core::stats::is_samplable(
                                pico_core::core::filterpipe::classify_origin(&facts.page_url),
                            ) {
                                // HEAD responses carry no body — the
                                // book must not learn
                                // durations/bytes from them. The
                                // book's method-aware entry point
                                // takes the method itself
                                // (stats::note_request_with_method).
                                stats.note_request_with_method(
                                    req_token,
                                    facts.rtype,
                                    stats_now_ms(),
                                    facts.method.as_deref(),
                                );
                            }
                            return Ok(());
                        }
                        pico_core::core::filterpipe::Verdict::ShieldBlock(r) => Hit::Shield(r),
                        pico_core::core::filterpipe::Verdict::LiteBlock(r) => Hit::Lite(r),
                        pico_core::core::filterpipe::Verdict::Rewrite(new_url) => {
                            // Apply it through the request object's
                            // SetUri (exposed by the vendored
                            // webview2-com bindings) and let the
                            // request proceed otherwise untouched. Any
                            // failure leaves the original URL standing
                            // — fail-open, like every step in this
                            // handler.
                            let wide: Vec<u16> =
                                new_url.encode_utf16().chain(std::iter::once(0)).collect();
                            if let Err(e) = request.SetUri(windows_core::PCWSTR(wide.as_ptr())) {
                                crate::log::error(&format!(
                                    "shield: removeparam rewrite failed for tab {tab} (request left untouched): {e}"
                                ));
                            }
                            return Ok(());
                        }
                    };
                    let rtype = match hit {
                        Hit::Shield(r) => r,
                        Hit::Lite(r) => r,
                    };
                    // Build and set the neutered
                    // response FIRST; only a delivered neuter may
                    // move the counters, the event, and the log.
                    let response = match make_neutered_response(&env, rtype) {
                        Ok(r) => r,
                        Err(why) => {
                            crate::log::error(&format!(
                                "shield: neuter failed for tab {tab} (request left untouched): {why}"
                            ));
                            return Ok(());
                        }
                    };
                    if let Err(e) = args.SetResponse(&response) {
                        crate::log::error(&format!(
                            "shield: SetResponse failed for tab {tab} (request left untouched): {e}"
                        ));
                        return Ok(());
                    }
                    match hit {
                        Hit::Shield(_) => {
                            let (_, _, log_it) = runtime.record_block(tab);
                            // The savings book records
                            // the same delivered block, credited
                            // from the ledger (core::stats).
                            stats.record_block(
                                pico_core::core::stats::Engine::Shield,
                                rtype,
                                facts.method.as_deref(),
                            );
                            let _ = proxy.send_event(UserEvent::ShieldBlocked);
                            if log_it {
                                if let Some(host) = host_of(&uri) {
                                    crate::log::info(&format!(
                                        "shield block: tab={tab} host={host} type={}",
                                        rtype.label()
                                    ));
                                }
                            }
                        }
                        Hit::Lite(_) => {
                            let (_, log_it) = lite.record_block();
                            stats.record_block(
                                pico_core::core::stats::Engine::Lite,
                                rtype,
                                facts.method.as_deref(),
                            );
                            let _ = proxy.send_event(UserEvent::LiteBlocked);
                            if log_it {
                                if let Some(host) = host_of(&uri) {
                                    // Context flags only (host /
                                    // type / chosen / watch):
                                    // enough to tell a preview
                                    // block from a chosen-video
                                    // block in the log, never a URL.
                                    crate::log::info(&format!(
                                        "lite block: tab={tab} host={host} type={} chosen={} watch={}",
                                        rtype.label(),
                                        facts.tab_chosen,
                                        facts.page_watch_shaped
                                    ));
                                }
                            }
                        }
                    }
                    Ok(())
                })();
            }
            Ok(())
        }));
        // The handler reads the sender's current Source and
        // forwards it; the event loop feeds it to the tab's URL
        // reducer. It ALSO mirrors the URL into the filter
        // page-state synchronously, here in the callback:
        // SourceChanged is the platform's authoritative live
        // URL (SPA routes included), and segment fetches after
        // an SPA route to a watch page must not race the event
        // loop's adoption — the same empty-200 poisoning as a
        // fresh load, one route later. The mirror is exactly
        // the value the reducer adopts from the forwarded
        // event; observer notes (page-controlled) never write
        // page-state.
        let source_handler =
            webview2_com::SourceChangedEventHandler::create(Box::new(move |sender, _args| {
                let Some(sender) = sender else {
                    return Ok(());
                };
                // SAFETY: the sender is the live core for this
                // synchronous callback; Source writes a PWSTR
                // whose ownership take_pwstr assumes, the same
                // pattern as the resource handler's Uri read.
                unsafe {
                    let mut ptr = windows_core::PWSTR::null();
                    if sender.Source(&mut ptr).is_ok() {
                        let url = webview2_com::take_pwstr(ptr);
                        if !url.is_empty() {
                            let url = pico_core::core::addr::normalize_pico_url(&url);
                            if url.starts_with("http://") || url.starts_with("https://") {
                                src_runtime.set_page_url(tab, &url);
                            }
                            let _ = src_proxy.send_event(UserEvent::SourceChanged { tab, url });
                        }
                    }
                }
                Ok(())
            }));
        // HistoryChanged: no payload is read (Pico's own
        // history machine is the nav-button authority);
        // the event only triggers a snapshot re-push.
        let history_handler =
            webview2_com::HistoryChangedEventHandler::create(Box::new(move |_sender, _args| {
                let _ = hist_proxy.send_event(UserEvent::HistoryChanged { tab });
                Ok(())
            }));
        let mut token: i64 = 0;
        let mut token_src: i64 = 0;
        let mut token_hist: i64 = 0;
        // SAFETY: the handlers are webview2-com callback objects
        // kept alive by the core's event table once registered.
        unsafe {
            core.add_WebResourceRequested(&handler, &mut token)
                .map_err(|e| format!("add_WebResourceRequested: {e}"))?;
            core.add_SourceChanged(&source_handler, &mut token_src)
                .map_err(|e| format!("add_SourceChanged: {e}"))?;
            core.add_HistoryChanged(&history_handler, &mut token_hist)
                .map_err(|e| format!("add_HistoryChanged: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("shield unavailable for tab {tab}: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_shield(
    _view: &WebView,
    _tab: u64,
    _runtime: Arc<ShieldRuntime>,
    _lite: Arc<LiteRuntime>,
    _stats: Arc<pico_core::core::stats::StatsBook>,
    _proxy: EventLoopProxy<UserEvent>,
) {
}

/// Find-in-page count events: the native Find object's
/// MatchCount/ActiveMatchIndex changes forward to the shell,
/// which mirrors them into the find bar. Registration failure
/// (older runtime without ICoreWebView2_28) is logged once and
/// find falls back to the page-script path.
#[cfg(windows)]
pub(super) fn attach_find_counts(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_28;
    use webview2_com::{
        FindActiveMatchIndexChangedEventHandler, FindMatchCountChangedEventHandler,
    };
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        // SAFETY: cast + getter on the view's live core.
        let find = unsafe {
            let core28: ICoreWebView2_28 = core
                .cast()
                .map_err(|e| format!("ICoreWebView2_28 cast: {e}"))?;
            core28.Find().map_err(|e| format!("Find(): {e}"))?
        };
        let read_counts =
            |find: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Find| {
                let mut count = -1i32;
                let mut active = -1i32;
                // SAFETY: plain out-params on the live Find object.
                unsafe {
                    let _ = find.MatchCount(&mut count);
                    let _ = find.ActiveMatchIndex(&mut active);
                }
                (i64::from(count), i64::from(active))
            };
        let proxy_a = proxy.clone();
        let handler_a =
            FindMatchCountChangedEventHandler::create(Box::new(move |sender, _args| {
                if let Some(find) = sender {
                    let (count, active) = read_counts(&find);
                    let _ = proxy_a.send_event(UserEvent::FindCounts { tab, count, active });
                }
                Ok(())
            }));
        let handler_b =
            FindActiveMatchIndexChangedEventHandler::create(Box::new(move |sender, _args| {
                if let Some(find) = sender {
                    let (count, active) = read_counts(&find);
                    let _ = proxy.send_event(UserEvent::FindCounts { tab, count, active });
                }
                Ok(())
            }));
        let mut token_a: i64 = 0;
        let mut token_b: i64 = 0;
        // SAFETY: handlers are kept alive by the Find object's
        // event table once registered.
        unsafe {
            find.add_MatchCountChanged(&handler_a, &mut token_a)
                .map_err(|e| format!("add_MatchCountChanged: {e}"))?;
            find.add_ActiveMatchIndexChanged(&handler_b, &mut token_b)
                .map_err(|e| format!("add_ActiveMatchIndexChanged: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "native find counts unavailable for tab {tab}: {why}"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_find_counts(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// HTML5 element fullscreen: when a page element (video)
/// goes fullscreen, the shell puts the WINDOW fullscreen so
/// the element truly fills the screen; leaving element
/// fullscreen restores the window (unless F11 owns it).
#[cfg(windows)]
pub(super) fn attach_element_fullscreen(
    view: &WebView,
    tab: u64,
    proxy: EventLoopProxy<UserEvent>,
) {
    use webview2_com::ContainsFullScreenElementChangedEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        let handler =
            ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _args| {
                if let Some(core) = sender {
                    let mut on = windows_core::BOOL(0);
                    // SAFETY: plain out-param on the live core.
                    let ok = unsafe { core.ContainsFullScreenElement(&mut on) }.is_ok();
                    if ok {
                        let _ = proxy.send_event(UserEvent::ElementFullscreen {
                            tab,
                            on: on.as_bool(),
                        });
                    }
                }
                Ok(())
            }));
        let mut token: i64 = 0;
        // SAFETY: handler kept alive by the core's event table.
        unsafe {
            core.add_ContainsFullScreenElementChanged(&handler, &mut token)
                .map_err(|e| format!("add_ContainsFullScreenElementChanged: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "element fullscreen unavailable for tab {tab}: {why}"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_element_fullscreen(
    _view: &WebView,
    _tab: u64,
    _proxy: EventLoopProxy<UserEvent>,
) {
}

/// Permission requests: camera, microphone, geolocation,
/// notifications, clipboard-read and multiple automatic
/// downloads prompt the user
/// (remembered per origin); everything else is denied by
/// default. The handler decides
/// synchronously for remembered/denied kinds and defers only
/// for a prompt, holding the deferral in the shell's pending
/// slot until the user answers.
#[cfg(windows)]
pub(super) fn attach_permissions(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        COREWEBVIEW2_PERMISSION_STATE_DENY,
    };
    use webview2_com::PermissionRequestedEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        let handler = PermissionRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: args are valid for this synchronous
            // callback; every getter is documented; failures
            // deny (the safe default) rather than allow.
            unsafe {
                let mut kind = COREWEBVIEW2_PERMISSION_KIND(0);
                if args.PermissionKind(&mut kind).is_err() {
                    let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                    return Ok(());
                }
                let mut uri_ptr = windows_core::PWSTR::null();
                let uri = if args.Uri(&mut uri_ptr).is_ok() {
                    webview2_com::take_pwstr(uri_ptr)
                } else {
                    String::new()
                };
                let origin = super::origin_of(&uri).unwrap_or_default();
                match super::permission_decision(kind.0, &origin) {
                    super::PermissionDecision::Allow => {
                        let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
                    }
                    super::PermissionDecision::Deny => {
                        let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                    }
                    super::PermissionDecision::Prompt(label) => match args.GetDeferral() {
                        Ok(deferral) => {
                            let token = super::stash_pending_permission(args, deferral);
                            let _ = proxy.send_event(UserEvent::PermissionRequested {
                                tab,
                                origin,
                                kind: label.to_string(),
                                token,
                            });
                        }
                        Err(_) => {
                            let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY);
                        }
                    },
                }
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: handler kept alive by the core's event table.
        unsafe {
            core.add_PermissionRequested(&handler, &mut token)
                .map_err(|e| format!("add_PermissionRequested: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!("permissions unavailable for tab {tab}: {why}"));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_permissions(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// New-window requests (window.open, target=_blank): the
/// raw registration reads IsUserInitiated for the popup
/// policy and always marks the request handled — WebView2
/// never spawns its own window; the event arm decides
/// (gesture opens a tab, non-gesture is blocked with a
/// notice). The opener relationship is severed by
/// construction: the new tab is a fresh WebView.
#[cfg(windows)]
pub(super) fn attach_new_window(view: &WebView, tab: u64, proxy: EventLoopProxy<UserEvent>) {
    use webview2_com::NewWindowRequestedEventHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        let handler = NewWindowRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: args valid for this synchronous
            // callback; SetHandled first so no failure below
            // can spawn a stock window.
            unsafe {
                let _ = args.SetHandled(true);
                let mut uri_ptr = windows_core::PWSTR::null();
                if args.Uri(&mut uri_ptr).is_err() {
                    return Ok(());
                }
                let url = webview2_com::take_pwstr(uri_ptr);
                let mut initiated = windows_core::BOOL(0);
                let user_initiated =
                    args.IsUserInitiated(&mut initiated).is_ok() && initiated.as_bool();
                let _ = proxy.send_event(UserEvent::NewWindow {
                    tab,
                    url: pico_core::core::addr::normalize_pico_url(&url),
                    user_initiated,
                });
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        // SAFETY: handler kept alive by the core's event table.
        unsafe {
            core.add_NewWindowRequested(&handler, &mut token)
                .map_err(|e| format!("add_NewWindowRequested: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "new-window policy unavailable for tab {tab}: {why}"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_new_window(_view: &WebView, _tab: u64, _proxy: EventLoopProxy<UserEvent>) {}

/// Register a document-start script on an EXISTING view, for
/// its future documents: the same
/// `AddScriptToExecuteOnDocumentCreated` registration wry
/// performs at build time for initialization scripts (on
/// Windows those run in every frame regardless of the
/// main-only flag, so a late registration is frame-equivalent
/// to a build-time one). This closes the asymmetry where a
/// tab built with Lite/Shield off (or before the lists
/// compiled) only got its document layer pushed at load
/// finish — after the player had already fetched. The
/// current document is untouched (callers still evaluate
/// into it); registration is permanent for the view's life,
/// so callers register at most once per view and the
/// runtimes' own disarm flags govern the off state, exactly
/// as for build-time scripts. The completion is async and
/// only logs: a failure leaves the load-finish push as the
/// mitigation, never a broken tab.
#[cfg(windows)]
pub(super) fn attach_doc_start_script(view: &WebView, tab: u64, label: &'static str, script: &str) {
    use webview2_com::AddScriptToExecuteOnDocumentCreatedCompletedHandler;
    use wry::WebViewExtWindows;

    let outcome = (|| -> Result<(), String> {
        let core = view.webview();
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |result, _script_id| {
                if let Err(e) = result {
                    crate::log::info(&format!(
                        "doc-start {label} registration failed for tab {tab}: {e} \
                         (load-finish push remains)"
                    ));
                }
                Ok(())
            },
        ));
        let wide: Vec<u16> = script.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: registration call on the view's live core;
        // the script is a NUL-terminated wide string valid
        // for the call, and the handler is kept alive by the
        // core until the completion fires.
        unsafe {
            core.AddScriptToExecuteOnDocumentCreated(windows_core::PCWSTR(wide.as_ptr()), &handler)
                .map_err(|e| format!("AddScriptToExecuteOnDocumentCreated: {e}"))?;
        }
        Ok(())
    })();
    if let Err(why) = outcome {
        log::info(&format!(
            "doc-start {label} unavailable for tab {tab}: {why} (load-finish push remains)"
        ));
    }
}

#[cfg(not(windows))]
pub(super) fn attach_doc_start_script(
    _view: &WebView,
    _tab: u64,
    _label: &'static str,
    _script: &str,
) {
}
