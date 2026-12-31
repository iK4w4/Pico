//! Typed JSON IPC protocol between the chrome page, content
//! pages and Rust. Protocol **version 1** (the `v` field; absent
//! means 1).
//!
//! Protocol shape:
//! - Chrome → Rust commands are JSON objects:
//!   `{"v": 1, "boot": "<random per page load>", "req": <monotonic
//!   u64>, "t": "<command>", ...fields}`. Every command carries
//!   the page's boot id and a request id; Rust dedupes on
//!   `(boot, req)` so a double-fired click can never run twice.
//!   A command announcing a newer protocol version than
//!   [`PROTOCOL_VERSION`] is rejected, never guessed at.
//! - Content → Rust navigation notes come from the injected
//!   observer script ([`NAV_OBSERVER_SCRIPT`]):
//!   `{"kind":"nav","how":"push|replace|pop|init","href":…,"title":…}`.
//! - Rust → chrome is always a full serde-serialized state
//!   snapshot (never string-formatted user text), pushed only
//!   when it changes.
//!
//! This module is pure parsing/state — fully host-testable.

use serde::Deserialize;
use std::collections::{HashSet, VecDeque};

/// The IPC protocol version this build speaks.
pub const PROTOCOL_VERSION: u64 = 1;

/// Hard caps that keep a hostile or malfunctioning page from
/// making the host allocate or scan unbounded input.
pub const MAX_COMMAND_BODY_BYTES: usize = 64 * 1024;
pub const MAX_NAV_BODY_BYTES: usize = 16 * 1024;
pub const MAX_BOOT_LEN: usize = 128;
pub const MAX_NAVIGATE_TEXT: usize = 8192;
pub const MAX_HREF_LEN: usize = 8192;
pub const MAX_TITLE_CHARS: usize = 512;

/// A social destination the user can open from Pico's branding
/// surfaces. An *enum*, never a URL: the wire carries only
/// `telegram` or `youtube`, and Rust maps the variant to one of
/// the two constant URLs below. No arbitrary URL string can cross
/// IPC for this feature, and serde rejects unknown variants, so
/// a compromised or confused sender cannot turn the branding
/// links into an open-redirect primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocialSite {
    Telegram,
    Youtube,
}

impl SocialSite {
    /// The constant URL this variant opens. These are the ONLY
    /// two social URLs in the program (the user's own links).
    pub fn url(self) -> &'static str {
        match self {
            Self::Telegram => "https://t.me/iK4w4",
            Self::Youtube => "https://www.youtube.com/@iK4w4",
        }
    }

    /// Parse the wire name (`telegram` / `youtube`) — used by the
    /// start-page action channel, which shares this enum
    /// discipline. Anything else returns `None`.
    pub fn from_wire(name: &str) -> Option<Self> {
        match name {
            "telegram" => Some(Self::Telegram),
            "youtube" => Some(Self::Youtube),
            _ => None,
        }
    }
}

