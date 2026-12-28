//! WebView2 process-failure policy — the
//! pure decision behind the shell's `ProcessFailed` /
//! `BrowserProcessExited` handling.
//!
//! Microsoft's process-events contract: `ProcessFailed`
//! fires on a view for any runtime process failure or
//! renderer unresponsiveness; `BrowserProcessExited` fires
//! on the environment when the main browser process exits
//! (on a browser-process crash both fire, in no guaranteed
//! order). Per kind:
//!
//! - Browser process exited: the view moves to Closed —
//!   recovery requires the view to be recreated.
//! - Renderer exited: a new renderer is created
//!   automatically and lands on an error page — the app
//!   may reload, or close and recreate.
//! - Renderer unresponsive: the event repeats every few
//!   seconds until responsiveness returns — the app may
//!   wait, reload, or navigate away.
//! - Utility / GPU / other process exited: recreated
//!   automatically — diagnostics only.
//!
//! This module classifies the raw kind and decides the
//! recovery, bounded by an attempt budget the shell keeps
//! per view (attempts inside a rolling window): a page
//! that reliably kills its renderer must not loop reloads
//! forever. The shell only gathers facts (which view, raw
//! kind, attempts so far) and executes; it never decides.
//! Recovery itself is always executed by the event loop,
//! never inside the `ProcessFailed` handler (the handler
//! only forwards the facts as an event).

/// The failure classes the policy distinguishes, from the
/// raw `COREWEBVIEW2_PROCESS_FAILED_KIND` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcKind {
    /// 0 — the main browser process exited; every view on
    /// its environment is Closed.
    BrowserExited,
    /// 1 — a content renderer process exited.
    RenderExited,
    /// 2 — a content renderer stopped responding; the
    /// event repeats while it stays unresponsive.
    RenderUnresponsive,
    /// 3 — a frame renderer process exited (same recovery
    /// shape as a full renderer exit).
    FrameRenderExited,
    /// Everything else (utility, GPU, PPAPI, sandbox
    /// helper, unknown): auto-recreated by the runtime.
    Other,
}

/// Classify one raw `COREWEBVIEW2_PROCESS_FAILED_KIND`.
pub fn classify(raw_kind: i32) -> ProcKind {
    match raw_kind {
        0 => ProcKind::BrowserExited,
        1 => ProcKind::RenderExited,
        2 => ProcKind::RenderUnresponsive,
        3 => ProcKind::FrameRenderExited,
        _ => ProcKind::Other,
    }
}

/// What the shell should do about one failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcRecovery {
    /// Record it in the log and nothing more.
    LogOnly,
    /// Reload the affected view (renderer exits land on
    /// the runtime's error page; a reload re-navigates).
    ReloadView,
    RecreateView,
    /// Rebuild the chrome view (a browser-process exit
    /// closes the chrome's controller too).
    RecreateChrome,
    /// The chrome's controller is Closed and the recovery
    /// budget is spent: recreating again would spin a
    /// crash loop, but LogOnly would leave a dead shell
    /// with no signal at all. Escalate to the user (the
    /// native-dialog path) instead.
    EscalateChrome,
}

/// The attempt window the shell counts recovery attempts
/// in, and the per-view budget inside it. Two recoveries
/// per view per minute is generous for genuine crashes
/// and far too tight for a crash-looping page to spin on.
pub const RECOVERY_WINDOW_SECS: u64 = 60;
pub const RECOVERY_BUDGET: u32 = 2;

/// Does a failure of this kind CONSUME the per-view recovery
/// budget? Only kinds whose recovery the budget actually gates
/// do. Unresponsive strikes DO count: the
/// reload-on-third-strike policy is defined over the strike
/// count, exactly as documented below.
pub fn consumes_budget(kind: ProcKind) -> bool {
    !matches!(kind, ProcKind::Other)
}

