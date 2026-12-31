//! It mirrors `core::navcmd` (and through it `core::dlcmd`) in
//! shape and discipline:
//!
//! ```json
//! {"kind":"tab","action":"<kebab-verb>", ...args}
//! ```
//!
//! - The chrome sends it over the chrome transport (the
//!   `{v, boot, req}` envelope is stripped before this
//!   parser runs, and the body dedupes like every chrome
//!   command — see app.rs). No other surface exists: tab
//!   order is shell state, and only the shell's own strip
//!   may ask to change it.
//! - [`parse_tab_body`] is the ONLY parser. It is strict:
//!   `deny_unknown_fields`, a hard size cap, the kind tag
//!   must be exactly `"tab"`, and every argument is
//!   validated here so downstream code trusts the values.
//!   The [`TAB_COMMANDS`] table is the single source of
//!   truth for which verbs exist; app.rs checks
//!   `spec.allows(surface)` for every parsed body.
//!
//! ORDER OWNERSHIP: the app's `Vec<Tab>` is the one source
//! of truth for tab order. The strip is a renderer — a
//! drag names a NEIGHBOUR tab (see below) and asks; the
//! app reorders its vec with [`final_from_neighbor`] and
//! re-renders from the next snapshot. The dragged tab's
//! identity never changes, so the active tab (an id, not
//! an index) stays active and each tab's WebView follows
//! its record.
//!
//! GAP (insertion) INDICES: a drop position is a gap between
//! tabs, numbered `0..=len` — gap `g` sits BEFORE the tab
//! currently at index `g` (gap `len` is after the last tab).
//! Gaps `from` and `from + 1` are the tab's own two edges — the
//! identity.
//!
//! A gap is a position in an order the SENDER rendered — if the
//! shell's order moved between render and drop, the same gap
//! named a different landing spot and the tab landed somewhere
//! the user never pointed at. The verb now carries `before`:
//! the id of the tab the dragged tab should land immediately
//! before (absent / null = the end of the strip). Ids name the
//! same landing spot in any order, and [`final_from_neighbor`]
//! converts (ids, dragged id, neighbour id) to the final index
//! with the same remove-then-insert semantics as the gap math.

use serde::Deserialize;

use crate::core::ctxmenu::CtxItem;

/// Bodies larger than this are refused before parsing —
/// the largest legitimate body (a move with two u64s)
/// fits with room to spare.
pub const MAX_TAB_BODY_BYTES: usize = 8192;

/// Which surface a tab body arrived from. Only the chrome
/// exists today; the table keeps the dlcmd/navcmd shape
/// so a future surface is a table edit, not a redesign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabSurface {
    /// The chrome (shell) transport.
    Chrome,
}

/// Argument shape of one verb (the table and the parser
/// must agree, and a test pins it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabArgSchema {
    /// `tab` (u64) + `before` (optional neighbour tab id,
    /// u64 or null; absent/null = end of strip).
    TabBefore,
    /// `tab` (u64) + `dir` (−1 or +1).
    TabDir,
    /// `tab` (u64) only.
    TabOnly,
    NoArgs,
}

/// One row of the vocabulary table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabCommandSpec {
    pub name: &'static str,
    pub args: TabArgSchema,
    pub surfaces: &'static [TabSurface],
}

impl TabCommandSpec {
    pub fn allows(&self, surface: TabSurface) -> bool {
        self.surfaces.contains(&surface)
    }
}

use TabSurface::Chrome;

/// THE vocabulary. Order is documentation order: the
/// drag verb, the step verb (keyboard + menu), the
/// new-Pico verb (menu).
pub const TAB_COMMANDS: &[TabCommandSpec] = &[
    // Drag-to-reorder drop: move `tab` to immediately
    // before the neighbour tab `before` (named-neighbour
    // semantics in the module header; absent/null
    // `before` = the end of the strip).
    TabCommandSpec {
        name: "move",
        args: TabArgSchema::TabBefore,
        surfaces: &[Chrome],
    },
    // Move `tab` one position left (dir −1) or right
    // (dir +1), clamped at the ends — Ctrl+Shift+PageUp /
    // PageDown (which names the ACTIVE tab) and the tab
    // menu's Move Left / Move Right rows.
    TabCommandSpec {
        name: "move-step",
        args: TabArgSchema::TabDir,
        surfaces: &[Chrome],
    },
    // The tab menu's new-window action: launch a new Pico
    // process for `tab` (see [`new_pico_plan`] for when
    // the original then closes). The tab id is the ONLY
    // argument — the URL comes from the shell's own tab
    // record, never from the body.
    TabCommandSpec {
        name: "open-in-new-pico",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    // Reopen the most recently closed tab:
    // Ctrl+Shift+T in the chrome and the tab menu's
    // Reopen Closed Tab row. No arguments — the entry
    // comes from the shell's own closed-tab stack, never
    // from the body (the new-Pico verb's discipline: the
    // URL is the shell's record, not the request's).
    TabCommandSpec {
        name: "reopen-closed",
        args: TabArgSchema::NoArgs,
        surfaces: &[Chrome],
    },
    // Tab-menu verbs: each names one tab; the shell owns
    // the records they act on.
    TabCommandSpec {
        name: "close-others",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "close-right",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "duplicate",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "reload-tab",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "pin-toggle",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "mute-toggle",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
    TabCommandSpec {
        name: "bookmark-tab",
        args: TabArgSchema::TabOnly,
        surfaces: &[Chrome],
    },
];

/// Look up a verb's spec by its wire spelling.
pub fn spec_for(name: &str) -> Option<&'static TabCommandSpec> {
    TAB_COMMANDS.iter().find(|s| s.name == name)
}

/// A parsed, validated tab command. Constructed ONLY by
/// [`parse_tab_body`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabCommand {
    /// Drag-to-reorder drop: land `tab`
    /// immediately before the neighbour tab `before`;
    /// `None` = the end of the strip.
    Move {
        tab: u64,
        before: Option<u64>,
    },
    MoveStep {
        tab: u64,
        dir: i32,
    },
    OpenInNewPico {
        tab: u64,
    },
    /// Reopen the most recently closed tab from the
    /// shell's closed-tab stack.
    ReopenClosed,
    CloseOthers {
        tab: u64,
    },
    CloseRight {
        tab: u64,
    },
    Duplicate {
        tab: u64,
    },
    ReloadTab {
        tab: u64,
    },
    PinToggle {
        tab: u64,
    },
    MuteToggle {
        tab: u64,
    },
    BookmarkTab {
        tab: u64,
    },
}

impl TabCommand {
    /// The wire spelling (the log line's verb).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::MoveStep { .. } => "move-step",
            Self::OpenInNewPico { .. } => "open-in-new-pico",
            Self::ReopenClosed => "reopen-closed",
            Self::CloseOthers { .. } => "close-others",
            Self::CloseRight { .. } => "close-right",
            Self::Duplicate { .. } => "duplicate",
            Self::ReloadTab { .. } => "reload-tab",
            Self::PinToggle { .. } => "pin-toggle",
            Self::MuteToggle { .. } => "mute-toggle",
            Self::BookmarkTab { .. } => "bookmark-tab",
        }
    }

    /// The tab every verb acts on (the log line's target).
    /// `ReopenClosed` names no tab — its target is the
    /// closed-tab stack — and reports 0.
    pub fn tab(&self) -> u64 {
        match self {
            Self::Move { tab, .. }
            | Self::MoveStep { tab, .. }
            | Self::OpenInNewPico { tab }
            | Self::CloseOthers { tab }
            | Self::CloseRight { tab }
            | Self::Duplicate { tab }
            | Self::ReloadTab { tab }
            | Self::PinToggle { tab }
            | Self::MuteToggle { tab }
            | Self::BookmarkTab { tab } => *tab,
            Self::ReopenClosed => 0,
        }
    }
}

/// Why a tab body was refused. Each variant is a closed
/// log word (never body content), mirroring `NavDeny`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabDeny {
    /// Over the byte cap, or not JSON of the body shape.
    Malformed,
    /// The `kind` tag was not exactly `"tab"`.
    WrongKind,
    /// The action string names no verb in the table.
    UnknownAction,
    /// A required argument was missing or invalid
    /// (wrong key for the verb, dir not ±1, gap absurd).
    BadArgs,
}