/// A command sent by the chrome page. Parsed from the `t` field.
/// Every variant is matched by the app layer's command handler —
/// `tests/addr_ipc.rs` pins the parse side, and the DOM suite
/// pins that every chrome control emits one of these.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Command {
    /// Chrome finished loading; answer with a full snapshot.
    Ready,
    NewTab,
    /// Open one of the author's social pages in a new tab.
    /// Carries only the [`SocialSite`] enum.
    Social {
        site: SocialSite,
    },
    CloseTab {
        tab: u64,
    },
    SwitchTab {
        tab: u64,
    },
    CycleTab {
        dir: i32,
    },
    Navigate {
        text: String,
    },
    Back,
    Forward,
    Reload,
    /// Stop the active tab's load — the controller Stop()
    /// behind one verb; the chrome's Esc chain sends it
    /// last and the Reload button sends it while the
    /// active tab is loading.
    StopLoad,
    /// /A4: cycle relative to the FOCUSED tab (the tab-strip
    /// arrow keys name their own tab), not the active tab.
    CycleTabFrom {
        tab: u64,
        dir: i32,
    },
    Home,
    OpenFile,
    ThemeToggle,
    /// Toggle the Shield (ad blocker) on/off. The new state is
    /// persisted; the shell re-renders from the next snapshot.
    ShieldToggle,
    /// Toggle Lite Mode on/off. Persisted like the Shield's
    /// flag; the shell re-renders from the next snapshot.
    LiteToggle,
    /// Phone Teleport: ask the app to resolve the active
    /// tab's URL for the phone and answer (via the next snapshot)
    /// with the QR payload. A chrome command — the chrome page is
    /// privileged by construction, so unlike start-page actions
    /// this needs no extra gate.
    Teleport,
    /// The Teleport panel was dismissed: the app restores
    /// the plain chrome bounds and drops the payload.
    TeleportClose,
    /// The panel's Copy button was used: the clipboard work
    /// happens in the page; this command exists so the action is
    /// logged like every other teleport event.
    TeleportCopy,
    /// Open the theme picker panel. A chrome command like
    /// Teleport's: the app opens the centered panel (closing
    /// Teleport's — the two panels are mutually exclusive) and
    /// the next snapshot carries the palette catalogue.
    Palette,
    /// The theme picker was dismissed: restore the plain
    /// chrome bounds.
    PaletteClose,
    /// Apply a palette by id. The id is validated against
    /// the core palette table by the app; an unknown id is
    /// logged and ignored, never persisted.
    ThemeSet {
        id: String,
    },
    /// A row of Pico's own context menu was picked. The id is
    /// validated at parse time against the menu model's
    /// whitelist (`core::ctxmenu::CTX_IDS`) — the chrome page
    /// can only ever name one of the ids the model
    /// can emit, so a forged or confused sender cannot turn
    /// this verb into a stock-menu action the shell never
    /// offered.
    CtxPick {
        id: String,
    },
    /// Pico's own context menu was dismissed without a pick:
    /// the app restores the plain chrome bounds and drops the
    /// pending target.
    CtxClose,
    /// The address-bar suggestions dropdown closed:
    /// the app drops its chrome-rect extension
    /// claim for the overlay. OPENING needs no command —
    /// it is implied by the `suggestions-query` nav body,
    /// whose answer push is what paints the dropdown.
    SuggestClose,
    /// Open the managed history page — the chrome
    /// document's Ctrl+H. (Content-view Ctrl+H never
    /// reaches the chrome document; the app's accelerator
    /// registration forwards it as a shell event instead,
    /// the Ctrl+J choke point.)
    HistoryPage,
    /// Carries the tab id and the click point in window DIP —
    /// the app builds the menu model
    /// (`core::tabcmd::tab_menu_items`), positions the card
    /// (`core::layout::ctx_menu_pos`, the content menu's
    /// geometry) and owns the open state, exactly like the
    /// content context menu; the snapshot carries it back for
    /// the chrome to draw. The menu's PICKS are not commands:
    /// they cross as `core::tabcmd` bodies (`move-step` /
    /// `open-in-new-pico`), the movable-tab vocabulary.
    TabMenuOpen {
        tab: u64,
        x: u32,
        y: u32,
    },
    /// The tab strip's context menu was dismissed without
    /// a pick: the app drops the stored menu and
    /// restores the plain chrome bounds, like `CtxClose`.
    TabMenuClose,
    // Downloads commands are NOT chrome `Command`s since
    // Every downloads verb on every surface travels
    // as the canonical `{"kind":"dl", ...}` body and is
    // parsed by `core::dlcmd::parse_dl_body` (the chrome
    // transport's inherent gate is the handler split in
    // app.rs, which routes dl bodies before `parse_command`
    // ever sees them).
    WinMin,
    WinMax,
    WinDrag,
    WinClose,
    /// Find-in-page verbs: open the bar, run/refresh the
    /// query, step matches, close (stops the session).
    FindOpen,
    FindQuery {
        text: String,
    },
    FindStep {
        dir: i32,
    },
    FindClose,
    /// Toggle match-case for the find session.
    FindCaseToggle,
    /// Page zoom: dir +1 in, -1 out, 0 reset. Persisted per
    /// origin by the app.
    Zoom {
        dir: i32,
    },
    /// F11 fullscreen toggle.
    FullscreenToggle,
    /// Tab search overlay open/close (Ctrl+Shift+A); the
    /// chrome filters locally and picks ride SwitchTab /
    /// tab-command reopen bodies.
    TabSearchOpen,
    TabSearchClose,
    /// Shortcuts help overlay open/close (F1); the list is
    /// static chrome markup, so no payload crosses IPC.
    HelpOpen,
    HelpClose,
    /// Copy the support report (help panel footer). The
    /// chrome names no payload — the app assembles the
    /// report from its own state (`core::diagnostics`),
    /// so a forged sender cannot put text on the clipboard.
    DiagnosticsCopy,
    /// Print the active page (Ctrl+P).
    PrintPage,
    /// Screenshot the active page to Downloads
    /// (Ctrl+Shift+S).
    Screenshot,
    /// Site panel open/close + its per-site toggles. The
    /// panel acts on the ACTIVE tab's origin; the chrome
    /// names no origin, so a forged sender cannot toggle
    /// another site.
    SitePanelOpen,
    SitePanelClose,
    SiteShieldToggle,
    SiteLiteToggle,
    /// Reader mode for the active tab.
    ReaderToggle,
    /// Permission prompt answer: allow=true grants (and
    /// remembers for the origin), false denies (remembered
    /// too). The prompt itself is app state; the chrome
    /// only answers the one showing.
    PermissionAnswer {
        allow: bool,
    },
    /// Clear browsing data for the active origin (site
    /// panel): cookies + storage for that site only.
    ClearSiteData,
    /// Address-bar answer row accepted: copy the answer
    /// text (the app recomputes it from the query — the
    /// chrome cannot inject clipboard text).
    AnswerCopy {
        text: String,
    },
    /// Ctrl+N: new Pico window.
    NewWindow,
    /// Update verbs. The chrome names no payload — no URL,
    /// version or hash crosses IPC for updates; the app
    /// holds the release it found and every verb acts on
    /// that one. `UpdateCheck` is the manual check (help
    /// panel), `UpdateInstall` downloads and stages the
    /// offered release, `UpdateRestart` swaps it in and
    /// relaunches, `UpdateDismiss` is Later (persist the
    /// dismissed version), `UpdateAutoToggle` flips the
    /// automatic-check setting, `UpdateOpen`/`UpdateClose`
    /// show and hide the dialog, `UpdateCancel` stops a
    /// download in progress, and `UpdateViewRelease` opens
    /// the release page in a new tab (the app picks the
    /// URL, never the chrome).
    UpdateCheck,
    UpdateInstall,
    UpdateRestart,
    UpdateDismiss,
    UpdateAutoToggle,
    UpdateOpen,
    UpdateClose,
    UpdateCancel,
    UpdateViewRelease,
}

/// A parsed chrome command with its dedupe identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub boot: String,
    pub req: u64,
    pub cmd: Command,
}

