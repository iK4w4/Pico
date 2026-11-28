//! WebView2 process-failure policy (revamp 01 G1/R1) — the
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
    /// Drop the affected content view and rebuild it
    /// (the only recovery from a browser-process exit:
    /// the old controller is Closed for good).
    RecreateView,
    /// Rebuild the chrome view (a browser-process exit
    /// closes the chrome's controller too).
    RecreateChrome,
}

/// The attempt window the shell counts recovery attempts
/// in, and the per-view budget inside it. Two recoveries
/// per view per minute is generous for genuine crashes
/// and far too tight for a crash-looping page to spin on.
pub const RECOVERY_WINDOW_SECS: u64 = 60;
pub const RECOVERY_BUDGET: u32 = 2;

/// Polish F5: does a failure of this kind CONSUME the
/// per-view recovery budget? Only kinds whose recovery the
/// budget actually gates do. Benign `Other` failures
/// (utility/GPU exits the runtime auto-recreates, answered
/// `LogOnly`) must not increment the attempt slot — two
/// harmless GPU exits in a window used to leave a genuine
/// renderer death unrecovered. Unresponsive strikes DO
/// count: the reload-on-third-strike policy is defined over
/// the strike count, exactly as documented below.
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
///   nothing less can recover a Closed controller.
/// - Renderer / frame-renderer exit: reload, while budget
///   remains (WebView2 already spawned a replacement
///   renderer on an error page).
/// - Renderer unresponsive: the event repeats every few
///   seconds on its own, so patience is the first policy —
///   log the first two strikes in the window, reload on
///   the third, log after that (the reload consumed the
///   budget the same way).
/// - Anything else: the runtime recreates those processes
///   itself; diagnostics only.
pub fn recovery(kind: ProcKind, is_chrome: bool, attempts: u32) -> ProcRecovery {
    match kind {
        ProcKind::BrowserExited => {
            if attempts >= RECOVERY_BUDGET {
                ProcRecovery::LogOnly
            } else if is_chrome {
                ProcRecovery::RecreateChrome
            } else {
                ProcRecovery::RecreateView
            }
        }
        ProcKind::RenderExited | ProcKind::FrameRenderExited => {
            if attempts >= RECOVERY_BUDGET {
                ProcRecovery::LogOnly
            } else {
                ProcRecovery::ReloadView
            }
        }
        ProcKind::RenderUnresponsive => {
            if attempts == RECOVERY_BUDGET {
                ProcRecovery::ReloadView
            } else {
                ProcRecovery::LogOnly
            }
        }
        ProcKind::Other => ProcRecovery::LogOnly,
    }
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
        // Utility (4), GPU (5) and anything newer or
        // negative is diagnostics-only.
        assert_eq!(classify(4), ProcKind::Other);
        assert_eq!(classify(5), ProcKind::Other);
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
            ProcRecovery::LogOnly
        );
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
        // Polish F5: Other is diagnostics-only and free;
        // every budget-gated kind (and the unresponsive
        // strike counter) still counts.
        assert!(!consumes_budget(ProcKind::Other));
        assert!(consumes_budget(ProcKind::BrowserExited));
        assert!(consumes_budget(ProcKind::RenderExited));
        assert!(consumes_budget(ProcKind::FrameRenderExited));
        assert!(consumes_budget(ProcKind::RenderUnresponsive));
    }

    #[test]
    fn other_kinds_are_diagnostics_only() {
        assert_eq!(recovery(ProcKind::Other, false, 0), ProcRecovery::LogOnly);
        assert_eq!(recovery(ProcKind::Other, true, 0), ProcRecovery::LogOnly);
    }
}