impl TabDeny {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::WrongKind => "wrong-kind",
            Self::UnknownAction => "unknown-action",
            Self::BadArgs => "bad-args",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTab {
    kind: String,
    action: String,
    tab: Option<u64>,
    before: Option<u64>,
    dir: Option<i64>,
}

/// Parse and validate one tab body. The ONLY parser.
pub fn parse_tab_body(raw: &str) -> Result<TabCommand, TabDeny> {
    if raw.len() > MAX_TAB_BODY_BYTES {
        return Err(TabDeny::Malformed);
    }
    let parsed: RawTab = serde_json::from_str(raw).map_err(|_| TabDeny::Malformed)?;
    if parsed.kind != "tab" {
        return Err(TabDeny::WrongKind);
    }
    let spec = spec_for(&parsed.action).ok_or(TabDeny::UnknownAction)?;
    // Tab ids start at 1 — dlcmd's `require_id` has
    // always refused 0, this parser accepted it (the
    // shell's id lookup then missed and the command
    // died silently downstream). Same rule, same place
    // in the pipeline. the `before` neighbour is a tab
    // id too — the same rule covers it when present.
    if parsed.tab == Some(0) || parsed.before == Some(0) {
        return Err(TabDeny::BadArgs);
    }
    // Argument-shape enforcement against the table: each
    // verb refuses the other verbs' keys and a missing
    // value of its own. (`move`'s `before` is the one
    // OPTIONAL argument in the vocabulary: absent and
    // null both mean the end of the strip, and serde's
    // `Option` already collapses the two spellings.)
    match spec.args {
        TabArgSchema::TabBefore => {
            if parsed.tab.is_none() || parsed.dir.is_some() {
                return Err(TabDeny::BadArgs);
            }
        }
        TabArgSchema::TabDir => {
            if parsed.tab.is_none() || parsed.dir.is_none() || parsed.before.is_some() {
                return Err(TabDeny::BadArgs);
            }
        }
        TabArgSchema::TabOnly => {
            if parsed.tab.is_none() || parsed.before.is_some() || parsed.dir.is_some() {
                return Err(TabDeny::BadArgs);
            }
        }
        TabArgSchema::NoArgs => {
            if parsed.tab.is_some() || parsed.before.is_some() || parsed.dir.is_some() {
                return Err(TabDeny::BadArgs);
            }
        }
    }
    match parsed.action.as_str() {
        "move" => Ok(TabCommand::Move {
            tab: parsed.tab.unwrap_or(0),
            before: parsed.before,
        }),
        "move-step" => {
            let dir = parsed.dir.unwrap_or(0);
            if dir != -1 && dir != 1 {
                return Err(TabDeny::BadArgs);
            }
            Ok(TabCommand::MoveStep {
                tab: parsed.tab.unwrap_or(0),
                dir: dir as i32,
            })
        }
        "open-in-new-pico" => Ok(TabCommand::OpenInNewPico {
            tab: parsed.tab.unwrap_or(0),
        }),
        "reopen-closed" => Ok(TabCommand::ReopenClosed),
        "close-others" => Ok(TabCommand::CloseOthers {
            tab: parsed.tab.unwrap_or(0),
        }),
        "close-right" => Ok(TabCommand::CloseRight {
            tab: parsed.tab.unwrap_or(0),
        }),
        "duplicate" => Ok(TabCommand::Duplicate {
            tab: parsed.tab.unwrap_or(0),
        }),
        "reload-tab" => Ok(TabCommand::ReloadTab {
            tab: parsed.tab.unwrap_or(0),
        }),
        "pin-toggle" => Ok(TabCommand::PinToggle {
            tab: parsed.tab.unwrap_or(0),
        }),
        "mute-toggle" => Ok(TabCommand::MuteToggle {
            tab: parsed.tab.unwrap_or(0),
        }),
        "bookmark-tab" => Ok(TabCommand::BookmarkTab {
            tab: parsed.tab.unwrap_or(0),
        }),
        _ => Err(TabDeny::UnknownAction),
    }
}

/// Cheap routing pre-filter for chrome bodies (the
/// handler's kind dispatch): is this plausibly a tab
/// COMMAND body? Requires the `"action"` key, like the
/// nav pre-filter — the two families are told apart by
/// their `kind` values, and a body must claim BOTH the
/// tab kind and an action to route here.
pub fn looks_like_tab_body(body: &str) -> bool {
    let t = body.trim_start();
    if !t.starts_with('{') {
        return false;
    }
    let has_kind = t.contains("\"kind\"") && t.contains("\"tab\"");
    let has_action = t.contains("\"action\"");
    has_kind && has_action
}

/// The action spelling of a tab body for the log line,
/// without parsing (closed words only — the value comes
/// from the table or is `unknown`).
pub fn action_label(body: &str) -> &'static str {
    if body.len() > MAX_TAB_BODY_BYTES {
        return "unknown";
    }
    #[derive(Deserialize)]
    struct Label {
        action: Option<String>,
    }
    if let Ok(l) = serde_json::from_str::<Label>(body) {
        if let Some(a) = l.action {
            if let Some(spec) = spec_for(&a) {
                return spec.name;
            }
        }
    }
    "unknown"
}

// ---------------------------------------------------------------------------
// Reorder math (pure)
// ---------------------------------------------------------------------------

/// Convert (list length, old index, gap index) to the
/// dragged element's FINAL index. `None` when any index
/// is out of range (`from >= len`, `insert > len`).
/// Gap semantics are the module header's: gaps `from`
/// and `from + 1` are the identity.
pub fn insertion_to_final(len: usize, from: usize, insert: usize) -> Option<usize> {
    if len == 0 || from >= len || insert > len {
        return None;
    }
    Some(if insert > from { insert - 1 } else { insert })
}

/// The new order of `ids` after moving the element at
/// `from` to gap `insert` (see [`insertion_to_final`]).
/// `None` on out-of-range input; the identity order for
/// the no-op gaps.
pub fn reorder_ids(ids: &[u64], from: usize, insert: usize) -> Option<Vec<u64>> {
    let fin = insertion_to_final(ids.len(), from, insert)?;
    let mut out = ids.to_vec();
    let id = out.remove(from);
    out.insert(fin, id);
    Some(out)
}

/// The final index of the dragged tab `from_id` when it
/// must land immediately before the neighbour tab
/// `before` (`None` = the end of the strip) — the named-neighbour form of
/// [`insertion_to_final`]. Derived through the gap math
/// so the two can never disagree: the neighbour's
/// CURRENT index is the gap (the end of the strip is
/// gap `len`), and remove-then-insert does the rest —
/// including the identity cases (before the dragged tab
/// itself, or before its current right neighbour).
/// `None` when the dragged id or a named neighbour id
/// is not in `ids`.
pub fn final_from_neighbor(ids: &[u64], from_id: u64, before: Option<u64>) -> Option<usize> {
    let from = ids.iter().position(|&id| id == from_id)?;
    let gap = match before {
        None => ids.len(),
        Some(neighbour) => ids.iter().position(|&id| id == neighbour)?,
    };
    insertion_to_final(ids.len(), from, gap)
}

/// The final index for a one-step move (keyboard / menu):
/// `from + dir`, CLAMPED to the list — a step at an edge
/// is a no-op (the same index back), never a wrap (tab
/// CYCLING wraps; tab MOVING must not teleport a tab to
/// the far end). `None` for an invalid dir or index.
pub fn step_final(len: usize, from: usize, dir: i32) -> Option<usize> {
    if len == 0 || from >= len || (dir != -1 && dir != 1) {
        return None;
    }
    let next = from as i64 + i64::from(dir);
    Some(next.clamp(0, len as i64 - 1) as usize)
}

// ---------------------------------------------------------------------------
// The new-Pico decision (pure)
// ---------------------------------------------------------------------------

/// The facts about one tab the new-Pico decision is
/// allowed to see — assembled by the app from its own
/// tab record, never from the requesting body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewPicoFacts {
    /// A Pico internal page tab (start / downloads /
    /// history): its "URL" is a `pico://` spelling the
    /// new process's argv parser refuses by design.
    pub is_internal: bool,
    /// The tab's URL is a plain web URL (http/https with
    /// an origin) a new process can open from argv.
    pub is_web: bool,
    /// The tab is served by THIS process's local file
    /// server: its URL embeds this server's port + root
    /// token, which a new process does not have.
    pub is_local_server: bool,
    /// The URL carries userinfo (credentials): it must
    /// never cross a process boundary on a command line.
    pub has_userinfo: bool,
    pub has_query_secret: bool,
    /// A download capture is mid-flight on this tab (the
    /// coordinator is still awaiting its cookies): the
    /// capture's tab fate belongs to THIS process.
    pub has_pending_capture: bool,
    /// The tab's WebView failed to build: there is no
    /// live page state to "move", only a URL to retry.
    pub failed: bool,
}

/// What launching a new Pico for a tab means. The label
/// the menu shows follows the plan (see
/// [`tab_menu_items`]): only `MoveAndClose` may be
/// labelled "Move to New Window".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewPicoPlan {
    /// Plain web tab, nothing in flight: launch with the
    /// tab's URL, then close the original — a true move.
    MoveAndClose,
    /// Launch with the tab's URL, keep the original (a
    /// capture is in flight, or the tab is a failed shell
    /// whose retry state stays here).
    OpenWithUrl,
    /// Launch with NO argument (the new process opens
    /// its own start tab), keep the original — internal
    /// pages cannot be handed over by URL.
    OpenBare,
    /// Do not offer the action at all: the URL cannot
    /// leave this process (local-server token, userinfo)
    /// or names nothing openable.
    NotOffered,
}

/// Decide the new-Pico plan for one tab from its facts.
/// The order of the checks is the safety order: a URL
/// that cannot cross processes refuses outright before
/// any closable reasoning runs.
pub fn new_pico_plan(f: &NewPicoFacts) -> NewPicoPlan {
    if f.is_local_server || f.has_userinfo || f.has_query_secret {
        return NewPicoPlan::NotOffered;
    }
    if f.is_internal {
        return NewPicoPlan::OpenBare;
    }
    if !f.is_web {
        return NewPicoPlan::NotOffered;
    }
    if f.has_pending_capture || f.failed {
        return NewPicoPlan::OpenWithUrl;
    }
    NewPicoPlan::MoveAndClose
}

