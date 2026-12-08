//! WebView2 has no MozAfterPaint; the proof substitute is an
//! in-page double-`requestAnimationFrame` ack: rAF callbacks
//! only advance while the compositor is producing frames for a
//! view that is rendering for display, so the ack certifies
//! "this view is presenting" in a way no navigation event can.
//! The gate's fallbacks are a multi-frame floor and a short
//! bounded timeout in the 400 ms switch-timeout shape, after
//! which the retire proceeds onto the target's (theme-painted)
//! surface and the log records a gate-timeout — measured, never
//! silent.
//!
//! This module decides; it never touches a WebView.

use std::time::Duration;

/// What the shell knows about one tab's view, for planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabViewFact {
    pub id: u64,
    /// The view's paint state (see [`PaintState`]).
    pub paint: PaintState,
}

/// A view's relationship to a presented frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintState {
    /// View creation failed: the tab exists, there is no
    /// view and nothing can ever be shown for it (until a
    /// retry builds one — a retry-built view is `Fresh`).
    NoView,
    /// The view exists but its first load has not started: it
    /// must wait for its first load event before it is shown.
    Fresh,
    /// The view exists and its load has started: eligible to
    /// show immediately on activation. Naming honesty:
    /// "painted" means LOAD STARTED — eligible to show — not "a
    /// frame has been presented". No WebView2 navigation event
    /// certifies a presented frame, and a hidden view's
    /// retained frame can regress (evicted under memory
    /// pressure) without any signal.
    Painted,
}

/// One ordered step of a visibility plan. The shell executes
/// the steps in order; `RetireOthersGated` is the only step
/// whose effect leaves the current turn: it arms the
/// presentation gate, and the hide it names runs only when
/// the gate releases (proof, floor, or timeout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisStep {
    /// Show this tab's view now (HWND show; the controller
    /// is already told it is visible — see the module doc).
    ShowNow(u64),
    /// Do not show this tab's view yet and do not hide the
    /// currently visible one: mark the tab reveal-pending;
    /// its first page-load event reveals it via
    /// [`reveal_plan`].
    RevealOnFirstLoad(u64),
    /// Hide every other tab's view, but ONLY once the
    /// target has proven presentation (the gate): the
    /// double-rAF ack, with the floor/timeout fallbacks of
    /// [`gate_timer_verdict`]. A newer activation
    /// supersedes the pending gate — its retire never
    /// runs, because the newer plan owns visibility.
    RetireOthersGated,
    /// Hide every other tab's view right now. Only for a
    /// target that can present nothing (no view): waiting
    /// would strand the previous page under a tab strip
    /// that says the failed tab is active.
    RetireOthersImmediate,
}

/// The activation plan for `target`, from the tabs' view facts
/// in tab-vec order.
///
/// - Target not in `facts`: no steps (the shell refuses
///   unknown tabs before planning; the empty plan keeps
///   this function total).
/// - Target has no view: retire the others immediately.
/// - Target is fresh: reveal-pending only — the currently
///   visible view (if any) stays up until the reveal.
/// - Target is painted: show it now, retire the others
///   when the presentation gate releases.
pub fn activation_plan(facts: &[TabViewFact], target: u64) -> Vec<VisStep> {
    let Some(fact) = facts.iter().find(|f| f.id == target) else {
        return Vec::new();
    };
    match fact.paint {
        PaintState::NoView => vec![VisStep::RetireOthersImmediate],
        PaintState::Fresh => vec![VisStep::RevealOnFirstLoad(target)],
        PaintState::Painted => vec![VisStep::ShowNow(target), VisStep::RetireOthersGated],
    }
}

/// The reveal plan for a reveal-pending tab whose first
/// load event (Started or Finished), or whose navigation
/// failure resolution, has arrived.
pub fn reveal_plan(facts: &[TabViewFact], tab: u64, is_active: bool) -> Vec<VisStep> {
    if !is_active {
        return Vec::new();
    }
    let Some(fact) = facts.iter().find(|f| f.id == tab) else {
        return Vec::new();
    };
    match fact.paint {
        PaintState::Fresh | PaintState::Painted => {
            vec![VisStep::ShowNow(tab), VisStep::RetireOthersGated]
        }
        PaintState::NoView => Vec::new(),
    }
}

