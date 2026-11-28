//! Downloads event handlers (split out of `app.rs`, pure
//! move): the downloads-page body pump and the download
//! starting/cookies hand-offs from the WebView2 events.

use super::*;

impl App {
    /// One downloads body from the DOWNLOADS PAGE (0.34):
    /// the page's action bridge, gated by the frozen
    /// `core::dlcmd::page_gate` over the app's own tab
    /// state, parsed by the same frozen parser, dispatched
    /// as `DlSource::Page`. EVERY body — allowed or denied
    /// — writes exactly one pico.log line naming the action
    /// and the decision, mirroring `on_start_action`.
    pub(super) fn on_downloads_page_body(&mut self, tab_id: u64, raw: &str) {
        let label = pico_core::core::dlcmd::action_label(raw);
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            log::error(&format!(
                "downloads action: kind={label} tab={tab_id} decision=deny reason=tab-gone"
            ));
            return;
        };
        let gate = pico_core::core::dlcmd::page_gate(
            tab.is_downloads,
            pico_core::core::dlcmd::is_downloads_url(&tab.url),
        );
        if !gate {
            log::error(&format!(
                "downloads action: kind={label} tab={tab_id} decision=deny reason=not-on-downloads-page"
            ));
            return;
        }
        let body = normalize_dl_body(raw);
        match pico_core::core::dlcmd::parse_dl_body(&body) {
            Ok(cmd) => {
                // same surface gate as the chrome
                // transport — the page may only send page verbs,
                // never chrome-only ones (set-connections,
                // set-default-connections, panel verbs, …).
                if !pico_core::core::dlcmd::spec_for(cmd.name())
                    .is_some_and(|s| s.allows(pico_core::core::dlcmd::DlSurface::Page))
                {
                    log::error(&format!(
                        "downloads action: kind={label} tab={tab_id} decision=deny reason=surface"
                    ));
                    return;
                }
                log::info(&format!(
                    "downloads action: kind={label} tab={tab_id} decision=ok cmd={}",
                    cmd.name()
                ));
                let effects = if cmd == pico_core::core::dlcmd::DlCommand::DismissNotice {
                    self.dl.notice_clicked()
                } else {
                    self.dl
                        .dispatch(cmd, pico_core::core::dlcoord::DlSource::Page)
                };
                self.exec_dl_effects(effects);
            }
            Err(deny) => {
                log::error(&format!(
                    "downloads action: kind={label} tab={tab_id} decision=deny reason={}",
                    deny.label()
                ));
            }
        }
    }

    /// A content tab's download attempt (0.34): the thin
    /// app side of a capture. The facts come from the tab
    /// as it stands at capture time; the coordinator
    /// triages, decides the tab's fate and (on acceptance)
    /// holds the capture open under a token until the
    /// cookie leg lands it. The app's remaining jobs: run
    /// the returned effects, then run the cookie leg for an
    /// ACCEPTED capture (acceptance is pre-triaged here
    /// with the core's pure `triage_download_uri` — the
    /// coordinator re-triages internally for its own
    /// decision; the double triage is pure and cheap).
    /// Only the host is ever logged — never the URL, never
    /// a cookie.
    ///
    /// 0.35, WS2: the facts carry the captured navigation's
    /// URL CHAIN (see the assembly in the body), and
    /// `from_context_menu` marks the context menu's
    /// Download Link / Download Image captures, which are
    /// NOT navigations: their chain is the file URL alone,
    /// so the page being read (their live URL) is outside
    /// it and their fate stays None, exactly as through
    /// 0.34.
    pub(super) fn on_download_starting(
        &mut self,
        tab: u64,
        uri: String,
        suggested: String,
        from_context_menu: bool,
    ) {
        use pico_core::core::dlcoord::CaptureFacts;
        // App-side accept pre-triage, for the cookie leg
        // only (see the doc above).
        let accepted = matches!(
            pico_core::core::download::triage_download_uri(&uri),
            pico_core::core::download::DownloadTriage::Accept
        );
        // Capture facts from the tab's CURRENT state. A
        // gone tab still gets a capture call (its facts are
        // the gone-tab shape); the landing revalidation
        // dominates the outcome there.
        let (facts, referer) = match self.tabs.iter().find(|t| t.id == tab) {
            Some(t) => {
                let committed = t.hist.current().map(|s| s.to_string());
                let prev = committed.as_ref().and_then(|_| {
                    let entries = t.hist.entries();
                    let idx = t.hist.index()?;
                    if idx > 0 {
                        entries.get(idx - 1).cloned()
                    } else {
                        None
                    }
                });
                // The capture's URL chain (0.35, WS2),
                // deduped, order preserved. A navigation
                // capture assembles it from the tab's
                // pending-navigation record (initial target
                // + redirect hops) plus the live URL plus
                // the captured URI — the live URL is a
                // pre-redirect hop the record may not have
                // seen (e.g. no Source event fired for it),
                // and the captured URI is the final hop the
                // record cannot have seen (the handler hands
                // it over post-redirect). A context-menu
                // capture is not a navigation: its chain is
                // the file URL alone, so the page being read
                // (its live URL) stays outside the chain and
                // the fate gate refuses, as through 0.34.
                // the live URL joins the
                // chain ONLY when a navigation is actually
                // in flight (the pending record is
                // non-empty). A NON-navigation capture — an
                // `<a download>` click on a settled page —
                // has an empty pending record, so its chain
                // is the captured URI alone, exactly like
                // the context-menu path: pushing the live
                // URL unconditionally put the page being
                // read IN the chain, which made the fate
                // matrix choose Back (leaving that page) or
                // close/convert on a first-entry page, and
                // made the referer the previous page instead
                // of the page being read (the referer branch
                // below keys off committed ∉ chain).
                let mut chain: Vec<String> = Vec::new();
                let push_unique = |chain: &mut Vec<String>, u: &str| {
                    if !chain.iter().any(|c| c == u) {
                        chain.push(u.to_string());
                    }
                };
                if from_context_menu {
                    push_unique(&mut chain, &uri);
                } else {
                    let nav_in_flight = !t.pending_chain.is_empty();
                    for hop in &t.pending_chain {
                        let hop = hop.clone();
                        push_unique(&mut chain, &hop);
                    }
                    if nav_in_flight {
                        push_unique(&mut chain, &t.url.clone());
                    }
                    push_unique(&mut chain, &uri);
                }
                let in_chain = |u: &str| chain.iter().any(|c| c == u);
                let committed_in_chain = committed.as_ref().is_some_and(|c| in_chain(c));
                let prev_is_real = prev.as_ref().is_some_and(|p| !in_chain(p));
                // Pre-capture-commit defense (0.35, WS2,
                // bounded): a committed entry that is IN
                // the chain is the captured navigation's own
                // artifact — a download renders no page, so
                // that "commit" is the WebView2Feedback-#5172
                // shape, a Finished for the file that landed
                // before this capture and polluted the
                // history (and, being a Commit, cleared the
                // tab's live `adopted`). When NO real page
                // sits behind it (the previous entry is
                // absent or itself a chain hop), the artifact
                // is presented to the matrix as NO committed
                // page, and the origin is recovered from the
                // pending record's adopted-at-start snapshot
                // — the download-only tab then closes as it
                // should instead of converting. When a real
                // previous page DOES sit behind it, the
                // committed entry is left in place on
                // purpose: the chain matrix judges a
                // chain-committed entry with a real previous
                // entry as GoBack to that page, origin
                // regardless, and presenting None here would
                // destroy exactly that row.
                let (committed_url, origin) =
                    if !from_context_menu && committed_in_chain && !prev_is_real {
                        (
                            None,
                            if t.pending_adopted {
                                pico_core::core::dlcoord::CaptureOrigin::Adopted
                            } else {
                                pico_core::core::dlcoord::CaptureOrigin::User
                            },
                        )
                    } else {
                        (
                            committed.clone(),
                            if t.adopted {
                                pico_core::core::dlcoord::CaptureOrigin::Adopted
                            } else {
                                pico_core::core::dlcoord::CaptureOrigin::User
                            },
                        )
                    };
                // The 0.33 referer rule: the page the
                // download was captured from (the committed
                // page when it differs from the download
                // URL); the manager/coordinator sanitizes
                // (userinfo-stripped http/https) downstream.
                // 0.35: an in-chain committed entry is the
                // artifact above, not a referring page — the
                // real page behind it (when there is one)
                // refers instead.
                let referer = if !from_context_menu && committed_in_chain {
                    if prev_is_real {
                        prev.clone().filter(|c| c != &uri)
                    } else {
                        None
                    }
                } else {
                    committed.clone().filter(|c| c != &uri)
                };
                (
                    CaptureFacts {
                        live_url: t.url.clone(),
                        captured_url: uri.clone(),
                        chain,
                        committed_url,
                        prev_url: prev,
                        origin,
                        only_tab: self.tabs.len() <= 1,
                        traversal_pending: t.hist.has_pending(),
                        nav_epoch: t.nav_epoch,
                    },
                    referer,
                )
            }
            None => (
                CaptureFacts {
                    live_url: uri.clone(),
                    captured_url: uri.clone(),
                    chain: vec![uri.clone()],
                    committed_url: None,
                    prev_url: None,
                    origin: pico_core::core::dlcoord::CaptureOrigin::User,
                    only_tab: self.tabs.len() <= 1,
                    traversal_pending: false,
                    nav_epoch: 0,
                },
                None,
            ),
        };
        let (token, effects) =
            self.dl
                .capture_started(tab, uri.clone(), suggested, referer.clone(), facts);
        self.exec_dl_effects(effects);
        if !accepted {
            // A rejected capture is complete: the effects
            // carried the fate and the blocked notice. No
            // cookie leg, no token to land.
            return;
        }
        // The cookie leg (0.32's plumbing, token-shaped):
        // the page's session cookies ride the task when the
        // capture crosses within the page's own site. Any
        // shortcut — no tab, no view, cross-site, COM error
        // — lands the capture immediately with no cookies:
        // a download must never hang on its session fetch.
        let page_url = {
            let t = self.tabs.iter().find(|t| t.id == tab);
            match (t, &referer) {
                (Some(_), Some(r)) => Some(r.clone()),
                (Some(t), None) => Some(t.url.clone()),
                _ => None,
            }
        };
        let has_view = self
            .tabs
            .iter()
            .find(|t| t.id == tab)
            .and_then(|t| t.view())
            .is_some();
        let (true, Some(page_url)) = (has_view, page_url) else {
            let effects = self
                .dl
                .cookies_arrived(token, Vec::new(), self.landing_facts_now(tab));
            self.exec_dl_effects(effects);
            return;
        };
        if !pico_core::core::download::cookie_capture_allowed(&page_url, &uri) {
            // P2-1, preserved: the page's
            // cookies are withheld when the download host is
            // not host-related to the page's host (neither the
            // same host nor a subdomain of it — the predicate
            // is host-relatedness only;
            // this comment, which used to claim scheme/port
            // checks the predicate never made) — a hostile page
            // must not pass its session to a third-party host by
            // pointing the browser at it, and the third party
            // must not receive the page's cookies either. The
            // jar slice itself is WebView2's, taken for the
            // download URI, and the send predicate re-checks
            // host-only/secure/path/expiry per request.
            log::info(&format!(
                "download cookies skipped (cross-site): page host {} download host {}",
                pico_core::core::download::url_host(&page_url)
                    .unwrap_or_else(|| "unknown host".to_string()),
                pico_core::core::download::url_host(&uri)
                    .unwrap_or_else(|| "unknown host".to_string())
            ));
            let effects = self
                .dl
                .cookies_arrived(token, Vec::new(), self.landing_facts_now(tab));
            self.exec_dl_effects(effects);
            return;
        }
        // The 1500 ms cookie timeout (0.32): whichever of
        // the answer and the timeout arrives first lands
        // the capture; the loser is ignored by the
        // coordinator (unknown token).
        let timeout_proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = timeout_proxy.send_event(UserEvent::DownloadCookiesTimeout { tab, token });
        });
        let fetch_result = {
            // was an `expect` on an invariant the
            // guard above establishes — under panic="abort" a
            // broken invariant would kill the browser, so this
            // now takes the same graceful path as a failed
            // fetch instead of panicking.
            let Some(view) = self
                .tabs
                .iter()
                .find(|t| t.id == tab)
                .and_then(|t| t.view())
            else {
                log::error(&format!(
                    "download cookie fetch skipped for tab {tab}: view gone (continuing without cookies)"
                ));
                let effects =
                    self.dl
                        .cookies_arrived(token, Vec::new(), self.landing_facts_now(tab));
                self.exec_dl_effects(effects);
                return;
            };
            fetch_download_cookies(view, &uri, tab, token, self.proxy.clone())
        };
        if let Err(why) = fetch_result {
            log::error(&format!(
                "download cookie fetch failed for tab {tab}: {why} (continuing without cookies)"
            ));
            let effects = self
                .dl
                .cookies_arrived(token, Vec::new(), self.landing_facts_now(tab));
            self.exec_dl_effects(effects);
        }
    }

    /// A capture's cookies arrived (0.34): land it in the
    /// coordinator with the tab's CURRENT landing facts —
    /// the coordinator revalidates the deferred fate
    /// against them (a tab that committed a real page
    /// since capture keeps it).
    pub(super) fn on_download_cookies(
        &mut self,
        tab: u64,
        token: u64,
        cookies: Vec<pico_core::core::download::CookiePair>,
    ) {
        let effects = self
            .dl
            .cookies_arrived(token, cookies, self.landing_facts_now(tab));
        self.exec_dl_effects(effects);
    }

    /// A capture's cookie fetch timed out (0.34): land it
    /// with no cookies rather than not at all.
    pub(super) fn on_download_cookies_timeout(&mut self, tab: u64, token: u64) {
        let effects = self.dl.cookies_timeout(token, self.landing_facts_now(tab));
        self.exec_dl_effects(effects);
    }
}