/// Percent-decode one parameter key. `+` decodes to a
/// space (the form-encoding rule query strings follow),
/// a `%` not followed by two hex digits stays literal,
/// and decoding repeats a bounded number of times so a
/// double-encoded key (`%2574oken`) normalizes to the
/// same key a double-decoding server reads. The result
/// is lossy UTF-8: a key that decodes to invalid bytes
/// still yields its ASCII segments for matching.
fn percent_decode_key(raw: &str) -> String {
    fn hex_val(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut current = raw.to_string();
    for _ in 0..3 {
        if !current.contains('%') && !current.contains('+') {
            break;
        }
        let bytes = current.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < bytes.len() => {
                    match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                        (Some(hi), Some(lo)) => {
                            out.push(hi * 16 + lo);
                            i += 3;
                        }
                        _ => {
                            out.push(bytes[i]);
                            i += 1;
                        }
                    }
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        let decoded = String::from_utf8_lossy(&out).into_owned();
        if decoded == current {
            break;
        }
        current = decoded;
    }
    current
}

/// Normalize one raw parameter key into its lowercase
/// segments: percent-decode first, then split on every
/// non-alphanumeric character (`_`, `-`, `.`, a decoded
/// separator, …), on camelCase boundaries
/// (`accessToken` → `access` + `token`,
/// `SAMLResponse` → `saml` + `response`,
/// `XAmzSignature` → `x` + `amz` + `signature`), and on
/// letter/digit boundaries (`token2` → `token` + `2`).
/// Segment equality — never substring — is what keeps
/// `author`, `design`, `monkey`, and `tokenize` (one
/// segment each) out of every secret list below.
fn normalized_key_segments(raw_key: &str) -> Vec<String> {
    let decoded = percent_decode_key(raw_key);
    let chars: Vec<char> = decoded.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let boundary = (c.is_uppercase()
                && (prev.is_lowercase()
                    || prev.is_numeric()
                    || (prev.is_uppercase() && next_is_lower)))
                || (c.is_numeric() && prev.is_alphabetic())
                || (c.is_alphabetic() && prev.is_numeric());
            if boundary {
                segments.push(std::mem::take(&mut current));
            }
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// The raw parameter keys a URL carries, from every
/// place parameters live: the query (after the first
/// `?` before any `#`), a fragment parameter list
/// (`#access_token=…`), a fragment route's own query
/// (`#/callback?access_token=…` — screened even when a
/// benign query precedes the fragment), a slash
/// fragment's own `key=value` segments
/// (`#/access_token=…`, `#/callback/access_token=…`),
/// and semicolon matrix parameters on a path segment
/// (`/app;jsessionid=…/page`). Parameters split on `&`
/// AND `;`; a key is the text before the parameter's
/// first `=`, and a value's presence is not required.
/// A fragment route segment with no `=` and no `;`
/// (`#/route/access_token/123`) and a plain anchor
/// (`#section`) carry no parameter list and yield no
/// keys — a route NAME that merely reads like a secret
/// word is not a parameter.
fn url_param_keys(url: &str) -> Vec<&str> {
    fn push_params<'a>(keys: &mut Vec<&'a str>, part: &'a str) {
        for param in part.split(['&', ';']) {
            if !param.is_empty() {
                keys.push(param.split('=').next().unwrap_or(param));
            }
        }
    }
    /// Matrix parameters ride after a path segment's
    /// first `;` (`app;jsessionid=…`); the segment's own
    /// name before the `;` is a route name, never a key.
    fn push_matrix_params<'a>(keys: &mut Vec<&'a str>, path: &'a str) {
        for segment in path.split('/') {
            if let Some((_, matrix)) = segment.split_once(';') {
                push_params(keys, matrix);
            }
        }
    }
    /// A slash fragment's route segments: a segment
    /// carrying `=` is a parameter list in its own right
    /// (`access_token=…`, `a=1;access_token=…`); a
    /// segment carrying only `;` is matrix parameters on
    /// a route name (`app;jsessionid=…`); a segment with
    /// neither is a plain route name and yields nothing.
    fn push_route_segment_params<'a>(keys: &mut Vec<&'a str>, route: &'a str) {
        for segment in route.split('/') {
            match segment.split_once(';') {
                Some((before, matrix)) if !before.contains('=') => {
                    push_params(keys, matrix);
                }
                _ if segment.contains('=') => push_params(keys, segment),
                _ => {}
            }
        }
    }
    let mut keys: Vec<&str> = Vec::new();
    let (head, fragment) = match url.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (url, None),
    };
    let (path, query) = match head.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (head, None),
    };
    push_matrix_params(&mut keys, path);
    if let Some(query) = query {
        push_params(&mut keys, query);
    }
    if let Some(fragment) = fragment {
        if let Some((route, route_query)) = fragment.split_once('?') {
            push_route_segment_params(&mut keys, route);
            push_params(&mut keys, route_query);
        } else if fragment.starts_with('/') {
            push_route_segment_params(&mut keys, fragment);
        } else if fragment.contains('=') {
            push_params(&mut keys, fragment);
        }
    }
    keys
}

/// Is one normalized key secret-bearing? Both screening
/// predicates share this core so they read a URL the
/// same way; `ephemeral` adds the stricter segment rule
/// described on [`has_query_secret`], which makes the
/// ephemeral predicate a strict superset of the
/// persisted one.
///
/// A key is secret when any segment equals a secret
/// word (`token`, `secret`, `signature`, `credential`,
/// `credentials`, `assertion`, `otp`, `pwd`, `passwd`,
/// `password`, `private`, `verifier`, `apikey`, `sig`,
/// `jwt`, `bearer`, `authorization`), when a segment
/// pair names one (`api` + `key`, `session` + `id` —
/// the shapes `api-key`, `x-api-key`, and `x-session-id`
/// normalize to), when the whole key matches an exact
/// shape joined (`session_id`, `saml_response`) or
/// squashed (`sessionid`, `phpsessid`, `samlresponse`,
/// `accesstoken`), or when it belongs to a presigned-URL
/// parameter family (`x-amz-*`, `x-goog-*` — every
/// member of those families rides a signed URL, so the
/// family itself is the marker, not only its
/// `signature`/`credential` members).
///
/// Benign shapes stay benign by construction: a `code`
/// segment that is not the whole key (`country_code`,
/// `promo_code`, `countryCode`), bare `key`, bare
/// `auth`, `auth_type`, `author`, and `session_duration`
/// match nothing here.
fn normalized_key_is_secret(segments: &[String], ephemeral: bool) -> bool {
    const SECRET_SEGMENTS: [&str; 19] = [
        "token",
        "secret",
        "signature",
        "credential",
        "credentials",
        "assertion",
        "otp",
        "pwd",
        "passwd",
        "password",
        "private",
        "verifier",
        "apikey",
        "sig",
        "jwt",
        "bearer",
        "authorization",
        "csrf",
        "totp",
    ];
    // The ephemeral-only segments: words that are
    // secret-bearing in a composed name only when the
    // cost of over-firing is a dropped closed-tab entry
    // or a refused command line, never a deleted
    // bookmark. This list is the one remaining
    // divergence between the two predicates.
    const EPHEMERAL_SEGMENTS: [&str; 4] = ["auth", "code", "key", "session"];
    const SECRET_JOINED: [&str; 8] = [
        "code",
        "session",
        "session_id",
        "api_key",
        "saml_response",
        "authorization",
        "key_pair_id",
        "mfa_code",
    ];
    const SECRET_SQUASHED: [&str; 27] = [
        "sessionid",
        "phpsessid",
        "jsessionid",
        "apikey",
        "apisecret",
        "samlresponse",
        "samlassertion",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "clientsecret",
        "authtoken",
        "sessiontoken",
        "privatekey",
        "codeverifier",
        // Squashed spellings of the composed credential
        // names: written as one word they normalize to a
        // single segment, so neither the segment list nor
        // the pair list above can see them — `accesskey=`,
        // `authcode=`, `passcode=` and friends rode past
        // the persisted screen whole.
        "accesskey",
        "authkey",
        "sessionkey",
        "loginkey",
        "authcode",
        "verificationcode",
        "passcode",
        "passphrase",
        "secretkey",
        "otpcode",
        "csrfmiddlewaretoken",
        "keypairid",
    ];
    if segments.is_empty() {
        return false;
    }
    // Presigned-URL parameter families.
    if segments.len() >= 3 && segments[0] == "x" && (segments[1] == "amz" || segments[1] == "goog")
    {
        return true;
    }
    if segments.iter().any(|seg| {
        SECRET_SEGMENTS.contains(&seg.as_str())
            || (ephemeral && EPHEMERAL_SEGMENTS.contains(&seg.as_str()))
    }) {
        return true;
    }
    if segments.windows(2).any(|pair| {
        (pair[0] == "api" && pair[1] == "key")
            || (pair[0] == "session" && pair[1] == "id")
            // Composed credential names whose parts are
            // benign alone (bare `key=` / `auth=` still
            // pass): the pair is the credential shape.
            || (pair[0] == "auth" && pair[1] == "code")
            || (pair[0] == "session" && pair[1] == "key")
            || (pair[0] == "access" && pair[1] == "key")
            || (pair[0] == "login" && pair[1] == "key")
            || (pair[0] == "verification" && pair[1] == "code")
    }) {
        return true;
    }
    let joined = segments.join("_");
    if SECRET_JOINED.contains(&joined.as_str()) {
        return true;
    }
    let squashed: String = segments.concat();
    // A digit suffix (`accesstoken2`) splits into its own
    // segment and defeats the exact squashed match; the
    // name with trailing digits stripped is the same
    // credential shape.
    let squashed = squashed.trim_end_matches(|c: char| c.is_ascii_digit());
    SECRET_SQUASHED.contains(&squashed)
}