/// The allowed object keys for one command variant
/// the common envelope keys (`t`, `v`,
/// `boot`, `req`) plus that variant's own fields — and
/// nothing else. `None` for an unknown `t` (serde rejects
/// those too; this check runs first so the error names the
/// real problem). The [`Command`] enum cannot carry
/// `deny_unknown_fields` (it is internally tagged, where
/// serde forbids it on the enum), so the check is done by
/// hand against the parsed JSON object.
fn allowed_command_keys(t: &str) -> Option<&'static [&'static str]> {
    const COMMON: &[&str] = &["t", "v", "boot", "req"];
    const SOCIAL: &[&str] = &["t", "v", "boot", "req", "site"];
    const TAB: &[&str] = &["t", "v", "boot", "req", "tab"];
    const DIR: &[&str] = &["t", "v", "boot", "req", "dir"];
    const TEXT: &[&str] = &["t", "v", "boot", "req", "text"];
    const ID: &[&str] = &["t", "v", "boot", "req", "id"];
    const TABXY: &[&str] = &["t", "v", "boot", "req", "tab", "x", "y"];
    match t {
        "ready"
        | "new_tab"
        | "back"
        | "forward"
        | "reload"
        | "home"
        | "open_file"
        | "theme_toggle"
        | "shield_toggle"
        | "lite_toggle"
        | "teleport"
        | "teleport_close"
        | "teleport_copy"
        | "palette"
        | "palette_close"
        | "ctx_close"
        | "win_min"
        | "win_max"
        | "win_drag"
        | "win_close"
        | "suggest_close"
        | "history_page"
        | "tab_menu_close"
        | "stop_load"
        | "find_open"
        | "find_close"
        | "find_case_toggle"
        | "fullscreen_toggle"
        | "tab_search_open"
        | "tab_search_close"
        | "help_open"
        | "help_close"
        | "diagnostics_copy"
        | "print_page"
        | "screenshot"
        | "site_panel_open"
        | "site_panel_close"
        | "site_shield_toggle"
        | "site_lite_toggle"
        | "reader_toggle"
        | "clear_site_data"
        | "new_window"
        | "update_check"
        | "update_install"
        | "update_restart"
        | "update_dismiss"
        | "update_auto_toggle"
        | "update_open"
        | "update_close"
        | "update_cancel"
        | "update_view_release" => Some(COMMON),
        "cycle_tab_from" => Some(&["t", "v", "boot", "req", "tab", "dir"]),
        "social" => Some(SOCIAL),
        "tab_menu_open" => Some(TABXY),
        "close_tab" | "switch_tab" => Some(TAB),
        "cycle_tab" | "find_step" | "zoom" => Some(DIR),
        "navigate" | "find_query" | "answer_copy" => Some(TEXT),
        "permission_answer" => Some(&["t", "v", "boot", "req", "allow"]),
        "theme_set" | "ctx_pick" => Some(ID),
        _ => None,
    }
}

/// May a same-tab navigation to `url` proceed when it
/// carries userinfo? A URL WITHOUT
/// userinfo is not this predicate's concern (`true`). A
/// credentialed URL is allowed ONLY when it is byte-exactly
/// the shell's one-shot expectation for that tab — the URL
/// the user themselves typed and submitted — because typed
/// credentialed URLs are the documented user's-own-act
/// exception; a page minting the same shape gets no match.
/// Does this URL's authority carry userinfo (`user[:pass]@`)?
pub fn url_has_userinfo(url: &str) -> bool {
    match url.split_once("://") {
        Some((_, rest)) => {
            // WHATWG special-scheme parsing treats extra
            // slashes/backslashes after "://" as separators
            // too: https:////user:pass@host/ is credentialed
            // to the webview, so it must read credentialed
            // here (the plain split saw an empty authority).
            let rest = rest.trim_start_matches(['/', '\\']);
            let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
            authority.contains('@')
        }
        None => false,
    }
}

pub fn userinfo_nav_allowed(url: &str, expected: Option<&str>) -> bool {
    if !url_has_userinfo(url) {
        return true;
    }
    expected == Some(url)
}

/// May a finished/started page load of `url` be ADOPTED into
/// tab state (address bar, history)? The `on_page_load`
/// second layer behind the navigation handler:
/// a non-credentialed URL always may; a credentialed
/// one only when `marker` — recorded by the navigation
/// handler at the moment it allowed the load on an exact
/// expectation match — names exactly this URL. A redirect
/// chain that lands on a credentialed URL the handler never
/// blessed (or never saw) is refused adoption, so the
/// spoofed prefix cannot reach the address bar through the
/// back door.
pub fn userinfo_adoption_allowed(url: &str, marker: Option<&str>) -> bool {
    !url_has_userinfo(url) || marker == Some(url)
}

/// Does this JSON text's TOP-LEVEL object repeat a key?
/// serde_json's `Value`
/// stage — which several app paths route bodies through
/// before the strict core parsers see them — collapses
/// duplicate keys last-wins, so `{"action":"pause",
/// "action":"clear-all"}` reached the downloads parser
/// as a clean ClearAll: the strict parsers' own
/// duplicate rejection never saw the original text.
/// This scanner is string/escape/depth aware, decodes
/// each top-level key with serde_json (so an escaped
/// spelling compares equal to its plain twin), and
/// reports malformed input as "no duplicates" — the
/// real parser downstream rejects malformed input on
/// its own; this check only guards the well-formed
/// case the reserialization would otherwise launder.
pub fn json_object_has_duplicate_keys(body: &str) -> bool {
    let b = body.as_bytes();
    let mut i = 0usize;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        }
    };
    // Skip one JSON string starting at the quote;
    // returns the index just past the closing quote.
    let skip_string = |mut i: usize| -> Option<usize> {
        if i >= b.len() || b[i] != b'"' {
            return None;
        }
        i += 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'"' => return Some(i + 1),
                _ => i += 1,
            }
        }
        None
    };
    // Skip one JSON value of any shape.
    let skip_value = |mut i: usize| -> Option<usize> {
        skip_ws(&mut i);
        if i >= b.len() {
            return None;
        }
        match b[i] {
            b'"' => skip_string(i),
            b'{' | b'[' => {
                let mut depth = 0usize;
                while i < b.len() {
                    match b[i] {
                        b'"' => {
                            i = skip_string(i)?;
                        }
                        b'{' | b'[' => {
                            depth += 1;
                            i += 1;
                        }
                        b'}' | b']' => {
                            depth -= 1;
                            i += 1;
                            if depth == 0 {
                                return Some(i);
                            }
                        }
                        _ => i += 1,
                    }
                }
                None
            }
            _ => {
                // Number / true / false / null: runs to the
                // next structural delimiter.
                while i < b.len() && !matches!(b[i], b',' | b'}' | b']') {
                    i += 1;
                }
                Some(i)
            }
        }
    };
    skip_ws(&mut i);
    if i >= b.len() || b[i] != b'{' {
        return false;
    }
    i += 1;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        skip_ws(&mut i);
        if i >= b.len() {
            return false;
        }
        if b[i] == b'}' {
            return false;
        }
        // A key string.
        let start = i;
        let Some(end) = skip_string(i) else {
            return false;
        };
        let Ok(key) = serde_json::from_str::<String>(&body[start..end]) else {
            return false;
        };
        if !seen.insert(key) {
            return true;
        }
        i = end;
        skip_ws(&mut i);
        if i >= b.len() || b[i] != b':' {
            return false;
        }
        i += 1;
        let Some(next) = skip_value(i) else {
            return false;
        };
        i = next;
        skip_ws(&mut i);
        if i < b.len() && b[i] == b',' {
            i += 1;
            continue;
        }
        return false;
    }
}

