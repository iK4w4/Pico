//! The unified request-filter pipeline.
//!
//! A page on 127.0.0.2 was "public" to one layer and "local" to
//! the other; the two layers read their on/off atomics at
//! different moments, so a toggle landing mid-handler could
//! produce a decision neither state described; and Lite-era
//! pages got no document layer at all when the Shield was off.
//!
//! * [`classify_origin`] is the ONE origin classifier — page
//!   and request, Shield and Lite all read it. Loopback means
//!   the full 127.0.0.0/8 block, `localhost`, `*.localhost` and
//!   `::1` (the definition Lite and Teleport already used; the
//!   Shield's host test is widened to match, see
//!   `shield::is_local_host`).
//! * [`decide`] takes the two on/off flags as *values* — the
//!   handler snapshots both atomics once per request, so the
//!   decision always describes one real instant of the toggles
//!   (the toggle-race pin).
//! * The verdict is a single enum: a request is allowed, or it
//!   is blocked by exactly one layer, which is the layer that
//!   counts it. Double-counting is impossible by construction.
//!
//! The Shield's ABP rule semantics are untouched: the pipeline
//! calls the same engine entry point the runtime called.
//! What changed is composition, classification and counting —
//! the layering — per the D6 order.
//!
//! Images and fonts stay Lite-blocked everywhere, so thumbnails
//! and posters still die; the document play gate remains the
//! guarantee that nothing unchosen can actually play.

use crate::core::shield::{host_of, is_local_host, ResourceType, ShieldEngine};

/// Where a URL lives, for filtering purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginClass {
    /// Loopback: this machine. Never filtered, either layer,
    /// in either direction (the local-sacred law).
    Local,
    /// Pico-internal (`pico:` scheme): the shell's own pages.
    Internal,
    /// The public web.
    Public,
}

/// The one origin classifier. A URL with no extractable host
/// (data:, blob:, a malformed string) is `Local` — not because
/// it is local, but because there is no network origin to
/// filter and both layers fail open on the unclassifiable.
pub fn classify_origin(url: &str) -> OriginClass {
    if url.starts_with("pico:") {
        return OriginClass::Internal;
    }
    match host_of(url) {
        Some(host) => {
            if is_local_host(&host) {
                OriginClass::Local
            } else {
                OriginClass::Public
            }
        }
        None => OriginClass::Local,
    }
}

/// The toggle states, snapshotted once per request by the
/// handler (a decision must describe one real
/// instant of the flags, never a blend of two reads). The
/// `*_site_off` flags are the page origin's per-site
/// exemptions: an exempt site gets no Shield block or
/// rewrite (`shield_site_off`) and no Lite block
/// (`lite_site_off`), whatever the global toggles say; the
/// two layers exempt independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterState {
    pub shield_on: bool,
    pub lite_on: bool,
    pub shield_site_off: bool,
    pub lite_site_off: bool,
}

/// The facts of one resource request, prepared by the handler:
/// the request URL, the page's live URL (the D7 single source
/// of truth via the runtime's page state), the resource type
/// *after* the main-frame reclassification (Document →
/// Subdocument for iframes), and the HTTP method for `$method=`
/// rules.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestFacts {
    pub url: String,
    pub page_url: String,
    pub rtype: ResourceType,
    pub method: Option<String>,
    /// The page is watch-shaped (committed or live pending
    /// main-frame URL — see
    /// `core::lite::effective_page_watch_shaped`). Opening a
    /// watch-shaped page IS the watch intent, so this grants
    /// the provisional Media/stream exemption on its own,
    /// before any designation report can land; the document
    /// gate still guarantees exactly one element plays.
    pub page_watch_shaped: bool,
    pub tab_chosen: bool,
}

/// One request, one verdict. The Block variants carry the
/// resource type so the handler can build the neutered response
/// and the log line; attribution travels with the verdict, so
/// exactly one counter can move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    ShieldBlock(ResourceType),
    LiteBlock(ResourceType),
    /// The Shield's `$removeparam` pass rewrote the request
    /// URL: the handler applies the carried URL
    /// through the request object's `SetUri` and lets the
    /// request proceed. Not a block — no counter moves.
    Rewrite(String),
}

/// Decide one request.
pub fn decide(facts: &RequestFacts, state: FilterState, engine: Option<&ShieldEngine>) -> Verdict {
    if classify_origin(&facts.page_url) != OriginClass::Public
        || classify_origin(&facts.url) != OriginClass::Public
    {
        return Verdict::Allow;
    }
    let shield_active = state.shield_on && !state.shield_site_off;
    let lite_active = state.lite_on && !state.lite_site_off;
    // Every method is the Shield's to judge: POST beacons and
    // form posts to tracker endpoints are consulted like any
    // other request, and `$method=` semantics in the engine
    // decide which rules apply to which method. The
    // main-frame document law is unchanged and lives in the
    // engine's type classification: a form-post navigation is
    // a Document, and only an anchored `$document` rule can
    // block a Document — generic rules never block it,
    // whatever the method.
    if shield_active {
        if let Some(engine) = engine {
            if engine
                .decide_with_method(
                    &facts.url,
                    &facts.page_url,
                    facts.rtype,
                    facts.method.as_deref(),
                )
                .is_block()
            {
                return Verdict::ShieldBlock(facts.rtype);
            }
        }
    }
    if lite_active {
        // The chosen video's exemption, provisional form:
        // a designated chosen video OR a watch-shaped page
        // means Media-class bytes and stream shapes are
        // presumed to be the video the user came to watch.
        // Opening a watch-shaped page IS the intent signal —
        // the old law ("watch shape alone grants nothing")
        // made the exemption wait on an asynchronous
        // designation report, and MSE players fetch their
        // init segments before/independent of play() and
        // immediately after it, so the first segments met a
        // synthesized empty 200 the player could treat as
        // terminal (the refresh-until-it-plays bug). The
        // document gate remains the guarantee that exactly
        // one element actually plays; this exemption only
        // stops poisoning its bytes. Images and fonts get no
        // exemption either way: thumbnails and posters stay
        // dead even on a watch page (and a poster is not
        // needed to play). Default-deny stands on every
        // non-watch page without a designation.
        let chosen_context = facts.tab_chosen || facts.page_watch_shaped;
        if crate::core::lite::is_lite_class(facts.rtype)
            && !(facts.rtype == ResourceType::Media && chosen_context)
        {
            return Verdict::LiteBlock(facts.rtype);
        }
        // A Media request in a chosen context is allowed by
        // Lite, but it is not decided yet: it falls through to
        // the step-4 `$removeparam` pass below, exactly like a
        // stream shape in a chosen context, so tracking
        // parameters on the chosen video's own media URLs are
        // still stripped. Default-deny stands everywhere else
        // — home/channel/search pages without a designation
        // (their stream fetches are previews until a tap
        // designates one). The matcher is deliberately narrow
        // (core::lite::is_media_stream_url): API JSON —
        // including the innertube player responses the Shield
        // prunes — is not a stream shape and never matches.
        if !chosen_context
            && matches!(facts.rtype, ResourceType::Xhr | ResourceType::Other)
            && crate::core::lite::is_media_stream_url(&facts.url)
        {
            return Verdict::LiteBlock(facts.rtype);
        }
    }
    // The `$removeparam` pass runs last: only
    // a request both layers allowed can be rewritten, for
    // every method like the Shield block step (`$method=`
    // scoping inside the engine still applies). A rewrite
    // never rescues a blocked request and never blocks an
    // allowed one.
    if shield_active {
        if let Some(engine) = engine {
            if let Some(new_url) = engine.rewritten_url(
                &facts.url,
                &facts.page_url,
                facts.rtype,
                facts.method.as_deref(),
            ) {
                return Verdict::Rewrite(new_url);
            }
        }
    }
    Verdict::Allow
}

