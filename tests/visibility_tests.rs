//! Tab visibility sequencing (0.41.3; presentation gate
//! revamp2) — the black-frame fix.
//!
//! The pure plan lives in `core::visibility` (unit-tested
//! there); this suite pins the SHELL wiring in `src/app.rs`
//! by source scan (the portable_data.rs builder-census
//! pattern), because the shell only compiles for Windows:
//! the sequencing shapes that caused the flash must not be
//! able to creep back in without a test going red.
//!
//! Revamp2 note: two pins below were REWRITTEN, not
//! relaxed — `pin_set_visible_has_exactly_three_call_sites`
//! and `pin_retire_and_reveal_wiring_exists` pinned the
//! 0.41.3 mechanism itself (wry's coupled set_visible; the
//! one-turn deferred retire), which the revamp2 research
//! proved to be the flash's cause. Their replacements pin
//! the new law at equal or greater strictness: the two
//! visibility halves may only be touched inside the named
//! primitives, and the retire may only run through the
//! presentation gate's release.

use pico_core::core::visibility::{
    activation_plan, reveal_plan, successor_after_close, PaintState, TabViewFact, VisStep,
};

fn app_src() -> String {
    // The app module as one text: app.rs plus its split
    // child modules (attach / dlevents / visglue).
    let root = env!("CARGO_MANIFEST_DIR");
    let mut out = String::new();
    for rel in [
        "src/app.rs",
        "src/app/attach.rs",
        "src/app/dlevents.rs",
        "src/app/visglue.rs",
    ] {
        out.push_str(&std::fs::read_to_string(format!("{root}/{rel}")).expect("read app module"));
        out.push('\n');
    }
    // The split child modules declare moved items
    // pub(super); the pins scan plain `fn` shapes.
    out = out.replace("pub(super) fn ", "fn ");
    out
}

/// The slice of app.rs between two markers (first occurrence
/// of each), for function-scoped pins.
fn slice_between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
    let a = src.find(from).unwrap_or_else(|| panic!("marker {from:?}"));
    let b = src[a..]
        .find(to)
        .unwrap_or_else(|| panic!("marker {to:?} after {from:?}"))
        + a;
    &src[a..b]
}

fn fact(id: u64, paint: PaintState) -> TabViewFact {
    TabViewFact { id, paint }
}

// ---------------------------------------------------------------------------
// The plan, through the public API
// ---------------------------------------------------------------------------

#[test]
fn public_plan_switch_both_directions_show_first_and_gate_the_hide() {
    let facts: Vec<TabViewFact> = [1, 2, 3]
        .iter()
        .map(|&id| fact(id, PaintState::Painted))
        .collect();
    for target in [1, 3] {
        assert_eq!(
            activation_plan(&facts, target),
            vec![VisStep::ShowNow(target), VisStep::RetireOthersGated],
            "switching to {target} must show first and gate the hide"
        );
    }
}

#[test]
fn public_plan_fresh_failed_and_reveal_shapes() {
    let facts = vec![
        fact(1, PaintState::Painted),
        fact(2, PaintState::Fresh),
        fact(3, PaintState::NoView),
    ];
    assert_eq!(
        activation_plan(&facts, 2),
        vec![VisStep::RevealOnFirstLoad(2)],
        "a fresh tab is reveal-pending: no show, no retire"
    );
    assert_eq!(
        activation_plan(&facts, 3),
        vec![VisStep::RetireOthersImmediate],
        "a failed tab retires the others at once"
    );
    assert_eq!(
        reveal_plan(&facts, 2, true),
        vec![VisStep::ShowNow(2), VisStep::RetireOthersGated]
    );
    assert!(reveal_plan(&facts, 2, false).is_empty());
    assert_eq!(successor_after_close(&[1, 2, 3], 2), Some(3));
    assert_eq!(successor_after_close(&[1, 2, 3], 3), Some(2));
    assert_eq!(successor_after_close(&[1], 1), None);
}

// ---------------------------------------------------------------------------
// Source-scan pins over the shell
// ---------------------------------------------------------------------------

#[test]
fn pin_no_single_pass_visibility_loop_remains_in_activate() {
    let src = app_src();
    assert!(
        !src.contains("set_visible(t.id =="),
        "the 0.41.2 single-pass hide/show loop must not exist anywhere in the shell"
    );
    let activate = slice_between(
        &src,
        "    fn activate(&mut self",
        "    fn close_tab(&mut self",
    );
    assert!(
        activate.contains("visibility::activation_plan"),
        "activate must take its sequencing from the pure plan"
    );
    assert!(
        activate.contains("self.exec_vis_plan(&plan, id)"),
        "activate must execute the plan through the one executor"
    );
    // Layout before presentation: the layout pass precedes
    // the plan execution inside activate.
    let layout_at = activate.find("self.layout();").expect("layout in activate");
    let exec_at = activate
        .find("self.exec_vis_plan(&plan, id)")
        .expect("exec in activate");
    assert!(
        layout_at < exec_at,
        "activate must lay out (bounds correct) before it shows anything"
    );
}

