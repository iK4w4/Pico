//! Address-bar input parsing and navigation-target validation.
//!
//! Accepts full HTTP(S) URLs, `localhost:5173`, bare ports (`5173`,
//! `5173/app`), plain domains (`example.com`), local Windows paths
//! (`C:\dev\page.html`) and local `file://` URLs, and decides whether
//! the target is a web URL or a local file to serve through the
//! static server.
//!
//! Security rules enforced here (see SECURITY.md):
//! - Only `http:`, `https:`, Pico's exact internal start URL, and
//!   local `file:` targets can survive parsing. Every other scheme
//!   is rejected, including whitespace/control-character
//!   obfuscations.
//! - UNC / network-namespace paths are rejected before any
//!   filesystem call can touch them, so Pico never triggers SMB
//!   authentication to a potentially hostile server (NTLM
//!   disclosure) by "opening" one.
//! - A `file:` URL must have an empty or `localhost` authority; a
//!   remote authority is a network path in disguise.
//!
//! [`route_new_window`] — the pure routing decision
//! for `window.open` / `target=_blank` requests.
//! It lives here, with the rest of the URL policy, so the shell's
//! handler is a one-line forward and the whole matrix is unit
//! tested without a window.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Url(String),
    File(PathBuf),
}

pub const START_URL: &str = "pico://start";

fn clean_input(raw: &str) -> Option<String> {
    // Trim whitespace only. Any control character that survives
    // (including non-whitespace controls like \x01 at the edges)
    // is rejected outright below rather than silently laundered.
    // invisible format characters (the
    // shared set in core::redact — zero-width marks, the BOM,
    // the Unicode Tags range, …) are rejected the same way: a
    // URL carrying one renders identically to one without it,
    // so it must never be navigated to as if it were the
    // address the user sees.
    let s = raw.trim_matches(|c: char| c.is_whitespace());
    if s.is_empty()
        || s.chars()
            .any(|c: char| c.is_control() || crate::core::redact::is_invisible_format(c))
    {
        return None;
    }
    Some(s.to_string())
}

fn scheme_prefix(s: &str) -> Option<&str> {
    let colon = s.find(':')?;
    let prefix = &s[..colon];
    if prefix.is_empty() || prefix.len() > 32 {
        return None;
    }
    let mut chars = prefix.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(prefix)
}

fn has_whitespace(s: &str) -> bool {
    s.chars().any(|c: char| c.is_whitespace())
}

/// True for address strings that name a Windows network location
/// or device namespace. Purely lexical: callers must run it
/// *before* `exists`, `metadata`, or `canonicalize`, because
/// merely resolving a UNC path can make Windows contact the
/// named server.
pub fn is_unc_address(s: &str) -> bool {
    let t = s.trim_start_matches(|c: char| c.is_control() || c.is_whitespace());
    // Windows categorises a path as UNC/device
    // when it begins with two separators of EITHER kind —
    // `/` and `\` are interchangeable separators there (and
    // in std's own prefix parser). The homogeneous spellings
    // alone let the mixed forms (`\/…`, `/\…`) through.
    let b = t.as_bytes();
    b.len() >= 2 && (b[0] == b'\\' || b[0] == b'/') && (b[1] == b'\\' || b[1] == b'/')
}

/// Lexically normalize a path spelling: drop `.` components,
/// pop the previous component on `..`, and refuse (`None`) a
/// `..` that would pop past the root — the rooted `\`, a drive
/// root (`C:\`, `/C:/`), a verbatim prefix (`\\?\C:\`), or a
/// UNC server/share pair. A relative path keeps leading `..`
/// components it cannot resolve (`a/../../b` -> `../b`).
/// Both separators split; `sep` joins the result. Purely
/// lexical: no filesystem call, so it is safe on a hostile
/// spelling. This must run BEFORE the namespace gate: the
/// gate judges the first components, and `\.\device\...` or
/// `/x/../../Device/...` only name the namespace once the
/// dot components are folded away.
fn normalize_lexical(s: &str, sep: char) -> Option<String> {
    let bytes = s.as_bytes();
    let leading = bytes
        .iter()
        .take_while(|&&b| b == b'/' || b == b'\\')
        .count();
    let rooted = leading >= 1;
    let double = leading >= 2;
    let comps: Vec<&str> = s.split(['/', '\\']).filter(|c| !c.is_empty()).collect();
    let is_drive =
        |c: &str| c.len() == 2 && c.as_bytes()[0].is_ascii_alphabetic() && c.as_bytes()[1] == b':';
    // Components a `..` may never pop: the verbatim/device
    // marker plus what follows it (`\\?\C:`, `\\.\pipe`'s
    // marker), a UNC server/share pair, or a drive root.
    let anchor = if double {
        if comps.first().is_some_and(|c| *c == "." || *c == "?") {
            if comps.first().is_some_and(|c| *c == "?") {
                2
            } else {
                1
            }
        } else {
            2
        }
    } else if comps.first().is_some_and(|c| is_drive(c)) {
        1
    } else {
        0
    };
    let mut stack: Vec<&str> = Vec::new();
    for comp in comps {
        match comp {
            "." => {}
            ".." => {
                if stack.len() > anchor && stack.last().is_some_and(|last| *last != "..") {
                    stack.pop();
                } else if rooted || anchor > 0 {
                    // Popping past the root (or into the
                    // anchor) is refused, never clamped: a
                    // clamped `/x/../../Device` would land
                    // in the namespace the gate exists to
                    // refuse, and a verbatim `\\?\UNC\..\C:`
                    // must not launder into a local drive.
                    return None;
                } else {
                    stack.push(comp);
                }
            }
            _ => stack.push(comp),
        }
    }
    let mut out = String::new();
    if double {
        out.push(sep);
        out.push(sep);
    } else if rooted {
        out.push(sep);
    }
    out.push_str(&stack.join(&sep.to_string()));
    // A drive root keeps its trailing separator when the
    // spelling had one (`/C:/`, `C:\`, `\\?\C:\`): the
    // drive-form detection below keys on it.
    if stack.len() == anchor && anchor > 0 && s.ends_with(['/', '\\']) && !out.ends_with(sep) {
        out.push(sep);
    }
    Some(out)
}