/// Does this URL's query or fragment carry a
/// secret-looking parameter? The ephemeral predicate:
/// it guards things that cost nothing to drop (a
/// closed-tab entry, a URL on a new process's command
/// line), so it over-fires on composed names a
/// persisted store must keep — any `auth`, `code`,
/// `key`, or `session` segment trips it (`country_code`,
/// bare `key=`, bare `auth=`), where
/// [`has_persisted_secret`] lets those pass. Keys are
/// extracted and normalized exactly as the persisted
/// predicate extracts and normalizes them (see
/// `url_param_keys` and `normalized_key_segments`):
/// percent-decoded, camelCase-split, `;` counts as a
/// separator, and fragment-route queries are screened.
pub fn has_query_secret(url: &str) -> bool {
    url_param_keys(url)
        .iter()
        .any(|key| normalized_key_is_secret(&normalized_key_segments(key), true))
        // The ephemeral predicate is a superset of the
        // persisted one: a bare JWT trips both. (It
        // tripped only the persisted screen, so a
        // JWT-bearing URL could still ride a command
        // line / closed-tab entry.)
        || url_carries_bare_jwt(url)
        || url_path_carries_secret(url)
}

/// Does this URL carry a secret that must not PERSIST?
/// The persisted predicate: wired into the persistent
/// store, over-firing silently deletes benign bookmarks
/// on load and silently refuses new stars, so it trips
/// only on true credential shapes — the shared core in
/// `normalized_key_is_secret` without the ephemeral
/// segment list. `country_code`, `promo_code`, bare
/// `key=`, bare `auth=`, `auth_type`, `author`, and
/// `session_duration` pass; `access_token` in any
/// spelling (`accessToken`, `access%5Ftoken`,
/// `%61ccess_token`, `;`-separated, in a fragment list,
/// or in a fragment route's query) trips.
pub fn has_persisted_secret(url: &str) -> bool {
    url_param_keys(url)
        .iter()
        .any(|key| normalized_key_is_secret(&normalized_key_segments(key), false))
        || url_carries_bare_jwt(url)
        || url_path_carries_secret(url)
}

/// A credential riding in the PATH itself:
/// `/reset/<token>`, `/invite/<code>`,
/// `/auth/callback/<token>` — no parameter name for the
/// key screening to see, yet the URL is a bearer secret
/// exactly as a `?token=` URL is. Trips only on the
/// conjunction that makes it a credential shape: a
/// keyword segment (`reset`, `invite`, `token`,
/// `verify`, `confirm`, `auth`, `magic`, `password` —
/// alone or as a hyphen/camel part, `reset-password`,
/// `magic-link`, `verifyEmail`) followed by a long
/// opaque segment, or a long opaque FINAL segment with
/// a keyword anywhere before it. Ordinary slugs and
/// article paths pass: a slug is lowercase words and
/// short numbers joined by `-`/`_`, which
/// [`is_long_opaque_segment`] refuses to call opaque,
/// and a keyword with only a short or wordy neighbour
/// (`/auth/login`, `/password/help`,
/// `/invite/friends`) trips nothing. The fragment is
/// not path: SPA routes (`#/route/access_token/123`)
/// stay benign, as before.
fn url_path_carries_secret(url: &str) -> bool {
    const KEYWORDS: [&str; 18] = [
        "reset",
        "invite",
        "invitation",
        "token",
        "verify",
        "confirm",
        "confirmation",
        "activate",
        "activation",
        "recover",
        "recovery",
        "auth",
        "magic",
        "magiclink",
        "verifyemail",
        "password",
        "passwd",
        "pwd",
    ];
    let head = url.split(['?', '#']).next().unwrap_or(url);
    let path = match head.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(at) => &rest[at..],
            None => return false,
        },
        None => head,
    };
    let segments: Vec<&str> = path
        .split('/')
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.split(';').next().unwrap_or(seg))
        .collect();
    let is_keyword = |seg: &str| {
        normalized_key_segments(seg)
            .iter()
            .any(|part| KEYWORDS.contains(&part.as_str()))
    };
    // Keyword immediately followed by a long opaque value.
    if segments
        .windows(2)
        .any(|pair| is_keyword(pair[0]) && is_long_opaque_segment(pair[1], 16))
    {
        return true;
    }
    // A long opaque final segment with a keyword earlier
    // in the path (`/auth/callback/<token>`): stricter
    // length, since the keyword is not adjacent.
    match segments.split_last() {
        Some((last, before)) => {
            is_long_opaque_segment(last, 20) && before.iter().any(|seg| is_keyword(seg))
        }
        None => false,
    }
}

/// Does this path segment look like a long opaque token
/// rather than words? At least `min_len` chars of
/// token charset (alphanumerics and `-_.~+=`), carrying
/// a digit+letter or upper+lower mix, and NOT slug
/// shaped: a segment whose `-`/`_`-separated parts are
/// each pure lowercase words or pure numbers
/// (`how-to-reset-2024`, `top_10_tips`) is prose, however
/// long. Hex, UUID, and base64url tokens all carry a
/// mixed part or no separator at all, so they pass.
fn is_long_opaque_segment(raw: &str, min_len: usize) -> bool {
    // Percent-decode only: the key decoder also folds
    // `+` to a space (query convention), which would
    // blind this check to base64 tokens carrying `+`.
    let seg = {
        let bytes = raw.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => Some(hi * 16 + lo),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(byte) = decoded {
                out.push(byte);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    if seg.len() < min_len
        || !seg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'=')
        })
    {
        return false;
    }
    let has_digit = seg.bytes().any(|b| b.is_ascii_digit());
    let has_lower = seg.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = seg.bytes().any(|b| b.is_ascii_uppercase());
    if !((has_digit && (has_lower || has_upper)) || (has_lower && has_upper)) {
        return false;
    }
    let slug_shaped = seg.split(['-', '_']).all(|part| {
        !part.is_empty()
            && (part.bytes().all(|b| b.is_ascii_lowercase())
                || part.bytes().all(|b| b.is_ascii_digit()))
    });
    !slug_shaped
}

/// A JWT riding bare with no parameter name at all —
/// in the query or fragment (`#eyJ... . ... . ...`) or
/// as a path segment (`/auth/eyJ... . ... . ...`): the
/// key-based screening above cannot see it, and a token
/// in a persisted URL is a credential whatever shape it
/// wears. Strict shape only: three base64url segments,
/// the first decoding-shaped (`eyJ` is `{"` in base64url,
/// how every JWT header starts). The path scan reads
/// path segments only, never the authority, so a dotted
/// hostname is not a candidate.
fn url_carries_bare_jwt(url: &str) -> bool {
    let head = url.split(['?', '#']).next().unwrap_or(url);
    let path = match head.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(at) => &rest[at..],
            None => "",
        },
        None => head,
    };
    let tail = match url.find(['?', '#']) {
        Some(at) => &url[at + 1..],
        None => "",
    };
    path.split(['/', ';', '='])
        .chain(tail.split(['&', ';', '/', '?', '#', '=', ',']))
        .any(|part| {
            // Percent-encoded dots (`%2E`) are the same
            // token wearing URL encoding.
            let decoded;
            let part = if part.contains('%') {
                decoded = part
                    .replace("%2E", ".")
                    .replace("%2e", ".")
                    .replace("%5F", "_")
                    .replace("%5f", "_")
                    .replace("%2D", "-")
                    .replace("%2d", "-");
                decoded.as_str()
            } else {
                part
            };
            let mut segs = part.split('.');
            match (segs.next(), segs.next(), segs.next(), segs.next()) {
                (Some(head), Some(mid), Some(sig), None) => {
                    head.starts_with("eyJ")
                        && head.len() >= 10
                        && mid.len() >= 4
                        // An empty signature is the
                        // `alg: none` shape — still a token
                        // riding bare, still screened.
                        && (sig.is_empty() || sig.len() >= 8)
                        && [head, mid, sig].iter().all(|seg| {
                            seg.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        })
                }
                _ => false,
            }
        })
}

/// Assemble a tab's new-Pico facts from its URL and the shell's
/// raw observations. The assembly is pure core now; the shell
/// only gathers (`is_internal`, whether the tab holds a server
/// root id, whether that root matches the URL exactly, this
/// server's port, the capture/failed flags).
#[allow(clippy::too_many_arguments)]
pub fn new_pico_facts_for(
    url: &str,
    is_internal: bool,
    root_id_present: bool,
    root_matches_url: bool,
    server_port: Option<u16>,
    has_pending_capture: bool,
    failed: bool,
) -> NewPicoFacts {
    NewPicoFacts {
        is_internal,
        is_web: crate::core::addr::web_origin(url).is_some(),
        is_local_server: root_id_present
            || root_matches_url
            || server_port.is_some_and(|port| crate::core::server::is_served_url(url, port)),
        has_userinfo: crate::core::ipc::url_has_userinfo(url),
        has_query_secret: has_query_secret(url),
        has_pending_capture,
        failed,
    }
}

