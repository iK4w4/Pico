//! Visibility glue (split out of `app.rs`, pure move): the
//! presentation gate, HWND show/hide, the close graveyard
//! and the reveal watchdog — the visibility machine.

use super::*;

impl App {
    /// Show one tab's view: the HWND half only —
    /// the controller was told it is visible at build and
    /// stays told, so its surface is alive to re-present
    /// (see the presentation-layer helpers). The real-hide
    /// may have landed since (a tab hidden 45 s+): the
    /// controller is re-asserted visible and the memory
    /// target restored to Normal BEFORE the HWND show, the
    /// mirror of the real hide's pair. The show also bumps
    /// the tab's visibility sequence, superseding any
    /// armed real hide.
    pub(super) fn show_tab_view(&mut self, id: u64) {
        let Some(idx) = self.tab_index(id) else {
            return;
        };
        let tab = &mut self.tabs[idx];
        tab.vis_seq += 1;
        tab.hwnd_shown = true;
        if let Some(v) = tab.view() {
            controller_set_visible(v, true);
            set_view_memory_level(v, false);
            hwnd_set_visible(v, true);
        }
    }

    pub(super) fn hide_tab_view(&mut self, id: u64) {
        let Some(idx) = self.tab_index(id) else {
            return;
        };
        {
            let tab = &mut self.tabs[idx];
            tab.vis_seq += 1;
            tab.hwnd_shown = false;
            if let Some(v) = tab.view() {
                hwnd_set_visible(v, false);
            }
        }
        self.arm_real_hide(id);
    }