/// The strict envelope identity of a command body that arrived as a parsed
/// `Value`: protocol version (absent = 1, anything else refused) and boot
/// id bounds (1..=MAX_BOOT_LEN), exactly as [`parse_command`] enforces them
/// inline.
pub fn strict_envelope_id(value: &serde_json::Value) -> Option<(String, u64)> {
    if let Some(v) = value.get("v") {
        match v.as_u64() {
            Some(n) if n == PROTOCOL_VERSION => {}
            _ => return None,
        }
    }
    let boot = value.get("boot").and_then(|b| b.as_str())?;
    if boot.is_empty() || boot.len() > MAX_BOOT_LEN {
        return None;
    }
    let req = value.get("req").and_then(serde_json::Value::as_u64)?;
    Some((boot.to_string(), req))
}

/// Parse one raw IPC message body from the chrome webview.
pub fn parse_command(body: &str) -> Result<Envelope, String> {
    if body.len() > MAX_COMMAND_BODY_BYTES {
        return Err(format!("command body too large ({} bytes)", body.len()));
    }
    // A duplicate top-level key would be collapsed
    // last-wins by the Value parse below, laundering
    // a body the strict field checks never actually
    // saw.
    if json_object_has_duplicate_keys(body) {
        return Err("duplicate key in command body".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("bad json: {e}"))?;
    // Protocol version: absent = 1 (the original shape). Anything
    // from the future is rejected rather than misinterpreted.
    if let Some(v) = value.get("v") {
        match v.as_u64() {
            Some(n) if n == PROTOCOL_VERSION => {}
            _ => return Err("unsupported protocol version".to_string()),
        }
    }
    let boot = value
        .get("boot")
        .and_then(|b| b.as_str())
        .ok_or("missing boot id")?
        .to_string();
    if boot.is_empty() || boot.len() > MAX_BOOT_LEN {
        return Err("boot id out of range".to_string());
    }
    let req = value
        .get("req")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing req id")?;
    // Reject unknown fields. The report
    // parsers below deny unknown fields; commands did not —
    // the internally-tagged enum silently IGNORED extra keys,
    // so a sender could smuggle a field the handler never
    // validated (and a future variant field could be spoofed
    // into an older handler's blind spot). Check the object's
    // keys against the variant's allowed set before parsing.
    {
        let t = value.get("t").and_then(|t| t.as_str()).unwrap_or("");
        let allowed = allowed_command_keys(t).ok_or("unknown command")?;
        if let Some(obj) = value.as_object() {
            for key in obj.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(format!("unknown field for command {t}: {key}"));
                }
            }
        }
    }
    let cmd: Command = serde_json::from_value(value).map_err(|e| format!("bad command: {e}"))?;
    if let Command::Navigate { text } = &cmd {
        if text.len() > MAX_NAVIGATE_TEXT {
            return Err("navigate text too large".to_string());
        }
    }
    if let Command::ThemeSet { id } = &cmd {
        // Palette ids are short slugs ("forest"); anything
        // longer is not a palette name, whatever it claims.
        if id.is_empty() || id.len() > 32 {
            return Err("theme id out of range".to_string());
        }
    }
    if let Command::CtxPick { id } = &cmd {
        // Context-menu ids are the menu model's fixed table
        // ("copy_link", "inspect"); anything else — empty,
        // over-long, or simply not an id `core::ctxmenu` can
        // emit — is not a pick, whatever it claims. The
        // whitelist is the point: a stock-menu verb ("save
        // as", "print") has no id here to hide behind.
        if id.is_empty() || id.len() > 32 || !super::ctxmenu::CTX_IDS.contains(&id.as_str()) {
            return Err("ctx id out of range".to_string());
        }
    }
    if let Command::TabMenuOpen { x, y, .. } = &cmd {
        // A menu anchor is a window-DIP point: any real
        // window is far inside this bound, and a point
        // outside it can only be a bug or an attack — the
        // app clamps the card into the window anyway, but
        // absurd input is rejected here, at the gate.
        if *x > 20_000 || *y > 20_000 {
            return Err("tab menu anchor out of range".to_string());
        }
    }
    // The focused-tab cycle carries the same dir
    // discipline as the active-tab cycle.
    if let Command::CycleTabFrom { dir, .. } = &cmd {
        if *dir != -1 && *dir != 1 {
            return Err("cycle dir out of range".to_string());
        }
    }
    if let Command::CycleTab { dir } = &cmd {
        // The chrome only ever sends ±1: any
        // other value is a bug or an attack, and feeding it raw
        // into the tab-index arithmetic could jump arbitrarily
        // (or overflow in debug builds).
        if *dir != -1 && *dir != 1 {
            return Err("cycle dir out of range".to_string());
        }
    }
    Ok(Envelope { boot, req, cmd })
}

/// Bounded dedupe set for `(boot, req)` pairs. When the chrome
/// page reloads it picks a fresh boot id, which resets the set.
///
/// A page that is *destroyed* (the watchdog's chrome
/// recreation) is a different case from a page that reloads.
/// Commands the dead page already queued can be delivered after
/// its replacement has booted; without retirement they would be
/// adopted as a "new boot" (clearing the live generation's
/// dedupe state), and a stale `ready` would mark the new
/// generation healthy even if it never handshakes.
/// [`Dedupe::retire_current_boot`] moves the current boot id
/// into a bounded retired set; envelopes carrying a retired boot
/// id are dropped without touching live state.
#[derive(Debug, Default)]
pub struct Dedupe {
    boot: String,
    seen: HashSet<u64>,
    order: VecDeque<u64>,
    cap: usize,
    retired: HashSet<String>,
    retired_order: VecDeque<String>,
}

