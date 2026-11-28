//! Start-page action dispatch — the SINGLE decision point for
//! every start-page gesture (carried into v22
//! unchanged in semantics).
//!
//! The start page offers four privileged gestures: open a recent
//! file, open the file picker, open a detected local service, and
//! open one of the author's social pages. The design rules:
//!
//! - **Two transports, one dispatch.** Clicks travel primarily as
//!   `window.ipc` messages and fall back to legacy `pico://…`
//!   anchor navigations when `window.ipc` is unavailable. Both
//!   transports parse into the same [`RawAction`] and are decided
//!   by the same [`dispatch`] — there is no second gate.
//! - **The gate is explicit state.** The caller supplies a
//!   [`Requester`] (is this webview the start tab? what page is
//!   it showing right now?) and [`dispatch`] requires BOTH. A
//!   start tab that has navigated away, and any other tab
//!   regardless of what it shows, are denied — and the gate runs
//!   BEFORE transport parsing, so a hostile page cannot probe
//!   the parser through a denied request.
//! - **Pure and total.** No I/O, no panics; every input produces
//!   a typed [`Decision`], and the app layer logs each one —
//!   silent action death is the historical bug being defended
//!   against, so the decision IS the log line.
//! - **Social destinations are enum-only** ([`SocialSite`]): no
//!   URL for them ever crosses either transport.
//!
//! v22 adds [`is_action_url`] here (it lived as an ad-hoc helper
//! in v21's app layer): the new-window router needs the same
//! classification, and classifications belong with the dispatch.
//!
//! v24 adds the recents-management gestures through the SAME
//! dispatch: `recent-remove` (per-row ×),
//! `recents-clear`, and `recents-visibility` (hide/show the
//! section). Same gate, same transports, same one-log-line law —
//! new action kinds, no new gate.
//!
//! 0.30 adds `stats-reset` (the savings band's Reset control)
//! the same way: zeroing the user's own statistics
//! is a privileged gesture exactly like clearing recents, so
//! it rides this dispatch and no other path exists.

use std::path::PathBuf;

use serde::Deserialize;

use crate::core::addr::{normalize_pico_url, web_origin, START_URL};
use crate::core::ipc::SocialSite;
use crate::core::navcmd::HISTORY_URL;

/// Hard cap on an action IPC body. The largest legitimate body is
/// a service-open carrying one localhost URL.
pub const MAX_ACTION_BODY_BYTES: usize = 4096;
/// Hard cap on a service URL carried by an action.
pub const MAX_SERVICE_URL_BYTES: usize = 2048;

/// How an action request arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionSource {
    /// An anchor navigation to a `pico://…` action URL (legacy
    /// fallback transport), or a web URL clicked on the start
    /// page (a service card whose IPC path was unavailable).
    Url(String),
    /// A `window.ipc` message body from the start page's script.
    Ipc(String),
}

/// Who is asking. Assembled by the app layer from its own tab
/// state — never from anything the requesting page supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requester {
    /// True when the requesting webview is the start tab.
    pub is_start_tab: bool,
    /// ROUND 3 (history background-open): true when the
    /// requesting webview is one of Pico's own internal-page
    /// tabs (the start tab or the history tab, by the app's
    /// own tab flags — never from page-supplied data). Such
    /// a requester may post `service` actions ONLY (see
    /// [`dispatch`]); every other action kind still requires
    /// the full start-tab + start-page gate.
    pub is_internal_tab: bool,
    /// The requesting tab's current URL as tracked by the app
    /// (normalized `pico://` form).
    pub current_url: String,
}

/// An action request after transport parsing, before the
/// semantic checks (index range, service-URL allowlist).
#[derive(Debug, Clone, PartialEq, Eq)]
enum RawAction {
    PickFile,
    Recent(String),
    Social(String),
    Service(String),
    /// v24: remove the recent at this (stringly) index.
    RecentRemove(String),
    /// v24: empty the recents list.
    RecentsClear,
    /// v24: set the Recents section's persisted visibility.
    RecentsVisibility(bool),
    /// 0.30: zero the savings book (band's Reset control).
    StatsReset,
}