/// How many closed tabs the stack remembers. Bounded like
/// every other Pico record: a misclick undo needs the
/// last few closes, not a second history.
pub const MAX_CLOSED_TABS: usize = 10;

/// One closed tab, as recorded at close time: everything
/// a reopen needs and nothing more — the URL, the strip
/// title, and the strip index it closed from. The tab's
/// per-tab back/forward history is NOT kept: a reopen is
/// a fresh navigation to the URL, the same honesty as the
/// new-Pico move (which also transfers only the URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTabEntry {
    pub url: String,
    pub title: String,
    pub index: usize,
}

/// May this tab's URL be recorded in the closed-tab stack? The
/// screen is the new-Pico plan itself — the same credential
/// discipline that keeps a URL off a command line keeps it out
/// of the stack: local-server token URLs, userinfo URLs and
/// query/fragment-secret URLs are `NotOffered` there and are
/// never recorded here; internal pages (`OpenBare`) have no
/// openable URL to record. Only plans that carry a plain web
/// URL (`MoveAndClose`, `OpenWithUrl`) record.
pub fn closed_tab_recordable(plan: NewPicoPlan) -> bool {
    matches!(plan, NewPicoPlan::MoveAndClose | NewPicoPlan::OpenWithUrl)
}

/// The bounded, in-memory stack of recently closed tabs:
/// last closed on top, oldest evicted past the cap.
/// Pure record-keeping — the shell decides recordability
/// (via [`closed_tab_recordable`] over the tab's facts)
/// and executes reopens; this type only bounds and orders.
#[derive(Debug, Clone, Default)]
pub struct ClosedTabStack {
    entries: Vec<ClosedTabEntry>,
}

impl ClosedTabStack {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Record one closed tab on top of the stack,
    /// evicting the oldest entries past the cap.
    pub fn push(&mut self, entry: ClosedTabEntry) {
        self.entries.push(entry);
        while self.entries.len() > MAX_CLOSED_TABS {
            self.entries.remove(0);
        }
    }

    /// Take the most recently closed tab, if any.
    pub fn pop(&mut self) -> Option<ClosedTabEntry> {
        self.entries.pop()
    }

    /// Empty the stack (Clear History clears the
    /// session's revisitable closed-page list too).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Entries newest-first (tab search's recently-closed
    /// list).
    pub fn entries_newest_first(&self) -> Vec<ClosedTabEntry> {
        self.entries.iter().rev().cloned().collect()
    }
}

// ---------------------------------------------------------------------------
// The tab context menu model (pure)
// ---------------------------------------------------------------------------

/// The tab menu's item ids. NOT `core::ctxmenu::CTX_IDS`:
/// that whitelist belongs to the content menu and its
/// `ctx_pick` command. Tab-menu picks cross as tab
/// commands (`move-step` / `open-in-new-pico`); these ids
/// are the chrome renderer's row names, pinned here so
/// the model and the renderer cannot drift.
pub const TAB_MENU_MOVE_LEFT: &str = "move_left";
pub const TAB_MENU_MOVE_RIGHT: &str = "move_right";
pub const TAB_MENU_OPEN_NEW_PICO: &str = "open_new_pico";
pub const TAB_MENU_REOPEN_CLOSED: &str = "reopen_closed";
pub const TAB_MENU_CLOSE_OTHERS: &str = "close_others";
pub const TAB_MENU_CLOSE_RIGHT: &str = "close_right";
pub const TAB_MENU_DUPLICATE: &str = "duplicate";
pub const TAB_MENU_RELOAD: &str = "reload_tab";
pub const TAB_MENU_PIN: &str = "pin_toggle";
pub const TAB_MENU_MUTE: &str = "mute_toggle";
pub const TAB_MENU_BOOKMARK: &str = "bookmark_tab";

/// The tab context menu for the tab at `index` in a strip
/// of `len`, under new-Pico `plan`: Move Left / Move
/// Right (enabled only when a neighbour exists that way)
/// and — unless the plan is `NotOffered` — the new-Pico
/// row, labelled honestly for the plan: "Move to New
/// Window" only when the original will actually close;
/// "Open in New Pico" whenever it stays. Rows reuse
/// `core::ctxmenu::CtxItem` so the chrome renders both of
/// Pico's menus from one shape and `core::layout` prices
/// both with one function.
pub fn tab_menu_items(
    index: usize,
    len: usize,
    plan: NewPicoPlan,
    has_closed: bool,
) -> Vec<CtxItem> {
    let row = |id: &'static str, label: &'static str, enabled: bool| CtxItem {
        id,
        label,
        shortcut: None,
        enabled,
        sep: false,
    };
    let mut out = vec![
        row(TAB_MENU_MOVE_LEFT, "Move Left", index > 0),
        row(
            TAB_MENU_MOVE_RIGHT,
            "Move Right",
            len > 0 && index + 1 < len,
        ),
    ];
    match plan {
        NewPicoPlan::MoveAndClose => {
            out.push(CtxItem::sep());
            out.push(row(TAB_MENU_OPEN_NEW_PICO, "Move to New Window", true));
        }
        NewPicoPlan::OpenWithUrl | NewPicoPlan::OpenBare => {
            out.push(CtxItem::sep());
            out.push(row(TAB_MENU_OPEN_NEW_PICO, "Open in New Pico", true));
        }
        NewPicoPlan::NotOffered => {}
    }
    // Reopen Closed Tab: offered whenever
    // the closed-tab stack is non-empty, under every plan
    // — it acts on the stack, not on this tab. It is the
    // menu twin of Ctrl+Shift+T.
    if has_closed {
        out.push(CtxItem::sep());
        out.push(row(TAB_MENU_REOPEN_CLOSED, "Reopen Closed Tab", true));
    }
    out
}