/// Whether `path` is safe to hand to filesystem APIs as a *local*
/// path. Allows ordinary absolute/relative paths and the local
/// verbatim-drive form Windows canonicalisation produces
/// (`\\?\C:\...`); rejects UNC, verbatim-UNC, device-namespace
/// and NT-namespace spellings.
pub fn is_safe_local_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.chars().any(|c: char| c.is_control()) {
        return false;
    }
    // Gate the lexically normalized spelling, so dot
    // components cannot hide a namespace (`\.\device\...`,
    // `/x/../../Device/...`) from the prefix checks below.
    let Some(normalized) = normalize_lexical(&s, '\\') else {
        return false;
    };
    let lower = normalized.to_ascii_lowercase();
    // The namespace and UNC classification
    // below runs on a separator-squashed view of the path.
    // Windows (and std's prefix parser) treat `/` and `\` as
    // the same separator, so the NT-namespace prefixes can
    // be spelled with slashes and a UNC can mix them
    // (`\/.\pipe\…`, `/\evil.example\share`) — the
    // homogeneous spellings alone let those forms through
    // both this gate and `is_unc_address`.
    let squashed: String = lower
        .chars()
        .map(|c| if c == '/' { '\\' } else { c })
        .collect();
    if squashed.starts_with("\\??\\")
        || squashed.starts_with("\\device\\")
        || squashed.starts_with("\\globalroot\\")
        // Bare namespace roots (no trailing separator)
        // name the same NT namespaces on Windows.
        || squashed == "\\??"
        || squashed == "\\device"
        || squashed == "\\globalroot"
    {
        return false;
    }
    if let Some(rest) = squashed.strip_prefix("\\\\?\\") {
        // Only \\?\X:\ or \\?\X:/ (a local drive) is acceptable.
        let b = rest.as_bytes();
        return b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/');
    }
    let b = normalized.as_bytes();
    !(b.len() >= 2 && (b[0] == b'\\' || b[0] == b'/') && (b[1] == b'\\' || b[1] == b'/'))
}

fn valid_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match text.parse::<u16>() {
        Ok(0) | Err(_) => None,
        Ok(p) => Some(p),
    }
}

/// A URL tail (path/query/fragment) that
/// will be carried verbatim into a minted URL must not
/// contain whitespace, controls, or backslashes — the same
/// refusal `web_origin` and the bare-port branch already
/// apply to their forms.
fn tail_dirty(tail: &str) -> bool {
    tail.chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
}

fn parse_host_port(s: &str) -> Option<Target> {
    // Refusing lets the caller fall through (to search), like
    // the bare-port branch does.
    let tail_at = s.find(['/', '?', '#']).unwrap_or(s.len());
    if tail_dirty(&s[tail_at..]) {
        return None;
    }
    // Bracketed IPv6, with optional port.
    if s.starts_with('[') {
        let close = s.find(']')?;
        let host = &s[1..close];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let rest = &s[close + 1..];
        if rest.is_empty() || matches!(rest.chars().next(), Some('/' | '?' | '#')) {
            return Some(Target::Url(format!("http://{s}")));
        }
        let port_and_tail = rest.strip_prefix(':')?;
        let tail_at = port_and_tail
            .find(|c| ['/', '?', '#'].contains(&c))
            .unwrap_or(port_and_tail.len());
        valid_port(&port_and_tail[..tail_at])?;
        return Some(Target::Url(format!("http://{s}")));
    }

    let (host, rest) = s.split_once(':')?;
    if host.is_empty() || has_whitespace(host) || host.contains(['/', '?', '#', '\\', '@']) {
        return None;
    }
    let tail_at = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    valid_port(&rest[..tail_at])?;
    // A digits-and-dots host is an IPv4 claim: if it does not
    // parse as one (`256.256.256.256:8080`), it is not a public
    // hostname either — refuse rather than navigate to a
    // dotted-quad-shaped https host.
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return if host.parse::<std::net::Ipv4Addr>().is_ok() {
            Some(Target::Url(format!("http://{s}")))
        } else {
            None
        };
    }
    let lower = host.to_ascii_lowercase();
    // `*.localhost` is local too (the Shield
    // and Lite already classify it so) — a dev server on
    // `app.localhost:5173` is plain http, like `localhost`.
    if is_local_only_host(&lower) || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return Some(Target::Url(format!("http://{s}")));
    }
    // A dotted or single-label host with an explicit port: keep
    // the historical https interpretation for public hosts.
    if host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        return Some(Target::Url(format!("https://{s}")));
    }
    None
}

/// Host names that only ever resolve on this machine or the local
/// network (`localhost`, `*.localhost`, mDNS `.local`, and the
/// reserved `.test`, `.internal`, `.home.arpa`, `.lan` and
/// `.localdomain` suffixes). No public CA issues certificates for
/// them, so an address typed without a scheme opens over plain http.
/// `lower` must already be ASCII-lowercased.
fn is_local_only_host(lower: &str) -> bool {
    const SUFFIXES: [&str; 7] = [
        ".localhost",
        ".local",
        ".test",
        ".internal",
        ".home.arpa",
        ".lan",
        ".localdomain",
    ];
    lower == "localhost"
        || SUFFIXES
            .iter()
            .any(|suffix| lower.len() > suffix.len() && lower.ends_with(suffix))
}