/// Why an action was denied. Each variant is one log word; the
/// set is closed so a denial is always classifiable from
/// pico.log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    NotStartTab,
    NotOnStartPage,
    Malformed,
    UnknownAction,
    RecentOutOfRange,
    BadServiceUrl,
    UnknownSocialSite,
}

impl DenyReason {
    /// Stable log spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            DenyReason::NotStartTab => "not-start-tab",
            DenyReason::NotOnStartPage => "not-on-start-page",
            DenyReason::Malformed => "malformed",
            DenyReason::UnknownAction => "unknown-action",
            DenyReason::RecentOutOfRange => "recent-out-of-range",
            DenyReason::BadServiceUrl => "bad-service-url",
            DenyReason::UnknownSocialSite => "unknown-social-site",
        }
    }
}

/// The one decision every start-page action funnels into. The
/// app layer executes exactly this and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    OpenRecent(PathBuf),
    OpenPicker,
    OpenService(String),
    OpenSocial(SocialSite),
    /// v24: remove the recent at this index (range-checked
    /// against the same list snapshot the page rendered from).
    RemoveRecent(usize),
    /// v24: empty the recents list.
    ClearRecents,
    /// v24: persist the Recents section's visibility.
    SetRecentsHidden(bool),
    /// 0.30: zero the savings book (lifetime, session, ledger).
    ResetStats,
    Deny(DenyReason),
}

/// True when `url` names a start-page ACTION (as opposed to a
/// document): the pick-file, recent, and social families, in
/// either the canonical `pico://` spelling or wry's folded
/// `https://pico.…` spelling. Used by the navigation handlers and
/// the new-window router: an action URL must only ever be decided
/// by [`dispatch`], never loaded or tab-opened directly.
pub fn is_action_url(url: &str) -> bool {
    let u = normalize_pico_url(url);
    let base = u.split(['?', '#']).next().unwrap_or("");
    let base = base.strip_suffix('/').unwrap_or(base);
    base == "pico://pick-file"
        || base == "pico://recent"
        || base.starts_with("pico://recent/")
        || base == "pico://social"
        || base.starts_with("pico://social/")
        || base == "pico://recent-remove"
        || base.starts_with("pico://recent-remove/")
        || base == "pico://recents-clear"
        || base == "pico://recents-visibility"
        || base.starts_with("pico://recents-visibility/")
        || base == "pico://stats-reset"
}

/// Best-effort action-kind label for the log line, derived from
/// the source alone (used even when the decision is a denial).
pub fn kind_label(source: &ActionSource) -> &'static str {
    match source {
        ActionSource::Url(u) => {
            let u = normalize_pico_url(u);
            if u.starts_with("pico://pick-") {
                "pick-file"
            } else if u.starts_with("pico://recent-remove") {
                "recent-remove"
            } else if u.starts_with("pico://recents-clear") {
                "recents-clear"
            } else if u.starts_with("pico://recents-visibility") {
                "recents-visibility"
            } else if u.starts_with("pico://stats-reset") {
                "stats-reset"
            } else if u.starts_with("pico://recent/") {
                "recent"
            } else if u.starts_with("pico://social/") {
                "social"
            } else if web_origin(&u).is_some() {
                "service"
            } else {
                "unknown"
            }
        }
        ActionSource::Ipc(body) => {
            // Substring scan is enough for a label; the real parse
            // happens in dispatch and its result is what is logged
            // as the decision.
            if body.contains("\"pick-file\"") {
                "pick-file"
            } else if body.contains("\"recent-remove\"") {
                "recent-remove"
            } else if body.contains("\"recents-clear\"") {
                "recents-clear"
            } else if body.contains("\"recents-visibility\"") {
                "recents-visibility"
            } else if body.contains("\"stats-reset\"") {
                "stats-reset"
            } else if body.contains("\"recent\"") {
                "recent"
            } else if body.contains("\"social\"") {
                "social"
            } else if body.contains("\"service\"") {
                "service"
            } else {
                "unknown"
            }
        }
    }
}