/// The successor an ACTIVE tab's close activates, from the tab
/// ids in vec order and the closing tab's id: the tab that
/// slides into the closing tab's index (its right neighbour),
/// or — when the closing tab was last — the new last tab (its
/// left neighbour). `None` when the closing tab is unknown or
/// is the only tab (the caller adopts the parked spare or
/// creates the replacement start tab in that case, then
/// activates THAT under the fresh-tab rules). The shell feeds
/// it the NON-PARKED tab ids: the parked spare is not a tab the
/// user can land on by closing another one (it is adopted
/// explicitly, by the last-tab path only).
pub fn successor_after_close(ids: &[u64], closing: u64) -> Option<u64> {
    let idx = ids.iter().position(|&id| id == closing)?;
    let remaining: Vec<u64> = ids.iter().copied().filter(|&id| id != closing).collect();
    if remaining.is_empty() {
        return None;
    }
    Some(remaining[idx.min(remaining.len() - 1)])
}

/// The reveal watchdog's bound: how long a fresh ACTIVE tab may
/// sit reveal-pending before the shell stops waiting for its
/// first load event and reveals it anyway. The pattern is the
/// 400 ms switch-timeout pattern, scaled for Pico's reality:
/// the reference switcher caps the wait at 400 ms and falls
/// back to a spinner; Pico's links are far slower (~300 kbps)
/// and its fallback surface is the view's themed background, so
/// the bound is generous — seconds, not milliseconds.
pub const REVEAL_TIMEOUT: Duration = Duration::from_secs(15);

/// The reveal watchdog's verdict when its timer fires for
/// one tab: reveal anyway only when the tab is STILL
/// reveal-pending, STILL the active tab, and still has a
/// view. Any of the three having moved on means the wait
/// resolved itself (a load event or verdict revealed it,
/// the user switched away — activation clears other tabs'
/// pending flags — or the view died), and the stale timer
/// must do nothing. When this returns true the shell
/// reveals through the ordinary [`reveal_plan`] path, so
/// the watchdog can never invent a second show mechanism.
pub fn reveal_watchdog_fires(still_pending: bool, is_active: bool, has_view: bool) -> bool {
    still_pending && is_active && has_view
}

// ---------------------------------------------------------------------------
// The presentation gate
// ---------------------------------------------------------------------------

pub const GATE_FLOOR: Duration = Duration::from_millis(50);

/// The switch timeout is 400 ms; Pico takes the same figure —
/// long enough that a healthy view essentially always acks
/// first, short enough that the fallback (retire onto the
/// target's theme-painted surface) is a beat, not a hang.
pub const GATE_TIMEOUT: Duration = Duration::from_millis(400);

/// The one pending gate, as the shell holds it: the tab
/// whose presentation is being proven, and the epoch of
/// the activation that showed it. Epochs are the shell's
/// monotonically increasing activation counter — the
/// correlation token other shells get from compositor
/// transaction ids (`switchPaintId`): a proof counts only
/// for the CURRENT pending record, so a late ack from a
/// superseded switch can never retire the views of the
/// switch the user is looking at now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingGate {
    pub target: u64,
    pub epoch: u64,
}

/// What a paint ack does to the pending gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckVerdict {
    Release,
    WaitForFloor,
    /// No pending gate, or the ack names another tab or
    /// a superseded epoch: a stale proof — it must do
    /// nothing.
    Ignore,
}

/// The ack verdict. `elapsed` is the time since the
/// pending gate's show. Only the CURRENT record can be
/// released by an ack, and only at or after the floor.
pub fn gate_ack_verdict(
    pending: Option<PendingGate>,
    tab: u64,
    epoch: u64,
    elapsed: Duration,
) -> AckVerdict {
    let Some(p) = pending else {
        return AckVerdict::Ignore;
    };
    if p.target != tab || p.epoch != epoch {
        return AckVerdict::Ignore;
    }
    if elapsed >= GATE_FLOOR {
        AckVerdict::Release
    } else {
        AckVerdict::WaitForFloor
    }
}

/// What released a gate, for the log: the witness data
/// distinguishes a proven presentation from a bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateRelease {
    /// The target's double-rAF ack arrived (at or after
    /// the floor — an early ack releases AT the floor,
    /// still as Ack: the proof, not the clock, released
    /// it).
    Ack,
    /// The bounded timeout expired with no proof.
    Timeout,
}