/// The full tab menu: the base rows plus pin/mute/
/// duplicate/reload/bookmark and the close-others/
/// close-right pair. Labels reflect current state.
pub fn tab_menu_items_full(
    index: usize,
    len: usize,
    plan: NewPicoPlan,
    has_closed: bool,
    pinned: bool,
    muted: bool,
) -> Vec<CtxItem> {
    let row = |id: &'static str, label: &'static str, enabled: bool| CtxItem {
        id,
        label,
        shortcut: None,
        enabled,
        sep: false,
    };
    let mut out = vec![
        row(TAB_MENU_RELOAD, "Reload Tab", true),
        CtxItem {
            id: TAB_MENU_DUPLICATE,
            label: "Duplicate Tab",
            shortcut: Some("Alt+Shift+D"),
            enabled: true,
            sep: false,
        },
        row(
            TAB_MENU_PIN,
            if pinned { "Unpin Tab" } else { "Pin Tab" },
            true,
        ),
        row(
            TAB_MENU_MUTE,
            if muted { "Unmute Tab" } else { "Mute Tab" },
            true,
        ),
        row(TAB_MENU_BOOKMARK, "Bookmark Tab", true),
        CtxItem::sep(),
    ];
    out.extend(tab_menu_items(index, len, plan, has_closed));
    out.push(CtxItem::sep());
    out.push(row(TAB_MENU_CLOSE_OTHERS, "Close Other Tabs", len > 1));
    out.push(row(
        TAB_MENU_CLOSE_RIGHT,
        "Close Tabs to the Right",
        len > 0 && index + 1 < len,
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_complete_and_unique() {
        let mut names: Vec<&str> = TAB_COMMANDS.iter().map(|s| s.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TAB_COMMANDS.len(), "verb names unique");
        assert_eq!(TAB_COMMANDS.len(), 11, "the tab vocabulary");
        for spec in TAB_COMMANDS {
            assert_eq!(spec_for(spec.name).map(|s| s.name), Some(spec.name));
            assert!(spec.allows(TabSurface::Chrome), "{} is chrome", spec.name);
        }
    }

    #[test]
    fn parse_matrix() {
        // The drop verb names its neighbour
        // (`before`), never a bare gap.
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7,"before":9}"#),
            Ok(TabCommand::Move {
                tab: 7,
                before: Some(9)
            })
        );
        // Absent and null `before` both mean the end.
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7}"#),
            Ok(TabCommand::Move {
                tab: 7,
                before: None
            })
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7,"before":null}"#),
            Ok(TabCommand::Move {
                tab: 7,
                before: None
            })
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7,"to":2}"#),
            Err(TabDeny::Malformed)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7,"before":0}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move-step","tab":7,"dir":-1}"#),
            Ok(TabCommand::MoveStep { tab: 7, dir: -1 })
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"open-in-new-pico","tab":7}"#),
            Ok(TabCommand::OpenInNewPico { tab: 7 })
        );
        // Strictness: unknown field refused (deny_unknown_fields).
        assert_eq!(
            parse_tab_body(
                r#"{"kind":"tab","action":"move","tab":7,"to":2,"url":"https://e.com/"}"#
            ),
            Err(TabDeny::Malformed)
        );
        // Wrong kind, unknown action.
        assert_eq!(
            parse_tab_body(r#"{"kind":"nav","action":"move","tab":7,"before":2}"#),
            Err(TabDeny::WrongKind)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"teleport","tab":7}"#),
            Err(TabDeny::UnknownAction)
        );
        // Arg shape: each verb refuses the others' keys
        // and its own missing value. (`move` alone is NOT
        // here: a missing `before` is the
        // valid end-of-strip drop, pinned above.)
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","dir":1}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":7,"before":2,"dir":1}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move-step","tab":7,"before":1}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"open-in-new-pico","tab":7,"before":1}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"open-in-new-pico"}"#),
            Err(TabDeny::BadArgs)
        );
        // Dir must be exactly ±1.
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move-step","tab":7,"dir":2}"#),
            Err(TabDeny::BadArgs)
        );
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move-step","tab":7,"dir":0}"#),
            Err(TabDeny::BadArgs)
        );
        // A negative or fractional tab id is not a u64:
        // malformed at the serde layer.
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"move","tab":-1,"before":2}"#),
            Err(TabDeny::Malformed)
        );
        // Over the byte cap.
        let big = format!(
            "{{\"kind\":\"tab\",\"action\":\"move\",\"tab\":7,\"before\":2,\"pad\":\"{}\"}}",
            "a".repeat(MAX_TAB_BODY_BYTES)
        );
        assert_eq!(parse_tab_body(&big), Err(TabDeny::Malformed));
    }

    #[test]
    fn routing_prefilter_requires_kind_and_action() {
        assert!(looks_like_tab_body(
            r#"{"kind":"tab","action":"move","tab":7,"before":2}"#
        ));
        assert!(!looks_like_tab_body(r#"{"kind":"tab","tab":7}"#));
        assert!(!looks_like_tab_body(
            r#"{"kind":"nav","action":"bookmark-toggle"}"#
        ));
        assert!(!looks_like_tab_body("not json"));
    }

    #[test]
    fn insertion_math_identity_and_ends() {
        // Identity: the tab's own two gaps.
        assert_eq!(insertion_to_final(4, 1, 1), Some(1));
        assert_eq!(insertion_to_final(4, 1, 2), Some(1));
        // To the very front / very end.
        assert_eq!(insertion_to_final(4, 2, 0), Some(0));
        assert_eq!(insertion_to_final(4, 1, 4), Some(3));
        assert_eq!(insertion_to_final(4, 0, 4), Some(3));
        // Forward move: gap past `from` lands one lower.
        assert_eq!(insertion_to_final(5, 1, 4), Some(3));
        // Backward move: gap at or before `from` is literal.
        assert_eq!(insertion_to_final(5, 3, 1), Some(1));
        // The only tab: both gaps are the identity.
        assert_eq!(insertion_to_final(1, 0, 0), Some(0));
        assert_eq!(insertion_to_final(1, 0, 1), Some(0));
        // Out of range.
        assert_eq!(insertion_to_final(0, 0, 0), None);
        assert_eq!(insertion_to_final(3, 3, 0), None);
        assert_eq!(insertion_to_final(3, 0, 4), None);
    }

    #[test]
    fn reorder_ids_moves_the_element_and_nothing_else() {
        let ids = [10, 20, 30, 40];
        assert_eq!(reorder_ids(&ids, 0, 3), Some(vec![20, 30, 10, 40]));
        assert_eq!(reorder_ids(&ids, 3, 0), Some(vec![40, 10, 20, 30]));
        assert_eq!(reorder_ids(&ids, 1, 4), Some(vec![10, 30, 40, 20]));
        assert_eq!(reorder_ids(&ids, 1, 1), Some(ids.to_vec()));
        assert_eq!(reorder_ids(&ids, 1, 2), Some(ids.to_vec()));
        assert_eq!(reorder_ids(&ids, 0, 4), Some(vec![20, 30, 40, 10]));
        assert_eq!(reorder_ids(&[7], 0, 1), Some(vec![7]));
        assert_eq!(reorder_ids(&ids, 4, 0), None);
        assert_eq!(reorder_ids(&ids, 0, 5), None);
        // Every (from, gap) pair is a permutation of the input.
        for from in 0..ids.len() {
            for gap in 0..=ids.len() {
                let out = reorder_ids(&ids, from, gap).unwrap();
                let mut sorted = out.clone();
                sorted.sort_unstable();
                assert_eq!(sorted, ids.to_vec(), "from={from} gap={gap}");
                assert_eq!(out[insertion_to_final(4, from, gap).unwrap()], ids[from]);
            }
        }
    }

    #[test]
    fn final_from_neighbor_matches_remove_and_insert_before() {
        // Brute-force over every permutation
        // of four tabs, every dragged tab, every neighbour
        // (and the end): remove the dragged tab, insert it
        // immediately before the neighbour in the REMAINING
        // list (before itself = the identity; the end =
        // push), and compare the landing index.
        fn permutations(ids: &[u64]) -> Vec<Vec<u64>> {
            if ids.len() <= 1 {
                return vec![ids.to_vec()];
            }
            let mut out = Vec::new();
            for i in 0..ids.len() {
                let mut rest: Vec<u64> = ids.to_vec();
                let head = rest.remove(i);
                for mut tail in permutations(&rest) {
                    let mut p = vec![head];
                    p.append(&mut tail);
                    out.push(p);
                }
            }
            out
        }
        for ids in permutations(&[10, 20, 30, 40]) {
            for &from_id in &ids {
                let mut neighbours: Vec<Option<u64>> = ids.iter().map(|&id| Some(id)).collect();
                neighbours.push(None);
                for before in neighbours {
                    let want = {
                        let mut sim: Vec<u64> = ids.clone();
                        let from = sim.iter().position(|&id| id == from_id).unwrap();
                        sim.remove(from);
                        match before {
                            None => sim.push(from_id),
                            Some(b) if b == from_id => {
                                sim.insert(from, from_id);
                            }
                            Some(b) => {
                                let at = sim.iter().position(|&id| id == b).unwrap();
                                sim.insert(at, from_id);
                            }
                        }
                        sim.iter().position(|&id| id == from_id).unwrap()
                    };
                    assert_eq!(
                        final_from_neighbor(&ids, from_id, before),
                        Some(want),
                        "ids={ids:?} from={from_id} before={before:?}"
                    );
                }
            }
        }
        // Unknown ids name nothing.
        assert_eq!(final_from_neighbor(&[1, 2], 9, None), None);
        assert_eq!(final_from_neighbor(&[1, 2], 1, Some(9)), None);
        assert_eq!(final_from_neighbor(&[], 1, None), None);
        // The only tab, either neighbour spelling: index 0.
        assert_eq!(final_from_neighbor(&[7], 7, None), Some(0));
        assert_eq!(final_from_neighbor(&[7], 7, Some(7)), Some(0));
    }

    #[test]
    fn query_secret_segment_matching() {
        // Composed keys block on any secret SEGMENT;
        // innocent keys whose segments merely CONTAIN a
        // secret word do not.
        for u in [
            "https://example.com/cb?refresh_token=abc",
            "https://example.com/cb?id_token=abc",
            "https://example.com/cb?client_secret=abc",
            "https://example.com/dl?x-amz-signature=abc",
            "https://example.com/cb?code=abc",
            "https://example.com/cb?CODE=abc",
            "https://example.com/cb?my-credentials=abc",
            "https://example.com/app#refresh_token=abc",
        ] {
            assert!(has_query_secret(u), "{u} must block");
        }
        for u in [
            "https://example.com/?author=abc",
            "https://example.com/?design=abc",
            "https://example.com/?monkey=abc",
            "https://example.com/?signaturex=abc",
            "https://example.com/?tokenize=abc",
        ] {
            assert!(!has_query_secret(u), "{u} must NOT block");
        }
    }

    #[test]
    fn persisted_secret_benign_keys_pass() {
        for u in [
            "https://example.com/?country_code=US",
            "https://example.com/?promo_code=SAVE10",
            "https://example.com/?zip_code=90210",
            "https://example.com/?error_code=404",
            "https://example.com/?key=abc",
            "https://example.com/?auth=abc",
            "https://example.com/?auth_type=oauth",
            "https://example.com/?author=abc",
            "https://example.com/?session_duration=30",
            // SPA fragments are not parameter lists.
            "https://example.com/app#/route",
            "https://example.com/app#/route/access_token/123",
            "https://example.com/app#section",
            "https://example.com/app#access_token",
        ] {
            assert!(!has_persisted_secret(u), "{u} must NOT block persistence");
        }
        assert!(has_query_secret("https://example.com/?country_code=US"));
        assert!(has_query_secret("https://example.com/?key=abc"));
        assert!(has_query_secret("https://example.com/?auth=abc"));
    }

    #[test]
    fn persisted_secret_true_secrets_trip() {
        for u in [
            "https://example.com/cb?access_token=abc",
            "https://example.com/cb?api_key=abc",
            "https://example.com/cb?auth_token=abc",
            "https://example.com/cb?refresh_token=abc",
            "https://example.com/cb?oauth_token=abc",
            "https://example.com/cb?id_token=abc",
            "https://example.com/cb?client_secret=abc",
            "https://example.com/cb?token=abc",
            "https://example.com/cb?secret=abc",
            // Bare `code` is an OAuth authorization code.
            "https://example.com/cb?code=abc",
            "https://example.com/cb?CODE=abc",
            "https://example.com/cb?session_id=abc",
            "https://example.com/cb?session=abc",
            "https://example.com/cb?sessionid=abc",
            "https://example.com/cb?phpsessid=abc",
            "https://example.com/cb?jsessionid=abc",
            "https://example.com/cb?apikey=abc",
            "https://example.com/cb?password=abc",
            "https://example.com/cb?passwd=abc",
            "https://example.com/cb?signature=abc",
            "https://example.com/cb?sig=abc",
            "https://example.com/cb?jwt=abc",
            "https://example.com/cb?bearer=abc",
            "https://example.com/cb?authCode=abc",
            "https://example.com/cb?sessionKey=abc",
            "https://example.com/cb?access_key=abc",
            "https://example.com/cb?verification_code=123456",
            "https://example.com/app#eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart",
            "https://example.com/cb?authorization=abc",
            // OAuth implicit flow: secrets in the fragment.
            "https://example.com/app#access_token=abc&id_token=def",
            "https://example.com/app#client_secret=abc",
        ] {
            assert!(has_persisted_secret(u), "{u} must block persistence");
        }
    }

    #[test]
    fn secret_screening_normalizes_keys() {
        // Every credential shape trips BOTH predicates:
        // the ephemeral one is a superset of the
        // persisted one, and normalization (percent-
        // decoding, camelCase splitting, `;` separators,
        // fragment-route queries) is shared.
        for u in [
            "https://example.com/cb?accessToken=abc",
            "https://example.com/cb?refreshToken=abc",
            "https://example.com/cb?idToken=abc",
            "https://example.com/cb?clientSecret=abc",
            "https://example.com/cb?authToken=abc",
            "https://example.com/cb?sessionToken=abc",
            "https://example.com/cb?apiKey=abc",
            "https://example.com/cb?privateKey=abc",
            "https://example.com/cb?codeVerifier=abc",
            "https://example.com/cb?sessionId=abc",
            "https://example.com/cb?accesstoken=abc",
            "https://example.com/cb?samlresponse=abc",
            "https://example.com/cb?codeverifier=abc",
            "https://example.com/dl?my_signature=abc",
            "https://example.com/cb?credential=abc",
            "https://example.com/cb?user_credentials=abc",
            "https://example.com/cb?SAMLResponse=abc",
            "https://example.com/cb?assertion=abc",
            "https://example.com/cb?saml_assertion=abc",
            "https://example.com/cb?otp=123456",
            "https://example.com/cb?user_otp=123456",
            "https://example.com/cb?pwd=abc",
            "https://example.com/cb?user_passwd=abc",
            "https://example.com/cb?user_password=abc",
            "https://example.com/cb?private_key=abc",
            "https://example.com/cb?code_verifier=abc",
            "https://example.com/cb?verifier=abc",
            "https://example.com/cb?api-key=abc",
            "https://example.com/cb?x-api-key=abc",
            "https://example.com/cb?x_apikey=abc",
            "https://example.com/cb?APIKEY=abc",
            // Presigned-URL parameter families: every
            // member trips, not only signature/credential.
            "https://example.com/dl?X-Amz-Signature=abc",
            "https://example.com/dl?X-Amz-Credential=abc",
            "https://example.com/dl?X-Amz-Security-Token=abc",
            "https://example.com/dl?X-Amz-Algorithm=abc",
            "https://example.com/dl?X-Amz-Expires=3600",
            "https://example.com/dl?X-Goog-Signature=abc",
            "https://example.com/dl?X-Goog-Credential=abc",
            "https://example.com/dl?X-Goog-Expires=3600",
            "https://example.com/dl?GoogleAccessId=abc&Signature=def",
            // Percent-encoded keys, single and double.
            "https://example.com/cb?%74oken=abc",
            "https://example.com/cb?access%5Ftoken=abc",
            "https://example.com/cb?%61ccess_token=abc",
            "https://example.com/cb?%2574oken=abc",
            // `;` separates parameters like `&` does.
            "https://example.com/cb?a=1;access_token=abc",
            "https://example.com/cb?a=1;token=abc",
            "https://example.com/app#a=1;access_token=abc",
            // Fragment-route callback queries, with and
            // without a benign query before the fragment.
            "https://example.com/app#/callback?access_token=abc",
            "https://example.com/app?x=1#/callback?access_token=abc",
            "https://example.com/app#/callback?code=abc",
        ] {
            assert!(has_persisted_secret(u), "{u} must block persistence");
            assert!(has_query_secret(u), "{u} must block ephemeral use");
        }
        // Benign shapes pass the persisted predicate
        // under normalization too.
        for u in [
            "https://example.com/?countryCode=US",
            "https://example.com/?promoCode=SAVE10",
            "https://example.com/?sessionDuration=30",
            "https://example.com/?authType=oauth",
            "https://example.com/?privacy=1",
            "https://example.com/app#/callback?next=/home",
            "https://example.com/app?x=1#/callback?country_code=US",
            "https://example.com/app#/route/access_token/123",
            "https://example.com/?design=abc",
            "https://example.com/?monkey=abc",
            "https://example.com/?tokenize=abc",
            "https://example.com/?signaturex=abc",
        ] {
            assert!(!has_persisted_secret(u), "{u} must NOT block persistence");
        }
    }

    #[test]
    fn secret_screening_covers_slash_fragments_and_matrix_params() {
        // A slash fragment can carry a parameter list as
        // its own segment, and a path segment can carry
        // matrix parameters after a `;`. Both shapes held
        // real credentials past both predicates.
        for u in [
            "https://example.com/#/access_token=abc",
            "https://example.com/app#/callback/access_token=abc",
            "https://example.com/app#/a=1;access_token=abc",
            "https://example.com/app#/app;jsessionid=abc/page",
            "https://example.com/app;jsessionid=abc/page",
            "https://example.com/app;v=2;jsessionid=abc/page",
            "https://example.com/app;jsessionid=abc",
            "https://example.com/app;session_id=abc/page?x=1",
        ] {
            assert!(has_persisted_secret(u), "{u} must block persistence");
            assert!(has_query_secret(u), "{u} must block ephemeral use");
        }
        // Benign route names and benign parameters in the
        // same shapes stay clean: a segment that merely
        // reads like a secret word, with no `=` and no
        // `;`, is a route name, not a parameter.
        for u in [
            "https://example.com/app#/route/access_token/123",
            "https://example.com/app#/route/token",
            "https://example.com/app#/search/country_code=US",
            "https://example.com/app#/route;section=2",
            "https://example.com/app;v=2/page",
            "https://example.com/app;session_duration=30/page",
            "https://example.com/token;v=2/page",
        ] {
            assert!(!has_persisted_secret(u), "{u} must NOT block persistence");
        }
    }

    #[test]
    fn step_final_clamps_at_the_ends_and_never_wraps() {
        assert_eq!(step_final(4, 1, -1), Some(0));
        assert_eq!(step_final(4, 1, 1), Some(2));
        assert_eq!(step_final(4, 0, -1), Some(0), "left edge: no-op");
        assert_eq!(step_final(4, 3, 1), Some(3), "right edge: no-op");
        assert_eq!(step_final(1, 0, 1), Some(0), "the only tab");
        assert_eq!(step_final(4, 1, 0), None);
        assert_eq!(step_final(4, 1, 2), None);
        assert_eq!(step_final(0, 0, 1), None);
        assert_eq!(step_final(4, 4, 1), None);
    }

    fn facts() -> NewPicoFacts {
        NewPicoFacts {
            is_internal: false,
            is_web: true,
            is_local_server: false,
            has_userinfo: false,
            has_query_secret: false,
            has_pending_capture: false,
            failed: false,
        }
    }

    #[test]
    fn new_pico_plan_matrix() {
        // The plain web tab: a true move.
        assert_eq!(new_pico_plan(&facts()), NewPicoPlan::MoveAndClose);
        // Mid-capture or failed: open, but keep the original.
        let mut f = facts();
        f.has_pending_capture = true;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::OpenWithUrl);
        let mut f = facts();
        f.failed = true;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::OpenWithUrl);
        // Internal pages hand over nothing: bare launch.
        let mut f = facts();
        f.is_internal = true;
        f.is_web = false;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::OpenBare);
        // A local-server URL or a credentialed URL never
        // crosses — even when everything else is plain.
        let mut f = facts();
        f.is_local_server = true;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::NotOffered);
        let mut f = facts();
        f.has_userinfo = true;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::NotOffered);
        // Not web, not internal: nothing openable.
        let mut f = facts();
        f.is_web = false;
        assert_eq!(new_pico_plan(&f), NewPicoPlan::NotOffered);
    }

    #[test]
    fn tab_menu_items_labels_follow_the_plan() {
        let ids = |items: &[CtxItem]| items.iter().map(|i| i.id).collect::<Vec<_>>();
        // Middle tab, closable: both moves enabled, the
        // honest "Move to New Window" label.
        let items = tab_menu_items(1, 3, NewPicoPlan::MoveAndClose, false);
        assert_eq!(
            ids(&items),
            [
                TAB_MENU_MOVE_LEFT,
                TAB_MENU_MOVE_RIGHT,
                "",
                TAB_MENU_OPEN_NEW_PICO
            ]
        );
        assert_eq!(items[3].label, "Move to New Window");
        assert!(items.iter().all(|i| i.enabled || i.sep));
        // Keep-the-original plans: "Open in New Pico".
        for plan in [NewPicoPlan::OpenWithUrl, NewPicoPlan::OpenBare] {
            let items = tab_menu_items(1, 3, plan, false);
            assert_eq!(items[3].label, "Open in New Pico", "{plan:?}");
        }
        // NotOffered: no new-Pico row at all, no separator.
        let items = tab_menu_items(1, 3, NewPicoPlan::NotOffered, false);
        assert_eq!(ids(&items), [TAB_MENU_MOVE_LEFT, TAB_MENU_MOVE_RIGHT]);
        // Edges: the outward move disables, never vanishes.
        let items = tab_menu_items(0, 3, NewPicoPlan::MoveAndClose, false);
        assert!(!items[0].enabled && items[1].enabled);
        let items = tab_menu_items(2, 3, NewPicoPlan::MoveAndClose, false);
        assert!(items[0].enabled && !items[1].enabled);
        // The only tab: both moves disabled, open still offered.
        let items = tab_menu_items(0, 1, NewPicoPlan::MoveAndClose, false);
        assert!(!items[0].enabled && !items[1].enabled && items[3].enabled);
    }

    #[test]
    fn reopen_closed_parses_with_no_args_and_refuses_any() {
        assert_eq!(
            parse_tab_body(r#"{"kind":"tab","action":"reopen-closed"}"#),
            Ok(TabCommand::ReopenClosed)
        );
        // Any argument key is a forgery shape for this
        // verb: the entry comes from the shell's stack.
        for body in [
            r#"{"kind":"tab","action":"reopen-closed","tab":7}"#,
            r#"{"kind":"tab","action":"reopen-closed","before":7}"#,
            r#"{"kind":"tab","action":"reopen-closed","dir":1}"#,
        ] {
            assert_eq!(parse_tab_body(body), Err(TabDeny::BadArgs), "{body}");
        }
        assert_eq!(TabCommand::ReopenClosed.name(), "reopen-closed");
        assert_eq!(TabCommand::ReopenClosed.tab(), 0);
    }

    #[test]
    fn closed_stack_is_bounded_and_lifo() {
        let mut stack = ClosedTabStack::new();
        assert!(stack.is_empty());
        assert_eq!(stack.pop(), None);
        for i in 0..(MAX_CLOSED_TABS + 3) {
            stack.push(ClosedTabEntry {
                url: format!("https://example.test/{i}"),
                title: format!("t{i}"),
                index: i,
            });
        }
        assert_eq!(stack.len(), MAX_CLOSED_TABS);
        // The newest is on top; the oldest three were
        // evicted by the cap.
        let top = stack.pop().expect("top");
        assert_eq!(
            top.url,
            format!("https://example.test/{}", MAX_CLOSED_TABS + 2)
        );
        let mut last = top;
        while let Some(e) = stack.pop() {
            last = e;
        }
        assert_eq!(last.url, "https://example.test/3");
        assert!(stack.is_empty());
    }

    #[test]
    fn closed_stack_screen_follows_the_new_pico_plan() {
        // Only plans carrying a plain web URL record.
        assert!(closed_tab_recordable(NewPicoPlan::MoveAndClose));
        assert!(closed_tab_recordable(NewPicoPlan::OpenWithUrl));
        // Internal pages have no openable URL; NotOffered
        // is the credential screen (local-server token,
        // userinfo, query/fragment secret).
        assert!(!closed_tab_recordable(NewPicoPlan::OpenBare));
        assert!(!closed_tab_recordable(NewPicoPlan::NotOffered));
        // The screen's inputs, end to end: a query-secret
        // URL plans NotOffered and so never records.
        let mut f = facts();
        f.has_query_secret = true;
        assert!(!closed_tab_recordable(new_pico_plan(&f)));
    }

    #[test]
    fn tab_menu_offers_reopen_only_with_a_nonempty_stack() {
        let ids = |items: &[CtxItem]| items.iter().map(|i| i.id).collect::<Vec<_>>();
        // Empty stack: the menu is exactly what it was.
        let items = tab_menu_items(1, 3, NewPicoPlan::NotOffered, false);
        assert_eq!(ids(&items), [TAB_MENU_MOVE_LEFT, TAB_MENU_MOVE_RIGHT]);
        // Non-empty: the row appears under EVERY plan,
        // after a separator, enabled.
        for plan in [
            NewPicoPlan::MoveAndClose,
            NewPicoPlan::OpenWithUrl,
            NewPicoPlan::OpenBare,
            NewPicoPlan::NotOffered,
        ] {
            let items = tab_menu_items(1, 3, plan, true);
            let last = items.last().expect("reopen row");
            assert_eq!(last.id, TAB_MENU_REOPEN_CLOSED, "{plan:?}");
            assert_eq!(last.label, "Reopen Closed Tab");
            assert!(last.enabled);
            assert!(items[items.len() - 2].sep, "{plan:?}");
        }
    }

    #[test]
    fn bare_jwt_and_squashed_secret_names_trip_both_screens() {
        // A bare JWT — fragment, query, or path segment —
        // trips the ephemeral screen too, not only the
        // persisted one.
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart";
        for u in [
            format!("https://example.com/app#{jwt}"),
            format!("https://example.com/cb?{jwt}"),
            format!("https://example.com/auth/{jwt}"),
            format!("https://example.com/{jwt}/callback"),
        ] {
            assert!(has_query_secret(&u), "{u} must block ephemeral use");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
        }
        // `alg: none` shape: empty signature still trips,
        // including comma-separated in the tail.
        let none_jwt = "eyJhbGciOiJub25lIn0.eyJzdWIiOiIxIn0.";
        for u in [
            format!("https://example.com/app#{none_jwt}"),
            format!("https://example.com/cb?x=1,{none_jwt}"),
            format!("https://example.com/cb?{jwt},other=1"),
        ] {
            assert!(has_query_secret(&u), "{u} must block ephemeral use");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
        }
        // Squashed credential names, one word each: the
        // persisted screen must catch every spelling.
        for name in [
            "accesskey",
            "authkey",
            "sessionkey",
            "loginkey",
            "authcode",
            "verificationcode",
            "passcode",
            "passphrase",
            "secretkey",
            "otpcode",
        ] {
            let u = format!("https://example.com/cb?{name}=abc123");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
            assert!(has_query_secret(&u), "{u} must block ephemeral use");
        }
        // Legit neighbours pass both screens: dotted
        // hosts/paths that are not JWT-shaped, and keys
        // that merely contain a credential word.
        for u in [
            "https://www.example.com/releases/v1.2.3/notes",
            "https://example.com/files/report.2024.final.pdf",
            "https://example.com/?monkey=abc&keyboard=us",
            "https://example.com/?passage=abc&secretary=abc",
            "https://example.com/?country_code=US&author=abc",
            "https://example.com/articles/how-to-choose-a-passphrase",
        ] {
            assert!(!has_persisted_secret(u), "{u} must NOT block persistence");
        }
        for u in [
            "https://www.example.com/releases/v1.2.3/notes",
            "https://example.com/?monkey=abc&keyboard=us",
            "https://example.com/?passage=abc&secretary=abc",
        ] {
            assert!(!has_query_secret(u), "{u} must NOT block ephemeral use");
        }
    }

    #[test]
    fn secret_screen_digit_suffix_encoded_jwt_and_path_keywords() {
        // Digit-suffixed squashed names: the digit boundary
        // splits `accesstoken2` into [accesstoken, 2], which
        // the exact squashed list never matched.
        for name in ["accesstoken2", "sessionid2", "clientsecret2", "apikey2"] {
            let u = format!("https://example.com/cb?{name}=abc123");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
        }
        // Composed credential names from real frameworks /
        // signed-URL families.
        for name in [
            "csrfmiddlewaretoken",
            "csrf_token",
            "_csrf",
            "Key-Pair-Id",
            "totp",
            "mfa_code",
        ] {
            let u = format!("https://example.com/cb?{name}=abc123");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
        }
        // Percent-encoded JWT dots evaded the bare-JWT scan.
        let jwt = "eyJhbGciOiJIUzI1NiJ9%2EeyJzdWIiOiIxIn0%2Esignaturepart";
        for u in [
            format!("https://example.com/app#{jwt}"),
            format!("https://example.com/auth/{jwt}"),
        ] {
            assert!(has_persisted_secret(&u), "{u} must block persistence");
            assert!(has_query_secret(&u), "{u} must block ephemeral use");
        }
        // Path keyword spellings that normalize to one
        // segment or were missing from the keyword list.
        let opaque = "aB3dF6hJ9kL2mN5pQ8rS";
        for kw in [
            "magiclink",
            "verifyemail",
            "invitation",
            "activate",
            "confirmation",
            "recover",
        ] {
            let u = format!("https://example.com/{kw}/{opaque}");
            assert!(has_persisted_secret(&u), "{u} must block persistence");
        }
        // Benign neighbours still pass the persisted screen.
        for u in [
            "https://example.com/?country_code=US&promo_code=x",
            "https://example.com/?session_duration=30&author=abc",
            "https://example.com/invitation/friends",
            "https://example.com/activate/how-to-activate-your-account",
            "https://example.com/articles/recover-your-password-safely",
        ] {
            assert!(!has_persisted_secret(u), "{u} must NOT block persistence");
        }
    }
}