/// True when the input is an explicit host:port (or bare :port)
/// whose port is present but impossible — `0`, over 65535, or
/// non-numeric. `parse_host_port` returning
/// `None` is ambiguous ("not this shape" vs "this shape, bad
/// port"); without this check the bad-port numeric forms fell
/// through the whole parser into a Google search, while the
/// alphabetic forms were refused by the scheme backstop — the
/// matrix now refuses every explicit bad port uniformly.
fn explicit_port_malformed(s: &str) -> bool {
    let head = s.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some(bracket) = head.strip_prefix('[') {
        if let Some((_, rest)) = bracket.split_once(']') {
            if rest.is_empty() {
                return false;
            }
            if let Some(port) = rest.strip_prefix(':') {
                return valid_port(port).is_none();
            }
            // A bracketed host followed by junk that is not
            // ':' (a port), '/', '?' or '#' (already split off
            // into `head` above) — e.g. `[::1]8080`,
            // `[::1]xyz` — is a malformed host:port claim, not
            // a search term.
            return true;
        }
        return false;
    }
    let Some((host, port)) = head.split_once(':') else {
        return false;
    };
    if port.contains(':') {
        return false; // unbracketed multi-colon: not a host:port form
    }
    if host.is_empty() {
        return valid_port(port).is_none(); // bare :port
    }
    // A digits-and-dots host that is not a valid IPv4 address is
    // a malformed host:port claim whatever the port (`256.256…`).
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && host.parse::<std::net::Ipv4Addr>().is_err()
    {
        return true;
    }
    let host_eligible = host.eq_ignore_ascii_case("localhost")
        || host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
    host_eligible && valid_port(port).is_none()
}

/// True when an http(s) URL carries userinfo (`user:pass@host`).
/// Typed credentials are the user's own act and stay untouched;
/// PAGE-initiated credentialed URLs are another matter (see
/// `route_new_window`).
fn has_userinfo(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.contains('@')
}