/// The gate timer's verdict when it fires (the shell arms it at
/// [`GATE_TIMEOUT`] on every show, and at the floor after an
/// early ack). `acked` is the pending record's own flag: an
/// acked gate releases as [`GateRelease::Ack`] once the floor
/// has passed; an un-acked gate releases as
/// [`GateRelease::Timeout`] only at the full bound — never
/// early, so a slow-but-alive view gets its whole window to
/// prove itself.
pub fn gate_timer_verdict(
    pending: Option<PendingGate>,
    epoch: u64,
    acked: bool,
    elapsed: Duration,
) -> Option<GateRelease> {
    let p = pending?;
    if p.epoch != epoch {
        return None;
    }
    if acked && elapsed >= GATE_FLOOR {
        return Some(GateRelease::Ack);
    }
    if elapsed >= GATE_TIMEOUT {
        return Some(GateRelease::Timeout);
    }
    None
}

/// What a gate TIMEOUT should do before releasing. Pico creates
/// every view hidden, so a first-presentation timeout earns
/// exactly ONE toggle + re-probe + fresh gate window. A view
/// that has presented before, or one that already spent its
/// re-assert, releases at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutAction {
    Release,
    /// Toggle the target's controller visibility once,
    /// re-probe, and give the gate one more window.
    Reassert,
}

pub fn gate_timeout_action(presented_once: bool, reasserted: bool) -> TimeoutAction {
    if !presented_once && !reasserted {
        TimeoutAction::Reassert
    } else {
        TimeoutAction::Release
    }
}

// ---------------------------------------------------------------------------
// The close graveyard
// ---------------------------------------------------------------------------

/// How many closed views the graveyard may hold before the
/// shell force-drains its oldest HIDDEN entries. Rapid closes
/// supersede each other's gates, so releases can be starved by
/// continuous switching; the cap keeps the parked renderers
/// bounded.
pub const GRAVEYARD_CAP: usize = 4;

/// Whether the graveyard holds more than it may.
pub fn graveyard_over_cap(len: usize) -> bool {
    len > GRAVEYARD_CAP
}

/// A parked (closed) view may be destroyed exactly when
/// BOTH hold:
///
/// - its view is HWND-hidden — a hidden view presents
///   nothing, so `Close()` + `DestroyWindow` cannot
///   empty the screen or force a parent repaint of a
///   visible rect; and
/// - its display handover is settled — the gate that
///   presented its successor has released, or it never
///   needed one (a background close, or a close whose
///   successor could present nothing: the view was
///   already hidden when parked, and a deferred destroy
///   on a later turn settles it).
///
/// Before both, the view stays parked: it is the cover
/// the successor's gate is measured against, exactly
/// like keeping the closed tab's browser alive
/// until the switcher's handover completes.
pub fn graveyard_destroy_due(view_hidden: bool, handover_settled: bool) -> bool {
    view_hidden && handover_settled
}

// ---------------------------------------------------------------------------
// The delayed real hide
// ---------------------------------------------------------------------------

/// The grace delay after a tab's HWND hide before the
/// REAL controller hide lands: `SetIsVisible(false)`
/// (letting WebView2 throttle the page and purge caches,
/// per Microsoft's remarks) together with the Low memory
/// target. In the 30–60 s band the research converged
/// on: long enough that the common switch-back (the
/// previous tab, seconds later) never pays a cold
/// re-show, short enough that a genuinely abandoned tab
/// still gets its memory back. Cancelled by any re-show
/// (the sequence check in [`real_hide_fires`]).
pub const REAL_HIDE_DELAY: Duration = Duration::from_secs(45);

/// The real-hide timer's verdict, in the
/// [`reveal_watchdog_fires`] style: apply the real hide
/// only when the timer is still the tab's current one
/// (its sequence matches — any show or hide since the
/// arm supersedes it), the view is STILL HWND-hidden,
/// the tab is not the active one, and the tab is not
/// the parked spare (the spare's whole value is its
/// retained frame; it already sits at the Low memory
/// target from birth, so the real hide would buy
/// nothing and could cost its frame).
pub fn real_hide_fires(seq_matches: bool, hwnd_shown: bool, is_active: bool, parked: bool) -> bool {
    seq_matches && !hwnd_shown && !is_active && !parked
}

// ---------------------------------------------------------------------------
// The spare pool
// ---------------------------------------------------------------------------