/// How many destroyed chrome generations' boot ids are
/// remembered. Recreation is a once-per-session event by design
/// (the watchdog recreates once, then escalates), so this bound
/// is generous.
const MAX_RETIRED_BOOTS: usize = 16;

impl Dedupe {
    pub fn new(cap: usize) -> Self {
        Self {
            boot: String::new(),
            seen: HashSet::new(),
            order: VecDeque::new(),
            cap: cap.max(16),
            retired: HashSet::new(),
            retired_order: VecDeque::new(),
        }
    }

    /// Retire the current boot id: its page is gone, and any of
    /// its still-queued commands must be ignored from now on.
    /// Called by the app layer when the watchdog destroys a
    /// chrome WebView.
    pub fn retire_current_boot(&mut self) {
        if self.boot.is_empty() {
            return;
        }
        let boot = std::mem::take(&mut self.boot);
        self.seen.clear();
        self.order.clear();
        if self.retired.insert(boot.clone()) {
            self.retired_order.push_back(boot);
        }
        while self.retired_order.len() > MAX_RETIRED_BOOTS {
            if let Some(old) = self.retired_order.pop_front() {
                self.retired.remove(&old);
            }
        }
    }

    /// `true` the first time a `(boot, req)` pair is seen,
    /// `false` for duplicates — and always `false` for envelopes
    /// from a retired (destroyed) page generation.
    ///
    /// A new boot id is adopted only when there
    /// is no live boot, or when the envelope is the new
    /// generation's `ready` handshake. The rule adopted ANY
    /// unseen boot, so a stale command queued by a chrome page
    /// that reloaded WITHOUT the watchdog (renderer recovery,
    /// DevTools reload) flipped the live boot and cleared the
    /// live generation's seen-set — a stale command executed, and
    /// a re-delivered live command could execute twice. A genuine
    /// new generation always introduces itself with `ready`
    /// (the chrome script sends it on load), so gating adoption
    /// on it costs a real generation nothing; a non-watchdog
    /// reload's pre-ready stragglers are dropped, and its `ready`
    /// starts the new generation cleanly.
    pub fn check(&mut self, env: &Envelope) -> bool {
        if self.retired.contains(&env.boot) {
            return false;
        }
        if env.boot != self.boot {
            if self.boot.is_empty() || matches!(env.cmd, Command::Ready) {
                self.boot = env.boot.clone();
                self.seen.clear();
                self.order.clear();
            } else {
                return false;
            }
        }
        if !self.seen.insert(env.req) {
            return false;
        }
        self.order.push_back(env.req);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Navigation observer notes (content webviews)
// ---------------------------------------------------------------------------

/// How a same-document navigation happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavHow {
    Init,
    Push,
    Replace,
    Pop,
}

/// A navigation note posted by the injected observer script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavNote {
    pub how: NavHow,
    pub href: String,
    pub title: String,
}

/// Parse a raw IPC message body from a content webview. `None`
/// for anything that is not a well-formed navigation note (pages
/// can post arbitrary messages to `window.ipc`; those are
/// ignored).
pub fn parse_nav_note(body: &str) -> Option<NavNote> {
    if body.len() > MAX_NAV_BODY_BYTES {
        return None;
    }
    // Family strictness parity: deny
    // unknown fields and reject duplicate top-level keys,
    // like this parser's three sibling report parsers.
    if json_object_has_duplicate_keys(body) {
        return None;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
        how: String,
        href: String,
        #[serde(default)]
        title: String,
    }
    let raw: Raw = serde_json::from_str(body).ok()?;
    if raw.kind != "nav" {
        return None;
    }
    let how = match raw.how.as_str() {
        "init" => NavHow::Init,
        "push" => NavHow::Push,
        "replace" => NavHow::Replace,
        "pop" => NavHow::Pop,
        _ => return None,
    };
    // A navigation note is an untrusted *hint* about an HTTP(S)
    // document, never a command: anything that is not a
    // well-formed HTTP(S) URL of bounded length is dropped here,
    // and the app layer additionally requires the note to stay in
    // the tab's current origin before it may move the history
    // machine.
    if raw.href.is_empty()
        || raw.href.len() > MAX_HREF_LEN
        || crate::core::addr::web_origin(&raw.href).is_none()
    {
        return None;
    }
    Some(NavNote {
        how,
        href: raw.href,
        title: raw.title.chars().take(MAX_TITLE_CHARS).collect(),
    })
}