// ---------------------------------------------------------------------------
// The ghost-box collapse layer
// ---------------------------------------------------------------------------

/// Document-layer companion to the network pipeline: when a
/// filter blocks an image, the network answer is a 1×1 GIF or an
/// empty body — the *element* keeps whatever box the page's CSS
/// gave it, and an image that fails outright keeps a
/// broken-image placeholder. On long-tail sites without
/// host-specific cosmetics (the user's soft98.ir screenshot:
/// ad sidebars of broken-image boxes in fully visible
/// containers) nothing ever collapses those boxes. This runtime
/// does: it listens for image load failures in the capture
/// phase (resource errors do not bubble) and sweeps for
/// already-broken images at DOMContentLoaded/load, collapsing
/// the `<img>` (or its `<picture>` parent) with an inline
/// `display:none !important`.
///
/// Narrowed WHAT it collapses. Now: `<source>` errors never
/// collapse (candidate fallthrough is the element's job; the
/// `<img>` errors only when every candidate is dead), and an
/// `<img>` error schedules a deferred revalidation — the
/// collapse lands only if the element is still broken, with the
/// same src, a moment later. Pico's own blocked images never
/// error at all (they are answered with a 1×1 GIF); the layer's
/// real targets are images that fail outright — dead ad slots
/// and filter-killed embeds — which stay broken through the
/// revalidation window and still collapse.
///
/// It rides inside the Shield's document script (third segment)
/// and is also injected standalone on Lite-only pages, where no
/// Shield script exists. Its own guard flag makes the two
/// paths mutually exclusive.
pub const COLLAPSE_RUNTIME: &str = r#"(function () {
  try {
    if (window.__picoCollapse) return;
    window.__picoCollapse = 1;
    if (location.protocol !== "http:" && location.protocol !== "https:") return;
    var host = (location.hostname || "").toLowerCase().replace(/\.+$/, "");
    if (!host || host === "localhost" || host === "localhost." || host === "::1" || host === "[::1]" || host === "0.0.0.0" ||
        host.endsWith(".localhost") || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)) return;
    function off() { return window.__picoCollapseOff === 1; }
    function collapse(el) {
      try {
        var t = el;
        if (el.closest && el.parentNode && el.parentNode.tagName === "PICTURE") {
          t = el.closest("picture") || el;
        }
        if (t.getAttribute && t.getAttribute("data-pico-collapsed")) return;
        if (t.setAttribute) t.setAttribute("data-pico-collapsed", "1");
        if (t.style) t.style.setProperty("display", "none", "important");
      } catch (e) { /* a hostile element must not break the layer */ }
    }
    window.addEventListener("error", function (ev) {
      if (off()) return;
      var t = ev && ev.target;
      if (!t || t.tagName !== "IMG") return;
      var srcAtError = "";
      try { srcAtError = t.getAttribute("src") || ""; } catch (e) {}
      // Deferred revalidation: collapse only if the element is
      // still there, still on the same src, and still broken —
      // a fallback swap or a late success rescues it.
      setTimeout(function () {
        try {
          if (off()) return;
          if (!t.isConnected) return;
          if ((t.getAttribute("src") || "") !== srcAtError) return;
          if (t.complete && t.naturalWidth === 0) collapse(t);
        } catch (e) { /* element gone or hostile: nothing to do */ }
      }, 350);
    }, true);
    function sweep() {
      if (off()) return;
      var imgs = document.getElementsByTagName("img");
      for (var i = 0; i < imgs.length; i++) {
        var im = imgs[i];
        try {
          if (im.complete && im.naturalWidth === 0 && im.getAttribute("src")) collapse(im);
        } catch (e) { /* keep sweeping */ }
      }
    }
    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", sweep);
    } else {
      sweep();
    }
    window.addEventListener("load", sweep);
  } catch (e) { /* never break the page */ }
})();
"#;