/// Whether the parked spare may be adopted by a new-tab
/// request right now: it exists as a view and its first
/// load has started (it is `Painted`, not `Fresh`). A
/// spare that is still warming is a pool MISS, never a
/// wait — the caller falls through to the ordinary
/// create path at today's speed (the MarkEdit pool
/// contract), and the spare keeps warming for the next
/// open.
pub fn spare_adoptable(has_view: bool, reveal_pending: bool) -> bool {
    has_view && !reveal_pending
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(id: u64, paint: PaintState) -> TabViewFact {
        TabViewFact { id, paint }
    }

    fn painted(ids: &[u64]) -> Vec<TabViewFact> {
        ids.iter()
            .map(|&id| fact(id, PaintState::Painted))
            .collect()
    }

    #[test]
    fn switch_right_shows_before_any_retire() {
        // The plan shows the target first and gates every
        // hide.
        let facts = painted(&[1, 2, 3]);
        assert_eq!(
            activation_plan(&facts, 3),
            vec![VisStep::ShowNow(3), VisStep::RetireOthersGated]
        );
    }

    #[test]
    fn switch_left_plan_is_identical_in_shape() {
        // Vec order must not matter: switching left produces
        // the same show-then-gated-retire shape.
        let facts = painted(&[1, 2, 3]);
        assert_eq!(
            activation_plan(&facts, 1),
            vec![VisStep::ShowNow(1), VisStep::RetireOthersGated]
        );
    }

    #[test]
    fn fresh_tab_is_reveal_pending_and_retires_nobody() {
        let mut facts = painted(&[1, 2]);
        facts.push(fact(3, PaintState::Fresh));
        assert_eq!(
            activation_plan(&facts, 3),
            vec![VisStep::RevealOnFirstLoad(3)]
        );
    }

    #[test]
    fn failed_tab_retires_others_immediately() {
        // No view: nothing can be presented, so the others
        // retire at once (the themed window background is
        // the surface), matching the historical failed-tab
        // behavior.
        let mut facts = painted(&[1, 2]);
        facts.push(fact(3, PaintState::NoView));
        assert_eq!(
            activation_plan(&facts, 3),
            vec![VisStep::RetireOthersImmediate]
        );
    }

    #[test]
    fn unknown_target_plans_nothing() {
        assert!(activation_plan(&painted(&[1, 2]), 99).is_empty());
        assert!(activation_plan(&[], 1).is_empty());
    }

    #[test]
    fn reveal_of_the_active_fresh_tab_shows_and_gates_retire() {
        let facts = vec![fact(1, PaintState::Painted), fact(2, PaintState::Fresh)];
        assert_eq!(
            reveal_plan(&facts, 2, true),
            vec![VisStep::ShowNow(2), VisStep::RetireOthersGated]
        );
    }

    #[test]
    fn reveal_in_the_background_shows_nothing() {
        // The pending tab's load started after the user had
        // already switched away: it must NOT pop visible
        // over the tab the user is looking at.
        let facts = vec![fact(1, PaintState::Painted), fact(2, PaintState::Fresh)];
        assert!(reveal_plan(&facts, 2, false).is_empty());
    }

    #[test]
    fn reveal_of_a_failed_or_unknown_tab_shows_nothing() {
        let facts = vec![fact(1, PaintState::Painted), fact(2, PaintState::NoView)];
        assert!(reveal_plan(&facts, 2, true).is_empty());
        assert!(reveal_plan(&facts, 99, true).is_empty());
    }

    #[test]
    fn reveal_watchdog_fires_only_for_a_still_stuck_active_tab() {
        // The stuck case: pending, active, has a view.
        assert!(reveal_watchdog_fires(true, true, true));
        // Resolved on its own (a load event cleared the
        // flag): the stale timer does nothing.
        assert!(!reveal_watchdog_fires(false, true, true));
        // The user switched away while it loaded: not the
        // active tab anymore, nothing to reveal.
        assert!(!reveal_watchdog_fires(true, false, true));
        // The view died in the meantime: nothing to show.
        assert!(!reveal_watchdog_fires(true, true, false));
    }

    #[test]
    fn close_successor_is_the_right_neighbour_when_there_is_one() {
        assert_eq!(successor_after_close(&[1, 2, 3], 1), Some(2));
        assert_eq!(successor_after_close(&[1, 2, 3], 2), Some(3));
    }

    #[test]
    fn close_successor_falls_back_to_the_left_neighbour_at_the_end() {
        assert_eq!(successor_after_close(&[1, 2, 3], 3), Some(2));
        assert_eq!(successor_after_close(&[1, 2], 2), Some(1));
    }

    #[test]
    fn close_successor_of_the_only_tab_is_none() {
        // The caller adopts the spare or creates the
        // replacement start tab first and activates that
        // instead.
        assert_eq!(successor_after_close(&[1], 1), None);
        assert_eq!(successor_after_close(&[1, 2], 99), None);
        assert_eq!(successor_after_close(&[], 1), None);
    }

    #[test]
    fn close_successor_cases_feed_activation_plans() {
        // Closing the active middle tab: the successor is
        // painted, so its activation is show-then-gate —
        // and crucially the plan is computed while the
        // closing tab still exists in the facts.
        let facts = painted(&[1, 2, 3]);
        let next = successor_after_close(&[1, 2, 3], 2).expect("successor");
        assert_eq!(
            activation_plan(&facts, next),
            vec![VisStep::ShowNow(3), VisStep::RetireOthersGated]
        );
        // Closing onto a FAILED successor: its activation
        // retires the others (the closing view included)
        // immediately — no gate can strand it.
        let facts = vec![
            fact(1, PaintState::Painted),
            fact(2, PaintState::Painted),
            fact(3, PaintState::NoView),
        ];
        let next = successor_after_close(&[1, 2, 3], 2).expect("successor");
        assert_eq!(
            activation_plan(&facts, next),
            vec![VisStep::RetireOthersImmediate]
        );
    }

    // -- The gate -----------------------------------------------------------

    fn gate(target: u64, epoch: u64) -> Option<PendingGate> {
        Some(PendingGate { target, epoch })
    }

    #[test]
    fn gate_ack_releases_the_current_gate_after_the_floor() {
        assert_eq!(
            gate_ack_verdict(gate(2, 7), 2, 7, GATE_FLOOR),
            AckVerdict::Release
        );
        assert_eq!(
            gate_ack_verdict(gate(2, 7), 2, 7, GATE_TIMEOUT),
            AckVerdict::Release
        );
    }

    #[test]
    fn gate_ack_before_the_floor_waits_for_it() {
        assert_eq!(
            gate_ack_verdict(gate(2, 7), 2, 7, Duration::from_millis(5)),
            AckVerdict::WaitForFloor
        );
        assert_eq!(
            gate_ack_verdict(gate(2, 7), 2, 7, Duration::ZERO),
            AckVerdict::WaitForFloor
        );
    }

    #[test]
    fn gate_ack_from_a_superseded_switch_is_ignored() {
        // Rapid A→B→C: the pending record is C's (epoch 3).
        let pending = gate(3, 3);
        assert_eq!(
            gate_ack_verdict(pending, 2, 2, GATE_TIMEOUT),
            AckVerdict::Ignore
        );
        // Right epoch, wrong tab: also stale.
        assert_eq!(
            gate_ack_verdict(pending, 2, 3, GATE_TIMEOUT),
            AckVerdict::Ignore
        );
        // Right tab, wrong epoch (an earlier show of the
        // same tab): stale.
        assert_eq!(
            gate_ack_verdict(pending, 3, 2, GATE_TIMEOUT),
            AckVerdict::Ignore
        );
        // No gate at all (already released): nothing to do.
        assert_eq!(
            gate_ack_verdict(None, 3, 3, GATE_TIMEOUT),
            AckVerdict::Ignore
        );
        // C's own ack releases.
        assert_eq!(
            gate_ack_verdict(pending, 3, 3, GATE_FLOOR),
            AckVerdict::Release
        );
    }

    #[test]
    fn gate_timer_releases_an_acked_gate_at_the_floor() {
        // The floor timer after an early ack.
        assert_eq!(
            gate_timer_verdict(gate(2, 7), 7, true, GATE_FLOOR),
            Some(GateRelease::Ack)
        );
        // Before the floor, even acked: not yet.
        assert_eq!(
            gate_timer_verdict(gate(2, 7), 7, true, Duration::from_millis(20)),
            None
        );
    }

    #[test]
    fn gate_timer_releases_an_unacked_gate_only_at_the_timeout() {
        assert_eq!(
            gate_timer_verdict(gate(2, 7), 7, false, GATE_TIMEOUT),
            Some(GateRelease::Timeout)
        );
        assert_eq!(gate_timer_verdict(gate(2, 7), 7, false, GATE_FLOOR), None);
        assert_eq!(
            gate_timer_verdict(gate(2, 7), 7, false, Duration::from_millis(399)),
            None
        );
    }

    #[test]
    fn gate_timer_for_a_superseded_epoch_does_nothing() {
        // Close-during-pending: tab 2 was shown (epoch 5,
        // gate pending), then closed; its successor 3 was
        // activated (epoch 6, the current record). Tab 2's
        // timeout timer now fires — stale, ignored.
        let pending = gate(3, 6);
        assert_eq!(gate_timer_verdict(pending, 5, false, GATE_TIMEOUT), None);
        assert_eq!(gate_timer_verdict(None, 5, false, GATE_TIMEOUT), None);
        // The current gate's own timer still works.
        assert_eq!(
            gate_timer_verdict(pending, 6, false, GATE_TIMEOUT),
            Some(GateRelease::Timeout)
        );
    }

    #[test]
    fn gate_timeout_reasserts_a_never_presented_view_exactly_once() {
        // WebView2Feedback #1077: a created-hidden view
        // that has never presented earns one visibility
        // toggle + re-probe before the gate gives up.
        assert_eq!(gate_timeout_action(false, false), TimeoutAction::Reassert);
        assert_eq!(gate_timeout_action(false, true), TimeoutAction::Release);
        assert_eq!(gate_timeout_action(true, false), TimeoutAction::Release);
        assert_eq!(gate_timeout_action(true, true), TimeoutAction::Release);
    }

    #[test]
    fn reveal_show_gates_like_a_switch() {
        // Reveal interplay: the fresh tab's reveal plan is
        // the same ShowNow + gate shape, so the gate the
        // reveal begins is an ordinary pending record for
        // that tab — its ack releases, a switch away
        // supersedes it.
        let facts = vec![fact(1, PaintState::Painted), fact(2, PaintState::Fresh)];
        let plan = reveal_plan(&facts, 2, true);
        assert_eq!(plan, vec![VisStep::ShowNow(2), VisStep::RetireOthersGated]);
        let pending = gate(2, 1);
        assert_eq!(
            gate_ack_verdict(pending, 2, 1, GATE_FLOOR),
            AckVerdict::Release
        );
        // The user switches to tab 1 before the ack: the
        // new activation's record (epoch 2, target 1)
        // supersedes; the revealed tab's ack is stale.
        let pending = gate(1, 2);
        assert_eq!(
            gate_ack_verdict(pending, 2, 1, GATE_FLOOR),
            AckVerdict::Ignore
        );
    }

    // -- The graveyard ------------------------------------------------------

    #[test]
    fn graveyard_destroy_needs_hidden_and_settled() {
        // The close defect itself: visible + settled is
        // the same-turn drop — never due.
        assert!(!graveyard_destroy_due(false, true));
        // Hidden but the successor's gate has not released:
        // the view is still the gate's cover — not due.
        assert!(!graveyard_destroy_due(true, false));
        // Neither: not due.
        assert!(!graveyard_destroy_due(false, false));
        // Hidden and the handover settled: due.
        assert!(graveyard_destroy_due(true, true));
    }

    #[test]
    fn graveyard_cap_is_a_strict_bound() {
        assert!(!graveyard_over_cap(GRAVEYARD_CAP));
        assert!(graveyard_over_cap(GRAVEYARD_CAP + 1));
        assert!(!graveyard_over_cap(0));
    }

    // -- The delayed real hide ----------------------------------------------

    #[test]
    fn real_hide_fires_only_for_a_still_hidden_background_tab() {
        // The arm's own case: current timer, HWND-hidden,
        // not active, not the spare.
        assert!(real_hide_fires(true, false, false, false));
        // Re-shown since the arm (the sequence moved on):
        // cancelled.
        assert!(!real_hide_fires(false, false, false, false));
        // Still HWND-shown (paranoia arm — the sequence
        // should already have caught it): no.
        assert!(!real_hide_fires(true, true, false, false));
        // The active tab never really hides.
        assert!(!real_hide_fires(true, false, true, false));
        // The parked spare keeps its frame by design.
        assert!(!real_hide_fires(true, false, false, true));
    }

    // -- The spare ------------------------------------------------------------

    #[test]
    fn spare_adoption_needs_a_painted_view() {
        assert!(spare_adoptable(true, false));
        // Still warming (first load not started): a miss,
        // never a wait.
        assert!(!spare_adoptable(true, true));
        // Creation failed: nothing to adopt.
        assert!(!spare_adoptable(false, false));
        assert!(!spare_adoptable(false, true));
    }
}