/// Decide the recovery for one failure. `attempts` is the
/// number of BUDGET-CONSUMING failures already seen for this
/// view inside the current window (see
/// [`consumes_budget`] — benign `Other` failures are not
/// counted; the unresponsive policy's strikes are, and its
/// reload depends on that count).
///
/// - Browser exit: recreate, while budget remains —
///   nothing less can recover a Closed controller. A tab
///   whose budget is spent stays Closed and is marked for
///   a manual reload (which recreates, see
///   [`reload_must_recreate`]); the CHROME has no manual
///   reload, so a budget-spent chrome exit escalates to
///   the user instead of leaving a dead shell silently.
/// - Renderer / frame-renderer exit: reload, while budget
///   remains (WebView2 already spawned a replacement
///   renderer on an error page). A budget-spent TAB stays
///   LogOnly (marked; manual reload works — its
///   controller is alive), but a budget-spent CHROME is
///   a dead shell with no manual reload: it escalates,
///   exactly like a budget-spent browser exit.
/// - Renderer unresponsive: the event repeats every few
///   seconds on its own, so patience is the first policy —
///   log the first two strikes in the window, reload on
///   the third, log after that (the reload consumed the
///   budget the same way). A chrome still unresponsive
///   after that reload escalates instead of sitting
///   frozen with no signal.
/// - Anything else: the runtime recreates those processes
///   itself; diagnostics only.
pub fn recovery(kind: ProcKind, is_chrome: bool, attempts: u32) -> ProcRecovery {
    match kind {
        ProcKind::BrowserExited => {
            if attempts >= RECOVERY_BUDGET && is_chrome {
                ProcRecovery::EscalateChrome
            } else if attempts >= RECOVERY_BUDGET {
                ProcRecovery::LogOnly
            } else if is_chrome {
                ProcRecovery::RecreateChrome
            } else {
                ProcRecovery::RecreateView
            }
        }
        ProcKind::RenderExited | ProcKind::FrameRenderExited => {
            if attempts >= RECOVERY_BUDGET && is_chrome {
                ProcRecovery::EscalateChrome
            } else if attempts >= RECOVERY_BUDGET {
                ProcRecovery::LogOnly
            } else {
                ProcRecovery::ReloadView
            }
        }
        ProcKind::RenderUnresponsive => {
            if attempts == RECOVERY_BUDGET {
                ProcRecovery::ReloadView
            } else if is_chrome && attempts > RECOVERY_BUDGET {
                ProcRecovery::EscalateChrome
            } else {
                ProcRecovery::LogOnly
            }
        }
        ProcKind::Other => ProcRecovery::LogOnly,
    }
}

/// Must a failure of this kind discard the parked
/// spare? Only failures that actually kill or hang its
/// renderer/browser: a GPU, utility or other
/// auto-recreated process exit (kind `Other`) leaves
/// the spare's painted start page intact, and
/// discarding + re-warming on every such event churns
/// views for nothing — a GPU crash loop would spin the
/// pool. `Other` is diagnostics-only for the spare
/// exactly as for every other view.
pub fn spare_must_discard(kind: ProcKind) -> bool {
    !matches!(kind, ProcKind::Other)
}