/// Revamp2 replacement for the 0.41.3 three-call-sites pin
/// (see the module doc): the law now is that the two
/// visibility halves are touched ONLY inside the named
/// primitives — `hwnd_set_visible` owns every ShowWindow
/// and every wry set_visible fallback, `controller_set_visible`
/// owns the one raw SetIsVisible call — and wry's coupled
/// `set_visible` never touches a content view directly
/// (its only remaining uses are the helper's own fallback
/// and the startup WINDOW show, which is not a view).
#[test]
fn pin_visibility_halves_stay_in_their_primitives() {
    let src = app_src();
    assert_eq!(
        src.matches("ShowWindow(hwnd").count(),
        1,
        "exactly one ShowWindow site: the hwnd_set_visible primitive"
    );
    assert_eq!(
        src.matches("controller.SetIsVisible(visible)").count(),
        1,
        "exactly one raw SetIsVisible site: the controller_set_visible primitive"
    );
    assert_eq!(
        src.matches(".set_visible(").count(),
        3,
        "wry's coupled set_visible survives only as the helper's two \
         cfg fallbacks and the startup window show"
    );
    assert!(
        !src.contains("set_visible(false)"),
        "nothing hides a view through the coupled call anymore"
    );
    assert!(
        src.contains("fn hide_views_except(&mut self, except: u64)"),
        "the hide loop is the shared helper"
    );
    assert!(
        src.contains("fn exec_vis_plan(&mut self, plan: &[VisStep], target: u64)"),
        "the plan executor exists"
    );
    // The switch path itself goes through the primitives:
    // the executor's ShowNow arm and the hide helper name
    // them, never the raw halves.
    let exec = slice_between(
        &src,
        "    fn exec_vis_plan(&mut self",
        "    /// Install the presentation gate",
    );
    assert!(
        exec.contains("VisStep::RetireOthersGated =>"),
        "the executor installs the gate for a gated retire"
    );
    assert!(
        exec.contains("self.begin_gate(target)"),
        "the gated retire goes through begin_gate"
    );
}

#[test]
fn pin_close_tab_activates_before_it_removes_in_the_active_paths() {
    let src = app_src();
    let close = slice_between(
        &src,
        "    fn close_tab(&mut self, id: u64)",
        "    fn cycle_tab(",
    );
    let remove_at = close
        .find("self.tabs.remove(idx)")
        .expect("close_tab removes the record exactly once, after activation");
    assert_eq!(
        close.matches("self.tabs.remove(idx)").count(),
        1,
        "close_tab must have exactly one removal site, after the activation"
    );
    let activate_next = close
        .find("self.activate(next, true)")
        .expect("the successor activation");
    assert!(
        activate_next < remove_at,
        "the successor must be activated BEFORE the closing tab is removed/dropped"
    );
    assert!(
        close.contains("visibility::successor_after_close"),
        "the successor comes from the pure plan, computed on the pre-removal vec"
    );
    // The last-tab path: the replacement is created
    // un-activated and then activated under the new rules,
    // both before the removal.
    let create_at = close
        .find("self.add_tab(START_URL, true, false)")
        .expect("last-tab replacement is created without the old activation");
    let activate_new = close
        .find("self.activate(new_id, false)")
        .expect("last-tab replacement activation");
    assert!(create_at < activate_new && activate_new < remove_at);
    // The pending-visit flush still precedes the removal.
    let flush_at = close
        .find("pending_visit.flush_all()")
        .expect("visit flush");
    assert!(
        flush_at < remove_at,
        "the visit flush precedes the record going"
    );
}

#[test]
fn pin_content_builder_keeps_the_themed_background_and_starts_hidden() {
    let src = app_src();
    let build = slice_between(
        &src,
        "    fn build_content_view(",
        "    fn add_tab(&mut self",
    );
    assert!(
        build.contains(".with_background_color(theme_bg_rgba("),
        "every content view keeps its explicit themed background (AUDIT V14-2)"
    );
    assert!(
        build.contains(".with_visible(false)"),
        "every content view is still built hidden"
    );
    // The chrome trap (AUDIT V16-2) stays shut: the chrome
    // builder is transparent and nothing backgrounds it.
    let chrome = slice_between(&src, "fn build_chrome(", "pub fn run()");
    assert!(chrome.contains(".with_transparent(true)"));
    assert!(
        !chrome.contains("with_background_color"),
        "the chrome view must never get a background color (it would kill the feather)"
    );
}