fn is_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Parse the origin-relevant parts of an HTTP(S) URL without a URL
/// crate: `(scheme, lowercase host, effective port)`. `None` for
/// anything malformed or carrying raw whitespace, controls, or
/// backslashes (which browsers may reinterpret).
pub fn web_origin(url: &str) -> Option<(String, String, u16)> {
    // Invisible format characters (the
    // shared set in core::redact) refuse the URL outright,
    // exactly like controls — a host containing U+FEFF or a
    // tag character is not the host it renders as, and must
    // not be treated as the same origin (or as local).
    if url.chars().any(|c: char| {
        c.is_control() || c.is_whitespace() || crate::core::redact::is_invisible_format(c)
    }) || url.contains('\\')
    {
        return None;
    }
    let (scheme_raw, rest) = url.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    // Userinfo, when present, is not part of the origin.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(stripped) = host_port.strip_prefix('[') {
        let close = stripped.find(']')?;
        let host = &stripped[..close];
        let parsed = host.parse::<std::net::Ipv6Addr>().ok()?;
        let tail = &stripped[close + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(valid_port(tail.strip_prefix(':')?)?)
        };
        (parsed.to_string(), port)
    } else {
        if host_port.matches(':').count() > 1 {
            return None;
        }
        match host_port.split_once(':') {
            Some((h, p)) => (h.to_ascii_lowercase(), Some(valid_port(p)?)),
            None => (host_port.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let default_port = if scheme == "http" { 80 } else { 443 };
    Some((scheme, host, port.unwrap_or(default_port)))
}

/// The navigation allowlist used for typed input, argv,
/// new-window requests and in-page navigations alike: HTTP(S),
/// or Pico's exact internal start URL. Nothing else may ever be
/// loaded as a document.
pub fn is_allowed_navigation_url(url: &str) -> bool {
    url == START_URL
        || url == "pico://start/"
        // The downloads page is the second internal
        // document; same exact-spelling rule as the start page.
        || url == "pico://downloads"
        || url == "pico://downloads/"
        || url == "pico://history"
        || url == "pico://history/"
        || web_origin(url).is_some()
}

/// Fold wry's internal rewrite of Pico's custom scheme back to
/// the canonical `pico://` form. On Windows, WebView2 cannot host
/// a `pico://` scheme directly, so wry rewrites `pico://<host>/...`
/// to `https://pico.<host>/...` before the URL reaches Pico's
/// handlers; both spellings must compare equal for the internal
/// pages.
pub fn normalize_pico_url(u: &str) -> String {
    for prefix in ["https://pico.", "http://pico."] {
        if let Some(rest) = u.strip_prefix(prefix) {
            let host_end = rest
                .find(|c| ['/', '?', '#'].contains(&c))
                .unwrap_or(rest.len());
            let host = &rest[..host_end];
            let internal = !host.contains('.')
                && (host == "chrome"
                    || host == "start"
                    || host == "downloads"
                    || host == "history"
                    || host == "recent"
                    || host == "social"
                    || host == "recent-remove"
                    || host == "recents-clear"
                    || host == "recents-visibility"
                    || host == "stats-reset"
                    || host.starts_with("pick-"));
            if internal {
                return format!("pico://{rest}");
            }
            return u.to_string();
        }
    }
    u.to_string()
}

/// True when two URLs share scheme, host and effective port.
pub fn same_origin(a: &str, b: &str) -> bool {
    match (web_origin(a), web_origin(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// The canonical origin string for a URL: `scheme://host` with
/// the host lowercased and the scheme's default port DROPPED
/// (`https://example.com:443/x` and `https://example.com/x`
/// are one origin), a non-default port kept, and an IPv6 host
/// bracketed. `None` for anything that is not a well-formed
/// http(s) URL — the same gate [`web_origin`] applies.
///
/// This is the ONE spelling every per-site map keys on: zoom,
/// Shield/Lite exemptions, permission answers and the site
/// panel. The shell's older `origin_of` kept the authority
/// verbatim, so `https://example.com:443/` and
/// `https://example.com/` produced two different keys and a
/// per-site setting silently failed to apply on the other
/// spelling. Building the key from `web_origin` — which
/// already parses the port and applies the default — makes
/// the two spellings one key by construction.
pub fn origin_key(url: &str) -> Option<String> {
    let (scheme, host, port) = web_origin(url)?;
    // A trailing dot is the same host (`example.com.` == `example.com`).
    // Strip them all, and refuse a host that is nothing but
    // dots: `https://./` must not mint the non-origin key
    // `https://`, which the next load would drop anyway.
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return None;
    }
    let default_port = if scheme == "http" { 80 } else { 443 };
    let mut key = if host.contains(':') {
        // IPv6: bracket the literal.
        format!("{scheme}://[{host}]")
    } else {
        format!("{scheme}://{host}")
    };
    if port != default_port {
        key.push(':');
        key.push_str(&port.to_string());
    }
    Some(key)
}

/// What the shell should do with a content webview's new-window
/// request (`window.open`, `target=_blank`, middle-click on some
/// flows). Decided by [`route_new_window`]; the shell only
/// executes the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewWindowRoute {
    /// Open the (normalized) URL in a fresh tab. The shell still
    /// applies the 30-tab cap at execution time — a cap refusal
    /// degrades the route to a deny, never to a bypass.
    OpenTab(String),
    /// Refuse the request. The payload is a short static reason
    /// for the pico.log line.
    Deny(&'static str),
}

/// The new-window routing decision.
///
/// Rules, in order:
/// 1. The URL is folded through [`normalize_pico_url`] first, so
///    wry's rewrite of an internal URL cannot smuggle it past —
///    or into — the web rules.
/// 2. Internal ACTION URLs (`pico://recent/…`, `pico://social/…`,
///    `pico://pick-file`) are denied: actions may only be decided
///    by the gated start-page dispatch, never by a popup. (The
///    start page itself is not an action; `pico://start` opens
///    as a tab like Home does.)
/// 3. Anything on the navigation allowlist (http/https, or the
///    start page) opens in a new tab — this is what makes
///    full-page OAuth sign-in flows and ordinary `target=_blank`
///    links work.
/// 4. Everything else (`javascript:`, `data:`, `file:`,
///    `about:blank` script-popups, malformed) is denied.
pub fn route_new_window(raw_url: &str) -> NewWindowRoute {
    let url = normalize_pico_url(raw_url);
    if crate::core::action::is_action_url(&url) {
        return NewWindowRoute::Deny("internal-action-url");
    }
    // A page must not mint a tab whose address
    // bar leads with a trusted-looking credentialed prefix
    // (`https://google.com:…@evil…`). Typed credentialed URLs
    // are the user's own act and are unaffected — this gate is
    // only on the page-initiated path.
    if has_userinfo(&url) {
        return NewWindowRoute::Deny("credentialed-url");
    }
    // A page must not mint a tab showing the downloads page —
    // it renders the user's download history. The start page
    // is the one deliberate exception (pinned in
    // newwindow_tests); every other `pico://` document is
    // refused by the allowlist fallthrough below with
    // "scheme-not-allowed", but the downloads spellings ARE in
    // the shared navigation allowlist (typed input and Pico's
    // own UI admit them), so they need this explicit refusal
    // here.
    if url == "pico://downloads" || url == "pico://downloads/" {
        return NewWindowRoute::Deny("internal-page");
    }
    // The history page gets the same treatment — it
    // renders the user's browsing record; no page may mint
    // a tab showing it.
    if url == "pico://history" || url == "pico://history/" {
        return NewWindowRoute::Deny("internal-page");
    }
    if is_allowed_navigation_url(&url) {
        // Canonicalize the start page's trailing-slash spelling
        // so the shell's `url == START_URL` check recognizes it.
        if url == "pico://start/" {
            return NewWindowRoute::OpenTab(START_URL.to_string());
        }
        return NewWindowRoute::OpenTab(url);
    }
    NewWindowRoute::Deny("scheme-not-allowed")
}

/// External protocols Pico hands to the OS: mail and phone
/// links are dead clicks otherwise. The allowlist is exact
/// — no other scheme ever reaches the OS opener. Matching is
/// ASCII case-insensitive on the scheme only; leading space
/// or control characters never match, so an obfuscated
/// spelling cannot slip through as a different scheme.
pub fn is_external_protocol(url: &str) -> bool {
    // No control / whitespace / invisible-format character
    // anywhere: the remainder is handed to the OS handler
    // unchanged, so it must not carry smuggled controls.
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || crate::core::redact::is_invisible_format(c))
    {
        return false;
    }
    let lower = url.get(..7).map(str::to_ascii_lowercase);
    matches!(lower.as_deref(), Some("mailto:"))
        || url.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("tel:"))
}

/// Whether an external-protocol request may hand off to the
/// OS now. Only a user gesture may launch another app: a
/// page script opening `mailto:`/`tel:` on its own is a
/// popup like any other, blocked with a one-click way to
/// open it instead of launching the mail or phone app
/// unprompted.
pub fn external_protocol_allowed(url: &str, user_initiated: bool) -> bool {
    user_initiated && is_external_protocol(url)
}

/// Where an address-bar submission goes.
///
/// Start-page *cards* (services, recents, socials) are launcher
/// actions, not address-bar submissions, and keep their
/// open-in-new-tab behavior — the distinction is pinned here
/// and in tests/action_tests.rs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitRoute {
    /// Start tab + web target: convert the start tab into a
    /// content tab showing the target.
    ConvertStart,
    /// Start tab + file target: convert the start tab into the
    /// content tab serving the file (via the static server).
    ConvertStartWithFile,
    /// Content tab + web target: navigate the current tab (the
    /// long-standing behavior).
    LoadCurrent,
    OpenFileInNewTab,
}

/// The routing decision for one parsed address-bar submission.
pub fn submit_route(active_is_start: bool, target: &Target) -> SubmitRoute {
    match (active_is_start, target) {
        (true, Target::Url(_)) => SubmitRoute::ConvertStart,
        (true, Target::File(_)) => SubmitRoute::ConvertStartWithFile,
        (false, Target::Url(_)) => SubmitRoute::LoadCurrent,
        (false, Target::File(_)) => SubmitRoute::OpenFileInNewTab,
    }
}

/// True when `candidate` names the start page once its
/// query/fragment and trailing slashes are stripped:
/// the action dispatch has always compared
/// start-page URLs that way, but `parse_input`'s comparisons
/// were exact, so typing `pico://start?x=1`, `pico://start#x`
/// or `pico://start//` missed the start page and fell through
/// to the `pico:` refusal. The comparison itself stays exact
/// after the strip — case differences and trailing-dot forms
/// (`pico://start.`) are still NOT the start page.
fn is_start_spelling(candidate: &str) -> bool {
    let base = candidate.split(['?', '#']).next().unwrap_or_default();
    base.trim_end_matches('/') == START_URL
}

/// The downloads and history pages are MANAGED documents: their
/// command verbs are gated on the tab KIND the shell assigns
/// when it opens them, so loading their URL into a normal tab
/// would strand the user on a page whose every control is
/// gate-denied. Typed (or otherwise submitted) spellings
/// therefore route to the shell's openers
/// (`open_downloads_page` / `open_history_page`), never to a
/// bare load — `navigate_active` consults this classifier
/// before the generic parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedInternalPage {
    Downloads,
    History,
}