/// The structural kind check behind the three report
/// pre-filters: trim, require `{`, parse the JSON Value, and
/// compare the `kind` field EXACTLY — the same shape as the
/// action/dl prefilters (`looks_like_action`,
/// `looks_like_dl_body`). The property is preserved
/// structurally: a nav note whose page TITLE contains the
/// quoted words has kind `"nav"`, not the report kind, so it
/// still cannot be misrouted into a report branch.
fn looks_like_kind(body: &str, kind: &str) -> bool {
    if body.len() > MAX_NAV_BODY_BYTES {
        return false;
    }
    let t = body.trim();
    if !t.starts_with('{') {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(t) else {
        return false;
    };
    v.get("kind").and_then(|k| k.as_str()) == Some(kind)
}

/// Cheap pre-filter for the content IPC handler: does this
/// body claim to be a Shield prune report? Full validation is
/// [`parse_shield_prune`]'s job.
///
/// The check is the kind ASSIGNMENT,
/// not the bare quoted word — a nav note whose page
/// title happens to contain the quoted word
/// "shield_prune" must not be routed into this branch
/// (the handler returns unconditionally per branch, so
/// a misroute would swallow the note). The exact match
/// also keeps it disjoint from `shield_pruned`.
/// the check is structural now (see
/// `looks_like_kind`) — whitespace-variant bodies
/// route the same as compact ones.
pub fn looks_like_shield_prune(body: &str) -> bool {
    looks_like_kind(body, "shield_prune")
}

/// Cheap pre-filter for paint-ack bodies: the
/// presentation gate's proof report — see
/// [`parse_paint_ack`]. Structural, like every sibling.
pub fn looks_like_paint_ack(body: &str) -> bool {
    looks_like_kind(body, "paintack")
}

/// Validate a paint-ack report: `{"kind":"paintack","epoch":N}`
/// — the in-page double-`requestAnimationFrame` probe's answer
/// to the shell's presentation gate (`core::visibility`). The
/// body carries exactly one datum, the gate epoch the probe was
/// armed with; the shell correlates it against its pending gate
/// record and ignores anything stale. Returns the epoch for
/// exactly this shape, else None.
pub fn parse_paint_ack(body: &str) -> Option<u64> {
    if body.len() > MAX_NAV_BODY_BYTES {
        return None;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
        epoch: u64,
    }
    match serde_json::from_str::<Raw>(body) {
        Ok(raw) if raw.kind == "paintack" => Some(raw.epoch),
        _ => None,
    }
}

/// Cheap pre-filter for lite-chosen bodies the kind assignment present, same bound
/// (see `looks_like_shield_prune`; structural since F5).
pub fn looks_like_lite_chosen(body: &str) -> bool {
    looks_like_kind(body, "lite_chosen")
}

/// Validate a lite-chosen report `{"kind":"lite_chosen"}` — the
/// report carries NO payload beyond the fact itself (no URL, no
/// selector, no counts), so there is nothing for a hostile page
/// to smuggle through it. Like every content report it is a
/// hint, never a command: the app gives it exactly one effect —
/// the sending tab's chosen flag is set in the Lite runtime —
/// and only when the sender is a live public content tab with
/// Lite on. Returns false for anything that is not exactly this
/// kind.
pub fn looks_like_lite_unchosen(body: &str) -> bool {
    looks_like_kind(body, "lite_unchosen")
}

/// Validate a lite-unchosen report:
/// `{"kind":"lite_unchosen"}` — payload-free like its twin;
/// the app honors it under the same sender discipline and
/// clears the sending tab's chosen designation.
pub fn parse_lite_unchosen(body: &str) -> bool {
    if body.len() > MAX_NAV_BODY_BYTES {
        return false;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
    }
    match serde_json::from_str::<Raw>(body) {
        Ok(raw) => raw.kind == "lite_unchosen",
        Err(_) => false,
    }
}

pub fn parse_lite_chosen(body: &str) -> bool {
    if body.len() > MAX_NAV_BODY_BYTES {
        return false;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
    }
    match serde_json::from_str::<Raw>(body) {
        Ok(raw) => raw.kind == "lite_chosen",
        Err(_) => false,
    }
}

/// One measured prune-payload report: the scriptlet
/// runtime's exact count of ad subtrees pruned in-page and
/// their serialized byte total. Unlike [`PruneItem`] (a
/// diagnostic hint worth only log lines), this report feeds
/// the savings book — so it is validated to the same standard
/// as the book's own gates: exact shape, unknown fields
/// denied, hard bounds, and the app re-checks the sender
/// (Shield on, live public content tab) plus a per-tab rate
/// floor before a single number moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunedReport {
    pub bytes: u64,
    pub events: u64,
}

/// Cheap pre-filter for measured prune reports: the
/// kind assignment present, same bound as every content
/// body (see `looks_like_shield_prune` for why the
/// check is the assignment, not the word; structural
/// since F5).
pub fn looks_like_shield_pruned(body: &str) -> bool {
    looks_like_kind(body, "shield_pruned")
}

/// Validate a `shield_pruned` report:
/// `{"kind":"shield_pruned","bytes":N,"events":M}` with
/// `bytes` ≤ [`crate::core::stats::MAX_PRUNE_REPORT_BYTES`]
/// and `events` ≤ [`crate::core::stats::MAX_PRUNE_REPORT_EVENTS`].
/// Deny-unknown-fields: a report that carries anything else
/// (a URL, a path, a count for another purpose) is not this
/// report. The values are payload-free aggregates — there is
/// nothing in them a page could aim at another page.
pub fn parse_shield_pruned(body: &str) -> Option<PrunedReport> {
    if body.len() > MAX_NAV_BODY_BYTES {
        return None;
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
        bytes: u64,
        events: u64,
    }
    let raw: Raw = serde_json::from_str(body).ok()?;
    if raw.kind != "shield_pruned"
        || raw.bytes > crate::core::stats::MAX_PRUNE_REPORT_BYTES
        || raw.events > crate::core::stats::MAX_PRUNE_REPORT_EVENTS
    {
        return None;
    }
    Some(PrunedReport {
        bytes: raw.bytes,
        events: raw.events,
    })
}

/// One per-path prune count reported by the scriptlet payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneItem {
    pub path: String,
    pub count: u64,
}