/// Revamp2 replacement for the 0.41.3 retire pin (see the
/// module doc): the one-turn deferred retire is GONE —
/// the only road from a show to a hide is the
/// presentation gate's release, judged by core's pure
/// verdicts, and the stale-epoch safety the old pin
/// guarded (a superseded activation's retire must do
/// nothing) is now structural: a release consumes the
/// CURRENT pending gate, and a superseded gate is cleared
/// without releasing.
#[test]
fn pin_gate_and_reveal_wiring_exists() {
    let src = app_src();
    assert!(
        !src.contains("RetireViews"),
        "the one-turn deferred retire must not exist anywhere in the shell"
    );
    assert!(
        src.contains("UserEvent::PaintAck { tab, epoch } => app.on_paint_ack(tab, epoch),")
            && src.contains("UserEvent::GateTimer { epoch } => app.on_gate_timer(epoch),"),
        "the gate's ack and timer events and their arms both exist"
    );
    assert!(
        src.contains("visibility::gate_ack_verdict")
            && src.contains("visibility::gate_timer_verdict"),
        "the gate verdicts are core's pure decisions"
    );
    let release = slice_between(
        &src,
        "    fn release_gate(&mut self",
        "    /// Destroy every graveyard entry",
    );
    assert!(
        release.contains("self.pending_gate.take()"),
        "a release consumes the current pending gate — a superseded gate releases nothing"
    );
    assert!(
        release.contains("self.hide_views_except(target)"),
        "the release is what hides the other views"
    );
    assert!(
        src.contains("fn reveal_pending_tab(&mut self, id: u64)"),
        "the reveal path exists"
    );
    assert!(
        src.contains("visibility::reveal_plan"),
        "the reveal is planned by core, not improvised in the shell"
    );
    let on_load = slice_between(
        &src,
        "    fn on_page_load(&mut self",
        "/// Watch a root folder",
    );
    assert!(
        on_load.contains("self.reveal_pending_tab(tab_id);"),
        "on_page_load resolves the reveal (Started and Finished alike)"
    );
    // The NavigationSettled arm is the failure-path
    // resolution (a refused navigation has no page-load
    // event): the arm must call the reveal too.
    assert!(
        src.contains("app.reveal_pending_tab(tab);"),
        "the NavigationSettled arm resolves a refused navigation's reveal"
    );
    // Freshness is recorded at both build sites.
    assert!(
        src.contains("reveal_pending: !failed_flag,"),
        "add_tab marks a successfully built view fresh"
    );
    assert!(
        src.contains("tab.reveal_pending = true;"),
        "retry_tab_view marks a rebuilt view fresh"
    );
}

/// Source pin (revamp 01/02): the process-failure,
/// shared-environment, memory-level, parent-move and
/// reveal-watchdog wiring exists in the shell and routes
/// through the pure core decisions.
#[test]
fn pin_revamp_recovery_and_watchdog_wiring_exists() {
    let src = app_src();
    // G1/R1: handlers registered, recovery decided by core.
    assert!(
        src.contains("fn attach_process_failed("),
        "ProcessFailed attach exists"
    );
    assert!(
        src.contains("fn attach_browser_process_exited("),
        "BrowserProcessExited attach exists"
    );
    assert!(
        src.contains("procfail::recovery(kind, is_chrome, attempts)"),
        "recovery is core's pure decision"
    );
    // G2/R2: content builders share the chrome's environment.
    assert!(
        src.contains("builder.with_environment(env.clone())"),
        "content views are built on the shared environment"
    );
    assert!(
        src.contains("fn adopt_chrome_environment(&mut self)"),
        "the environment adoption point exists"
    );
    // G7/R6: Low on hide, Normal on show — through the one
    // helper, at the plan's own choke points.
    assert!(
        src.contains("fn set_view_memory_level(view: &WebView, low: bool)"),
        "the memory-level helper exists"
    );
    // G5/R5: the Moved arm forwards to every controller.
    assert!(
        src.contains("WindowEvent::Moved(_)"),
        "the tao Moved arm exists"
    );
    assert!(
        src.contains("controller.NotifyParentWindowPositionChanged()"),
        "the controller notification is called"
    );
    // 02 G4/R4: the watchdog is armed from activation and
    // decided by core's pure predicate.
    assert!(
        src.contains("fn arm_reveal_watchdog(&mut self, tab: u64)"),
        "the reveal watchdog arm exists"
    );
    assert!(
        src.contains("visibility::reveal_watchdog_fires("),
        "the watchdog verdict is core's pure decision"
    );
    // 02 G3/R2: the AppUserModelID is set at startup.
    assert!(
        src.contains("SetCurrentProcessExplicitAppUserModelID"),
        "the explicit AppUserModelID is set"
    );
}