/// Classify raw address-bar text as a managed internal
/// page. The comparison is the start spelling's rule —
/// fold wry's rewrite, strip query/fragment, trim trailing
/// slashes, then compare EXACTLY — so lookalikes stay
/// refused by the wall below: `pico://downloads.evil`,
/// `pico://historyx`, `pico://downloads.` all classify as
/// nothing (and `parse_input` then refuses the `pico:`
/// scheme as it always has).
pub fn typed_internal_page(raw: &str) -> Option<TypedInternalPage> {
    let s = clean_input(raw)?;
    // (The only caller is the user's own typed input, so this
    // was an inconsistency, not a bypass.)
    let folded = normalize_pico_url(&s);
    let base = folded
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    match base {
        "pico://downloads" => Some(TypedInternalPage::Downloads),
        "pico://history" => Some(TypedInternalPage::History),
        _ => None,
    }
}

/// A bare host typed with its trailing root dot
/// (`example.com.`, `example.com./path`,
/// `app.localhost.:5173`): the same host without the
/// dot, tail and port preserved. `None` when the input
/// is not that shape — the stripped host must itself be
/// a plausible bare host, a local-only host, an IPv4
/// address, or `localhost`, so a sentence ending in a
/// period or a search term keeps its dot and its
/// meaning. (A full `https://example.com./` URL already
/// navigates verbatim; only the bare form fell through
/// to search, because the bare-host check refuses a
/// final empty label.)
fn strip_bare_host_trailing_dot(s: &str) -> Option<String> {
    let authority_end = s.find(['/', '?', '#']).unwrap_or(s.len());
    let (authority, tail) = s.split_at(authority_end);
    if authority.starts_with('[') || authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let stripped = host.trim_end_matches('.');
    if stripped.len() == host.len() || stripped.is_empty() {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    if !(is_plausible_bare_host(stripped)
        || is_local_only_host(&lower)
        || lower == "localhost"
        || stripped.parse::<std::net::Ipv4Addr>().is_ok())
    {
        return None;
    }
    Some(match port {
        Some(port) => format!("{stripped}:{port}{tail}"),
        None => format!("{stripped}{tail}"),
    })
}

/// Parse raw address-bar text. `None` for empty or unsafe input.
pub fn parse_input(raw: &str) -> Option<Target> {
    let s = clean_input(raw)?;
    let lower = s.to_ascii_lowercase();

    // Network locations are refused before anything can resolve.
    if is_unc_address(&s) {
        return None;
    }

    // Wry's folded spelling of the start URL, typed by hand —
    // `https://pico.start/` — is the start page, not a
    // website. The fold only knows Pico's internal hosts, so
    // real `pico.*` sites are untouched.
    {
        let folded = normalize_pico_url(&s);
        // Compare through `is_start_spelling`, so the folded
        // form carrying a query, fragment or extra trailing
        // slashes is the start page too.
        if is_start_spelling(&folded) {
            return Some(Target::Url(START_URL.to_string()));
        }
    }

    if lower.starts_with("http://") || lower.starts_with("https://") {
        return if web_origin(&s).is_some() {
            Some(Target::Url(s))
        } else {
            None
        };
    }
    // The same stripped comparison for the
    // direct `pico://start` spelling.
    if is_start_spelling(&lower) {
        return Some(Target::Url(START_URL.to_string()));
    }
    if lower.starts_with("pico:") {
        return None;
    }
    if lower.starts_with("file:") {
        return file_url_to_path(&s).map(Target::File);
    }
    if is_drive_path(&s) {
        return Some(Target::File(PathBuf::from(&s)));
    }
    // Bare trailing-dot host: navigate to the same host
    // without the root dot (see the helper). Everything
    // below then reads the normalized spelling.
    let s = strip_bare_host_trailing_dot(&s).unwrap_or(s);
    let lower = s.to_ascii_lowercase();
    // `localhost` with no port. The tail
    // guard from `parse_host_port` applies here too — the
    // whole input rides into the minted URL verbatim.
    if (lower == "localhost"
        || lower.starts_with("localhost/")
        || lower.starts_with("localhost?")
        || lower.starts_with("localhost#"))
        && !tail_dirty(&s["localhost".len()..])
    {
        return Some(Target::Url(format!("http://{s}")));
    }
    // An explicit host:port with an impossible port is refused
    // uniformly, whatever the host's shape.
    if explicit_port_malformed(&s) {
        return None;
    }
    // Host:port forms (localhost, IPv4, [IPv6], domains).
    if let Some(t) = parse_host_port(&s) {
        return Some(t);
    }
    // Bare port, optionally with a path: "5173", "5173/app", ":5173"
    {
        let t = s.strip_prefix(':').unwrap_or(&s);
        let head: String = t
            .chars()
            .take_while(|c| !matches!(c, '/' | '?' | '#'))
            .collect();
        if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) {
            // A bare number that cannot be a port (`0`, `65536`,
            // `99999`) is a refused port claim, not a search term
            // — the `?` refuses the whole input.
            let port = valid_port(&head)?;
            let rest = &t[head.len()..];
            let rest = if rest.is_empty() { "/" } else { rest };
            // The tail rides into the minted URL verbatim, so it
            // gets the same refusal as every other minted form:
            // no whitespace, controls or backslashes.
            if !tail_dirty(rest) {
                return Some(Target::Url(format!("http://127.0.0.1:{port}{rest}")));
            }
        }
    }
    // Any remaining explicit scheme is not on the allowlist —
    // including a scheme-SHAPED word ("recipe: …"), which is
    // refused even when prose follows the colon: a single clean
    // token before a colon is a scheme claim, not a sentence. A
    // colon whose prefix contains whitespace AND whose payload
    // is a single token is an obfuscated scheme ("java
    // script:alert(1)") — refuse it too.
    if let Some(colon) = s.find(':') {
        let prefix = &s[..colon];
        if scheme_prefix(&s).is_some()
            || (has_whitespace(prefix) && !has_whitespace(&s[colon + 1..]))
        {
            return None;
        }
    }
    // An existing local file (absolute or relative). The safety
    // check runs before `exists`, by design.
    let p = PathBuf::from(&s);
    if is_safe_local_path(&p) && p.exists() {
        return Some(Target::File(p));
    }
    if s.contains('\\') {
        return None;
    }
    if has_whitespace(&s) {
        return Some(Target::Url(google_search_url(&s)));
    }
    // Bare loopback / unspecified IPv4 with no port goes over
    // plain HTTP, like its with-port form
    // typing `127.0.0.1` for a dev server must not attempt TLS
    // to 443.
    {
        let hostpart = s.split(['/', '?', '#']).next().unwrap_or_default();
        if let Ok(ip) = hostpart.parse::<std::net::Ipv4Addr>() {
            // Loopback, unspecified, private (RFC 1918), shared
            // (RFC 6598) and link-local addresses are LAN devices
            // and dev servers: none can hold a public certificate,
            // so https would only fail. Public addresses keep https.
            let shared = ip.octets()[0] == 100 && (ip.octets()[1] & 0xC0) == 64;
            if ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_private()
                || ip.is_link_local()
                || shared
            {
                return Some(Target::Url(format!("http://{s}")));
            }
        }
        // Bare `*.localhost` (no port) is a
        // local dev host too — plain http, matching its
        // with-port form in `parse_host_port`.
        let lower_host = hostpart.to_ascii_lowercase();
        if is_local_only_host(&lower_host) {
            return Some(Target::Url(format!("http://{s}")));
        }
    }
    if is_plausible_bare_host(&s) || has_file_extension(&s) {
        return Some(Target::Url(format!("https://{s}")));
    }
    Some(Target::Url(google_search_url(&s)))
}