/// What a MANUAL reload (toolbar / F5 / tab menu — the
/// user's own act, outside the automatic-recovery budget)
/// must do for one tab. A view whose controller is Closed
/// (browser-process exit with the budget spent) cannot be
/// reloaded — `Reload` on a Closed controller is a no-op
/// and the tab would stay dead forever — so the view is
/// recreated. A missing view retries creation, as before.
/// Anything else reloads in place (a renderer-exit error
/// page reloads fine; the controller is alive).
pub fn reload_must_recreate(view_present: bool, controller_closed: bool) -> bool {
    !view_present || controller_closed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_maps_the_documented_kinds() {
        assert_eq!(classify(0), ProcKind::BrowserExited);
        assert_eq!(classify(1), ProcKind::RenderExited);
        assert_eq!(classify(2), ProcKind::RenderUnresponsive);
        assert_eq!(classify(3), ProcKind::FrameRenderExited);
        // Utility (4), sandbox helper (5), GPU (6),
        // PPAPI plugin (7), PPAPI broker (8), unknown
        // (9) — and anything newer or negative — is
        // diagnostics-only.
        assert_eq!(classify(4), ProcKind::Other);
        assert_eq!(classify(5), ProcKind::Other);
        assert_eq!(classify(6), ProcKind::Other);
        assert_eq!(classify(7), ProcKind::Other);
        assert_eq!(classify(8), ProcKind::Other);
        assert_eq!(classify(9), ProcKind::Other);
        assert_eq!(classify(99), ProcKind::Other);
        assert_eq!(classify(-1), ProcKind::Other);
    }

    #[test]
    fn browser_exit_recreates_until_the_budget_is_spent() {
        assert_eq!(
            recovery(ProcKind::BrowserExited, false, 0),
            ProcRecovery::RecreateView
        );
        assert_eq!(
            recovery(ProcKind::BrowserExited, true, 0),
            ProcRecovery::RecreateChrome
        );
        assert_eq!(
            recovery(ProcKind::BrowserExited, false, RECOVERY_BUDGET),
            ProcRecovery::LogOnly
        );
        assert_eq!(
            recovery(ProcKind::BrowserExited, true, RECOVERY_BUDGET + 1),
            ProcRecovery::EscalateChrome
        );
    }

    #[test]
    fn budget_spent_chrome_exit_escalates_never_silent() {
        // The chrome has no manual reload: a Closed chrome
        // controller answered LogOnly is a dead shell with
        // no signal. It escalates; a tab in the same state
        // stays LogOnly (marked, manual reload recreates).
        assert_eq!(
            recovery(ProcKind::BrowserExited, true, RECOVERY_BUDGET),
            ProcRecovery::EscalateChrome
        );
        assert_eq!(
            recovery(ProcKind::BrowserExited, false, RECOVERY_BUDGET),
            ProcRecovery::LogOnly
        );
        // A budget-spent chrome RENDERER exit escalates
        // too: the controller is alive but the shell's
        // page is an error page and the chrome has no
        // manual reload — LogOnly there is the same
        // silent dead shell.
        assert_eq!(
            recovery(ProcKind::RenderExited, true, RECOVERY_BUDGET),
            ProcRecovery::EscalateChrome
        );
        assert_eq!(
            recovery(ProcKind::FrameRenderExited, true, RECOVERY_BUDGET),
            ProcRecovery::EscalateChrome
        );
    }

    #[test]
    fn manual_reload_recreates_a_closed_controller() {
        assert!(reload_must_recreate(false, false));
        assert!(reload_must_recreate(true, true));
        assert!(reload_must_recreate(false, true));
        assert!(!reload_must_recreate(true, false));
    }

    #[test]
    fn renderer_exit_reloads_within_budget_only() {
        for kind in [ProcKind::RenderExited, ProcKind::FrameRenderExited] {
            assert_eq!(recovery(kind, false, 0), ProcRecovery::ReloadView);
            assert_eq!(recovery(kind, true, 1), ProcRecovery::ReloadView);
            assert_eq!(
                recovery(kind, false, RECOVERY_BUDGET),
                ProcRecovery::LogOnly
            );
        }
    }

    #[test]
    fn unresponsive_waits_two_strikes_then_reloads_once() {
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, false, 0),
            ProcRecovery::LogOnly
        );
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, false, 1),
            ProcRecovery::LogOnly
        );
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, false, RECOVERY_BUDGET),
            ProcRecovery::ReloadView
        );
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, false, RECOVERY_BUDGET + 1),
            ProcRecovery::LogOnly
        );
    }

    #[test]
    fn benign_other_failures_do_not_consume_the_budget() {
        // Other is diagnostics-only and free; every
        // budget-gated kind (and the unresponsive strike
        // counter) still counts.
        assert!(!consumes_budget(ProcKind::Other));
        assert!(consumes_budget(ProcKind::BrowserExited));
        assert!(consumes_budget(ProcKind::RenderExited));
        assert!(consumes_budget(ProcKind::FrameRenderExited));
        assert!(consumes_budget(ProcKind::RenderUnresponsive));
    }

    #[test]
    fn chrome_still_unresponsive_after_the_reload_escalates() {
        // Strikes 1-2 log, strike 3 reloads, a chrome
        // still frozen after that escalates; a tab in
        // the same state stays LogOnly (the user can
        // close or reload it by hand).
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, true, RECOVERY_BUDGET),
            ProcRecovery::ReloadView
        );
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, true, RECOVERY_BUDGET + 1),
            ProcRecovery::EscalateChrome
        );
        assert_eq!(
            recovery(ProcKind::RenderUnresponsive, false, RECOVERY_BUDGET + 1),
            ProcRecovery::LogOnly
        );
    }

    #[test]
    fn spare_survives_auto_recreated_process_exits() {
        // GPU (6) / utility (4) exits are recreated by
        // the runtime; the parked spare keeps its
        // painted start page and is NOT discarded.
        assert!(!spare_must_discard(classify(6)));
        assert!(!spare_must_discard(classify(4)));
        assert!(!spare_must_discard(ProcKind::Other));
        // Browser/renderer death and a hung renderer do
        // discard it — a dead spare is never adopted.
        assert!(spare_must_discard(ProcKind::BrowserExited));
        assert!(spare_must_discard(ProcKind::RenderExited));
        assert!(spare_must_discard(ProcKind::FrameRenderExited));
        assert!(spare_must_discard(ProcKind::RenderUnresponsive));
    }

    #[test]
    fn other_kinds_are_diagnostics_only() {
        assert_eq!(recovery(ProcKind::Other, false, 0), ProcRecovery::LogOnly);
        assert_eq!(recovery(ProcKind::Other, true, 0), ProcRecovery::LogOnly);
    }
}
