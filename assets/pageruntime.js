/* PageRuntime — the ONE page runtime shared by Pico's internal
   pages (start, downloads, history), spliced by core::assets
   into each page's single inline <script> at assembly, next to
   the shared CSS. It carries the pieces every internal page
   needs exactly once: the IPC post helper, the theme entry
   point, the byte/duration formatters, and the favicon attach
   helper. The chrome document does NOT load it (the chrome has
   its own command senders), and DlRows keeps its own guarded
   formatter copies: DlRows is spliced into the chrome as well,
   where this runtime never loads, and its formatters return ""
   for invalid input where the ones below assume valid numbers. */

/* Action transport: every internal-page gesture is posted to
   Rust as a typed IPC message ({kind: <kind>, ...payload}) —
   the same channel the chrome's commands and the navigation
   observer already use. Rust decides each one in ONE dispatch
   per kind. If window.ipc is somehow unavailable the post is a
   no-op: on the start page the click is NOT intercepted, so the
   anchor's own navigation proceeds and the legacy pico://
   transport lands in exactly the same dispatch. `ev`, when
   given, is preventDefaulted only when the post will happen. */
function post(kind, payload, ev) {
  if (window.ipc && typeof window.ipc.postMessage === "function") {
    if (ev) ev.preventDefault();
    try {
      var msg = { kind: kind };
      for (var k in payload) msg[k] = payload[k];
      window.ipc.postMessage(JSON.stringify(msg));
    } catch (e) { /* IPC died mid-click; the log line in Rust is the witness either way */ }
  }
}
function postAction(payload, ev) {
  /* Forward the click's open disposition (start page): Ctrl+click /
     Ctrl+Enter and middle-click (button 1) ask for a background tab;
     a plain click keeps the foreground behaviour each action has. */
  if (ev && (ev.ctrlKey || ev.metaKey || ev.button === 1)) payload.open = "background";
  else if (ev) payload.open = "foreground";
  post("action", payload, ev);
}
function postNav(payload) { post("nav", payload); }
function postDl(payload) { post("dl", payload); }

function applyTheme(t, p) {
  document.documentElement.setAttribute("data-theme", t === "dark" ? "dark" : "light");
  /* The palette rides along (second arg); older one-arg
     pushes keep working — mode-only updates leave the palette
     attribute untouched. */
  if (p) document.documentElement.setAttribute("data-palette", p);
}

/* The ONE theme entry point. The app pushes only
   window.__picoTheme(payload) with payload =
   {"v":1,"mode":"dark"|"light","palette":"<id>"}; every other
   theme input was removed. The hook is defensive: any invalid
   payload changes nothing, logs one console.warn line, returns
   false, and never throws. Extra fields are ignored. */
var _knownPalettes = null;
var _paletteScanFailed = false;
function probeKnownPalettes() {
  if (_knownPalettes !== null || _paletteScanFailed) return _knownPalettes;
  var found = {};
  var readable = false;
  try {
    var sheets = document.styleSheets;
    for (var i = 0; i < sheets.length; i++) {
      var rules = null;
      try { rules = sheets[i].cssRules; } catch (e) { continue; }
      if (!rules) continue;
      readable = true;
      for (var j = 0; j < rules.length; j++) {
        var sel = rules[j] && rules[j].selectorText;
        if (!sel) continue;
        var re = /\[data-palette="([a-z0-9-]+)"\]/g;
        var m;
        while ((m = re.exec(sel)) !== null) found[m[1]] = true;
      }
    }
  } catch (e) {
    _paletteScanFailed = true;
    _knownPalettes = null;
    return null;
  }
  if (!readable || Object.keys(found).length === 0) {
    /* Fallback: the stylesheet scan itself failed (no readable
       sheet or no palette selectors found), so palette ids are
       accepted by shape only — see __picoTheme below. */
    _paletteScanFailed = true;
    _knownPalettes = null;
    return null;
  }
  _knownPalettes = found;
  return _knownPalettes;
}
function warnInvalidTheme() {
  try { console.warn("pico: ignored invalid theme payload"); } catch (e) {}
}
window.__picoTheme = function (payload) {
  try {
    if (!payload || typeof payload !== "object" || Array.isArray(payload)) { warnInvalidTheme(); return false; }
    if (payload.v !== 1) { warnInvalidTheme(); return false; }
    if (payload.mode !== "dark" && payload.mode !== "light") { warnInvalidTheme(); return false; }
    if (typeof payload.palette !== "string") { warnInvalidTheme(); return false; }
    var known = probeKnownPalettes();
    if (known) {
      if (!known[payload.palette]) { warnInvalidTheme(); return false; }
    } else {
      /* Fallback when the stylesheet scan fails: accept only
         ids matching the palette-id shape. */
      if (!/^[a-z][a-z0-9-]{0,31}$/.test(payload.palette)) { warnInvalidTheme(); return false; }
    }
    applyTheme(payload.mode, payload.palette);
    return true;
  } catch (e) {
    warnInvalidTheme();
    return false;
  }
};

/* The formatters MIRROR core::stats' humanize_bytes /
   humanize_duration exactly — the shared fixture cases are
   pinned against both implementations (Rust unit tests + the
   pages' DOM suite). */
function sigFigs(v) {
  if (v >= 99.95) return String(Math.round(v));
  var s = v >= 9.995 ? v.toFixed(1) : v.toFixed(2);
  if (s.indexOf(".") >= 0) s = s.replace(/0+$/, "").replace(/\.$/, "");
  return s;
}
function fmtInt(n) {
  return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

function humanizeBytes(n) {
  if (n < 1000) return n + " B";
  var units = ["KB", "MB", "GB", "TB", "PB", "EB"], v = n, u = 0;
  while (v >= 1000 && u < units.length) { v /= 1000; u++; }
  if (v >= 999.95 && u < units.length) { v /= 1000; u++; }
  return sigFigs(v) + " " + units[u - 1];
}
function humanizeDuration(ms) {
  var s = ms / 1000;
  if (s < 60) return sigFigs(s) + " s";
  var m = s / 60;
  if (m < 60) return sigFigs(m) + " min";
  var h = m / 60;
  if (h < 24) return sigFigs(h) + " h";
  var d = sigFigs(h / 24);
  return d === "1" ? "1 day" : d + " days";
}

/* Favicons: a payload's `icon` field is the host's cached
   icon as a data URI, or null. Anything else — missing, not
   a string, not a PNG data URI — degrades to the letter in
   the caller's fixed slot, never a broken row; a loaded icon
   covers the letter inside its slot, and an image error
   removes it so the letter is back. */
function iconUri(v) {
  return typeof v === "string" && v.indexOf("data:image/png;base64,") === 0 ? v : null;
}
function attachIcon(slot, v) {
  var uri = iconUri(v);
  if (!uri) return;
  var img = document.createElement("img");
  img.className = "fav-img";
  img.alt = "";
  img.src = uri;
  img.addEventListener("error", function () { img.remove(); });
  slot.appendChild(img);
}