/// True when an IPC body *claims* to be a start-page action (its
/// `kind` field is `"action"`). The content IPC handler routes
/// such bodies to [`dispatch`] instead of the navigation-note
/// parser; the two families are disjoint by `kind`, and anything
/// misrouted is still decided by the gate.
pub fn looks_like_action(body: &str) -> bool {
    if body.len() > MAX_ACTION_BODY_BYTES {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    v.get("kind").and_then(|k| k.as_str()) == Some("action")
}

/// Polish F1 (UX): how a start-page open should land —
/// derived from the click's modifiers, forwarded by
/// `postAction` as the IPC body's `open` field. The legacy
/// URL transport carries no modifiers, so it is always
/// [`OpenMode::SameTab`] (the anchor's own navigation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// Plain click on a start-page element that today
    /// navigates/opens in the foreground path the app
    /// already uses for it (service/social: a foreground new
    /// tab; recent: the open_path path).
    Foreground,
    /// Ctrl+click / middle-click: open a NEW tab and do NOT
    /// activate it.
    Background,
    /// No open disposition requested (management gestures,
    /// legacy URL transport).
    SameTab,
}

/// The open disposition for one action source (polish F1).
/// Pure string discipline like the rest of this module: an
/// `open` field outside the vocabulary is ignored here and
/// refused in `parse_ipc`.
pub fn open_mode(source: &ActionSource) -> OpenMode {
    match source {
        ActionSource::Url(_) => OpenMode::SameTab,
        ActionSource::Ipc(body) => {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
                return OpenMode::SameTab;
            };
            match v.get("open").and_then(|o| o.as_str()) {
                Some("background") => OpenMode::Background,
                Some("foreground") => OpenMode::Foreground,
                _ => OpenMode::SameTab,
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IpcAction {
    kind: String,
    action: String,
    /// Polish F1: the click's open disposition
    /// ("foreground" | "background"), when the page sent one.
    #[serde(default)]
    open: Option<String>,
    #[serde(default)]
    index: Option<serde_json::Value>,
    #[serde(default)]
    site: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    hidden: Option<bool>,
}

/// The `index` field shared by `recent` and `recent-remove`: a
/// JSON number, or a short string carrying one.
fn ipc_index(raw: &IpcAction) -> Result<String, DenyReason> {
    let idx = raw.index.clone().ok_or(DenyReason::Malformed)?;
    match idx.as_u64() {
        Some(n) => Ok(n.to_string()),
        // A string index is accepted too — the range and
        // parse checks downstream are identical either way.
        None => match idx.as_str() {
            Some(s) if !s.is_empty() && s.len() <= 20 => Ok(s.to_string()),
            _ => Err(DenyReason::Malformed),
        },
    }
}

fn parse_ipc(body: &str) -> Result<RawAction, DenyReason> {
    if body.len() > MAX_ACTION_BODY_BYTES {
        return Err(DenyReason::Malformed);
    }
    // Family strictness parity (research 10 §3.3): duplicate
    // top-level keys are rejected before serde can collapse
    // them last-wins, exactly as `parse_command` does, and
    // `IpcAction` denies unknown fields like its sibling
    // parsers (dlcmd/tabcmd/navcmd).
    if crate::core::ipc::json_object_has_duplicate_keys(body) {
        return Err(DenyReason::Malformed);
    }
    let raw: IpcAction = serde_json::from_str(body).map_err(|_| DenyReason::Malformed)?;
    if raw.kind != "action" {
        return Err(DenyReason::Malformed);
    }
    // Polish F1: an `open` disposition outside the vocabulary
    // is malformed, never silently a foreground open.
    if let Some(open) = raw.open.as_deref() {
        if !matches!(open, "foreground" | "background") {
            return Err(DenyReason::Malformed);
        }
    }
    match raw.action.as_str() {
        "pick-file" => Ok(RawAction::PickFile),
        "recent" => Ok(RawAction::Recent(ipc_index(&raw)?)),
        "recent-remove" => Ok(RawAction::RecentRemove(ipc_index(&raw)?)),
        "recents-clear" => Ok(RawAction::RecentsClear),
        "stats-reset" => Ok(RawAction::StatsReset),
        "recents-visibility" => Ok(RawAction::RecentsVisibility(
            raw.hidden.ok_or(DenyReason::Malformed)?,
        )),
        "social" => Ok(RawAction::Social(raw.site.ok_or(DenyReason::Malformed)?)),
        "service" => Ok(RawAction::Service(raw.url.ok_or(DenyReason::Malformed)?)),
        _ => Err(DenyReason::UnknownAction),
    }
}

fn parse_url(raw: &str) -> Result<RawAction, DenyReason> {
    let url = normalize_pico_url(raw);
    let base = url.split(['?', '#']).next().unwrap_or("");
    let base = base.strip_suffix('/').unwrap_or(base);
    if base == "pico://pick-file" {
        return Ok(RawAction::PickFile);
    }
    if base == "pico://recents-clear" {
        return Ok(RawAction::RecentsClear);
    }
    if base == "pico://stats-reset" {
        return Ok(RawAction::StatsReset);
    }
    if base == "pico://recent"
        || base == "pico://social"
        || base == "pico://recent-remove"
        || base == "pico://recents-visibility"
    {
        // The family is named but its argument segment is missing
        // entirely — malformed, not merely unknown.
        return Err(DenyReason::Malformed);
    }
    if let Some(rest) = base.strip_prefix("pico://recent-remove/") {
        let seg = rest.split('/').next().unwrap_or("");
        if seg.is_empty() {
            return Err(DenyReason::Malformed);
        }
        return Ok(RawAction::RecentRemove(seg.to_string()));
    }
    if let Some(rest) = base.strip_prefix("pico://recents-visibility/") {
        let seg = rest.split('/').next().unwrap_or("");
        return match seg {
            "hide" => Ok(RawAction::RecentsVisibility(true)),
            "show" => Ok(RawAction::RecentsVisibility(false)),
            _ => Err(DenyReason::Malformed),
        };
    }
    if let Some(rest) = base.strip_prefix("pico://recent/") {
        let seg = rest.split('/').next().unwrap_or("");
        if seg.is_empty() {
            return Err(DenyReason::Malformed);
        }
        return Ok(RawAction::Recent(seg.to_string()));
    }
    if let Some(rest) = base.strip_prefix("pico://social/") {
        let seg = rest.split('/').next().unwrap_or("");
        if seg.is_empty() {
            return Err(DenyReason::Malformed);
        }
        return Ok(RawAction::Social(seg.to_string()));
    }
    if url.starts_with("pico://") {
        // Any other internal URL is not an action (the start and
        // chrome documents are served by the protocol handler and
        // never decided here).
        return Err(DenyReason::UnknownAction);
    }
    if web_origin(&url).is_some() {
        return Ok(RawAction::Service(url));
    }
    Err(DenyReason::Malformed)
}

/// Decide one start-page action. Pure: the same inputs always
/// give the same decision; `tests/action_tests.rs` pins the full
/// requester × action grid for both transports.
pub fn dispatch(source: &ActionSource, requester: &Requester, recents: &[String]) -> Decision {
    // The gate comes first and is conjunctive: start tab AND
    // start page. Transport parsing of a denied request never
    // runs, so a hostile page cannot probe the parser through
    // this path.
    //
    // ROUND 3 (history background-open): ONE widening. The
    // history page posts the same `service` action (with
    // open:"background" for Ctrl/middle-click) as the start
    // page, so a requester tab showing one of Pico's own
    // internal pages (start or history — the `pico://` page
    // set this dispatcher recognises, by the app's own tab
    // flags) may post `service` actions, under exactly the
    // same URL screening the start path applies below. The
    // widening is service-only: parsing runs for an internal
    // requester (Pico's own trusted pages, never web
    // content), and any non-service action from a non-start
    // requester is denied exactly as before. Web-content
    // requesters stay denied before parsing, unchanged.
    let current = normalize_pico_url(&requester.current_url);
    let current_base = current.split(['?', '#']).next().unwrap_or_default();
    let current_base = current_base.trim_end_matches('/');
    let on_start_page = current_base == START_URL;
    let on_internal_page = on_start_page || current_base == HISTORY_URL;
    let full_gate = requester.is_start_tab && on_start_page;
    let service_gate = requester.is_internal_tab && on_internal_page;
    if !full_gate && !service_gate {
        if !requester.is_start_tab && !requester.is_internal_tab {
            return Decision::Deny(DenyReason::NotStartTab);
        }
        return Decision::Deny(DenyReason::NotOnStartPage);
    }
    let raw = match source {
        ActionSource::Url(u) => parse_url(u),
        ActionSource::Ipc(b) => parse_ipc(b),
    };
    let raw = match raw {
        Ok(r) => r,
        Err(reason) => return Decision::Deny(reason),
    };
    if !full_gate {
        // Internal-page requester outside the full gate:
        // `service` only, screened exactly as the start
        // path's Service arm below screens it.
        return match raw {
            RawAction::Service(url) => {
                if url.len() <= MAX_SERVICE_URL_BYTES
                    && web_origin(&url).is_some()
                    && !crate::core::ipc::url_has_userinfo(&url)
                {
                    Decision::OpenService(url)
                } else {
                    Decision::Deny(DenyReason::BadServiceUrl)
                }
            }
            _ => Decision::Deny(DenyReason::NotStartTab),
        };
    }
    match raw {
        RawAction::PickFile => Decision::OpenPicker,
        RawAction::Recent(seg) => {
            let Ok(idx) = seg.parse::<usize>() else {
                return Decision::Deny(DenyReason::Malformed);
            };
            match recents.get(idx) {
                Some(p) => Decision::OpenRecent(PathBuf::from(p)),
                None => Decision::Deny(DenyReason::RecentOutOfRange),
            }
        }
        RawAction::RecentRemove(seg) => {
            let Ok(idx) = seg.parse::<usize>() else {
                return Decision::Deny(DenyReason::Malformed);
            };
            if idx < recents.len() {
                Decision::RemoveRecent(idx)
            } else {
                Decision::Deny(DenyReason::RecentOutOfRange)
            }
        }
        RawAction::RecentsClear => Decision::ClearRecents,
        RawAction::StatsReset => Decision::ResetStats,
        RawAction::RecentsVisibility(hidden) => Decision::SetRecentsHidden(hidden),
        RawAction::Social(name) => match SocialSite::from_wire(&name) {
            Some(site) => Decision::OpenSocial(site),
            None => Decision::Deny(DenyReason::UnknownSocialSite),
        },
        RawAction::Service(url) => {
            // a credentialed
            // URL is refused too. There is no legitimate
            // credentialed service URL — `detect` builds
            // service URLs from localhost origins only —
            // and `web_origin` ACCEPTS userinfo spellings
            // (`https://google.com:443@evil.example/`
            // parses with origin evil.example), so behind
            // the start-page gate a page could otherwise
            // register a "service" whose real host is
            // attacker-chosen and credential-bearing.
            if url.len() <= MAX_SERVICE_URL_BYTES
                && web_origin(&url).is_some()
                && !crate::core::ipc::url_has_userinfo(&url)
            {
                Decision::OpenService(url)
            } else {
                Decision::Deny(DenyReason::BadServiceUrl)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_url_classification() {
        assert!(is_action_url("pico://pick-file"));
        assert!(is_action_url("pico://recent/3"));
        assert!(is_action_url("pico://social/youtube"));
        assert!(is_action_url("pico://recent-remove/1"));
        assert!(is_action_url("pico://recents-clear"));
        assert!(is_action_url("pico://recents-visibility/hide"));
        assert!(is_action_url("pico://stats-reset"));
        assert!(is_action_url("https://pico.recent/3"));
        assert!(!is_action_url("pico://start"));
        assert!(!is_action_url("pico://chrome"));
        assert!(!is_action_url("https://example.com/recent/3"));
    }
}