    /// Arm the delayed real hide for one tab: a
    /// one-shot timer thread in the reveal watchdog's
    /// shape. The arm carries the tab's CURRENT visibility
    /// sequence — any show or hide since supersedes it, so
    /// at most one arm per tab is ever effective.
    pub(super) fn arm_real_hide(&mut self, tab: u64) {
        let Some(idx) = self.tab_index(tab) else {
            return;
        };
        let seq = self.tabs[idx].vis_seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(visibility::REAL_HIDE_DELAY);
            let _ = proxy.send_event(UserEvent::RealHide { tab, seq });
        });
    }

    /// The real-hide timer's arm: core's pure
    /// verdict (`real_hide_fires`) confirms the tab is
    /// still HWND-hidden, still background, not the spare,
    /// and the arm is still current — only then do the
    /// controller hide and the Low memory target land.
    pub(super) fn on_real_hide(&mut self, tab: u64, seq: u64) {
        let Some(idx) = self.tab_index(tab) else {
            return;
        };
        let t = &self.tabs[idx];
        if !visibility::real_hide_fires(
            t.vis_seq == seq,
            t.hwnd_shown,
            self.active == tab,
            t.parked,
        ) {
            return;
        }
        if let Some(v) = t.view() {
            controller_set_visible(v, false);
            set_view_memory_level(v, true);
        }
        log::info(&format!(
            "vis: real hide applied to tab {tab} (HWND-hidden {}s+; controller hide + Low memory)",
            visibility::REAL_HIDE_DELAY.as_secs()
        ));
    }

    pub(super) fn hide_views_except(&mut self, except: u64) {
        let ids: Vec<u64> = self
            .tabs
            .iter()
            .map(|t| t.id)
            .filter(|&id| id != except)
            .collect();
        for id in ids {
            self.hide_tab_view(id);
        }
        for d in &mut self.graveyard {
            if d.tab.id != except && d.tab.hwnd_shown {
                d.tab.vis_seq += 1;
                d.tab.hwnd_shown = false;
                if let Some(v) = d.tab.view() {
                    hwnd_set_visible(v, false);
                }
            }
        }
    }

    /// `target` is the tab the plan was made for. Hiding them
    /// here would re-open the exact gap the gate exists to
    /// close, and a plan with no gate (a Fresh target loading
    /// in the background) defers its retire to the reveal's
    /// plan, which gates in turn. The shell never invents
    /// visibility steps of its own: every show and hide of a
    /// content view goes through a plan executed here.
    pub(super) fn exec_vis_plan(&mut self, plan: &[VisStep], target: u64) {
        self.pending_gate = None;
        for step in plan {
            match step {
                VisStep::ShowNow(id) => {
                    self.show_tab_view(*id);
                }
                VisStep::RevealOnFirstLoad(id) => {
                    if let Some(t) = self.tab_mut(*id) {
                        t.reveal_pending = true;
                    }
                }
                VisStep::RetireOthersGated => {
                    self.begin_gate(target);
                }
                VisStep::RetireOthersImmediate => {
                    // Without the promotion an Immediate
                    // retire (a NoView target) stranded a
                    // parked cover whose successor was still
                    // in the tab vec: its stored flag stayed
                    // unset and no gate would ever run for the
                    // view-less target to settle it.
                    self.hide_views_except(target);
                    self.promote_graveyard_settled(target);
                    self.drain_graveyard();
                }
            }
        }
    }

    /// Install the presentation gate for a just-shown target:
    /// arm the in-page proof probe and the bounded-timeout
    /// timer.
    pub(super) fn begin_gate(&mut self, target: u64) {
        self.gate_epoch += 1;
        let epoch = self.gate_epoch;
        self.pending_gate = Some(PendingGateState {
            gate: visibility::PendingGate { target, epoch },
            shown_at: Instant::now(),
            acked: false,
            ack_at: None,
            reasserted: false,
        });
        log::info(&format!("vis gate: begin tab={target} epoch={epoch}"));
        self.probe_gate(target, epoch);
        self.arm_gate_timer(epoch, visibility::GATE_TIMEOUT);
    }

    /// Send the gate's proof probe to one view.
    /// The epoch rides inside the script; the page answers
    /// with a `paintack` content report (core::ipc). A
    /// view that cannot run the script (mid-teardown, a
    /// failed document) simply never acks — the timeout
    /// arm is the bound, by design.
    pub(super) fn probe_gate(&self, target: u64, epoch: u64) {
        const PROBE: &str = "(function(){requestAnimationFrame(function(){\
            requestAnimationFrame(function(){try{window.ipc.postMessage(\
            JSON.stringify({kind:\"paintack\",epoch:__EPOCH__}))}catch(_){}})})})();";
        let Some(v) = self
            .tabs
            .iter()
            .find(|t| t.id == target)
            .and_then(|t| t.view())
        else {
            return;
        };
        let _ = v.evaluate_script(&PROBE.replace("__EPOCH__", &epoch.to_string()));
    }

    /// Arm one gate timer: a one-shot thread in
    /// the watchdog's shape, carrying the gate epoch. A
    /// superseded epoch's timer is a no-op when it lands.
    pub(super) fn arm_gate_timer(&self, epoch: u64, delay: Duration) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let _ = proxy.send_event(UserEvent::GateTimer { epoch });
        });
    }

    /// The paint ack's arm: the target's view proved
    /// presentation.
    pub(super) fn on_paint_ack(&mut self, tab: u64, epoch: u64) {
        let (current, elapsed) = match &self.pending_gate {
            Some(pg) => (Some(pg.gate), pg.shown_at.elapsed()),
            None => (None, Duration::ZERO),
        };
        match visibility::gate_ack_verdict(current, tab, epoch, elapsed) {
            visibility::AckVerdict::Ignore => {}
            visibility::AckVerdict::WaitForFloor => {
                // The ack beat the floor: presentation is
                // PROVEN, the retire just waits out the
                // remainder so a sub-frame switch cannot
                // thrash the compositor.
                if let Some(t) = self.tab_mut(tab) {
                    t.presented_once = true;
                }
                let floor_in = visibility::GATE_FLOOR.saturating_sub(elapsed);
                if let Some(pg) = &mut self.pending_gate {
                    pg.acked = true;
                    pg.ack_at = Some(Instant::now());
                }
                self.arm_gate_timer(epoch, floor_in);
            }
            visibility::AckVerdict::Release => {
                if let Some(t) = self.tab_mut(tab) {
                    t.presented_once = true;
                }
                if let Some(pg) = &mut self.pending_gate {
                    pg.ack_at = Some(Instant::now());
                }
                self.release_gate(visibility::GateRelease::Ack);
            }
        }
    }

    /// The gate timer's arm: the floor timer for
    /// an early ack, or the bounded timeout for a view
    /// that never proved presentation. Core's verdicts
    /// decide; the timeout path gets exactly ONE #1077
    /// re-assert for a never-presented view before it
    /// releases.
    pub(super) fn on_gate_timer(&mut self, epoch: u64) {
        // `drain_graveyard` only destroys entries already
        // judged due (hidden + settled, or over cap), so this
        // is safe.
        if self.pending_gate.is_none() {
            self.drain_graveyard();
            return;
        }
        let (current, elapsed, acked, reasserted) = match &self.pending_gate {
            Some(pg) => (
                Some(pg.gate),
                pg.shown_at.elapsed(),
                pg.acked,
                pg.reasserted,
            ),
            None => (None, Duration::ZERO, false, false),
        };
        match visibility::gate_timer_verdict(current, epoch, acked, elapsed) {
            None => {}
            Some(visibility::GateRelease::Ack) => {
                self.release_gate(visibility::GateRelease::Ack);
            }
            Some(visibility::GateRelease::Timeout) => {
                let target = current.map_or(0, |g| g.target);
                let presented_once = self
                    .tabs
                    .iter()
                    .find(|t| t.id == target)
                    .is_some_and(|t| t.presented_once);
                match visibility::gate_timeout_action(presented_once, reasserted) {
                    visibility::TimeoutAction::Release => {
                        self.release_gate(visibility::GateRelease::Timeout);
                    }
                    visibility::TimeoutAction::Reassert => {
                        if let Some(pg) = &mut self.pending_gate {
                            pg.reasserted = true;
                            pg.shown_at = Instant::now();
                            pg.acked = false;
                            pg.ack_at = None;
                        }
                        if let Some(v) = self
                            .tabs
                            .iter()
                            .find(|t| t.id == target)
                            .and_then(|t| t.view())
                        {
                            // The #1077 toggle: a view told
                            // visible before it had a
                            // compositor surface may never
                            // start rendering until it is
                            // told again. HWND untouched.
                            controller_set_visible(v, false);
                            controller_set_visible(v, true);
                        }
                        log::error(&format!(
                            "vis gate: tab={target} epoch={epoch} never presented; \
                             visibility re-asserted once (#1077), gate re-armed"
                        ));
                        self.probe_gate(target, epoch);
                        self.arm_gate_timer(epoch, visibility::GATE_TIMEOUT);
                    }
                }
            }
        }
    }

    /// Settlement is not keyed to the successor alone: any
    /// retire whose hide hid a parked view settles that view's
    /// handover. The absence rule and the cap drain in
    /// `drain_graveyard` remain as backstops. Callers must hide
    /// BEFORE promoting: entries the retire itself hid are
    /// settled by it.
    fn promote_graveyard_settled(&mut self, target: u64) {
        for d in &mut self.graveyard {
            if d.successor == target || !d.tab.hwnd_shown {
                d.handover_settled = true;
            }
        }
    }

    /// If the active tab's view is `None`, this runs the same
    /// plan machinery activation would use for it:
    /// `activation_plan` over `view_facts` yields
    /// `RetireOthersImmediate` for a NoView target, and
    /// `exec_vis_plan` (post-VIS-1) hides the others, promotes
    /// the graveyard settle, and drains — so entries parked
    /// with this tab as successor are freed instead of
    /// stranding until the user switches away, closes the tab,
    /// or exits. A no-op when the active tab is unknown,
    /// parked, or still has a view.
    ///
    /// CALL SITE (app.rs, wired by the coordinator —
    /// this helper is deliberately not called from
    /// visglue): in `retry_tab_view`'s `Err` arm, after
    /// `failed` is recorded, when the retried tab is the
    /// active tab (`self.active == id`), call
    /// `self.retire_others_for_viewless_active();`.
    /// That arm covers both entry shapes: a direct
    /// retry of a failed active tab, and the
    /// process-failure `RecreateView` path in
    /// `on_process_failed`, which sets `view = None`
    /// and then calls `retry_tab_view`.
    pub(super) fn retire_others_for_viewless_active(&mut self) {
        let target = self.active;
        let Some(idx) = self.tab_index(target) else {
            return;
        };
        if self.tabs[idx].parked || self.tabs[idx].view().is_some() {
            return;
        }
        let plan = visibility::activation_plan(&self.view_facts(), target);
        self.exec_vis_plan(&plan, target);
    }

    pub(super) fn release_gate(&mut self, kind: visibility::GateRelease) {
        let Some(pg) = self.pending_gate.take() else {
            return;
        };
        let target = pg.gate.target;
        let total_ms = pg.shown_at.elapsed().as_millis();
        self.hide_views_except(target);
        self.promote_graveyard_settled(target);
        self.drain_graveyard();
        match kind {
            visibility::GateRelease::Ack => {
                let ack_ms = pg
                    .ack_at
                    .map_or(total_ms, |at| at.duration_since(pg.shown_at).as_millis());
                log::info(&format!(
                    "vis gate: tab={target} epoch={} release=ack ack_ms={ack_ms} retire_ms={total_ms}",
                    pg.gate.epoch
                ));
            }
            visibility::GateRelease::Timeout => {
                log::error(&format!(
                    "vis gate: tab={target} epoch={} release=timeout retire_ms={total_ms} \
                     (no presentation proof; retired anyway — the bounded fallback)",
                    pg.gate.epoch
                ));
            }
        }
    }

    /// Destroy every graveyard entry whose verdict holds:
    /// HWND-hidden AND handover settled (a
    /// successor that has since left the tab vec settles
    /// its predecessors by absence — whatever is on
    /// screen now is not the closed view). Past the cap,
    /// the oldest HWND-hidden entries go regardless of
    /// settlement: their views are hidden, the active
    /// view is presenting, and destruction cannot flash.
    /// The drop itself (wry's `Close` +
    /// `DestroyWindow`) runs here, on a later turn than
    /// the close — never in it.
    pub(super) fn drain_graveyard(&mut self) {
        let mut i = 0;
        while i < self.graveyard.len() {
            let (id, hidden, settled, parked_at) = {
                let d = &self.graveyard[i];
                (
                    d.tab.id,
                    !d.tab.hwnd_shown,
                    d.handover_settled || !self.tabs.iter().any(|t| t.id == d.successor),
                    d.parked_at,
                )
            };
            if visibility::graveyard_destroy_due(hidden, settled) {
                let d = self.graveyard.remove(i);
                log::info(&format!(
                    "vis graveyard: tab={id} view destroyed {}ms after close",
                    parked_at.elapsed().as_millis()
                ));
                drop(d);
            } else {
                i += 1;
            }
        }
        while visibility::graveyard_over_cap(self.graveyard.len()) {
            // Hidden entries first (cannot flash). If
            // every entry is still shown, the OLDEST shown
            // cover goes — never the newest, which is the
            // live presentation cover — after the
            // mute/stop it already got at close time.
            // Rapid closes inside one gate window are the
            // only way here; without this, shown covers
            // accumulated without bound.
            let pos = self
                .graveyard
                .iter()
                .position(|d| !d.tab.hwnd_shown)
                .or_else(|| {
                    let last = self.graveyard.len().saturating_sub(1);
                    self.graveyard
                        .iter()
                        .position(|d| d.tab.hwnd_shown)
                        .filter(|&p| p < last)
                });
            let Some(pos) = pos else {
                break;
            };
            let d = self.graveyard.remove(pos);
            log::error(&format!(
                "vis graveyard: tab={} view destroyed over the cap ({}ms after close)",
                d.tab.id,
                d.parked_at.elapsed().as_millis()
            ));
            drop(d);
        }
    }

    /// Reveal a reveal-pending tab: called from
    /// `on_page_load` (Started AND Finished — whichever
    /// arrives first for the tab) and from the
    /// NavigationSettled arm (the failure resolution: a
    /// navigation refused at NavigationStarting produces no
    /// page-load event, but its completion verdict still
    /// arrives, and the pending tab must not strand the
    /// previous view forever). The flag clears in every
    /// case; the show happens only when the tab is the
    /// active one, under `core::visibility::reveal_plan`.
    /// A pending tab whose load starts in the background
    /// becomes an ordinary background tab — its later
    /// activation shows it under the painted arm, and no
    /// future load event is needed (or waited for) to make
    /// that activation work.
    pub(super) fn reveal_pending_tab(&mut self, id: u64) {
        let Some(idx) = self.tab_index(id) else {
            return;
        };
        if !self.tabs[idx].reveal_pending {
            return;
        }
        let is_active = self.active == id;
        let plan = visibility::reveal_plan(&self.view_facts(), id, is_active);
        self.tabs[idx].reveal_pending = false;
        if !plan.is_empty() {
            // Bounds correct before presentation, as in
            // activate: the layout pass targets the ACTIVE
            // tab, which this tab is (the plan is empty
            // otherwise).
            self.layout();
            self.exec_vis_plan(&plan, id);
            // Focus follows reveal — this tab was the
            // activation target and has now been shown, so
            // keyboard focus moves into its view (it must not
            // stay on the retired cover view). This funnel is
            // also the last-tab close replacement's reveal
            // path, so that path gains the same focus.
            if is_active {
                self.focus_tab_view(id);
            }
            log::info(&format!(
                "tab visibility: fresh tab {id} revealed on first load"
            ));
            // Idempotent: later reveals re-post harmlessly.
            let _ = self.proxy.send_event(UserEvent::WarmSpare);
        }
    }

    /// The arming sequence supersedes any earlier arm — at most
    /// one watchdog is ever live, and a stale timer (a newer
    /// activation armed its own, or the wait resolved) is
    /// ignored by `on_reveal_watchdog`.
    pub(super) fn arm_reveal_watchdog(&mut self, tab: u64) {
        self.reveal_watchdog_seq += 1;
        let seq = self.reveal_watchdog_seq;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(visibility::REVEAL_TIMEOUT);
            let _ = proxy.send_event(UserEvent::RevealWatchdog { tab, seq });
        });
    }

    /// The reveal watchdog's verdict:
    /// when the timer fires, core's pure decision
    /// (`visibility::reveal_watchdog_fires`) checks the
    /// tab is STILL reveal-pending, STILL active, and
    /// still has a view — only then is the wait genuinely
    /// stuck (no page-load event, no navigation verdict,
    /// for the whole bound), and the tab is revealed
    /// through the ordinary `reveal_pending_tab` path:
    /// its themed background is the surface, exactly the
    /// failed-tab honesty, instead of the previous tab's
    /// page sitting under a strip that names this tab
    /// active forever.
    pub(super) fn on_reveal_watchdog(&mut self, tab: u64, seq: u64) {
        if seq != self.reveal_watchdog_seq {
            return; // superseded by a newer activation's arm
        }
        let Some(idx) = self.tab_index(tab) else {
            return;
        };
        let t = &self.tabs[idx];
        if visibility::reveal_watchdog_fires(t.reveal_pending, self.active == tab, t.view.is_some())
        {
            log::error(&format!(
                "tab visibility: reveal watchdog fired for tab {tab} — no first load \
                 within {}s; revealing on its themed background",
                visibility::REVEAL_TIMEOUT.as_secs()
            ));
            self.reveal_pending_tab(tab);
        }
    }
}