pub const LITE_GATE_RUNTIME: &str = r#"(function () {
  try {
    if (location.protocol !== "http:" && location.protocol !== "https:") return;
    var host = (location.hostname || "").toLowerCase().replace(/\.+$/, "");
    if (!host || host === "localhost" || host === "localhost." || host === "::1" || host === "[::1]" || host === "0.0.0.0" ||
        host.endsWith(".localhost") || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)) return;
    if (window.__picoLiteGate && window.__picoLiteGate.installed) {
      // Re-arm. Two callers share this entry: the load-finish
      // re-push (same document, designation PRESERVED — the
      // old reset here could pause the main video and drop
      // its host flag mid-load) and a Lite toggle back on
      // (full reset, the toggle law). The toggle path sets
      // __picoLiteGateReset before evaluating; anything else
      // is a re-push and preserves.
      var doReset = window.__picoLiteGateReset === 1;
      window.__picoLiteGateReset = 0;
      window.__picoLiteGateOff = 0;
      try {
        if (typeof window.__picoLiteGate.rearm === "function") {
          window.__picoLiteGate.rearm(doReset);
        } else {
          window.__picoLiteGate.reset();
          window.__picoLiteGate.sweep();
        }
      } catch (e) {}
      return;
    }
    window.__picoLiteGateReset = 0;
    var proto = window.HTMLMediaElement && window.HTMLMediaElement.prototype;
    if (!proto || typeof proto.play !== "function") return;
    var original = proto.play;
    var marks = new WeakMap();
    var INTENT_WINDOW_MS = 2000;
    var ROUTE_INTENT_TTL_MS = 30000;
    var RE_REPORT_MS = 5000;
    var WATCH_SEGMENTS = { watch: 1, video: 1, view: 1, play: 1, episode: 1, clip: 1 };
    var chosen = null;
    var reported = false;
    var lastReportAt = 0;
    var lastGestureAt = 0;
    var routeIntentUntil = 0;
    var routeHref = "";
    var freshWatch = false;
    var observer = null;
    var observerTimer = 0;
    var earlyQueued = false;
    function watchShaped() {
      try {
        var parts = (location.pathname || "").split("/");
        for (var i = 0; i < parts.length; i++) {
          if (WATCH_SEGMENTS[parts[i].toLowerCase()]) return true;
        }
      } catch (e) {}
      return false;
    }
    function resetChoice() {
      chosen = null;
      reported = false;
      lastReportAt = 0;
      routeIntentUntil = 0;
      freshWatch = watchShaped();
    }
    function watchIdentityOf(href) {
      try {
        var u = new URL(href);
        var parts = (u.pathname || "").split("/");
        var shaped = false;
        for (var i = 0; i < parts.length; i++) {
          if (WATCH_SEGMENTS[parts[i].toLowerCase()]) { shaped = true; break; }
        }
        if (!shaped) return null;
        var query = (u.search || "").replace(/^\?/, "");
        var id = query;
        var pairs = query.split("&");
        for (var j = 0; j < pairs.length; j++) {
          var eq = pairs[j].indexOf("=");
          if (eq >= 0 && pairs[j].slice(0, eq) === "v") { id = pairs[j].slice(eq + 1); break; }
        }
        return (u.pathname || "") + "|" + id;
      } catch (e) { return null; }
    }
    function onRoute(ev) {
      try {
        var h = location.href;
        if (h === routeHref) return;
        var prevHref = routeHref;
        routeHref = h;
        var prevId = watchIdentityOf(prevHref);
        var newId = watchIdentityOf(h);
        if (prevId !== null && newId !== null && prevId === newId) return;
        var followedGesture = lastGestureAt > 0 && (Date.now() - lastGestureAt) <= INTENT_WINDOW_MS;
        var viaPopstate = !!(ev && ev.type === "popstate");
        // Watch-to-watch continuation (autoplay-next, the
        // next-episode hop): the user is already watching,
        // so the route itself is the intent — no fresh
        // gesture exists to read, and without this the next
        // video could never designate.
        var continuation = prevId !== null && newId !== null;
        // Tell the host mirror before clearing: a stale
        // chosen flag would exempt the new route's media.
        // Sent before any early re-designation below, so
        // the host never sees chosen-then-unchosen for the
        // new route.
        if (chosen || reported) {
          try {
            if (window.ipc && typeof window.ipc.postMessage === "function") {
              window.ipc.postMessage(JSON.stringify({ kind: "lite_unchosen" }));
            }
          } catch (e) {}
        }
        chosen = null;
        reported = false;
        lastReportAt = 0;
        freshWatch = false;
        routeIntentUntil = (followedGesture || continuation) ? Date.now() + ROUTE_INTENT_TTL_MS : (viaPopstate ? Date.now() + 2000 : 0);
        if (routeIntentUntil) {
          startObserver();
          earlyDesignate();
        } else {
          stopObserver();
        }
      } catch (e) {}
    }
    function wrapHistory(name) {
      try {
        var orig = history[name];
        if (typeof orig !== "function" || orig.__picoLiteWrapped) return;
        var wrapped = function () {
          var r = orig.apply(this, arguments);
          onRoute();
          return r;
        };
        wrapped.__picoLiteWrapped = true;
        wrapped.__picoLiteOriginal = orig;
        history[name] = wrapped;
      } catch (e) {}
    }
    function markTree(target, now) {
      try {
        var node = target, hops = 0;
        while (node && hops < 8) {
          if (node instanceof window.HTMLMediaElement) marks.set(node, now);
          if (node.querySelectorAll) {
            var found = node.querySelectorAll("video, audio");
            if (found.length === 1) {
              marks.set(found[0], now);
            } else if (found.length > 1) {
              for (var i = 0; i < found.length; i++) {
                var m = found[i];
                try {
                  if (m === target || (target && m.contains && m.contains(target))) marks.set(m, now);
                } catch (e) {}
              }
            }
          }
          node = node.parentElement || node.parentNode;
          hops++;
        }
      } catch (e) {}
    }
    function onGesture(ev) {
      try {
        var now = Date.now();
        if (ev && (ev.type === "pointerdown" || ev.type === "keydown")) lastGestureAt = now;
        markTree(ev && ev.target, now);
        // Keyboard intent lands on the focused element, which
        // is not always the event target chain in every
        // engine — but a keypress with the body focused (a
        // scroll space, say) must not bless a whole player.
        try {
          var ae = document.activeElement;
          if (ev && ev.type === "keydown" && ae && ae !== document.body) markTree(ae, now);
        } catch (e) {}
      } catch (e) {}
    }
    function marked(el) {
      try {
        var t = marks.get(el);
        return !!(t && (Date.now() - t) < INTENT_WINDOW_MS);
      } catch (e) { return false; }
    }
    function renderedWidth(el) {
      try {
        if (el.getBoundingClientRect) {
          var w = el.getBoundingClientRect().width;
          if (typeof w === "number" && w > 0) return w;
        }
        if (el.clientWidth) return el.clientWidth;
      } catch (e) {}
      return 0;
    }
    function isLarge(el) {
      var w = renderedWidth(el);
      if (w >= 320) return true;
      try {
        var vw = window.innerWidth || 0;
        if (vw > 0 && w >= vw * 0.4) return true;
      } catch (e) {}
      return false;
    }
    function isFirstVideo(el) {
      try { return el.tagName === "VIDEO" && document.querySelector("video") === el; } catch (e) { return false; }
    }
    function hasLargeVideo() {
      try {
        var vs = document.querySelectorAll("video");
        for (var i = 0; i < vs.length; i++) {
          if (isLarge(vs[i])) return true;
        }
      } catch (e) {}
      return false;
    }
    function canChoose(el) {
      // (i) A direct tap on the element or its controls
      // container chooses it, on any page, at any size.
      if (marked(el)) return true;
      try { if (!el || el.tagName !== "VIDEO") return false; } catch (e) { return false; }
      // (ii) A route change that followed a tap anywhere —
      // or a watch-to-watch continuation: the next LARGE
      // video to ask becomes chosen.
      if (routeIntentUntil && Date.now() <= routeIntentUntil && isLarge(el)) return true;
      // (iii) A fresh watch-shaped load: the first LARGE
      // video to ask becomes chosen with no gesture at all;
      // if it has no layout size yet, the first video in DOM
      // order stands in for it — but only while NO large
      // video exists, so a hidden/preview element can never
      // steal the designation from the real player.
      if (freshWatch && (isLarge(el) || (renderedWidth(el) === 0 && isFirstVideo(el) && !hasLargeVideo()))) return true;
      return false;
    }
    function reportChosen() {
      reported = true;
      lastReportAt = Date.now();
      try {
        if (window.ipc && typeof window.ipc.postMessage === "function") {
          window.ipc.postMessage(JSON.stringify({ kind: "lite_chosen" }));
        }
      } catch (e) {}
    }
    function designate(el, alwaysReport) {
      var prev = chosen;
      chosen = el;
      freshWatch = false;
      routeIntentUntil = 0;
      stopObserver();
      // A transfer pauses the element it replaces: exactly
      // one element plays, even when the designation moves.
      if (prev && prev !== el) {
        try { if (!prev.paused) prev.pause(); } catch (e) {}
      }
      if (!reported || alwaysReport) reportChosen();
    }
    function intentActive() {
      return freshWatch || (routeIntentUntil && Date.now() <= routeIntentUntil);
    }
    // Early designation: MSE players fetch init segments
    // before/independent of play(), so waiting for play()
    // to designate is the race that poisoned first loads.
    // While watch/route intent is active and nothing is
    // chosen, watch the DOM and designate the qualifying
    // video the moment it appears — before its segments.
    function earlyDesignate() {
      try {
        if (window.__picoLiteGateOff === 1) return;
        if (chosenStale()) releaseStaleChosen();
        if (chosen || !intentActive()) return;
        var vs = document.querySelectorAll("video");
        var i;
        for (i = 0; i < vs.length; i++) {
          if (isLarge(vs[i])) { designate(vs[i]); return; }
        }
        // No large video yet: the zero-width first-in-DOM
        // stand-in, under the same steal guard as canChoose.
        if (freshWatch && vs.length > 0 && renderedWidth(vs[0]) === 0) {
          designate(vs[0]);
        }
      } catch (e) {}
    }
    function queueEarly() {
      if (earlyQueued) return;
      earlyQueued = true;
      try {
        setTimeout(function () {
          earlyQueued = false;
          earlyDesignate();
        }, 0);
      } catch (e) { earlyQueued = false; }
    }
    function startObserver() {
      try {
        if (observer || typeof window.MutationObserver !== "function") return;
        if (!intentActive() || chosen) return;
        observer = new window.MutationObserver(function () {
          try {
            if (window.__picoLiteGateOff === 1) return;
            if (chosen || !intentActive()) { stopObserver(); return; }
            queueEarly();
          } catch (e) {}
        });
        var root = document.documentElement || document;
        observer.observe(root, { childList: true, subtree: true, attributes: true, attributeFilter: ["class", "style"] });
        // Bounded watch: a player that has not appeared in
        // 30s designates through play() as before; the
        // observer never lives for the whole page.
        observerTimer = setTimeout(stopObserver, ROUTE_INTENT_TTL_MS);
      } catch (e) { observer = null; }
    }
    function stopObserver() {
      try { if (observer) observer.disconnect(); } catch (e) {}
      observer = null;
      try { if (observerTimer) clearTimeout(observerTimer); } catch (e) {}
      observerTimer = 0;
    }
    function refusal() {
      try {
        return Promise.reject(new DOMException("play() refused by Pico Lite: not the chosen video", "NotAllowedError"));
      } catch (e) {
        var err = new Error("play() refused by Pico Lite: not the chosen video");
        err.name = "NotAllowedError";
        return Promise.reject(err);
      }
    }
    function releaseStaleChosen() {
      chosen = null;
      reported = false;
      lastReportAt = 0;
      try {
        if (window.ipc && typeof window.ipc.postMessage === "function") {
          window.ipc.postMessage(JSON.stringify({ kind: "lite_unchosen" }));
        }
      } catch (e) {}
    }
    function chosenStale() {
      return !!(chosen && !chosen.isConnected);
    }
    // The designation report is one-shot IPC; if it was
    // lost or the host cleared its mirror, the chosen
    // element's own play() re-reports it, throttled.
    function healReport() {
      try {
        if (!reported || (Date.now() - lastReportAt) >= RE_REPORT_MS) reportChosen();
      } catch (e) {}
    }
    function gatedPlay() {
      try {
        if (window.__picoLiteGateOff === 1) return original.apply(this, arguments);
        if (chosenStale()) releaseStaleChosen();
        if (this === chosen) { healReport(); return original.apply(this, arguments); }
        if (!chosen && canChoose(this)) {
          designate(this);
          return original.apply(this, arguments);
        }
        // Gesture transfer: a direct tap on a different
        // element is the user's intent and overrides any
        // earlier designation (including a stolen one).
        if (chosen && marked(this)) {
          designate(this, true);
          return original.apply(this, arguments);
        }
        try { this.pause(); } catch (e) {}
        return refusal();
      } catch (e) {
        return original.apply(this, arguments);
      }
    }
    function onPlayEvent(ev) {
      try {
        if (window.__picoLiteGateOff === 1) return;
        var el = ev && ev.target;
        if (!el || !(el instanceof window.HTMLMediaElement)) return;
        if (chosenStale()) releaseStaleChosen();
        if (el === chosen) { healReport(); return; }
        if (!chosen && canChoose(el)) { designate(el); return; }
        if (chosen && marked(el)) { designate(el, true); return; }
        try { el.pause(); } catch (e) {}
      } catch (e) {}
    }
    function sweep() {
      try {
        var ms = document.querySelectorAll("video, audio");
        for (var i = 0; i < ms.length; i++) {
          var el = ms[i];
          try {
            if (chosenStale()) releaseStaleChosen();
            if (el.paused || el === chosen) continue;
            if (!chosen && canChoose(el)) { designate(el); continue; }
            el.pause();
          } catch (e) {}
        }
      } catch (e) {}
    }
    function rearm(doReset) {
      try {
        if (doReset) {
          // Lite toggled back on: full reset both sides
          // (the host cleared its flags at the toggle).
          try { routeHref = location.href; } catch (e) {}
          resetChoice();
        } else if (chosenStale()) {
          // Load-finish re-push, chosen element gone: release
          // it and let a watch-shaped page re-designate.
          releaseStaleChosen();
          freshWatch = watchShaped();
        } else if (chosen) {
          // Load-finish re-push, chosen element alive:
          // preserve it and re-report, healing any host-side
          // desync. The sweep below touches only unchosen.
          reportChosen();
        }
        startObserver();
        earlyDesignate();
        sweep();
      } catch (e) {}
    }
    function restore() {
      stopObserver();
      try { proto.play = original; } catch (e) {}
      try {
        if (history.pushState && history.pushState.__picoLiteWrapped) history.pushState = history.pushState.__picoLiteOriginal;
        if (history.replaceState && history.replaceState.__picoLiteWrapped) history.replaceState = history.replaceState.__picoLiteOriginal;
      } catch (e) {}
      try {
        document.removeEventListener("pointerdown", onGesture, true);
        document.removeEventListener("click", onGesture, true);
        document.removeEventListener("keydown", onGesture, true);
        document.removeEventListener("play", onPlayEvent, true);
        window.removeEventListener("popstate", onRoute);
        window.removeEventListener("hashchange", onRoute);
      } catch (e) {}
      try { delete window.__picoLiteGate; } catch (e) { window.__picoLiteGate = undefined; }
    }
    try { routeHref = location.href; } catch (e) {}
    freshWatch = watchShaped();
    wrapHistory("pushState");
    wrapHistory("replaceState");
    proto.play = gatedPlay;
    document.addEventListener("pointerdown", onGesture, true);
    document.addEventListener("click", onGesture, true);
    document.addEventListener("keydown", onGesture, true);
    document.addEventListener("play", onPlayEvent, true);
    window.addEventListener("popstate", onRoute);
    window.addEventListener("hashchange", onRoute);
    window.__picoLiteGateOff = 0;
    window.__picoLiteGate = { installed: true, sweep: sweep, restore: restore, rearm: rearm, reset: function () {
      try { routeHref = location.href; } catch (e) {}
      resetChoice();
      startObserver();
      earlyDesignate();
    } };
    startObserver();
    earlyDesignate();
    sweep();
  } catch (e) { /* never break the page */ }
})();
"#;