/// Parse a `shield_prune` IPC body: the document-start
/// scriptlet runtime reports how many ad properties it deleted,
/// per property path, so the host can log proof the layer is
/// working. This is a *diagnostic hint only*: pages can post
/// arbitrary IPC bodies, so the parsed items feed nothing but
/// capped sample log lines — never the blocked counters, never
/// any decision. Every field is bounded here: at most 16
/// items, paths at most 256 bytes with no control characters,
/// counts clamped to the payload's own ceiling.
pub fn parse_shield_prune(body: &str) -> Option<Vec<PruneItem>> {
    if body.len() > MAX_NAV_BODY_BYTES {
        return None;
    }
    // deny_unknown_fields, like both
    // sibling report parsers (lite_chosen, shield_pruned) —
    // this was the one report shape that silently tolerated
    // extra fields.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawItem {
        p: String,
        n: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        kind: String,
        items: Vec<RawItem>,
    }
    let raw: Raw = serde_json::from_str(body).ok()?;
    if raw.kind != "shield_prune" || raw.items.len() > 16 {
        return None;
    }
    let mut out = Vec::with_capacity(raw.items.len());
    for item in raw.items {
        // The path is page-controlled text that reaches
        // pico.log verbatim.
        let path = item
            .p
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_string();
        // The cut above strips a URL's query/fragment, but a
        // forged "path" shaped like a CREDENTIALED URL
        // (`https://user:pass@host/…`) carries its secret in
        // the authority — nothing to cut — and reached
        // pico.log verbatim at the call site, breaking the
        // redactor's stated law that no log line carries
        // userinfo. An item whose path is a URL with userinfo
        // is dropped whole.
        // Reuse the navigation guard's own check: the
        // hand-split version missed the extra-separator
        // spellings (`https:////user:pass@host/`) that
        // `url_has_userinfo` was fixed for, and the
        // credential-shaped head below stops at `https:`.
        let has_url_userinfo = url_has_userinfo(&path);
        // The `://` check above misses CREDENTIAL-SHAPED
        // HEADS with no scheme —
        // `user:pass@evil.example`, `//user:pass@…`,
        // `a:b@…` all carry the same secret in the same
        // place and reached the log verbatim. Drop any
        // item whose head segment — the path with leading
        // `/`/`\` trimmed, up to the next `/`/`\` —
        // contains `@`: a JS property path's head never
        // does. (This parser feeds only the prune log
        // sample — `app::on_shield_prune` logs the items
        // and nothing else consumes them — so dropping
        // the item whole is the whole cost.)
        let head = path
            .trim_start_matches(['/', '\\'])
            .split(['/', '\\'])
            .next()
            .unwrap_or_default();
        // The head check above stops at the scheme colon:
        // `https:\\user:pass@example.com/x` (backslashes
        // where `url_has_userinfo` expects `://`) has head
        // `https:` and slipped through. Strip a leading
        // `scheme:` prefix, trim separators, and run the
        // same head-@ check on the remainder.
        let after_scheme = match path.split_once(':') {
            Some((scheme, rest))
                if !scheme.is_empty()
                    && scheme.len() <= 32
                    && scheme
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
            {
                rest
            }
            _ => path.as_str(),
        };
        let scheme_head = after_scheme
            .trim_start_matches(['/', '\\'])
            .split(['/', '\\'])
            .next()
            .unwrap_or_default();
        let has_credential_head = head.contains('@') || scheme_head.contains('@');
        if item.n == 0
            || path.is_empty()
            || path.len() > 256
            || has_url_userinfo
            || has_credential_head
            || path.chars().any(char::is_control)
        {
            continue;
        }
        out.push(PruneItem {
            path,
            count: item.n.min(100_000),
        });
    }
    Some(out)
}