/// The one search URL shape Pico builds: the
/// user's own typed text, percent-encoded, as the `q` of a
/// Google search. Nothing else is ever appended — no client id,
/// no referral parameters.
pub fn google_search_url(query: &str) -> String {
    format!(
        "https://www.google.com/search?q={}",
        percent_encode_query(query)
    )
}

/// RFC 3986 percent-encoding for a query value: unreserved
/// characters pass through, everything else (spaces included)
/// becomes `%XX` over the UTF-8 bytes.
fn percent_encode_query(q: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(q.len());
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xF) as usize] as char);
            }
        }
    }
    out
}

/// Is this (whitespace-free, backslash-free) input shaped like a
/// host a user would navigate to? A bare IPv4, or ≥2 well-formed
/// DNS labels whose final label is an alphabetic TLD of ≥2
/// characters.
///
/// Labels are ASCII-only by design: Pico has no IDNA /
/// punycode helper (no such dependency), so a bare
/// unicode host (`münchen.de`) is not claimed here and
/// falls through to search rather than minting a URL
/// whose host spelling Pico cannot canonicalize or
/// vet. The full form still navigates —
/// `https://münchen.de/` passes `web_origin` verbatim
/// and WebView2 applies its own IDNA handling — so the
/// gap is only the schemeless spelling, documented
/// here until a real IDNA conversion exists.
fn is_plausible_bare_host(s: &str) -> bool {
    let host = s.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    let well_formed = labels.iter().all(|l| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    if !well_formed {
        return false;
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

const FILE_EXTENSIONS: &[&str] = &[
    "html", "htm", "xhtml", "shtml", "css", "js", "mjs", "json", "txt", "md", "pdf", "png", "jpg",
    "jpeg", "gif", "svg", "webp", "ico", "xml", "csv", "zip", "mp3", "mp4", "wav",
];

/// Does the input's final path segment end in a known file
/// extension (case-insensitive)?
fn has_file_extension(s: &str) -> bool {
    let last = s.rsplit(['/', '\\']).next().unwrap_or(s);
    match last.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty() && FILE_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e))
        }
        None => false,
    }
}