/// Each runtime carries its own guard flag, so a page that
/// already has either piece simply re-arms it.
pub fn lite_document_script() -> String {
    let mut s = String::with_capacity(COLLAPSE_RUNTIME.len() + LITE_GATE_RUNTIME.len() + 1);
    s.push_str(COLLAPSE_RUNTIME);
    s.push('\n');
    s.push_str(LITE_GATE_RUNTIME);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::shield::ResourceType::*;

    fn facts(url: &str, page: &str, rtype: ResourceType) -> RequestFacts {
        RequestFacts {
            url: url.to_string(),
            page_url: page.to_string(),
            rtype,
            method: Some("GET".to_string()),
            page_watch_shaped: crate::core::lite::is_watch_shaped_url(page),
            tab_chosen: false,
        }
    }

    fn engine() -> ShieldEngine {
        // A tiny hand-fed list is enough to exercise the
        // composition: one anchored ad rule + one generic rule.
        ShieldEngine::compile(&["||ads.example.com^", "/banner-ad.", "---not-a-rule---"])
    }

    const ON_ON: FilterState = FilterState {
        shield_on: true,
        lite_on: true,
        shield_site_off: false,
        lite_site_off: false,
    };

    #[test]
    fn classifier_agrees_with_itself_everywhere() {
        assert_eq!(
            classify_origin("http://127.0.0.2:8080/x"),
            OriginClass::Local
        );
        assert_eq!(classify_origin("http://127.0.0.1/x"), OriginClass::Local);
        assert_eq!(classify_origin("http://dev.localhost/"), OriginClass::Local);
        assert_eq!(classify_origin("http://[::1]:3000/"), OriginClass::Local);
        assert_eq!(classify_origin("pico://start"), OriginClass::Internal);
        assert_eq!(classify_origin("https://soft98.ir/"), OriginClass::Public);
        assert_eq!(
            classify_origin("data:image/png;base64,x"),
            OriginClass::Local
        );
    }

    #[test]
    fn matrix_shield_hit_wins_over_lite() {
        let e = engine();
        // An image the Shield blocks is the Shield's, even with
        // Lite also on (both layers want it; attribution is the
        // Shield's and Lite never counts it).
        let f = facts(
            "https://ads.example.com/banner.png",
            "https://news.example/",
            Image,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Image));
        // Shield off → the same image becomes Lite's.
        let f2 = facts(
            "https://ads.example.com/banner.png",
            "https://news.example/",
            Image,
        );
        assert_eq!(
            decide(
                &f2,
                FilterState {
                    shield_on: false,
                    lite_on: true,
                    shield_site_off: false,
                    lite_site_off: false
                },
                Some(&e)
            ),
            Verdict::LiteBlock(Image)
        );
    }

    #[test]
    fn matrix_classes_and_toggles() {
        let e = engine();
        let page = "https://news.example/";
        // Lite classes blocked only by Lite; non-Lite classes
        // pass both layers when no rule hits.
        for rt in [Image, Font, Media] {
            let f = facts("https://cdn.example/file", page, rt);
            assert_eq!(
                decide(&f, ON_ON, Some(&e)),
                Verdict::LiteBlock(rt),
                "{rt:?}"
            );
        }
        for rt in [Script, Stylesheet, Xhr, Document, Other] {
            let f = facts("https://cdn.example/file", page, rt);
            assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow, "{rt:?}");
        }
        // Both off: even a rule-hit image is allowed (the
        // engine is never consulted with shield_on=false, and
        // the toggle snapshot is what decides).
        let f = facts("https://ads.example.com/banner.png", page, Image);
        assert_eq!(
            decide(
                &f,
                FilterState {
                    shield_on: false,
                    lite_on: false,
                    shield_site_off: false,
                    lite_site_off: false
                },
                Some(&e)
            ),
            Verdict::Allow
        );
        // A generic-rule script hit is the Shield's with Lite on.
        let f = facts("https://cdn.example/banner-ad.js", page, Script);
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Script));
        // No engine yet (still compiling): fail open for the
        // Shield; Lite still works (it needs no engine).
        let f = facts("https://cdn.example/pic.png", page, Image);
        assert_eq!(decide(&f, ON_ON, None), Verdict::LiteBlock(Image));
        let f = facts("https://ads.example.com/banner.png", page, Image);
        assert_eq!(decide(&f, ON_ON, None), Verdict::LiteBlock(Image));
    }

    #[test]
    fn matrix_local_is_sacred_both_directions() {
        let e = engine();
        // A 127.0.0.2 page (the classifier disagreement):
        // both layers now agree it is local.
        let f = facts(
            "https://ads.example.com/banner.png",
            "http://127.0.0.2:8080/app",
            Image,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        // A local REQUEST on a public page is likewise sacred.
        let f = facts(
            "http://localhost:9000/banner-ad.js",
            "https://news.example/",
            Script,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        // Internal page: nothing is filtered.
        let f = facts("https://ads.example.com/x.png", "pico://start", Image);
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
    }

    #[test]
    fn collapse_runtime_carries_its_laws() {
        // The JS is data here; pin the load-bearing spellings so
        // an edit cannot quietly drop a law.
        assert!(COLLAPSE_RUNTIME.contains("window.__picoCollapseOff"));
        assert!(COLLAPSE_RUNTIME.contains("/^127\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}$/"));
        assert!(COLLAPSE_RUNTIME.contains("endsWith(\".localhost\")"));
        assert!(COLLAPSE_RUNTIME.contains("data-pico-collapsed"));
        assert!(COLLAPSE_RUNTIME.contains("naturalWidth === 0"));
        assert!(
            COLLAPSE_RUNTIME.contains("}, true);"),
            "capture-phase listener"
        );
        assert!(COLLAPSE_RUNTIME.contains("t.tagName !== \"IMG\""));
        assert!(COLLAPSE_RUNTIME.contains("setTimeout"));
        assert!(COLLAPSE_RUNTIME.contains("srcAtError"));
    }

    #[test]
    fn lite_gate_runtime_carries_its_laws() {
        // The chosen-video gate's document half: pin the
        // spellings that carry its laws (gesture marking on
        // real intent events only, the designation report, the
        // route watcher, the watch corpus, the size test, the
        // NotAllowedError refusal shape, the disarm flag, the
        // exact-restore handle, the double-wrap guard).
        assert!(LITE_GATE_RUNTIME.contains("window.__picoLiteGate"));
        assert!(LITE_GATE_RUNTIME.contains("window.__picoLiteGateOff"));
        assert!(LITE_GATE_RUNTIME.contains("\"pointerdown\""));
        assert!(LITE_GATE_RUNTIME.contains("\"click\""));
        assert!(LITE_GATE_RUNTIME.contains("\"keydown\""));
        assert!(
            !LITE_GATE_RUNTIME.contains("mouseenter"),
            "hover must never mark intent"
        );
        assert!(
            !LITE_GATE_RUNTIME.contains("mouseover"),
            "hover must never mark intent"
        );
        assert!(
            !LITE_GATE_RUNTIME.contains("userActivation"),
            "no document-wide activation pass under the chosen model"
        );
        assert!(LITE_GATE_RUNTIME.contains("NotAllowedError"));
        assert!(LITE_GATE_RUNTIME.contains("restore"));
        assert!(LITE_GATE_RUNTIME.contains("reset"));
        assert!(LITE_GATE_RUNTIME.contains("/^127\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}$/"));
        // The chosen model, spelled: the report, the route
        // hooks, the corpus, the LARGE test.
        assert!(LITE_GATE_RUNTIME.contains("lite_chosen"));
        // A detached chosen element is re-validated and
        // released, page-side and host-side.
        assert!(LITE_GATE_RUNTIME.contains("isConnected"));
        assert!(LITE_GATE_RUNTIME.contains("lite_unchosen"));
        assert!(LITE_GATE_RUNTIME.contains("releaseStaleChosen"));
        // Gesture-based route intent
        // (pointer + keyboard), the popstate intent window,
        // and the JS watch-identity port that lets same-video
        // churn keep its designation.
        assert!(LITE_GATE_RUNTIME.contains("lastGestureAt"));
        assert!(LITE_GATE_RUNTIME.contains("watchIdentityOf"));
        assert!(LITE_GATE_RUNTIME.contains("prevId === newId"));
        assert!(LITE_GATE_RUNTIME.contains("viaPopstate"));
        // Multi-media containers mark
        // only the media containing the event target.
        assert!(LITE_GATE_RUNTIME.contains("m.contains(target)"));
        assert!(LITE_GATE_RUNTIME.contains("found.length === 1"));
        // Trailing-dot host normalization at acquisition,
        // in both filterpipe runtimes.
        assert!(LITE_GATE_RUNTIME.contains("replace(/\\.+$/, \"\")"));
        assert!(COLLAPSE_RUNTIME.contains("replace(/\\.+$/, \"\")"));
        assert!(LITE_GATE_RUNTIME.contains("pushState"));
        assert!(LITE_GATE_RUNTIME.contains("replaceState"));
        assert!(LITE_GATE_RUNTIME.contains("popstate"));
        assert!(LITE_GATE_RUNTIME.contains("getBoundingClientRect"));
        for seg in crate::core::lite::WATCH_PATH_SEGMENTS {
            assert!(
                LITE_GATE_RUNTIME.contains(&format!("{seg}: 1")),
                "JS watch corpus must spell {seg}"
            );
        }
        // The gate wraps play() and the two history methods —
        // fetch/XHR belong to the Shield scriptlet runtime
        // (orthogonal surfaces).
        assert!(LITE_GATE_RUNTIME.contains("proto.play = gatedPlay"));
        assert!(!LITE_GATE_RUNTIME.contains("window.fetch"));
        assert!(!LITE_GATE_RUNTIME.contains("XMLHttpRequest"));
        // Early designation: a bounded MutationObserver
        // designates the qualifying video when it appears,
        // before play()/segments, and disconnects once
        // designated.
        assert!(LITE_GATE_RUNTIME.contains("MutationObserver"));
        assert!(LITE_GATE_RUNTIME.contains("earlyDesignate"));
        assert!(LITE_GATE_RUNTIME.contains("observer.disconnect()"));
        assert!(LITE_GATE_RUNTIME.contains("startObserver"));
        assert!(LITE_GATE_RUNTIME.contains("stopObserver"));
        // Steal guard: the zero-width first-DOM fallback only
        // fires while no large video exists.
        assert!(LITE_GATE_RUNTIME.contains("hasLargeVideo"));
        assert!(LITE_GATE_RUNTIME.contains("!hasLargeVideo()"));
        // Gesture transfer: a marked play() on another
        // element takes the designation (and re-reports).
        assert!(LITE_GATE_RUNTIME.contains("designate(this, true)"));
        assert!(LITE_GATE_RUNTIME.contains("designate(el, true)"));
        // Watch-to-watch continuation intent (autoplay-next).
        assert!(LITE_GATE_RUNTIME.contains("continuation"));
        assert!(LITE_GATE_RUNTIME.contains("prevId !== null && newId !== null"));
        // Re-report healing, throttled to once per 5s.
        assert!(LITE_GATE_RUNTIME.contains("RE_REPORT_MS = 5000"));
        assert!(LITE_GATE_RUNTIME.contains("healReport"));
        assert!(LITE_GATE_RUNTIME.contains("lastReportAt"));
        // Re-arm preserve: the toggle reset marker is the
        // only full reset; a load-finish re-push preserves a
        // connected chosen element and re-reports it.
        assert!(LITE_GATE_RUNTIME.contains("__picoLiteGateReset"));
        assert!(LITE_GATE_RUNTIME.contains("rearm"));
        assert!(LITE_GATE_RUNTIME.contains("rearm(doReset)"));
    }

    #[test]
    fn lite_document_script_is_collapse_then_gate_once_each() {
        let s = lite_document_script();
        let c = s.find("window.__picoCollapse = 1").unwrap_or(usize::MAX);
        let g = s.find("window.__picoLiteGate = {").unwrap_or(usize::MAX);
        assert!(c < g, "collapse installs before the gate");
        assert_eq!(s.matches("__picoLiteGate = {").count(), 1);
    }

    #[test]
    fn matrix_lite_stream_backstop() {
        let e = engine();
        let page = "https://www.youtube.com/";
        let lite_only = FilterState {
            shield_on: false,
            lite_on: true,
            shield_site_off: false,
            lite_site_off: false,
        };
        // MSE segment shapes through fetch/XHR: Lite's now.
        for url in [
            "https://rr1.googlevideo.com/videoplayback?id=abc&itag=137",
            "https://cdn.example/hls/master.m3u8",
            "https://cdn.example/dash/manifest.mpd",
            "https://cdn.example/v/segment-0042.ts",
            "https://cdn.example/media/movie.mp4?token=zzz",
            "https://cdn.example/audio/track.m4a",
        ] {
            let f = facts(url, page, Xhr);
            assert_eq!(
                decide(&f, lite_only, Some(&e)),
                Verdict::LiteBlock(Xhr),
                "{url}"
            );
        }
        // The innertube API is NOT a stream shape: the Shield's
        // prune path owns it; the backstop must never touch it.
        for url in [
            "https://www.youtube.com/youtubei/v1/player?key=abc",
            "https://www.youtube.com/youtubei/v1/browse?key=abc",
            "https://api.example/v1/data.json",
            "https://cdn.example/app.js",
            "https://cdn.example/style.css",
        ] {
            let f = facts(url, page, Xhr);
            assert_eq!(decide(&f, lite_only, Some(&e)), Verdict::Allow, "{url}");
        }
        // Lite off: the backstop is off with it.
        let f = facts(
            "https://rr1.googlevideo.com/videoplayback?id=abc",
            page,
            Xhr,
        );
        assert_eq!(
            decide(
                &f,
                FilterState {
                    shield_on: false,
                    lite_on: false,
                    shield_site_off: false,
                    lite_site_off: false
                },
                Some(&e)
            ),
            Verdict::Allow
        );
        // A stream shape on a LOCAL page stays sacred.
        let f = facts(
            "https://cdn.example/hls/master.m3u8",
            "http://127.0.0.1:5173/",
            Xhr,
        );
        assert_eq!(decide(&f, lite_only, Some(&e)), Verdict::Allow);
    }

    #[test]
    fn regression_watch_page_main_video_lives_under_lite() {
        // The provisional law: opening a watch-shaped page IS
        // the watch intent, so media and stream shapes pass
        // BEFORE any designation report can land — MSE
        // players fetch init segments ahead of play(), and
        // the old designation-first law answered those with
        // an empty 200 the player could treat as terminal
        // (refresh-until-it-plays). The document gate still
        // guarantees exactly one element actually plays.
        let e = engine();
        let page = "https://www.youtube.com/watch?v=fixture1";
        let lite_only = FilterState {
            shield_on: false,
            lite_on: true,
            shield_site_off: false,
            lite_site_off: false,
        };
        for (url, rt) in [
            (
                "https://rr1.googlevideo.com/videoplayback?id=abc&itag=137",
                Xhr,
            ),
            (
                "https://rr1.googlevideo.com/videoplayback?id=abc&itag=140",
                Other,
            ),
            ("https://cdn.example/hls/master.m3u8", Xhr),
            ("https://cdn.example/media/movie.mp4", Media),
            ("https://cdn.example/media/movie.mp4", Other),
        ] {
            let f = facts(url, page, rt);
            assert!(f.page_watch_shaped, "fixture page is watch-shaped");
            assert!(!f.tab_chosen, "no designation has landed yet");
            assert_eq!(
                decide(&f, lite_only, Some(&e)),
                Verdict::Allow,
                "watch page pre-designation: {url} {rt:?}"
            );
            let mut chosen = f.clone();
            chosen.tab_chosen = true;
            assert_eq!(
                decide(&chosen, lite_only, Some(&e)),
                Verdict::Allow,
                "designated: {url} {rt:?}"
            );
        }
        // Thumbnails/posters/fonts on the same page: still
        // dead, designated or not.
        for rt in [Image, Font] {
            let mut f = facts("https://i.ytimg.com/vi/abc/hqdefault.jpg", page, rt);
            assert_eq!(
                decide(&f, lite_only, Some(&e)),
                Verdict::LiteBlock(rt),
                "{rt:?}"
            );
            f.tab_chosen = true;
            assert_eq!(
                decide(&f, lite_only, Some(&e)),
                Verdict::LiteBlock(rt),
                "chosen context never covers {rt:?}"
            );
        }
        // The innertube player response still passes (the
        // Shield prune path owns it; Lite never touches it).
        let f = facts(
            "https://www.youtube.com/youtubei/v1/player?key=abc",
            page,
            Xhr,
        );
        assert_eq!(decide(&f, lite_only, Some(&e)), Verdict::Allow);
    }

    #[test]
    fn recorded_watch_load_sequence_verdicts_in_order() {
        // A recorded watch-page load, request by request, with
        // BOTH layers on and no designation landed yet (the
        // race window): document, player API, the first MSE
        // segments, a thumbnail, and an ad endpoint a hand-fed
        // rule hits. The segments must pass pre-designation;
        // the thumbnail is Lite's; the ad endpoint is the
        // Shield's. No host is whitelisted — the page's watch
        // shape is the whole exemption.
        let e = ShieldEngine::compile(&["||ads.example.com^"]);
        let page = "https://www.youtube.com/watch?v=fixture1";
        let sequence: [(&str, ResourceType, Verdict); 7] = [
            (page, Document, Verdict::Allow),
            (
                "https://www.youtube.com/youtubei/v1/player?key=abc",
                Xhr,
                Verdict::Allow,
            ),
            (
                "https://rr1.googlevideo.com/videoplayback?id=abc&itag=137&range=0-1023",
                Xhr,
                Verdict::Allow,
            ),
            (
                "https://rr1.googlevideo.com/videoplayback?id=abc&itag=140&range=0-1023",
                Other,
                Verdict::Allow,
            ),
            (
                "https://rr1.googlevideo.com/videoplayback?id=abc&itag=137",
                Media,
                Verdict::Allow,
            ),
            (
                "https://i.ytimg.com/vi/abc/hqdefault.jpg",
                Image,
                Verdict::LiteBlock(Image),
            ),
            (
                "https://ads.example.com/pagead/interaction",
                Xhr,
                Verdict::ShieldBlock(Xhr),
            ),
        ];
        for (i, (url, rt, want)) in sequence.iter().enumerate() {
            let f = facts(url, page, *rt);
            assert!(!f.tab_chosen, "step {i}: pre-designation");
            assert_eq!(decide(&f, ON_ON, Some(&e)), *want, "step {i}: {url} {rt:?}");
        }
        // The same segment on the home page, still
        // undesignated, is a preview fetch: Lite-blocked.
        // Default-deny off watch pages is untouched.
        let f = facts(
            "https://rr1.googlevideo.com/videoplayback?id=abc&itag=137",
            "https://www.youtube.com/",
            Xhr,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::LiteBlock(Xhr));
    }

    #[test]
    fn lite_route_change_reports_unchosen_before_redesignating() {
        // onRoute clears the designation page-side; the
        // host mirror must hear lite_unchosen BEFORE any
        // early re-designation reports lite_chosen, or a
        // stale chosen flag exempts the new route's media.
        let start = LITE_GATE_RUNTIME
            .find("function onRoute")
            .expect("onRoute exists");
        let body = &LITE_GATE_RUNTIME[start..start + 2600];
        let unchosen = body
            .find("lite_unchosen")
            .expect("onRoute reports unchosen");
        let early = body
            .find("earlyDesignate()")
            .expect("onRoute early-designates");
        assert!(unchosen < early, "unchosen must precede re-designation");
    }

    #[test]
    fn matrix_lite_chosen_tab_exemption_is_media_only() {
        // A tab that designated a chosen video on a NON-watch
        // page (the tapped embedded player): its media and
        // stream shapes pass, its images/fonts still die, and
        // without the designation the same requests are
        // Lite-blocked (default-deny preserved).
        let e = engine();
        let page = "https://news.example/story";
        let lite_only = FilterState {
            shield_on: false,
            lite_on: true,
            shield_site_off: false,
            lite_site_off: false,
        };
        let mut chosen = facts("https://cdn.example/media/movie.mp4", page, Media);
        chosen.tab_chosen = true;
        assert_eq!(decide(&chosen, lite_only, Some(&e)), Verdict::Allow);
        let mut chosen_stream = facts("https://cdn.example/hls/master.m3u8", page, Xhr);
        chosen_stream.tab_chosen = true;
        assert_eq!(decide(&chosen_stream, lite_only, Some(&e)), Verdict::Allow);
        let mut chosen_img = facts("https://cdn.example/pic.png", page, Image);
        chosen_img.tab_chosen = true;
        assert_eq!(
            decide(&chosen_img, lite_only, Some(&e)),
            Verdict::LiteBlock(Image),
            "the chosen exemption never covers images"
        );
        let unchosen = facts("https://cdn.example/media/movie.mp4", page, Media);
        assert_eq!(
            decide(&unchosen, lite_only, Some(&e)),
            Verdict::LiteBlock(Media)
        );
        // Watch-shape is read from the path only: a search
        // page whose QUERY mentions /watch is not a watch page.
        let f = facts(
            "https://cdn.example/hls/master.m3u8",
            "https://site.example/results?next=/watch",
            Xhr,
        );
        assert_eq!(decide(&f, lite_only, Some(&e)), Verdict::LiteBlock(Xhr));
        // The provisional half: a watch-shaped page with NO
        // designation yet passes media/stream shapes (the
        // intent is the page itself)…
        let watch = "https://www.youtube.com/watch?v=fixture1";
        for (url, rt) in [
            ("https://cdn.example/media/movie.mp4", Media),
            ("https://cdn.example/hls/master.m3u8", Xhr),
        ] {
            let f = facts(url, watch, rt);
            assert!(!f.tab_chosen && f.page_watch_shaped);
            assert_eq!(
                decide(&f, lite_only, Some(&e)),
                Verdict::Allow,
                "provisional watch exemption: {url} {rt:?}"
            );
        }
        // …but never images/fonts, designated or not.
        let f = facts("https://cdn.example/pic.png", watch, Image);
        assert_eq!(decide(&f, lite_only, Some(&e)), Verdict::LiteBlock(Image));
        // Shield still wins inside a chosen context: a
        // rule-hit stream is the Shield's, not Lite's pass —
        // designated and provisional alike.
        let mut ad = facts(
            "https://ads.example.com/banner-ad.mp4",
            "https://www.youtube.com/watch?v=fixture1",
            Media,
        );
        assert_eq!(
            decide(&ad, ON_ON, Some(&e)),
            Verdict::ShieldBlock(Media),
            "provisional context: the Shield rule still hits first"
        );
        ad.tab_chosen = true;
        assert_eq!(
            decide(&ad, ON_ON, Some(&e)),
            Verdict::ShieldBlock(Media),
            "generic /banner-ad. rule must still hit before Lite's exemption"
        );
    }

    #[test]
    fn matrix_every_method_is_the_shields_to_judge() {
        // The new posture, replacing the old GET/HEAD gate:
        // the pipeline consults the engine for every method
        // and `$method=` semantics decide. A `$method=post`
        // rule blocks a POST beacon, a plain rule blocks a
        // POST tracker, and `$method=` scoping still spares
        // the methods it does not name.
        let e = ShieldEngine::compile(&[
            "||ads.example.com^",
            "||post.example^$method=post",
            "/banner-ad.",
            "||docblock.example^$document",
        ]);
        let page = "https://news.example/";
        let mut f = facts("https://ads.example.com/x.js", page, Script);
        f.method = Some("HEAD".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Script));
        // $method=post blocks the POST beacon…
        let mut f = facts("https://post.example/collect", page, Ping);
        f.method = Some("POST".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Ping));
        // …and spares a GET to the same host.
        let f = facts("https://post.example/collect", page, Ping);
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        // A plain rule blocks a POST tracker (no $method=
        // needed — unscoped rules apply to every method).
        let mut f = facts("https://ads.example.com/collect", page, Xhr);
        f.method = Some("POST".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Xhr));
        let mut f = facts("https://cdn.example/banner-ad.js", page, Xhr);
        f.method = Some("POST".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Xhr));
        // The main-frame document law is unchanged: a
        // form-post navigation (Document) to a host a plain
        // or generic rule matches is NOT blocked — only an
        // anchored $document rule blocks a document, by POST
        // exactly as by GET.
        let mut f = facts("https://ads.example.com/submit", page, Document);
        f.method = Some("POST".to_string());
        assert_eq!(
            decide(&f, ON_ON, Some(&e)),
            Verdict::Allow,
            "form-post navigation survives generic rules"
        );
        let mut f = facts("https://cdn.example/banner-ad.js", page, Document);
        f.method = Some("POST".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        let mut f = facts("https://docblock.example/submit", page, Document);
        f.method = Some("POST".to_string());
        assert_eq!(
            decide(&f, ON_ON, Some(&e)),
            Verdict::ShieldBlock(Document),
            "$document still blocks a document"
        );
    }
    #[test]
    fn matrix_origin_dimension() {
        let e = engine();
        // A local PAGE is fully immune: even a rule-hit ad image
        // on a loopback page is allowed, with both filters on.
        for page in [
            "http://127.0.0.2:8080/app",
            "http://localhost:5173/",
            "http://dev.localhost/",
            "http://[::1]:3000/",
        ] {
            let f = facts("https://ads.example.com/banner.png", page, Image);
            assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow, "{page}");
        }
        // A local REQUEST is immune even on a public page (a
        // dev page's own assets, a LAN image CDN).
        let f = facts(
            "http://127.0.0.1:9000/pic.png",
            "https://news.example/",
            Image,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        // Internal pages never reach the engine at all.
        let f = facts("https://ads.example.com/banner.png", "pico://start", Image);
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::Allow);
        // Shield on, Lite off: a non-rule image passes (Lite is
        // the only image layer besides rules).
        let f = facts(
            "https://cdn.example/pic.png",
            "https://news.example/",
            Image,
        );
        assert_eq!(
            decide(
                &f,
                FilterState {
                    shield_on: true,
                    lite_on: false,
                    shield_site_off: false,
                    lite_site_off: false
                },
                Some(&e)
            ),
            Verdict::Allow
        );
        // A POST is the Shield's like any method: the rule
        // hit is the Shield's, not Lite's.
        let mut f = facts(
            "https://ads.example.com/banner.png",
            "https://news.example/",
            Image,
        );
        f.method = Some("POST".to_string());
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Image));
    }

    #[test]
    fn removeparam_rewrite_is_the_last_step() {
        // G3 composition: a $removeparam hit rewrites only a
        // request both layers allowed, for every method like
        // Shield blocking; a Shield block still wins over a
        // rewrite, and Lite's classes are untouched.
        let e = ShieldEngine::compile(&[
            "||tracker.example^$removeparam=utm_source",
            "||ads.example.com^",
        ]);
        let page = "https://news.example/";
        let f = facts(
            "https://tracker.example/p?utm_source=x&id=7",
            page,
            ResourceType::Document,
        );
        assert_eq!(
            decide(&f, ON_ON, Some(&e)),
            Verdict::Rewrite("https://tracker.example/p?id=7".to_string())
        );
        // Shield off: no rewrite (the engine is never consulted
        // for it), and Lite does not block a document.
        assert_eq!(
            decide(
                &f,
                FilterState {
                    shield_on: false,
                    lite_on: true,
                    shield_site_off: false,
                    lite_site_off: false
                },
                Some(&e)
            ),
            Verdict::Allow
        );
        // POST: consulted like any method — the rewrite
        // applies to a form-post target too.
        let mut post = facts(
            "https://tracker.example/p?utm_source=x&id=7",
            page,
            ResourceType::Document,
        );
        post.method = Some("POST".to_string());
        assert_eq!(
            decide(&post, ON_ON, Some(&e)),
            Verdict::Rewrite("https://tracker.example/p?id=7".to_string())
        );
        // A blocked URL is blocked, never rewritten first.
        let f = facts(
            "https://ads.example.com/banner.png?utm_source=x",
            page,
            Image,
        );
        assert_eq!(decide(&f, ON_ON, Some(&e)), Verdict::ShieldBlock(Image));
    }

    #[test]
    fn chosen_context_media_still_reaches_the_removeparam_pass() {
        // A Media request in a chosen context is allowed by
        // Lite, but the allowance is not the end of the
        // pipeline: the step-4 `$removeparam` pass must still
        // rewrite its URL, exactly as it does for a stream
        // shape in a chosen context.
        let e = ShieldEngine::compile(&["||media.example^$removeparam=utm_source"]);
        let mut f = facts(
            "https://media.example/movie.mp4?utm_source=x&id=7",
            "https://news.example/story",
            Media,
        );
        f.tab_chosen = true;
        assert_eq!(
            decide(&f, ON_ON, Some(&e)),
            Verdict::Rewrite("https://media.example/movie.mp4?id=7".to_string()),
            "chosen tab: the rewrite applies"
        );
        // A watch-shaped page with no tab designation yet is
        // a provisional chosen context: Lite allows, and the
        // rewrite pass still applies to its media URLs.
        let f = facts(
            "https://media.example/movie.mp4?utm_source=x&id=7",
            "https://www.youtube.com/watch?v=fixture1",
            Media,
        );
        assert_eq!(
            decide(&f, ON_ON, Some(&e)),
            Verdict::Rewrite("https://media.example/movie.mp4?id=7".to_string()),
            "provisional watch context: allowed and rewritten"
        );
        // Without a matching rule the chosen media request is
        // a plain Allow, and without a chosen context the same
        // request is still Lite-blocked (the exemption did not
        // widen).
        let mut plain = facts(
            "https://media.example/movie.mp4?id=7",
            "https://news.example/story",
            Media,
        );
        plain.tab_chosen = true;
        assert_eq!(decide(&plain, ON_ON, Some(&e)), Verdict::Allow);
        let unchosen = facts(
            "https://media.example/movie.mp4?utm_source=x&id=7",
            "https://news.example/story",
            Media,
        );
        assert_eq!(
            decide(&unchosen, ON_ON, Some(&e)),
            Verdict::LiteBlock(Media),
            "no chosen context: Lite still blocks, rewrite never rescues"
        );
    }

    #[test]
    fn matrix_per_site_exemptions_are_independent() {
        // shield_site_off: no ShieldBlock and no Rewrite for
        // the page, Lite still blocks its classes.
        // lite_site_off: no LiteBlock, the Shield still
        // blocks. Both off: everything passes.
        let e = ShieldEngine::compile(&[
            "||ads.example.com^",
            "||tracker.example^$removeparam=utm_source",
        ]);
        let page = "https://news.example/";
        let ad_img = facts("https://ads.example.com/banner.png", page, Image);
        let plain_img = facts("https://cdn.example/pic.png", page, Image);
        let rewrite = facts(
            "https://tracker.example/p?utm_source=x&id=7",
            page,
            Document,
        );
        let shield_off = FilterState {
            shield_site_off: true,
            ..ON_ON
        };
        assert_eq!(
            decide(&ad_img, shield_off, Some(&e)),
            Verdict::LiteBlock(Image),
            "exempt from Shield, still Lite's image"
        );
        assert_eq!(decide(&rewrite, shield_off, Some(&e)), Verdict::Allow);
        let lite_off = FilterState {
            lite_site_off: true,
            ..ON_ON
        };
        assert_eq!(
            decide(&ad_img, lite_off, Some(&e)),
            Verdict::ShieldBlock(Image),
            "exempt from Lite, still the Shield's ad"
        );
        assert_eq!(decide(&plain_img, lite_off, Some(&e)), Verdict::Allow);
        let both_off = FilterState {
            shield_site_off: true,
            lite_site_off: true,
            ..ON_ON
        };
        assert_eq!(decide(&ad_img, both_off, Some(&e)), Verdict::Allow);
        assert_eq!(decide(&rewrite, both_off, Some(&e)), Verdict::Allow);
    }
}