/// The document-created script injected into every content
/// webview. It hooks `history.pushState`/`replaceState` and
/// listens for `popstate`/`hashchange` so same-document (SPA)
/// navigations reach Rust the moment they happen — wry page-load
/// events never fire for them. Notes are posted through wry's IPC
/// channel; the receiving handler knows which tab the webview
/// belongs to, so the script itself needs no tab identity.
///
/// Defensive by construction: everything is wrapped in try/catch,
/// it bails out in subframes and on non-http(s) pages, it posts
/// nothing if `window.ipc` is unavailable, and if anything throws
/// the page is left completely untouched.
pub const NAV_OBSERVER_SCRIPT: &str = r#"
(function () {
  try {
    if (window.top !== window.self) return;
    if (location.protocol !== "http:" && location.protocol !== "https:") return;
    if (!window.ipc || typeof window.ipc.postMessage !== "function") return;
    var last = location.href;
    function post(how) {
      try {
        window.ipc.postMessage(JSON.stringify({
          kind: "nav", how: how,
          href: location.href,
          title: document.title || ""
        }));
      } catch (e) { /* IPC unavailable: stay silent */ }
    }
    function check(how) {
      var h = location.href;
      if (h !== last) { last = h; post(how); }
    }
    var origPush = history.pushState;
    var origReplace = history.replaceState;
    if (typeof origPush === "function") {
      history.pushState = function () {
        var r = origPush.apply(this, arguments);
        check("push");
        return r;
      };
    }
    if (typeof origReplace === "function") {
      history.replaceState = function () {
        var r = origReplace.apply(this, arguments);
        check("replace");
        return r;
      };
    }
    window.addEventListener("popstate", function () { check("pop"); });
    window.addEventListener("hashchange", function () { check("pop"); });
    post("init");
  } catch (e) { /* never break the page */ }
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shield_prune_drops_extra_separator_credential_url() {
        let body = r#"{"kind":"shield_prune","items":[{"p":"https:////user:pass@example.com/x","n":1},{"p":"navigator.userAgent","n":2}]}"#;
        let items = parse_shield_prune(body).expect("parses");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, "navigator.userAgent");
    }

    #[test]
    fn ctx_pick_parses_for_every_whitelisted_id() {
        for id in super::super::ctxmenu::CTX_IDS {
            let body = format!(r#"{{"v":1,"boot":"b","req":1,"t":"ctx_pick","id":"{id}"}}"#);
            let env = parse_command(&body).expect("whitelisted id parses");
            assert_eq!(env.cmd, Command::CtxPick { id: id.to_string() });
        }
        let env = parse_command(r#"{"boot":"b","req":7,"t":"ctx_pick","id":"copy_link"}"#)
            .expect("ctx_pick parses");
        assert_eq!(env.boot, "b");
        assert_eq!(env.req, 7);
    }

    #[test]
    fn ctx_close_parses() {
        let env = parse_command(r#"{"v":1,"boot":"b","req":2,"t":"ctx_close"}"#)
            .expect("ctx_close parses");
        assert_eq!(env.cmd, Command::CtxClose);
    }

    #[test]
    fn ctx_pick_rejects_ids_the_model_cannot_emit() {
        // Unknown, stock-shaped, empty, and over-long ids are
        // all rejected at parse time — the app never sees a
        // pick it did not offer.
        for bad_id in ["save_as", "print", "bogus", "", "copy-link"] {
            let body = format!(r#"{{"boot":"b","req":1,"t":"ctx_pick","id":"{bad_id}"}}"#);
            assert!(parse_command(&body).is_err(), "id {bad_id:?} rejected");
        }
        let huge = format!(
            r#"{{"boot":"b","req":1,"t":"ctx_pick","id":"{}"}}"#,
            "x".repeat(200)
        );
        assert!(parse_command(&huge).is_err(), "oversized id rejected");
        // A missing id is not a pick either.
        assert!(parse_command(r#"{"boot":"b","req":1,"t":"ctx_pick"}"#).is_err());
    }

    #[test]
    fn tab_menu_open_and_close_parse() {
        let env = parse_command(
            r#"{"v":1,"boot":"b","req":3,"t":"tab_menu_open","tab":7,"x":120,"y":40}"#,
        )
        .expect("tab_menu_open parses");
        assert_eq!(
            env.cmd,
            Command::TabMenuOpen {
                tab: 7,
                x: 120,
                y: 40
            }
        );
        let env = parse_command(r#"{"v":1,"boot":"b","req":4,"t":"tab_menu_close"}"#)
            .expect("tab_menu_close parses");
        assert_eq!(env.cmd, Command::TabMenuClose);
        let env = parse_command(r#"{"v":1,"boot":"b","req":5,"t":"find_case_toggle"}"#)
            .expect("find_case_toggle parses");
        assert_eq!(env.cmd, Command::FindCaseToggle);
        // Missing a coordinate, an absurd coordinate, and
        // an extra field are all rejected at the gate.
        assert!(
            parse_command(r#"{"boot":"b","req":1,"t":"tab_menu_open","tab":7,"x":1}"#).is_err()
        );
        assert!(parse_command(
            r#"{"boot":"b","req":1,"t":"tab_menu_open","tab":7,"x":99999,"y":1}"#
        )
        .is_err());
        assert!(parse_command(
            r#"{"boot":"b","req":1,"t":"tab_menu_open","tab":7,"x":1,"y":2,"url":"https://e.com/"}"#
        )
        .is_err());
        assert!(parse_command(r#"{"boot":"b","req":1,"t":"tab_menu_close","tab":7}"#).is_err());
    }

    #[test]
    fn ctx_pick_rejects_unknown_fields() {
        // The unknown-field law covers
        // the new verbs: an extra field on ctx_pick — even
        // one naming a real field of another variant — is a
        // rejection, and ctx_close takes no fields at all.
        assert!(parse_command(
            r#"{"boot":"b","req":1,"t":"ctx_pick","id":"copy","url":"https://evil.example"}"#
        )
        .is_err());
        assert!(
            parse_command(r#"{"boot":"b","req":1,"t":"ctx_pick","id":"copy","tab":9}"#).is_err()
        );
        assert!(parse_command(r#"{"boot":"b","req":1,"t":"ctx_close","id":"copy"}"#).is_err());
    }

    #[test]
    fn paint_ack_round_trips_and_rejects_everything_else() {
        // The gate probe's exact shape.
        assert!(looks_like_paint_ack(r#"{"kind":"paintack","epoch":7}"#));
        assert_eq!(parse_paint_ack(r#"{"kind":"paintack","epoch":7}"#), Some(7));
        assert_eq!(parse_paint_ack(r#"{"kind":"paintack","epoch":0}"#), Some(0));
        // Wrong kind, missing epoch, non-numeric epoch,
        // unknown fields, and non-JSON all refuse.
        assert_eq!(parse_paint_ack(r#"{"kind":"nav","epoch":7}"#), None);
        assert_eq!(parse_paint_ack(r#"{"kind":"paintack"}"#), None);
        assert_eq!(parse_paint_ack(r#"{"kind":"paintack","epoch":"7"}"#), None);
        assert_eq!(
            parse_paint_ack(r#"{"kind":"paintack","epoch":7,"url":"x"}"#),
            None
        );
        assert_eq!(parse_paint_ack("paintack"), None);
        // The pre-filter does not claim sibling kinds.
        assert!(!looks_like_paint_ack(r#"{"kind":"lite_chosen"}"#));
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn shield_prune_drops_backslash_scheme_credential_url() {
        // `https:\\user:pass@...` evades url_has_userinfo
        // (no `://`) and the plain head check (head is
        // `https:`); the scheme-stripped head check drops
        // it, and its separator variants, whole.
        for p in [
            r"https:\\user:pass@example.com/x",
            r"https:\user:pass@example.com/x",
            "https:user:pass@example.com/x",
            r"https:/\user:pass@example.com/x",
        ] {
            let body = format!(
                r#"{{"kind":"shield_prune","items":[{{"p":{},"n":1}},{{"p":"navigator.userAgent","n":2}}]}}"#,
                serde_json::to_string(p).expect("json string")
            );
            let items = parse_shield_prune(&body).expect("parses");
            assert_eq!(items.len(), 1, "{p} dropped");
            assert_eq!(items[0].path, "navigator.userAgent");
        }
    }

    #[test]
    fn chrome_body_cap_covers_every_legitimate_body() {
        // The on_chrome_cmd entry cap is this 64 KiB: the
        // command parser's own cap, with the dl/nav/tab
        // bodies it also routes capped well under it, so
        // the entry refusal loses no legitimate body.
        assert_eq!(MAX_COMMAND_BODY_BYTES, 64 * 1024);
        const _: () = assert!(crate::core::dlcmd::MAX_DL_BODY_BYTES <= MAX_COMMAND_BODY_BYTES);
        const _: () = assert!(crate::core::navcmd::MAX_NAV_BODY_BYTES <= MAX_COMMAND_BODY_BYTES);
        const _: () = assert!(crate::core::tabcmd::MAX_TAB_BODY_BYTES <= MAX_COMMAND_BODY_BYTES);
        let oversize = "x".repeat(MAX_COMMAND_BODY_BYTES + 1);
        assert!(parse_command(&oversize).is_err());
    }

    #[test]
    fn userinfo_extra_separator_forms_detected() {
        assert!(url_has_userinfo("https:////user:pass@example.com/"));
        assert!(url_has_userinfo("https://user:pass@example.com/"));
        assert!(!url_has_userinfo("https://example.com/path@x"));
        assert!(!url_has_userinfo("https://example.com/"));
    }
}