/// Convert a local `file://` URL to a path. `None` for remote
/// authorities, malformed percent-encoding, embedded controls, or
/// backslash tricks.
pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("file://") {
        return None;
    }
    let after = &url["file://".len()..];
    // File:////server/share is a UNC path wearing a URL costume.
    if after.starts_with("//") {
        return None;
    }
    // The drive-letter form with BACKSLASH
    // separators (`file://C:\…`), as some Windows tools emit
    // it. Normalise the separators and let the ONE pipeline
    // below handle the result, so percent-decoding and the
    // decoded-control rejection apply exactly as they do to
    // the slash form. (An external patch once returned
    // early for this form, skipping the decode — the slash
    // spelling `file://C:/my%20file.html` then came back
    // with a literal `%20` in the path.)
    let after_owned;
    let after = if after.len() >= 2
        && after.as_bytes()[0].is_ascii_alphabetic()
        && after.as_bytes()[1] == b':'
    {
        after_owned = after.replace('\\', "/");
        after_owned.as_str()
    } else {
        after
    };
    let (authority, path_part) = match after.find('/') {
        Some(0) => ("", after),
        Some(i) => (&after[..i], &after[i..]),
        None => return None,
    };
    let combined: String = if authority.len() == 2
        && authority.as_bytes()[0].is_ascii_alphabetic()
        && authority.as_bytes()[1] == b':'
    {
        format!("/{authority}{path_part}")
    } else {
        let a = authority.to_ascii_lowercase();
        if !a.is_empty() && a != "localhost" {
            return None;
        }
        path_part.to_string()
    };
    let decoded = crate::core::server::percent_decode(&combined)?;
    if decoded.chars().any(|c: char| c.is_control()) || decoded.contains('\\') {
        // Backslashes have no business in a URL path. (The
        // drive-form conversion below introduces them itself,
        // from '/'.)
        return None;
    }
    if decoded.starts_with("//") {
        return None;
    }
    // Lexically normalize the decoded components before
    // any gate or component check: dot components must
    // not hide a namespace (`file:///./??/UNC/host/share`,
    // `file:///x/../../Device/...`), and a `..` popping
    // past the root (or the drive root) is refused, never
    // clamped into the namespace. The normalized path is
    // also the path handed out, so what was gated is
    // exactly what the caller opens.
    let decoded = normalize_lexical(&decoded, '/')?;
    // Rooted NT/device namespace (file:///??/UNC/host,
    // file:///Device/..., file:///GlobalRoot/...): the
    // constructed path must pass the same gate every
    // other local path passes.
    if !is_safe_local_path(Path::new(&decoded)) {
        return None;
    }
    // Win32 component tricks the namespace gate does not
    // judge: an ADS colon (`file.txt:stream`), or a
    // trailing dot/space Windows silently strips
    // (`secret.txt.` opens `secret.txt`). The drive
    // colon in the first component is the one exception.
    for (i, comp) in decoded.split('/').enumerate() {
        let drive = i == 1
            && comp.len() == 2
            && comp.as_bytes()[0].is_ascii_alphabetic()
            && comp.as_bytes()[1] == b':';
        if comp.is_empty() || comp == "." || comp == ".." || drive {
            continue;
        }
        if comp.contains(':') || comp.ends_with(['.', ' ']) {
            return None;
        }
    }
    let bytes = decoded.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
        #[cfg(windows)]
        let out = PathBuf::from(decoded[1..].replace('/', "\\"));
        #[cfg(not(windows))]
        let out = PathBuf::from(&decoded[1..]);
        // Validate the exact path handed out, not only
        // the URL spelling it was derived from.
        return is_safe_local_path(&out).then_some(out);
    }
    let out = PathBuf::from(decoded);
    is_safe_local_path(&out).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_window_matrix() {
        assert_eq!(
            route_new_window("https://accounts.google.com/signin"),
            NewWindowRoute::OpenTab("https://accounts.google.com/signin".to_string())
        );
        assert_eq!(
            route_new_window("http://localhost:5173/app"),
            NewWindowRoute::OpenTab("http://localhost:5173/app".to_string())
        );
        assert!(matches!(
            route_new_window("pico://social/telegram"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("pico://recent/0"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("pico://pick-file"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("javascript:alert(1)"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("data:text/html,hi"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("file:///C:/x.html"),
            NewWindowRoute::Deny(_)
        ));
        assert!(matches!(
            route_new_window("about:blank"),
            NewWindowRoute::Deny(_)
        ));
        // Wry's folded spelling of an action URL is still an action.
        assert!(matches!(
            route_new_window("https://pico.social/telegram"),
            NewWindowRoute::Deny(_)
        ));
        // The start page itself is a page, not an action.
        assert_eq!(
            route_new_window("pico://start"),
            NewWindowRoute::OpenTab(START_URL.to_string())
        );
    }

    #[test]
    fn external_protocols_need_a_user_gesture() {
        assert!(external_protocol_allowed("mailto:a@example.com", true));
        assert!(external_protocol_allowed("MAILTO:a@example.com", true));
        assert!(external_protocol_allowed("tel:+123", true));
        // No gesture: a page must not launch another app.
        assert!(!external_protocol_allowed("mailto:a@example.com", false));
        assert!(!external_protocol_allowed("tel:+123", false));
        // Exact allowlist only, however it is spelled.
        assert!(!external_protocol_allowed("sms:+123", true));
        assert!(!external_protocol_allowed(" mailto:a@example.com", true));
        assert!(!external_protocol_allowed("mailto", true));
        assert!(!is_external_protocol("https://example.com"));
    }

    #[test]
    fn start_spellings_with_query_fragment_or_extra_slashes_go_home() {
        // The three newly accepted
        // spellings — query, fragment and doubled trailing
        // slash — go home like the action dispatch's
        // comparison already allowed.
        for spelling in ["pico://start?x=1", "pico://start#x", "pico://start//"] {
            assert_eq!(
                parse_input(spelling),
                Some(Target::Url(START_URL.to_string())),
                "{spelling} is the start page"
            );
        }
        // The folded spelling carrying a query goes home too.
        assert_eq!(
            parse_input("https://pico.start/?x=1"),
            Some(Target::Url(START_URL.to_string()))
        );
        // Deliberate pins stay: a trailing-dot form is NOT
        // the start page and stays refused.
        assert_eq!(parse_input("pico://start."), None);
        assert_eq!(parse_input("pico://start./"), None);
    }

    #[test]
    fn bracketed_host_followed_by_junk_is_refused() {
        // The C8 bad-port matrix grows
        // the junk-after-bracket forms — a bracketed host
        // followed by anything that is not ':', '/', '?' or
        // '#' is malformed, not a Google search.
        for bad in ["[::1]8080", "[::1]xyz"] {
            assert_eq!(parse_input(bad), None, "{bad} must be refused");
        }
        // The valid neighbours still navigate.
        assert_eq!(
            parse_input("[::1]:8080"),
            Some(Target::Url("http://[::1]:8080".to_string()))
        );
        assert_eq!(
            parse_input("[::1]/path"),
            Some(Target::Url("http://[::1]/path".to_string()))
        );
    }

    #[test]
    fn invisible_format_characters_are_refused_in_typed_input() {
        // Zero-width and tag characters
        // in typed input are refused by clean_input, and a
        // host carrying one has no web origin.
        assert_eq!(parse_input("https://example.com\u{200B}/"), None);
        assert_eq!(parse_input("https://exa\u{FEFF}mple.com/"), None);
        assert_eq!(parse_input("https://exa\u{E0041}mple.com/"), None);
        assert_eq!(web_origin("https://exa\u{E0041}mple.com/"), None);
        assert_eq!(web_origin("https://example.com\u{200B}/"), None);
        // The same addresses without the invisible guest
        // are unaffected.
        assert_eq!(
            parse_input("https://example.com/"),
            Some(Target::Url("https://example.com/".to_string()))
        );
    }

    #[test]
    fn origin_key_drops_default_ports_and_normalizes_the_host() {
        // One origin, one key: the default port drops, the host
        // lowercases, a trailing dot is the same host. The shell
        // used to key per-site settings on the verbatim
        // authority, so `https://example.com:443/` and
        // `https://example.com/` were two keys.
        assert_eq!(
            origin_key("https://example.com/"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            origin_key("https://example.com:443/x"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            origin_key("https://EXAMPLE.com:443/x"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            origin_key("http://example.com:80/x"),
            Some("http://example.com".to_string())
        );
        assert_eq!(
            origin_key("https://example.com./x"),
            Some("https://example.com".to_string())
        );
        // A non-default port is part of the origin and stays.
        assert_eq!(
            origin_key("https://example.com:8443/x"),
            Some("https://example.com:8443".to_string())
        );
        assert_eq!(
            origin_key("http://localhost:5173/app"),
            Some("http://localhost:5173".to_string())
        );
        // IPv6 brackets the literal.
        assert_eq!(
            origin_key("http://[::1]:8080/x"),
            Some("http://[::1]:8080".to_string())
        );
        // Non-web and malformed URLs have no origin key.
        assert_eq!(origin_key("pico://start"), None);
        assert_eq!(origin_key("file:///C:/x.html"), None);
        assert_eq!(origin_key("https://"), None);
        // A host of nothing but dots must not mint the
        // non-origin key `https://`.
        assert_eq!(origin_key("https://./"), None);
        assert_eq!(origin_key("https://../"), None);
        assert_eq!(
            origin_key("https://example.com../x"),
            Some("https://example.com".to_string())
        );
        assert_eq!(origin_key("https://exa\u{E0041}mple.com/"), None);
    }

    #[test]
    fn bare_host_trailing_dot_navigates_without_the_dot() {
        for (input, want) in [
            ("example.com.", "https://example.com"),
            ("example.com./path?q=1", "https://example.com/path?q=1"),
            ("www.example.com.", "https://www.example.com"),
            ("example.com.:8080", "https://example.com:8080"),
            ("localhost.", "http://localhost"),
            ("localhost.:5173/app", "http://localhost:5173/app"),
            ("app.localhost.", "http://app.localhost"),
            ("127.0.0.1.", "http://127.0.0.1"),
        ] {
            assert_eq!(
                parse_input(input),
                Some(Target::Url(want.to_string())),
                "{input}"
            );
        }
        // Not hosts: the dot and the search meaning stay.
        for input in ["hello.", "just a sentence."] {
            match parse_input(input) {
                Some(Target::Url(url)) => assert!(
                    url.starts_with("https://www.google.com/search?q="),
                    "{input} stays a search: {url}"
                ),
                other => panic!("{input} stays a search, got {other:?}"),
            }
        }
        // Documented gap: no IDNA helper, so a bare
        // unicode host stays a search while the full
        // URL form navigates verbatim for WebView2.
        match parse_input("münchen.de") {
            Some(Target::Url(url)) => assert!(
                url.starts_with("https://www.google.com/search?q="),
                "bare unicode host stays a search: {url}"
            ),
            other => panic!("bare unicode host stays a search, got {other:?}"),
        }
        assert_eq!(
            parse_input("https://münchen.de/"),
            Some(Target::Url("https://münchen.de/".to_string()))
        );
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn file_url_namespace_forms_refused() {
        assert!(file_url_to_path("file:///??/UNC/host/share/x.html").is_none());
        assert!(file_url_to_path("file:///Device/HarddiskVolume1/x").is_none());
        assert!(file_url_to_path("file:///GlobalRoot/Device/x").is_none());
        assert!(file_url_to_path("file:///tmp/x.html").is_some());
    }

    #[test]
    fn dot_components_cannot_hide_a_namespace() {
        // Dot components fold away BEFORE the namespace
        // gate, so these name the same NT/device paths as
        // their plain spellings and are refused the same.
        assert!(file_url_to_path("file:///./??/UNC/host/share/x").is_none());
        assert!(file_url_to_path("file:///x/../../Device/HarddiskVolume1/x").is_none());
        assert!(file_url_to_path("file:///./Device/x").is_none());
        assert!(file_url_to_path("file:///C:/a/../../Device/x").is_none());
        // A `..` that stays inside the drive still resolves.
        assert!(file_url_to_path("file:///C:/a/../ok.html").is_some());
        assert!(file_url_to_path("file:///tmp/a/../ok.html").is_some());
        // The typed single-separator spelling reaches the
        // same gate through is_safe_local_path / parse_input.
        assert!(!is_safe_local_path(Path::new(
            r"\.\device\HarddiskVolume1\x"
        )));
        assert!(!is_safe_local_path(Path::new(r"\x\..\..\device\x")));
        assert_eq!(parse_input(r"\.\device\HarddiskVolume1\x"), None);
        // Ordinary dot-component paths stay safe.
        assert!(is_safe_local_path(Path::new(r"C:\a\..\ok.html")));
        assert!(is_safe_local_path(Path::new("../ok.html")));
        assert!(is_safe_local_path(Path::new(r"\\?\C:\a\..\ok.html")));
    }

    #[test]
    fn file_url_ads_and_trailing_tricks_refused() {
        assert!(file_url_to_path("file:///C:/x.txt:stream").is_none());
        assert!(file_url_to_path("file:///C:/secret.txt.").is_none());
        assert!(file_url_to_path("file:///C:/secret.txt%20").is_none());
        assert!(file_url_to_path("file:///C:/ok.html").is_some());
    }

    #[test]
    fn external_protocol_rejects_controls() {
        assert!(is_external_protocol("mailto:a@example.com"));
        assert!(!is_external_protocol("mailto:a@example.com\u{7}"));
        assert!(!is_external_protocol("tel:+1 23"));
        assert!(!is_external_protocol("mailto:a\u{200b}@example.com"));
    }
}
