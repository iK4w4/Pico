//! The Shield: Pico's ad blocker — network, cosmetic and
//! scriptlet layers, Adblock-Plus rule semantics.
//!
//! This engine is built to the opposite standard of the C#-era
//! "Shield" whose *flattened* domain list caused the catastrophe
//! (google.com blocked as a main document): the real filter lists
//! (EasyList, EasyPrivacy, uBlock filters + privacy, see
//! SOURCES.md) are fetched on first run from their canonical
//! sources and cached in the Pico home
//! (`%LOCALAPPDATA%\Pico\lists\`; acquisition policy in
//! [`super::lists`]), then parsed once with Adblock-Plus semantics
//! — anchors, wildcards, separators, exceptions, `$important`,
//! `$badfilter`, party/type/`domain=` options — and every list
//! line is accounted for in a [`CompileReport`]. Lines the engine
//! cannot honor exactly (regex patterns, procedural and scriptlet
//! cosmetics, `$csp`/`$redirect` and other unsupported options)
//! are *skipped and counted*, never silently misapplied.
//! Plain-name `$removeparam` rules ARE honored: the vendored
//! WebView2 bindings expose
//! `ICoreWebView2WebResourceRequest::SetUri`, so the pipeline can
//! rewrite a request URI before it is sent; the `/regex/` form
//! stays skipped with the rest of the regex posture.
//!
//! Three safety laws are structural, and pinned by tests:
//! 1. A main-frame DOCUMENT is never blocked except by a
//!    domain-anchored rule that explicitly carries the `document`
//!    type (uBO's default no-strict-blocking posture).
//! 2. Localhost / loopback / Pico's internal origins are never
//!    blocked in either layer, whatever the lists say.
//! 3. The engine fails open: decisions come from pure data, the
//!    matcher contains no panicking operations, and any doubt
//!    resolves to Allow.
//!
//! Everything here is pure and host-testable; `app.rs` only wires
//! the compiled engine into WebView2's `WebResourceRequested`.
//!
//! The compiler now compiles the scriptlet families the shipped
//! lists actually use into a per-host payload; the payload is
//! DATA (name + raw argument tokens, JSON-encoded) interpreted
//! by ONE hand-written, audited JS runtime (`SCRIPTLET_RUNTIME`)
//! through a fixed dispatch table — list content never becomes
//! code. All three Shield layers — network, cosmetic, scriptlet
//! — share the same laws: loopback never touched, fail-open
//! everywhere, and OFF is one atomic flag
//! (`window.__picoShieldOff` in-page).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// The 1×1 transparent GIF89a served in place of blocked images:
/// the standard neutered body (a real image, so pages lay out as
/// if the ad had been an empty pixel instead of erroring).
///
/// Raised to 344,000. The payload carries the
/// new generic-exception channel and a larger runtime, and the
/// accounting now counts the real runtime length; full
/// coverage of the lists measures 341,567 bytes, so the
/// old ceiling cut the last 10 hosts. 344,000 restores the
/// every-host guarantee with ~2.4 KB of headroom.
/// The most of a request URL pattern matching reads in
/// `decide_with_method` and `rewritten_url`: the generic
/// (AC needle) scan, host-anchored rules and
/// always-candidate rules all match against at most this
/// prefix. The cap is the generic scan's long-standing
/// budget, applied uniformly so no matching path is linear
/// in a page-minted URL length; a pattern whose match lies
/// wholly past the cap does not fire (the fail-open
/// direction for block rules), and end-of-string pattern
/// semantics never trigger at the cap boundary itself.
pub const GENERIC_SCAN_CAP: usize = 16 * 1024;
pub const COSMETIC_SCRIPT_BUDGET: usize = 344_000;
pub const SCRIPTLET_SCRIPT_BUDGET: usize = 220_000;

pub const TRANSPARENT_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
];

// ---------------------------------------------------------------------------
// Resource types
// ---------------------------------------------------------------------------

/// The resource classes ABP type options name. Mapped from
/// WebView2's `COREWEBVIEW2_WEB_RESOURCE_CONTEXT` by
/// [`resource_type_from_context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceType {
    Document,
    Subdocument,
    Script,
    Image,
    Stylesheet,
    Xhr,
    Media,
    Font,
    WebSocket,
    Ping,
    Other,
}

impl ResourceType {
    fn bit(self) -> u32 {
        1u32 << (self as u32)
    }
    /// Short label for log lines (`shield block: … type=script`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Subdocument => "subdocument",
            Self::Script => "script",
            Self::Image => "image",
            Self::Stylesheet => "stylesheet",
            Self::Xhr => "xmlhttprequest",
            Self::Media => "media",
            Self::Font => "font",
            Self::WebSocket => "websocket",
            Self::Ping => "ping",
            Self::Other => "other",
        }
    }
}

/// Map a WebView2 `COREWEBVIEW2_WEB_RESOURCE_CONTEXT` value to a
/// [`ResourceType`]. Frame documents arrive as DOCUMENT (1) for
/// both main frame and iframes; the app layer reclassifies with
/// its main-frame knowledge (see `app.rs::attach_shield`), so this
/// function maps 1 → Document and the caller downgrades to
/// Subdocument for non-main frames before deciding.
pub fn resource_type_from_context(code: i32) -> ResourceType {
    match code {
        1 => ResourceType::Document,
        2 => ResourceType::Stylesheet,
        3 => ResourceType::Image,
        4 => ResourceType::Media,
        5 => ResourceType::Font,
        6 => ResourceType::Script,
        7 | 8 => ResourceType::Xhr,
        11 => ResourceType::WebSocket,
        14 => ResourceType::Ping,
        _ => ResourceType::Other,
    }
}

/// The resource type a request is decided under: the context
/// mapping, with the main-frame reclassification — a Document
/// that is not the tab's main frame is a Subdocument (an
/// iframe), which is what keeps law 1 (documents are never
/// blocked) from being an iframe-shaped hole. Pure; the
/// request handler and the tests share it (it lived inline in the handler and inside the deleted
/// `should_block` seam, in two copies).
pub fn effective_rtype(context_code: i32, main_frame: bool) -> ResourceType {
    let rtype = resource_type_from_context(context_code);
    if rtype == ResourceType::Document && !main_frame {
        ResourceType::Subdocument
    } else {
        rtype
    }
}

fn type_bit_for_name(name: &str) -> Option<u32> {
    let t = match name {
        // The uBO/ABP alias spellings the real lists use
        // (`doc`, `frame`, `css`, `xhr`) map to the same bits.
        "document" | "doc" => ResourceType::Document,
        "subdocument" | "frame" => ResourceType::Subdocument,
        "script" => ResourceType::Script,
        "image" => ResourceType::Image,
        "stylesheet" | "css" => ResourceType::Stylesheet,
        "xmlhttprequest" | "xhr" => ResourceType::Xhr,
        "media" => ResourceType::Media,
        "font" => ResourceType::Font,
        "websocket" => ResourceType::WebSocket,
        "ping" | "beacon" => ResourceType::Ping,
        "other" => ResourceType::Other,
        _ => return None,
    };
    Some(t.bit())
}

// ---------------------------------------------------------------------------
// URL helpers
// ---------------------------------------------------------------------------

/// Lowercased host of an http(s) URL (userinfo/port stripped,
/// IPv6 brackets removed). `None` for non-web or hostless URLs.
pub fn host_of(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(inner) = host_port.strip_prefix('[') {
        inner.split(']').next().unwrap_or(inner)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        return None;
    }
    // A trailing-dot FQDN (`ads.example.com.`)
    // is the same host; without the trim, every suffix walk
    // misses its anchored rules. All host consumers share this
    // one extraction, so the trim lives here.
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

/// The byte span of the authority's host inside a (lowercased)
/// URL, plus the offset where the post-host remainder begins
/// (the first of `:`, `/`, `?`, `#` at or after the host's end —
/// the port colon belongs to the remainder, exactly as pattern
/// remainders expect). Parsed from the authority structure, so
/// userinfo and path content can never alias the host.
/// IPv6 literals are bracketed in the URL but bare in
/// `host_of`'s output; the bracket pair is part of the span.
pub fn host_span(url: &str, host: &str) -> Option<(usize, usize)> {
    let auth_start = match url.find("://") {
        Some(i) => i + 3,
        None => 0,
    };
    let rest = &url[auth_start..];
    let auth_len = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_len];
    let userinfo_len = authority.rfind('@').map_or(0, |i| i + 1);
    let host_start = auth_start + userinfo_len;
    let host_field = &authority[userinfo_len..];
    let host_len = if host_field.starts_with('[') {
        // Bracketed IPv6: the field runs to the closing bracket.
        host_field.find(']').map(|i| i + 1)?
    } else {
        host.len()
    };
    if host_start + host_len > url.len() {
        return None;
    }
    // The length guard above is not enough — `host` is
    // supplied independently of `url`, so `host_start +
    // host_len` can land INSIDE a multi-byte character
    // of the URL (a short host measured against a
    // non-ASCII authority), and slicing there panics.
    // `.get(..)` returns None on a non-boundary instead:
    // no span, no panic.
    let after_host = url.get(host_start + host_len..)?;
    let after = after_host
        .find(|c| ['/', '?', '#', ':'].contains(&c))
        .map_or(url.len(), |i| host_start + host_len + i);
    Some((host_start, after))
}

/// The spelling every host classifier compares against:
/// lowercased, trailing dots trimmed. Host names are
/// case-insensitive and a trailing-dot FQDN is the same
/// host, but not every caller hands over a normalized
/// host — the download transport passes the raw host out
/// of a redirect URL, so `LOCALHOST`, `x.LOCAL` and
/// `localhost.` reached the lowercase-literal compares
/// below unnormalized and classified as public (the LAN
/// guard bypass). Normalizing HERE, in the classifier,
/// covers every caller at once. Borrows when the host is
/// already in canonical spelling (the per-request hot
/// path through `host_of` always is).
fn normalized_host(host: &str) -> std::borrow::Cow<'_, str> {
    if host.ends_with('.') || host.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(host.trim_end_matches('.').to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(host)
    }
}

/// Loopback / this-machine hosts: the Shield's second safety law.
///
/// RFC 1122 reserves all of 127/8 as loopback, so the widest
/// correct definition wins and is now the ONLY one:
/// `filterpipe::classify_origin` reads this function, Lite
/// delegates to it, and the document runtimes spell the same
/// rule for JS. Teleport delegates as well. Case and
/// trailing dots are normalized inside (see
/// `normalized_host`), so raw hosts classify the same
/// as `host_of` output.
pub fn is_local_host(host: &str) -> bool {
    let normalized = normalized_host(host);
    let host: &str = &normalized;
    // 0.0.0.0 is this machine too (dev servers
    // print it as a URL host; Teleport already treated it as
    // loopback while the filter layers called it public and
    // Lite stripped a local dev page's images).
    if host == "localhost" || host == "::1" || host == "0.0.0.0" || host.ends_with(".localhost") {
        return true;
    }
    if host.contains(':') {
        return match host.parse::<std::net::Ipv6Addr>() {
            Ok(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.octets()[0] == 127)
            }
            Err(_) => false,
        };
    }
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(v4) => v4.octets()[0] == 127,
        Err(_) => match parse_whatwg_ipv4(host) {
            // WHATWG IPv4 number forms
            // that the dotted-quad parser rejects — a browser
            // resolves 2130706433, 0x7f000001, 017700000001,
            // 127.1 and 127.0.1 all to 127.0.0.1, so the filter
            // layers must classify them loopback too, or a page
            // spelled that way escaped the local-sacred law.
            Some(addr) => addr >> 24 == 127,
            None => false,
        },
    }
}

/// Non-public hosts: loopback (see [`is_local_host`]),
/// private, link-local, carrier-grade NAT, unspecified,
/// `.local`/intranet-suffix names and single-label
/// hostnames — every address a public page
/// must not be able to reach by bouncing a download
/// redirect onto the user's own network. A download the
/// user starts at a local address stays welcome; only
/// the public → non-public crossing is refused (see
/// [`redirect_crosses_to_non_public`]). Name-based: a
/// public name that resolves locally (DNS rebinding)
/// is out of this classifier's reach.
pub fn is_non_public_host(host: &str) -> bool {
    // Same normalization as `is_local_host` (case +
    // trailing dots): the `.local` compare below is a
    // lowercase literal, and the download transport hands
    // over the raw redirect host.
    let normalized = normalized_host(host);
    let host: &str = &normalized;
    if is_local_host(host)
        || host.ends_with(".local")
        // Intranet-only suffixes: no public DNS name ends
        // in these, so a redirect onto one is a redirect
        // onto the user's own network by construction.
        || [".internal", ".lan", ".home", ".corp", ".intranet"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return true;
    }
    if host.contains(':') {
        return match host.parse::<std::net::Ipv6Addr>() {
            Ok(v6) => {
                v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| is_non_public_ipv4(v4.octets()))
                    // IPv4-compatible form (`::192.168.0.1`):
                    // deprecated but still parsed and routed
                    // as the embedded IPv4 by stacks that
                    // accept it, so it classifies as that
                    // IPv4. `to_ipv4` also covers the mapped
                    // form above; loopback/unspecified are
                    // already judged (`::1` is local, `::`
                    // is unspecified).
                    || v6
                        .to_ipv4()
                        .is_some_and(|v4| is_non_public_ipv4(v4.octets()))
            }
            Err(_) => false,
        };
    }
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(v4) => is_non_public_ipv4(v4.octets()),
        Err(_) => match parse_whatwg_ipv4(host) {
            Some(addr) => is_non_public_ipv4(addr.to_be_bytes()),
            // A single-label hostname (`nas`, `router`,
            // `printer`) has no public DNS existence: it
            // resolves, if at all, through the LAN's search
            // domains / mDNS / hosts file. A public page
            // redirecting a download onto one is reaching
            // into the local network. (Numeric single
            // labels were judged as WHATWG IPv4 above, so
            // `134744072` stays as public as 8.8.8.8.)
            None => !host.is_empty() && !host.contains('.'),
        },
    }
}

fn is_non_public_ipv4(o: [u8; 4]) -> bool {
    matches!(o[0], 0 | 10 | 127)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        || o == [255, 255, 255, 255]
}

/// May a download redirect go from `current_host` to
/// `next_host`? Only the public → non-public crossing
/// is refused: a public URL must not bounce the
/// download manager onto loopback, the LAN, or a
/// link-local metadata address. Local → local and
/// local → public stay welcome (the user asked for a
/// local download; its redirects are its own).
pub fn redirect_crosses_to_non_public(current_host: &str, next_host: &str) -> bool {
    !is_non_public_host(current_host) && is_non_public_host(next_host)
}

/// Parse a WHATWG IPv4 number-form host into its 32-bit
/// address. 1–4 dot-separated parts; each
/// part is hex (`0x` prefix), octal (`0` prefix), or decimal;
/// every part but the last is one byte (≤ 255) and the last
/// part spans the remaining bytes. `None` for anything that is
/// not such an address — the caller falls through to name
/// handling, exactly as for an ordinary hostname.
fn parse_whatwg_ipv4(host: &str) -> Option<u32> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums: Vec<u64> = Vec::with_capacity(parts.len());
    for part in &parts {
        if part.is_empty() {
            return None;
        }
        let (digits, radix) =
            if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                if hex.is_empty() {
                    return None;
                }
                (hex, 16)
            } else if part.len() > 1 && part.starts_with('0') {
                (&part[1..], 8)
            } else {
                (*part, 10)
            };
        // U64::from_str_radix rejects empty strings, digits
        // outside the radix (an octal part carrying 8/9 is not
        // an address part), signs and overflow.
        nums.push(u64::from_str_radix(digits, radix).ok()?);
    }
    let last = nums.len() - 1;
    for (i, n) in nums.iter().enumerate() {
        if i < last {
            if *n > 255 {
                return None;
            }
        } else if *n >= (1u64 << (8 * (4 - last))) {
            // The last part must fit the bytes it spans:
            // 256^(5 - parts) values, i.e. < 2^(8*(4-last)).
            return None;
        }
    }
    let mut addr: u32 = nums[last] as u32;
    for (i, n) in nums.iter().enumerate().take(last) {
        addr += (*n as u32) << (8 * (3 - i));
    }
    Some(addr)
}

/// Is this URL one of Pico's own (the internal `pico:` scheme or
/// the loopback static-server origin)?
fn is_internal_url(url: &str) -> bool {
    if url.starts_with("pico:") || url.starts_with("pico://") {
        return true;
    }
    match host_of(url) {
        Some(h) => is_local_host(&h),
        None => false,
    }
}

/// Two-level public suffixes common enough to matter for party
/// computation (a pragmatic eTLD table, not the full PSL — the
/// approximation is documented in a miss can only
/// misjudge *party*, nudging a rule toward or away from matching;
/// it can never block a document by itself).
const TWO_LEVEL_SUFFIXES: &[&str] = &[
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "com.au",
    "net.au",
    "org.au",
    "co.jp",
    "ne.jp",
    "or.jp",
    "com.br",
    "com.cn",
    "com.tw",
    "com.hk",
    "co.in",
    "com.in",
    "co.kr",
    "com.mx",
    "com.ar",
    "com.co",
    "com.pe",
    "com.ve",
    "com.sg",
    "com.my",
    "com.ph",
    "com.pk",
    "com.bd",
    "com.ng",
    "com.eg",
    "com.sa",
    "com.ae",
    "com.tr",
    "com.pl",
    "com.ru",
    "com.ua",
    "co.il",
    "com.vn",
    "com.th",
    "co.id",
    "com.np",
    "com.kh",
    "com.mm",
    "co.ke",
    "com.gh",
    "com.et",
    "com.tn",
    "com.dz",
    "com.ma",
    "com.ly",
    "co.za",
    "com.na",
    "com.uy",
    "com.py",
    "com.bo",
    "com.ec",
    "com.gt",
    "com.cu",
    "com.do",
    "com.sv",
    "com.hn",
    "com.ni",
    "com.pa",
    "com.cl",
    // co.nz was missing (two *.co.nz sites
    // computed as one party); github.io is a private suffix —
    // every *.github.io site is a different party.
    "co.nz",
    "github.io",
    // The full PSL is NOT vendored: the reference route (the
    // `addr` crate) is a new dependency, and vendoring the raw
    // PSL text is a data/licensing decision still owed (PSL is
    // MPL-2.0/CC0 upstream).
    "blogspot.com",
    "azurewebsites.net",
];

/// Registrable domain (eTLD+1) under the pragmatic suffix table:
/// the last two labels, or the last three when the last two form
/// a known two-level suffix. IP literals are their own domain.
/// The answer is always a suffix of the host, so it is returned
/// as a borrowed slice: this runs twice per request check and
/// must not allocate.
pub fn registrable_domain(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host;
    }
    // The last three dot positions, oldest first; `usize::MAX`
    // marks a dot the host does not have.
    let mut dots = [usize::MAX; 3];
    for (i, b) in host.bytes().enumerate() {
        if b == b'.' {
            dots = [dots[1], dots[2], i];
        }
    }
    if dots[2] == usize::MAX {
        return host; // one label: its own domain
    }
    if dots[1] != usize::MAX && TWO_LEVEL_SUFFIXES.contains(&&host[dots[1] + 1..]) {
        // Three labels, or the whole host when it has only three.
        return if dots[0] == usize::MAX {
            host
        } else {
            &host[dots[0] + 1..]
        };
    }
    if dots[1] == usize::MAX {
        host // two labels already
    } else {
        &host[dots[1] + 1..]
    }
}

/// URL equality for main-frame determination. Only the
/// scheme and host fold case (both are case-insensitive
/// by spec); the path and query compare EXACTLY — an
/// iframe at `/Watch` is not the main frame at `/watch`,
/// and lowercasing the whole URL let it masquerade as
/// one (law 1 then protected the iframe). The fragment
/// is dropped (a document request never carries one, so
/// the recorded target's fragment must not split the
/// match), a default port drops, a trailing-dot host is
/// the same host, and the root slash is the empty path
/// (`https://example.com` \u{2261} `https://example.com/`,
/// `/?q` \u{2261} `?q`) — but a trailing slash anywhere
/// else is part of the path and distinguishes
/// (`/watch/` \u{2260} `/watch`). Used by app.rs to
/// recognize a main-frame document request.
pub fn urls_equivalent(a: &str, b: &str) -> bool {
    fn norm(u: &str) -> String {
        let u = u.trim();
        let u = u.split('#').next().unwrap_or("");
        let (scheme, rest) = match u.split_once("://") {
            Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
            None => match u.strip_prefix("//") {
                Some(rest) => (String::new(), rest),
                // No authority: a bare path, compared as-is.
                None => return u.to_string(),
            },
        };
        let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(auth_end);
        // Userinfo is case-sensitive; only the host folds.
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((user, hp)) => (Some(user), hp),
            None => (None, authority),
        };
        let (host, port) = if let Some(inner) = host_port.strip_prefix('[') {
            match inner.split_once(']') {
                Some((host, after)) => (
                    format!("[{}]", host.to_ascii_lowercase()),
                    after.strip_prefix(':'),
                ),
                None => (host_port.to_ascii_lowercase(), None),
            }
        } else {
            match host_port.rsplit_once(':') {
                Some((host, port))
                    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    (host.trim_end_matches('.').to_ascii_lowercase(), Some(port))
                }
                _ => (host_port.trim_end_matches('.').to_ascii_lowercase(), None),
            }
        };
        let default_port = match scheme.as_str() {
            "http" => Some("80"),
            "https" => Some("443"),
            _ => None,
        };
        let mut out = String::new();
        if !scheme.is_empty() {
            out.push_str(&scheme);
            out.push_str("://");
        } else {
            out.push_str("//");
        }
        if let Some(user) = userinfo {
            out.push_str(user);
            out.push('@');
        }
        out.push_str(&host);
        if let Some(port) = port {
            if Some(port) != default_port {
                out.push(':');
                out.push_str(port);
            }
        }
        // The root slash alone is the empty path; any
        // other trailing slash stays.
        let tail = if tail == "/" {
            ""
        } else if let Some(query) = tail.strip_prefix("/?") {
            // Rebuilt below without the slash.
            out.push('?');
            out.push_str(query);
            return out;
        } else {
            tail
        };
        out.push_str(tail);
        out
    }
    norm(a) == norm(b)
}
// ---------------------------------------------------------------------------
// Patterns
// ---------------------------------------------------------------------------

/// One piece of a pattern segment: literal bytes, or the `^`
/// separator (any one character that is not a letter, digit, or
/// one of `_-.%` — or the end of the URL).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Lit(String),
    Sep,
}

/// A compiled ABP pattern body (the part after `||` handling and
/// option stripping): segments split by `*`, each a sequence of
/// literal/separator pieces, with optional `|` edge anchors.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    anchor_start: bool,
    anchor_end: bool,
    segments: Vec<Vec<Piece>>,
}

fn is_separator_byte(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'%'))
}

/// Try to match one segment's pieces starting exactly at `pos`;
/// returns the end position on success. `truncated` says
/// `url` is a capped prefix of a longer URL: its end is not
/// the string's end, so a separator does not match there.
fn segment_match_at(pieces: &[Piece], url: &[u8], pos: usize, truncated: bool) -> Option<usize> {
    let mut p = pos;
    for piece in pieces {
        match piece {
            Piece::Lit(lit) => {
                let lb = lit.as_bytes();
                if p + lb.len() > url.len() || &url[p..p + lb.len()] != lb {
                    return None;
                }
                p += lb.len();
            }
            Piece::Sep => {
                if p == url.len() && !truncated {
                    // Separator may match end-of-string.
                } else if p < url.len() && is_separator_byte(url[p]) {
                    p += 1;
                } else {
                    return None;
                }
            }
        }
    }
    Some(p)
}

/// Find a segment match at or after `from`; returns (start, end).
fn segment_find(
    pieces: &[Piece],
    url: &[u8],
    from: usize,
    truncated: bool,
) -> Option<(usize, usize)> {
    if pieces.is_empty() {
        return Some((from, from));
    }
    // A segment beginning with literals can only start where its
    // first literal piece could begin after any leading separators
    // (each leading Sep consumes at most one byte, or zero at the
    // end of the string).
    let mut leading_seps = 0usize;
    for piece in pieces {
        if *piece == Piece::Sep {
            leading_seps += 1;
        } else {
            break;
        }
    }
    let mut start = from;
    loop {
        if start > url.len() {
            return None;
        }
        if let Some(end) = segment_match_at(pieces, url, start, truncated) {
            return Some((start, end));
        }
        if start == url.len() {
            return None;
        }
        start += 1;
        // Leading separators bound how far the *pieces* can slide:
        // the search itself is over start positions, and
        // segment_match_at handles separator consumption, so no
        // extra pruning is needed beyond the string end.
        let _ = leading_seps;
    }
}

impl Pattern {
    fn compile(body: &str) -> Self {
        let mut b = body;
        let mut anchor_start = false;
        let mut anchor_end = false;
        if let Some(rest) = b.strip_prefix('|') {
            anchor_start = true;
            b = rest;
        }
        if b.len() > 1 && b.ends_with('|') {
            anchor_end = true;
            b = &b[..b.len() - 1];
        }
        let mut segments = Vec::new();
        for seg in b.split('*') {
            let mut pieces = Vec::new();
            let mut lit = String::new();
            for ch in seg.chars() {
                if ch == '^' {
                    if !lit.is_empty() {
                        pieces.push(Piece::Lit(std::mem::take(&mut lit)));
                    }
                    pieces.push(Piece::Sep);
                } else {
                    lit.push(ch);
                }
            }
            if !lit.is_empty() {
                pieces.push(Piece::Lit(lit));
            }
            segments.push(pieces);
        }
        Self {
            anchor_start,
            anchor_end,
            segments,
        }
    }

    /// Match against `url` (already lowercased). When
    /// `exact_start` is set, the first segment must begin exactly
    /// at `start` (domain-anchored rules: the remainder begins
    /// right after the matched host); otherwise it may begin at
    /// or after `start`. `truncated` says `url` is a capped
    /// prefix of a longer URL (see [`GENERIC_SCAN_CAP`]): the
    /// prefix end is not the string end, so separator-at-end
    /// and end-anchor semantics do not fire there.
    fn matches_from(&self, url: &str, start: usize, exact_start: bool, truncated: bool) -> bool {
        let bytes = url.as_bytes();
        if bytes.len() < start {
            return false;
        }
        let mut pos = start;
        let mut wildcard_end = false;
        let n = self.segments.len();
        for (i, seg) in self.segments.iter().enumerate() {
            let last = i + 1 == n;
            if seg.is_empty() {
                // A trailing `*` before the end anchor
                // (`abc*|`): the wildcard absorbs the rest
                // of the URL, so the anchor is satisfied
                // wherever the preceding segment matched —
                // including past a capped prefix.
                if last && self.anchor_end && n > 1 {
                    wildcard_end = true;
                    pos = bytes.len();
                }
                continue;
            }
            if i == 0 && (self.anchor_start || exact_start) {
                let begin = if self.anchor_start { 0 } else { start };
                match segment_match_at(seg, bytes, begin, truncated) {
                    Some(end) => pos = end,
                    None => return false,
                }
            } else if last && self.anchor_end {
                // The final segment must end exactly at the end.
                // Try every start position from pos; accept one
                // whose match ends at the string end.
                let mut s = pos;
                let mut ok = false;
                loop {
                    if s > bytes.len() {
                        break;
                    }
                    if let Some(end) = segment_match_at(seg, bytes, s, truncated) {
                        if end == bytes.len() && !truncated {
                            ok = true;
                            break;
                        }
                    }
                    if s == bytes.len() {
                        break;
                    }
                    s += 1;
                }
                if !ok {
                    return false;
                }
                pos = bytes.len();
            } else {
                match segment_find(seg, bytes, pos, truncated) {
                    Some((_, end)) => pos = end,
                    None => return false,
                }
            }
        }
        !self.anchor_end || wildcard_end || (pos == bytes.len() && !truncated) || n == 0
    }

    /// Does the pattern body begin with a literal `/`?
    /// (the anchored matcher needs this to
    /// skip an explicit `:port` segment before matching — see
    /// `decide_with_method`.)
    fn begins_with_slash(&self) -> bool {
        match self.segments.first().and_then(|seg| seg.first()) {
            Some(Piece::Lit(lit)) => lit.starts_with('/'),
            _ => false,
        }
    }

    /// The longest literal piece anywhere in the pattern (the
    /// Aho-Corasick needle candidate for generic rules: a piece
    /// that must appear verbatim in any URL the rule matches).
    fn longest_literal(&self) -> Option<String> {
        let mut best: Option<&str> = None;
        for seg in &self.segments {
            for piece in seg {
                if let Piece::Lit(lit) = piece {
                    if best.is_none_or(|b| lit.len() > b.len()) {
                        best = Some(lit.as_str());
                    }
                }
            }
        }
        best.map(std::string::ToString::to_string)
    }
}

// ---------------------------------------------------------------------------
// Aho-Corasick (multi-literal search for generic-rule candidates)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AcNode {
    /// Build-time transition map; emptied once `trans`
    /// is derived from it at the end of `build`.
    next: HashMap<u8, u32>,
    /// Scan-time transitions, sorted by byte. Most nodes
    /// have a handful of children, so a short linear scan
    /// beats hashing every URL byte (the old scan paid a
    /// SipHash lookup per byte — ~19 ns/byte on long
    /// URLs, the decide path's dominant cost there).
    trans: Vec<(u8, u32)>,
    fail: u32,
    out: Vec<u32>,
}

struct AhoCorasick {
    nodes: Vec<AcNode>,
    /// Dense root transitions: the root is where most
    /// bytes of a benign URL resolve, so it gets a table
    /// instead of a scan. 0 = stay at the root.
    root: [u32; 256],
}

impl AhoCorasick {
    fn build(needles: &[String]) -> Self {
        let mut nodes: Vec<AcNode> = vec![AcNode::default()];
        for (id, needle) in needles.iter().enumerate() {
            let mut state = 0usize;
            for &b in needle.as_bytes() {
                let nxt = {
                    let node = &nodes[state];
                    node.next.get(&b).copied()
                };
                state = match nxt {
                    Some(s) => s as usize,
                    None => {
                        let s = nodes.len();
                        nodes.push(AcNode::default());
                        nodes[state].next.insert(b, s as u32);
                        s
                    }
                };
            }
            nodes[state].out.push(id as u32);
        }
        // Failure links, breadth-first.
        let mut queue: std::collections::VecDeque<u32> = std::collections::VecDeque::new();
        let root_children: Vec<u32> = nodes[0].next.values().copied().collect();
        for child in root_children {
            nodes[child as usize].fail = 0;
            queue.push_back(child);
        }
        while let Some(state) = queue.pop_front() {
            let state = state as usize;
            // Propagate outputs along the fail chain lazily by
            // copying the fail node's outputs into this node.
            let fail = nodes[state].fail as usize;
            if fail != state && !nodes[fail].out.is_empty() {
                let outs = nodes[fail].out.clone();
                nodes[state].out.extend(outs);
            }
            let transitions: Vec<(u8, u32)> =
                nodes[state].next.iter().map(|(b, s)| (*b, *s)).collect();
            for (b, child) in transitions {
                let mut f = nodes[state].fail as usize;
                let target = loop {
                    if let Some(&t) = nodes[f].next.get(&b) {
                        break t as usize;
                    }
                    if f == 0 {
                        break 0;
                    }
                    f = nodes[f].fail as usize;
                };
                nodes[child as usize].fail = target as u32;
                queue.push_back(child);
            }
        }
        // Freeze the transitions into their scan shape:
        // sorted vectors per node, a dense table for the
        // root, and the build maps dropped.
        let mut root = [0u32; 256];
        for (node_idx, node) in nodes.iter_mut().enumerate() {
            let mut trans: Vec<(u8, u32)> = std::mem::take(&mut node.next).into_iter().collect();
            trans.sort_unstable();
            if node_idx == 0 {
                for (b, child) in &trans {
                    root[*b as usize] = *child;
                }
            }
            node.trans = trans;
        }
        Self { nodes, root }
    }

    /// Invoke `f(needle_id)` for every needle occurrence in
    /// `text`. Ids may repeat (overlapping occurrences); callers
    /// dedupe.
    fn scan<F: FnMut(u32)>(&self, text: &[u8], mut f: F) {
        if self.nodes.is_empty() {
            return;
        }
        let mut state = 0usize;
        for &b in text {
            loop {
                if state == 0 {
                    state = self.root[b as usize] as usize;
                    break;
                }
                let node = &self.nodes[state];
                let mut found = None;
                for (tb, child) in &node.trans {
                    if *tb == b {
                        found = Some(*child);
                        break;
                    }
                    if *tb > b {
                        break;
                    }
                }
                match found {
                    Some(t) => {
                        state = t as usize;
                        break;
                    }
                    None => state = node.fail as usize,
                }
            }
            for &id in &self.nodes[state].out {
                f(id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// A `domain=` restriction (also reused for page-flag scoping):
/// applies when the page host matches an include entry (or there
/// are no includes) and no exclude entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DomainSet {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl DomainSet {
    fn parse(value: &str) -> Self {
        let mut include = Vec::new();
        let mut exclude = Vec::new();
        for part in value.split('|') {
            let part = part.trim().to_ascii_lowercase();
            if let Some(neg) = part.strip_prefix('~') {
                if !neg.is_empty() {
                    exclude.push(neg.to_string());
                }
            } else if !part.is_empty() {
                include.push(part);
            }
        }
        Self { include, exclude }
    }

    fn matches(&self, page_host: &str) -> bool {
        if self.exclude.iter().any(|e| host_matches(page_host, e)) {
            return false;
        }
        self.include.is_empty() || self.include.iter().any(|e| host_matches(page_host, e))
    }

    fn parse_cosmetic(scope: &str) -> Self {
        let mut include = Vec::new();
        let mut exclude = Vec::new();
        for part in scope.split(',') {
            let part = part.trim().to_ascii_lowercase();
            // Strip it; the rule scopes to the host either way
            // in Pico's data-only scriptlet model.
            let part = part
                .strip_suffix(">>")
                .map(std::string::ToString::to_string)
                .unwrap_or(part);
            if let Some(neg) = part.strip_prefix('~') {
                if !neg.is_empty() {
                    exclude.push(neg.to_string());
                }
            } else if !part.is_empty() {
                include.push(part);
            }
        }
        Self { include, exclude }
    }
}

/// One `domain=` entry against a page host. Plain entries cover
/// the host and its subdomains. Entries ending in `.*` (89 of
/// them in the shipped lists — `gentside.*`, `ohmymag.*`) are
/// TLD wildcards: they match when the host with its final label
/// stripped equals the stem or ends with `.<stem>`.
fn host_matches(page_host: &str, entry: &str) -> bool {
    if let Some(stem) = entry.strip_suffix(".*") {
        if stem.is_empty() || stem.contains('*') {
            return false;
        }
        let bare = match page_host.rfind('.') {
            Some(i) if i > 0 => &page_host[..i],
            _ => page_host,
        };
        return bare == stem
            || bare
                .strip_suffix(stem)
                .is_some_and(|pre| pre.ends_with('.'));
    }
    page_host == entry
        || page_host
            .strip_suffix(entry)
            .is_some_and(|pre| pre.ends_with('.'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageFlag {
    Generichide,
    Genericblock,
    Elemhide,
}

/// `push` files a scope under its kind; `scopes` reads one kind
/// back.
#[derive(Debug, Default)]
struct PageFlags {
    generichide: Vec<Option<DomainSet>>,
    genericblock: Vec<Option<DomainSet>>,
    elemhide: Vec<Option<DomainSet>>,
}

impl PageFlags {
    fn push(&mut self, scope: Option<DomainSet>, flag: PageFlag) {
        match flag {
            PageFlag::Generichide => self.generichide.push(scope),
            PageFlag::Genericblock => self.genericblock.push(scope),
            PageFlag::Elemhide => self.elemhide.push(scope),
        }
    }

    fn scopes(&self, flag: PageFlag) -> &[Option<DomainSet>] {
        match flag {
            PageFlag::Generichide => &self.generichide,
            PageFlag::Genericblock => &self.genericblock,
            PageFlag::Elemhide => &self.elemhide,
        }
    }
}

#[derive(Debug, Clone)]
struct NetRule {
    /// The pattern text (lowercased, options stripped) — the
    /// identity used for dedupe and `$badfilter` twinning.
    text: String,
    pattern: Pattern,
    /// `||host` anchor, when present: the rule is indexed under
    /// this host and only applies to it and its subdomains; the
    /// pattern remainder matches right after the host in the URL.
    anchor_host: Option<String>,
    exception: bool,
    important: bool,
    /// Some(true) = `$third-party` only; Some(false) =
    /// `~third-party` (first-party only); None = either.
    party: Option<bool>,
    types_pos: u32,
    types_neg: u32,
    domains: Option<DomainSet>,
    page_flag: Option<PageFlag>,
    /// Empty = any method. Deny wins, as with types.
    methods_pos: Vec<String>,
    methods_neg: Vec<String>,
    to: Option<DomainSet>,
    /// `$removeparam` payload: when present the
    /// rule lives in the engine's rewrite table, never in the
    /// block indexes — it strips query parameters instead of
    /// blocking. Always `None` for block/exception rules in the
    /// matcher pass.
    remove_param: Option<RemoveParam>,
}

/// One `$removeparam` specification: a query-parameter name
/// (lowercased at parse) to strip from a matching request's
/// URL. `inverse` is the `~name` form: strip every parameter
/// EXCEPT this one. The `/regex/` form is not represented —
/// it is skipped at parse, with the engine's regex posture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveParam {
    pub name: String,
    pub inverse: bool,
}

impl NetRule {
    fn method_allows(&self, method: Option<&str>) -> bool {
        if self.methods_pos.is_empty() && self.methods_neg.is_empty() {
            return true;
        }
        // A caller that cannot name the method cannot satisfy a
        // method-scoped rule: the rule does not apply (fail-open
        // — an uninformed caller never gets blocked by it).
        let Some(m) = method else { return false };
        let m = m.to_ascii_lowercase();
        if self.methods_neg.contains(&m) {
            return false;
        }
        self.methods_pos.is_empty() || self.methods_pos.contains(&m)
    }

    fn types_allow(&self, t: ResourceType) -> bool {
        let bit = t.bit();
        if self.types_neg & bit != 0 {
            return false;
        }
        self.types_pos == 0 || self.types_pos & bit != 0
    }

    /// The dedupe/badfilter identity: pattern text + the full
    /// option set, minus the `badfilter` flag itself.
    ///
    /// The exception bit is part of the identity. (Zero shipped
    /// collisions — a refreshed list could have created one.)
    fn identity(&self, options_key: &str) -> String {
        format!(
            "{}\u{1}{}\u{1}{}",
            self.text,
            options_key,
            if self.exception { "exc" } else { "blk" }
        )
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CompileReport {
    pub total_lines: usize,
    pub comments: usize,
    pub network_rules: usize,
    pub network_exceptions: usize,
    /// Cosmetic hide LINES accepted (generic + host-specific,
    /// before deduplication/subtraction) — the line-accounting
    /// counterpart to the compiled-set counts below.
    pub cosmetic_lines: usize,
    pub cosmetic_generic: usize,
    pub cosmetic_specific_hosts: usize,
    pub cosmetic_specific_rules: usize,
    pub cosmetic_exceptions: usize,
    pub page_flag_rules: usize,
    /// `##+js(...)` LINES compiled into the scriptlet payload.
    /// [`scriptlet_entries`](Self::scriptlet_entries) is
    /// the per-host entry count those lines produced.
    pub scriptlet_rules: usize,
    /// Scriptlet payload entries across all hosts (after
    /// deduplication and exception subtraction).
    pub scriptlet_entries: usize,
    /// Host keys carrying at least one scriptlet entry.
    pub scriptlet_hosts: usize,
    /// `#@#+js(...)` exception LINES compiled (they subtract
    /// matching entries; a line is counted once however many
    /// entries it removes).
    pub scriptlet_exceptions: usize,
    /// Generic (unscoped) scriptlet entries — the shipped
    /// lists define none, but the channel exists.
    pub scriptlet_generic: usize,
    pub skipped_regex: usize,
    pub skipped_procedural: usize,
    pub skipped_scriptlet: usize,
    pub skipped_unsupported_option: usize,
    /// `$replace=` network rules: counted apart because the reason
    /// is structural — WebView2 offers no response- body mutation
    /// for network requests, and the reference filter engine lacks
    /// `$replace` for the same reason.
    pub skipped_replace: usize,
    pub skipped_other: usize,
    pub skipped_invalid: usize,
    pub badfilter_neutralized: usize,
    /// `$badfilter` lines that reached the matcher pass (each
    /// disables its twin and never applies itself).
    pub badfilter_rules: usize,
    pub duplicates_removed: usize,
    pub generic_always_rules: usize,
    /// Plain-name `$removeparam` rules compiled into the
    /// rewrite table. They are not block rules
    /// and never enter `network_rules`; the pipeline consults
    /// them only after a request is otherwise allowed.
    pub removeparam_rules: usize,
    /// Lines inside a `!#if` branch Pico's environment profile
    /// evaluates to false: not compiled, counted
    /// here so every line stays accounted for.
    pub skipped_conditional: usize,
    /// `!#include` lines that reached the compiler unresolved:
    /// acquisition expands them before compile
    /// in the public edition, so a nonzero count means a stale
    /// cache or the bundled-snapshot edition, whose sublists are
    /// not part of the pinned snapshot.
    pub includes_dropped: usize,
}

impl CompileReport {
    pub fn skipped_total(&self) -> usize {
        self.skipped_regex
            + self.skipped_procedural
            + self.skipped_scriptlet
            + self.skipped_unsupported_option
            + self.skipped_replace
            + self.skipped_other
            + self.skipped_invalid
            + self.skipped_conditional
            + self.includes_dropped
    }
    /// Network lines that carried a rule (compiled + skipped for
    /// a *known* unsupported feature). The compile-quality ratio
    /// the tests threshold on.
    pub fn network_accounted(&self) -> usize {
        self.network_rules
            + self.network_exceptions
            + self.skipped_regex
            + self.skipped_unsupported_option
            + self.skipped_replace
            + self.skipped_other
    }
}

// ---------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------

pub struct ShieldEngine {
    rules: Vec<NetRule>,
    /// Domain-anchored rules by anchor host.
    by_host: HashMap<String, Vec<u32>>,
    /// Generic rules reachable through the AC needle index.
    ac: AhoCorasick,
    ac_rules: Vec<Vec<u32>>,
    /// Generic rules with no usable needle (< 3 chars): always
    /// candidates. Kept few by construction; counted in the
    /// report.
    always: Vec<u32>,
    page_flags: PageFlags,
    generic_cosmetic: Vec<String>,
    specific_cosmetic: HashMap<String, Vec<String>>,
    /// Host/entity -> generic-set selectors a scoped `#@#`
    /// exception (or an exclude-only `##` rule, via its inverted
    /// exception) suppresses on that host.
    generic_exceptions: HashMap<String, Vec<String>>,
    generic_scriptlets: Vec<ScriptletEntry>,
    specific_scriptlets: HashMap<String, Vec<ScriptletEntry>>,
    /// Host/entity -> scriptlet entries suppressed on that
    /// host: the exclude half of an exclude-only rule
    /// (`~host##+js(...)`, whose entry itself is generic)
    /// and scoped `#@#+js` exceptions whose entry reaches
    /// the host through a parent-domain walk the compile
    /// subtraction cannot see. Mirrors the cosmetic
    /// generic-exception channel.
    /// Each entry carries its scope's exclude list: an
    /// exception `example.com,~sub.example.com#@#+js(...)`
    /// suppresses on example.com and below EXCEPT the
    /// excluded host, and an exclude-only exception
    /// (`~sub.example.com#@#+js(...)`) is global-minus-one
    /// and ships under the empty key the runtime always
    /// collects.
    generic_scriptlet_exceptions: HashMap<String, Vec<(ScriptletEntry, Vec<String>)>>,
    /// `$removeparam` rules, kept out of the
    /// block indexes: the corpus carries ~220, so the rewrite
    /// pass scans them linearly with the same option checks the
    /// matcher applies (party, types, method, `domain=`, `to=`,
    /// pattern) — minus the document law, which is a blocking
    /// law and removeparam's whole point is documents.
    remove_rules: Vec<NetRule>,
    report: CompileReport,
    /// The full (unbounded-budget) cosmetic script, built
    /// once and reused: the install sequence derives the
    /// budget from the full script's length and then
    /// builds the script again under that budget, which
    /// paid the whole generation twice. The fourth field
    /// is the exact minimal budget that admits every
    /// host, so a cached script is served only when the
    /// caller's budget would have admitted them all —
    /// byte-identical to building fresh. Scriptlet twin
    /// below.
    cosmetic_cache: std::sync::OnceLock<(String, usize, usize, usize)>,
    scriptlet_cache: std::sync::OnceLock<(String, usize, usize, usize)>,
}

/// Options the parser understands exactly.
const TYPE_OPTION_NAMES: &[&str] = &[
    "document",
    "doc",
    "subdocument",
    "frame",
    "script",
    "image",
    "stylesheet",
    "css",
    "xmlhttprequest",
    "xhr",
    "media",
    "font",
    "websocket",
    "ping",
    "beacon",
    "other",
];
const UNSUPPORTED_OPTIONS: &[&str] = &[
    "csp",
    "redirect",
    "redirect-rule",
    "rewrite",
    "match-case",
    "popup",
    "webrtc",
    "sitekey",
    "collapse",
    "donor",
    "urlskip",
    "denyallow",
    "header",
    "permissions",
    "uritransform",
    "popunder",
];

struct ParsedOptions {
    party: Option<bool>,
    types_pos: u32,
    types_neg: u32,
    domains: Option<DomainSet>,
    important: bool,
    badfilter: bool,
    page_flag: Option<PageFlag>,
    methods_pos: Vec<String>,
    methods_neg: Vec<String>,
    to: Option<DomainSet>,
    /// `$removeparam` payload.
    remove_param: Option<RemoveParam>,
    /// Canonical option string (badfilter removed) for identity.
    key: String,
}

enum OptParse {
    Ok(Box<ParsedOptions>),
    /// An option the engine does not implement: skip the rule.
    Unsupported,
    /// A `$replace=` rule: skipped, but counted in its own
    /// report category (see [`CompileReport::skipped_replace`]).
    Replace,
    /// The option tail was not option-shaped at all: the `$` was
    /// part of the pattern.
    NotOptions,
}

/// Parse an option tail (`a,b=c,~d`). `NotOptions` unless every
/// comma part is option-shaped AND at least one is a known name.
fn parse_options(tail: &str) -> OptParse {
    // `$replace=` is intercepted before the comma split: its
    // value is a /regex/replacement/ pair whose commas belong
    // to the value, not to the option grammar. (Without this,
    // a replace rule containing a comma would fall through to
    // NotOptions and be compiled as a never-matching pattern —
    // a silent misapplication.)
    let tail_lower = tail.to_ascii_lowercase();
    if tail_lower == "replace"
        || tail_lower.starts_with("replace=")
        || tail_lower.contains(",replace=")
        || tail_lower.contains(",replace,")
    {
        return OptParse::Replace;
    }
    let mut out = ParsedOptions {
        party: None,
        types_pos: 0,
        types_neg: 0,
        domains: None,
        important: false,
        badfilter: false,
        page_flag: None,
        methods_pos: Vec::new(),
        methods_neg: Vec::new(),
        to: None,
        remove_param: None,
        key: String::new(),
    };
    let mut key_parts: Vec<String> = Vec::new();
    let mut any_known = false;
    for raw_part in tail.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return OptParse::NotOptions;
        }
        let (neg, name, value) = match part.split_once('=') {
            Some((n, v)) => {
                let (neg, n) = if let Some(stripped) = n.strip_prefix('~') {
                    (true, stripped)
                } else {
                    (false, n)
                };
                (neg, n, Some(v))
            }
            None => {
                if let Some(stripped) = part.strip_prefix('~') {
                    (true, stripped, None)
                } else {
                    (false, part, None)
                }
            }
        };
        // Option names are case-insensitive (`$SCRIPT`
        // is `$script`): fold the name before matching,
        // or an uppercase option tail read as pattern
        // text and the rule silently never fired.
        let name_owned = name.to_ascii_lowercase();
        let name = name_owned.as_str();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return OptParse::NotOptions;
        }
        if UNSUPPORTED_OPTIONS.contains(&name) {
            return OptParse::Unsupported;
        }
        match name {
            "third-party" | "first-party" => {
                if value.is_some() {
                    return OptParse::Unsupported;
                }
                let third = name == "third-party";
                out.party = Some(third != neg);
                any_known = true;
            }
            "1p" | "strict1p" => {
                if value.is_some() {
                    return OptParse::Unsupported;
                }
                // `~1p` inverts like `~third-party` does.
                out.party = Some(neg);
                any_known = true;
            }
            "3p" | "strict3p" => {
                if value.is_some() {
                    return OptParse::Unsupported;
                }
                out.party = Some(!neg);
                any_known = true;
            }
            // `$all`: every resource type, document
            // included. It must set the type bits, not
            // read as a no-op: law 1 admits a main-frame
            // block only from a rule carrying the
            // document bit, and an anchored `$all` rule
            // is exactly such a rule.
            "all" => {
                if value.is_some() {
                    return OptParse::Unsupported;
                }
                const ALL_TYPES: u32 = (1 << 11) - 1;
                if neg {
                    out.types_neg |= ALL_TYPES;
                } else {
                    out.types_pos |= ALL_TYPES;
                }
                any_known = true;
            }
            "important" => {
                // `~important` / `$important=x` are not
                // list syntax: skip, never silently invert
                // or ignore.
                if neg || value.is_some() {
                    return OptParse::Unsupported;
                }
                out.important = true;
                any_known = true;
            }
            // `$removeparam=name` / `$removeparam=~name`:
            // plain parameter names only. The
            // `/regex/` value form is unsupported with the rest
            // of the regex posture, a negated `~removeparam`
            // option is not a uBO form, and a bare `$removeparam`
            // with no value names nothing to strip — all three
            // skip the rule rather than misapply it.
            "removeparam" => {
                if neg {
                    return OptParse::Unsupported;
                }
                let Some(v) = value else {
                    return OptParse::Unsupported;
                };
                let v = v.trim();
                let (inverse, name) = match v.strip_prefix('~') {
                    Some(rest) => (true, rest),
                    None => (false, v),
                };
                if name.is_empty() || name.starts_with('/') || name.contains(char::is_whitespace) {
                    return OptParse::Unsupported;
                }
                out.remove_param = Some(RemoveParam {
                    name: name.to_ascii_lowercase(),
                    inverse,
                });
                any_known = true;
            }
            "badfilter" => {
                if neg || value.is_some() {
                    return OptParse::Unsupported;
                }
                out.badfilter = true;
                any_known = true;
            }
            "domain" | "from" | "to" => {
                // `from=` is uBO's spelling of `domain=`.
                // An empty value (`$domain=`, `$domain=~`)
                // would widen to everywhere: skip.
                if neg || value.is_none() {
                    return OptParse::Unsupported;
                }
                let set = DomainSet::parse(value.unwrap_or(""));
                if set.include.is_empty() && set.exclude.is_empty() {
                    return OptParse::Unsupported;
                }
                if name == "to" {
                    out.to = Some(set);
                } else {
                    out.domains = Some(set);
                }
                any_known = true;
            }
            "method" => {
                if value.is_none() {
                    return OptParse::Unsupported;
                }
                for m in value.unwrap_or("").split('|') {
                    // Real syntax negates inside the value:
                    // `$method=~get`. `$~method=get` is the
                    // same statement and stays accepted.
                    let m = m.trim().to_ascii_lowercase();
                    let (entry_neg, m) = match m.strip_prefix('~') {
                        Some(rest) => (true, rest.to_string()),
                        None => (false, m),
                    };
                    if m.is_empty() || !m.chars().all(|c| c.is_ascii_alphabetic() || c == '-') {
                        return OptParse::Unsupported;
                    }
                    if neg != entry_neg {
                        out.methods_neg.push(m);
                    } else {
                        out.methods_pos.push(m);
                    }
                }
                any_known = true;
            }
            "generichide" | "ghide" | "genericblock" | "elemhide" => {
                if neg || value.is_some() {
                    return OptParse::Unsupported;
                }
                out.page_flag = Some(match name {
                    "genericblock" => PageFlag::Genericblock,
                    "elemhide" => PageFlag::Elemhide,
                    _ => PageFlag::Generichide,
                });
                any_known = true;
            }
            _ if TYPE_OPTION_NAMES.contains(&name) => {
                if value.is_some() {
                    return OptParse::Unsupported;
                }
                if let Some(bit) = type_bit_for_name(name) {
                    if neg {
                        out.types_neg |= bit;
                    } else {
                        out.types_pos |= bit;
                    }
                }
                any_known = true;
            }
            _ => return OptParse::Unsupported,
        }
        if name != "badfilter" {
            key_parts.push(part.to_ascii_lowercase());
        }
    }
    if !any_known {
        return OptParse::NotOptions;
    }
    key_parts.sort();
    out.key = key_parts.join(",");
    OptParse::Ok(Box::new(out))
}

/// Why a rule's option tail stops it from compiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptSkip {
    None,
    Unsupported,
    Replace,
}

/// Split a network rule into (body, options, skip) at the
/// first `$` whose tail parses as options. ABP patterns may
/// contain literal `$` (rare); those survive as pattern text.
fn split_options(rule: &str) -> (&str, Option<ParsedOptions>, OptSkip) {
    let mut search_from = 0;
    while let Some(rel) = rule[search_from..].find('$') {
        let at = search_from + rel;
        match parse_options(&rule[at + 1..]) {
            OptParse::Ok(opts) => return (&rule[..at], Some(*opts), OptSkip::None),
            OptParse::Unsupported => return (&rule[..at], None, OptSkip::Unsupported),
            OptParse::Replace => return (&rule[..at], None, OptSkip::Replace),
            OptParse::NotOptions => search_from = at + 1,
        }
    }
    (rule, None, OptSkip::None)
}

// ---------------------------------------------------------------------------
// List preprocessing: `!#if` conditionals and
// `!#include` sublists
// ---------------------------------------------------------------------------

/// Pico's `!#if` environment profile. uBO
/// evaluates `!#if` conditions against a fixed token table;
/// Pico's values are knowable constants of the product:
///
/// - `env_chromium` = true — WebView2's engine sets this token.
/// - `ext_ublock` = true — Pico consumes the uBlock lists with
///   uBO semantics, so uBO-targeted branches apply.
/// - `cap_html_filtering` = false — Pico has no `$replace`/HTML
///   filtering; the `!#else` fallbacks (scriptlets) are the
///   branches written for engines like this one.
/// - `env_mobile` = false — desktop browser.
/// - `ext_ubol` = false — Pico is not uBlock Origin Lite.
/// - `ext_abp` = false, `adguard` = false (and every
///   `adguard_*` token) — Pico is neither of those products.
/// - `env_firefox` / `env_safari` / `cap_ipaddress` = false.
///
/// Any token not listed is false, which is also uBO's answer
/// for a token its table does not know.
fn shield_env_token(token: &str) -> bool {
    matches!(token, "env_chromium" | "ext_ublock")
}

/// Evaluate one `!#if` condition against [`shield_env_token`].
/// Grammar: `expr := or; or := and ("||" and)*; and := unary
/// ("&&" unary)*; unary := "!" unary | "(" expr ")" | TOKEN`.
/// The shipped lists use single (optionally negated) tokens;
/// the compound forms exist in the included sublists.
/// A malformed condition evaluates to false — the branch is
/// dropped, never misapplied (fail-open: fewer rules, and the
/// lines are counted in `skipped_conditional`).
fn eval_if_condition(expr: &str) -> bool {
    // Recursion cap: a hostile or corrupted list line
    // (`!#if !!!!!...` a hundred thousand deep, or the
    // same in parens) must evaluate false, not overflow
    // the stack and take the process down at compile.
    // Real conditions nest a handful of levels.
    const MAX_DEPTH: usize = 64;
    fn parse_or(t: &[String], i: &mut usize, depth: usize) -> Option<bool> {
        let mut v = parse_and(t, i, depth)?;
        while t.get(*i).map(std::string::String::as_str) == Some("||") {
            *i += 1;
            let r = parse_and(t, i, depth)?;
            v = v || r;
        }
        Some(v)
    }
    fn parse_and(t: &[String], i: &mut usize, depth: usize) -> Option<bool> {
        let mut v = parse_unary(t, i, depth)?;
        while t.get(*i).map(std::string::String::as_str) == Some("&&") {
            *i += 1;
            let r = parse_unary(t, i, depth)?;
            v = v && r;
        }
        Some(v)
    }
    fn parse_unary(t: &[String], i: &mut usize, depth: usize) -> Option<bool> {
        if depth > MAX_DEPTH {
            return None;
        }
        match t.get(*i).map(std::string::String::as_str) {
            Some("!") => {
                *i += 1;
                Some(!parse_unary(t, i, depth + 1)?)
            }
            Some("(") => {
                *i += 1;
                let v = parse_or(t, i, depth + 1)?;
                if t.get(*i).map(std::string::String::as_str) != Some(")") {
                    return None;
                }
                *i += 1;
                Some(v)
            }
            Some(tok) if !matches!(tok, ")" | "&&" | "||") => {
                *i += 1;
                Some(shield_env_token(tok))
            }
            _ => None,
        }
    }
    // Tokenize: words, `!`, parens, `&&`, `||` are the only
    // shapes; any other character fails the whole condition.
    let mut toks: Vec<String> = Vec::new();
    let mut word = String::new();
    let b = expr.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b' ' | b'\t' => {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                i += 1;
            }
            b'!' | b'(' | b')' => {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                toks.push((b[i] as char).to_string());
                i += 1;
            }
            b'&' | b'|' => {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                if i + 1 < b.len() && b[i + 1] == b[i] {
                    toks.push(format!("{}{}", b[i] as char, b[i] as char));
                    i += 2;
                } else {
                    return false;
                }
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.' => {
                word.push(c as char);
                i += 1;
            }
            _ => return false,
        }
    }
    if !word.is_empty() {
        toks.push(word);
    }
    let mut pos = 0usize;
    match parse_or(&toks, &mut pos, 0) {
        Some(v) if pos == toks.len() => v,
        _ => false,
    }
}

/// One open `!#if` frame on the compile pass's conditional
/// stack.
struct IfFrame {
    /// Whether the enclosing context is active.
    parent_active: bool,
    /// Whether the CURRENT branch is active.
    active: bool,
    /// Whether any branch of this frame has been active yet
    /// (drives `!#else`).
    taken: bool,
    else_seen: bool,
}

/// The outcome of expanding one list's `!#include` directives.
pub struct IncludeOutcome {
    pub text: String,
    /// Sublists fetched and inlined.
    pub resolved: usize,
    /// Include lines dropped by the guards (cycle, depth,
    /// invalid name) — the sublist's rules simply never exist,
    /// the fail-open direction.
    pub dropped: usize,
}

/// Maximum `!#include` nesting depth. uBO's
/// shipped sublists nest one level; the cap exists so a cyclic
/// or pathological list cannot recurse without bound.
const MAX_INCLUDE_DEPTH: usize = 4;

/// Default cap on total expanded `!#include` output bytes:
/// the largest single list's download cap (see
/// `core::lists`), so an expansion can never grow past what
/// the biggest list may itself be. Callers with a smaller
/// parent cap pass it through [`expand_includes_capped`].
pub const MAX_EXPANDED_INCLUDE_BYTES: usize = 8 * 1024 * 1024;

/// Cap on the number of sublists one expansion resolves.
/// Shipped lists include a handful; the cap bounds the
/// fetch-and-inline work a pathological list can demand
/// (repeated sibling includes included).
pub const MAX_INCLUDE_COUNT: usize = 64;

/// A legal `!#include` target: a bare file name in the SAME
/// directory as the including list (uBO's rule). No path
/// separators, no `..`, no leading dot — the resolver can only
/// ever be pointed at a sibling of a canonical list.
fn valid_include_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The URL prefix pattern matching reads, and whether it
/// is a truncated prefix of a longer URL. One cap for every
/// matching path — generic scan, anchored rules,
/// always-candidates, `$removeparam` — so per-request cost
/// is bounded by [`GENERIC_SCAN_CAP`], never by a
/// page-minted URL length.
fn capped_match_view(url_lower: &str) -> (&str, bool) {
    if url_lower.len() <= GENERIC_SCAN_CAP {
        (url_lower, false)
    } else {
        (
            &url_lower[..url_lower.floor_char_boundary(GENERIC_SCAN_CAP)],
            true,
        )
    }
}

/// Expand a list text's `!#include` directives in place:
/// each directive line is replaced by the
/// resolved sublist's text, recursively. `resolve` maps a
/// validated bare file name to the sublist's text (the public
/// edition's acquisition fetches it from the including list's
/// own directory; tests feed fixtures). Returns `None` when a
/// resolver call fails — a sublist that cannot be fetched
/// fails its parent list whole, so a half-expanded Shield
/// never runs (the acquisition layer then fails open to the
/// standing cache). Guard drops (cycle / depth / bad name)
/// return the text with that one directive removed instead.
/// Total expanded bytes and resolved-include count are
/// capped ([`MAX_EXPANDED_INCLUDE_BYTES`],
/// [`MAX_INCLUDE_COUNT`]); past either cap the expansion
/// fails whole with `None`, like a failed fetch.
pub fn expand_includes(
    text: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<IncludeOutcome> {
    expand_includes_capped(text, resolve, MAX_EXPANDED_INCLUDE_BYTES, MAX_INCLUDE_COUNT)
}

/// [`expand_includes`] with explicit caps. The acquisition
/// layer passes the parent list's own byte cap, so the
/// expanded text it caches is never larger than the cache
/// loader accepts back — an over-cap expansion fails the
/// parent honestly and the standing cache keeps serving,
/// instead of storing a cache the next launch rejects and
/// re-downloads forever.
pub fn expand_includes_capped(
    text: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
    max_expanded_bytes: usize,
    max_includes: usize,
) -> Option<IncludeOutcome> {
    #[allow(clippy::too_many_arguments)]
    fn expand_into(
        text: &str,
        depth: usize,
        stack: &mut Vec<String>,
        resolve: &dyn Fn(&str) -> Option<String>,
        out: &mut String,
        resolved: &mut usize,
        dropped: &mut usize,
        max_expanded_bytes: usize,
        max_includes: usize,
    ) -> Option<()> {
        // `!#if` stack for THIS text: an include inside a
        // branch the environment profile turns off must not
        // be fetched (a missing sublist there would fail the
        // parent whole) — the compiler drops those lines
        // unread, and expansion must do the same. The
        // directive lines themselves still pass through to
        // the output for the compiler's own accounting.
        let mut if_stack: Vec<IfFrame> = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("!#if")
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                let parent_active = if_stack.last().is_none_or(|f| f.active);
                let active = parent_active && eval_if_condition(rest.trim());
                if_stack.push(IfFrame {
                    parent_active,
                    active,
                    taken: active,
                    else_seen: false,
                });
            } else if trimmed == "!#else" {
                if let Some(f) = if_stack.last_mut() {
                    if f.else_seen {
                        f.active = false;
                    } else {
                        f.else_seen = true;
                        f.active = f.parent_active && !f.taken;
                        f.taken = true;
                    }
                }
            } else if trimmed == "!#endif" {
                if_stack.pop();
            }
            let name = line
                .trim()
                .strip_prefix("!#include")
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                .map(str::trim);
            let Some(name) = name else {
                // The byte cap covers every output line,
                // parent and sublist alike: branching includes
                // cannot grow the expansion past it.
                if out.len().saturating_add(line.len()).saturating_add(1) > max_expanded_bytes {
                    return None;
                }
                out.push_str(line);
                out.push('\n');
                continue;
            };
            if if_stack.last().is_some_and(|f| !f.active)
                || !valid_include_name(name)
                || depth >= MAX_INCLUDE_DEPTH
                || stack.iter().any(|n| n == name)
            {
                *dropped += 1;
                continue;
            }
            if *resolved >= max_includes {
                return None;
            }
            let sub = resolve(name)?;
            *resolved += 1;
            stack.push(name.to_string());
            let r = expand_into(
                &sub,
                depth + 1,
                stack,
                resolve,
                out,
                resolved,
                dropped,
                max_expanded_bytes,
                max_includes,
            );
            stack.pop();
            r?;
        }
        Some(())
    }
    let mut out = String::with_capacity(text.len().min(max_expanded_bytes));
    let mut resolved = 0usize;
    let mut dropped = 0usize;
    expand_into(
        text,
        0,
        &mut Vec::new(),
        resolve,
        &mut out,
        &mut resolved,
        &mut dropped,
        max_expanded_bytes,
        max_includes,
    )?;
    Some(IncludeOutcome {
        text: out,
        resolved,
        dropped,
    })
}

/// Apply `$removeparam` specs to a URL's query string:
/// a normal spec drops parameters whose name
/// matches (case-insensitive, raw — no percent-decoding, the
/// same surface the lists write against); an inverse spec
/// drops every parameter whose name does NOT match. The
/// fragment is preserved; a query emptied by the strip loses
/// its `?`. Returns `None` when nothing would change.
fn strip_query_params(url: &str, specs: &[&RemoveParam]) -> Option<String> {
    let (before_frag, frag) = match url.find('#') {
        Some(i) => (&url[..i], Some(&url[i..])),
        None => (url, None),
    };
    let q = before_frag.find('?')?;
    let (base, query) = (&before_frag[..q], &before_frag[q + 1..]);
    if query.is_empty() {
        return None;
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped_any = false;
    for param in query.split('&') {
        let name = param.split('=').next().unwrap_or("");
        // Percent-encoded names are the same parameter
        // (`utm%5Fsource` is `utm_source`).
        let decoded;
        let name = if name.contains('%') {
            let bytes = name.as_bytes();
            let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if bytes[i] == b'%' && i + 2 < bytes.len() {
                    if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                        out.push(hi * 16 + lo);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            decoded = String::from_utf8_lossy(&out).into_owned();
            decoded.as_str()
        } else {
            name
        };
        let name_lower = name.to_ascii_lowercase();
        let mut drop = false;
        for spec in specs {
            let hit = name_lower == spec.name;
            if hit != spec.inverse {
                drop = true;
                break;
            }
        }
        if drop {
            dropped_any = true;
        } else {
            kept.push(param);
        }
    }
    if !dropped_any {
        return None;
    }
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(frag) = frag {
        out.push_str(frag);
    }
    Some(out)
}

impl ShieldEngine {
    /// Compile the given list texts into an engine. Every line
    /// is classified and counted in the report; nothing panics
    /// on malformed input (worst case: a line is skipped).
    pub fn compile(lists: &[&str]) -> Self {
        let mut report = CompileReport::default();
        let mut raw_rules: Vec<(NetRule, String, bool)> = Vec::new(); // (rule, identity, is_badfilter)
                                                                      // `$removeparam` rules: same tuple
                                                                      // shape, neutralized by the same badfilter/dedupe pass,
                                                                      // then filed into the rewrite table instead of the
                                                                      // block indexes.
        let mut remove_raw: Vec<(NetRule, String, bool)> = Vec::new();
        let mut generic_cosmetic: HashSet<String> = HashSet::new();
        let mut cosmetic_exceptions_generic: HashSet<String> = HashSet::new();
        // Host -> selectors; and (domains, selector) exceptions to
        // subtract after all lists are read.
        let mut specific: HashMap<String, HashSet<String>> = HashMap::new();
        let mut specific_exceptions: Vec<(DomainSet, String)> = Vec::new();
        let mut page_flags = PageFlags::default();
        // Scriptlets: per-host entries, generic entries,
        // and exceptions to subtract after all lists are read.
        let mut specific_scriptlets: HashMap<String, Vec<ScriptletEntry>> = HashMap::new();
        let mut generic_scriptlets: Vec<ScriptletEntry> = Vec::new();
        let mut scriptlet_exceptions: Vec<(DomainSet, ScriptletEntry)> = Vec::new();

        for list in lists {
            // `!#if` conditional stack: scoped
            // to ONE list — a directive never spans lists, and
            // an unterminated frame dies with its list.
            let mut if_stack: Vec<IfFrame> = Vec::new();
            'lines: for raw_line in list.lines() {
                let line = raw_line.trim();
                if line.is_empty() {
                    continue;
                }
                report.total_lines += 1;
                // --- preprocessor directives ----
                // Checked before the comment catch-all, and
                // processed even inside an inactive branch
                // (nesting must be tracked to find the matching
                // `!#endif`). A commented directive (`! !#if`)
                // does not start with `!#` and stays a comment.
                if let Some(rest) = line
                    .strip_prefix("!#if")
                    .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                {
                    report.comments += 1;
                    let parent_active = if_stack.last().is_none_or(|f| f.active);
                    let active = parent_active && eval_if_condition(rest.trim());
                    if_stack.push(IfFrame {
                        parent_active,
                        active,
                        taken: active,
                        else_seen: false,
                    });
                    continue;
                }
                if line == "!#else" {
                    report.comments += 1;
                    if let Some(f) = if_stack.last_mut() {
                        if f.else_seen {
                            f.active = false;
                        } else {
                            f.else_seen = true;
                            f.active = f.parent_active && !f.taken;
                            f.taken = true;
                        }
                    }
                    continue;
                }
                if line == "!#endif" {
                    report.comments += 1;
                    if_stack.pop();
                    continue;
                }
                if line
                    .strip_prefix("!#include")
                    .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                    .is_some()
                {
                    // Counted apart, never a comment.
                    report.includes_dropped += 1;
                    continue;
                }
                if if_stack.last().is_some_and(|f| !f.active) {
                    // Inside a branch the environment profile
                    // turns off: the line is not compiled.
                    report.skipped_conditional += 1;
                    continue;
                }
                if line.starts_with('!') || line.starts_with('[') {
                    report.comments += 1;
                    continue;
                }
                // --- cosmetic family -------------------------------
                // Every cosmetic/scriptlet/page-flag marker
                // contains '#': a line without one is a
                // network rule, and the seven marker scans
                // below are skipped whole (most lines in a
                // list set are network rules).
                'cosmetic: {
                    if !line.contains('#') {
                        break 'cosmetic;
                    }
                    if line.contains("#?#") || line.contains("#@?#") {
                        report.skipped_procedural += 1;
                        continue 'lines;
                    }
                    // --- scriptlets --------------------------
                    // `host##+js(name, args...)` compiles into the
                    // per-host payload when the name is in the
                    // supported dispatch set; `#@#+js` lines are
                    // exceptions, subtracted after the pass. Any
                    // other scriptlet name is skipped-and-counted,
                    // never approximated.
                    if let Some(at) = line.find("#@#+js") {
                        let (lhs, rhs) = (&line[..at], line[at + 6..].trim());
                        match parse_scriptlet_call(rhs) {
                            Some(entry) => {
                                report.scriptlet_exceptions += 1;
                                scriptlet_exceptions.push((DomainSet::parse_cosmetic(lhs), entry));
                            }
                            None => report.skipped_invalid += 1,
                        }
                        continue 'lines;
                    }
                    if let Some(at) = line.find("##+js") {
                        let (lhs, rhs) = (&line[..at], line[at + 5..].trim());
                        match parse_scriptlet_call(rhs) {
                            Some(entry) if scriptlet_supported(&entry.name) => {
                                report.scriptlet_rules += 1;
                                let domains = DomainSet::parse_cosmetic(lhs);
                                if domains.include.is_empty() {
                                    // Exclude-only scope: generic
                                    // entry PLUS a scoped
                                    // exception, or it would run
                                    // on the excluded host too.
                                    if !domains.exclude.is_empty() {
                                        scriptlet_exceptions.push((
                                            DomainSet {
                                                include: domains.exclude,
                                                exclude: Vec::new(),
                                            },
                                            entry.clone(),
                                        ));
                                    }
                                    generic_scriptlets.push(entry);
                                } else {
                                    for host in &domains.include {
                                        specific_scriptlets
                                            .entry(host.clone())
                                            .or_default()
                                            .push(entry.clone());
                                    }
                                    // Negative scope entries (`~host`)
                                    // become subtractions, the cosmetic
                                    // convention in this engine.
                                    if !domains.exclude.is_empty() {
                                        scriptlet_exceptions.push((
                                            DomainSet {
                                                include: domains.exclude,
                                                exclude: Vec::new(),
                                            },
                                            entry,
                                        ));
                                    }
                                }
                            }
                            Some(_) => report.skipped_scriptlet += 1,
                            None => report.skipped_invalid += 1,
                        }
                        continue 'lines;
                    }
                    if line.contains("#$?#") {
                        report.skipped_other += 1;
                        continue 'lines;
                    }
                    // `host#$#generichide` (and genericblock/elemhide)
                    // are page-flag declarations, not style rules —
                    // the only `#$#` content this engine honors. Other
                    // `#$#` lines (style injections) are skipped.
                    if let Some(at) = line.find("#$#") {
                        let (lhs, rhs) = (&line[..at], line[at + 3..].trim());
                        let flag = match rhs {
                            "generichide" => Some(PageFlag::Generichide),
                            "genericblock" => Some(PageFlag::Genericblock),
                            "elemhide" => Some(PageFlag::Elemhide),
                            _ => None,
                        };
                        if let Some(flag) = flag {
                            let domains = DomainSet::parse_cosmetic(lhs);
                            let scope = if domains.include.is_empty() && domains.exclude.is_empty()
                            {
                                None
                            } else {
                                Some(domains)
                            };
                            page_flags.push(scope, flag);
                            report.page_flag_rules += 1;
                        } else {
                            report.skipped_other += 1;
                        }
                        continue 'lines;
                    }
                    if let Some(at) = line.find("#@#") {
                        let (lhs, sel) = (&line[..at], line[at + 3..].trim());
                        if !valid_selector(sel) {
                            report.skipped_invalid += 1;
                            continue 'lines;
                        }
                        report.cosmetic_exceptions += 1;
                        let domains = DomainSet::parse_cosmetic(lhs);
                        if domains.include.is_empty() && domains.exclude.is_empty() {
                            cosmetic_exceptions_generic.insert(sel.to_string());
                        } else {
                            specific_exceptions.push((domains, sel.to_string()));
                        }
                        continue 'lines;
                    }
                    if let Some(at) = line.find("##") {
                        let (lhs, sel) = (&line[..at], line[at + 2..].trim());
                        if !valid_selector(sel) {
                            report.skipped_invalid += 1;
                            continue 'lines;
                        }
                        // UBO ships PROCEDURAL filters under `##` too
                        // — `##^script:has-text(...)` html filters
                        // and selectors built on extended
                        // pseudo-classes (`:has-text`, `:upward`, …).
                        // They are classified procedural and skipped,
                        // like their `#?#` spellings.
                        if is_procedural_selector(sel) {
                            report.skipped_procedural += 1;
                            continue 'lines;
                        }
                        report.cosmetic_lines += 1;
                        let domains = DomainSet::parse_cosmetic(lhs);
                        if domains.include.is_empty() {
                            // They are now recorded as inverted
                            // exceptions, exactly like the
                            // include+exclude case below, and reach the
                            // page through the generic- exception
                            // channel.
                            generic_cosmetic.insert(sel.to_string());
                            if !domains.exclude.is_empty() {
                                specific_exceptions.push((
                                    DomainSet {
                                        include: domains.exclude,
                                        exclude: Vec::new(),
                                    },
                                    sel.to_string(),
                                ));
                            }
                        } else {
                            for host in &domains.include {
                                specific
                                    .entry(host.clone())
                                    .or_default()
                                    .insert(sel.to_string());
                            }
                            // Exclusions are applied below against
                            // concrete host keys.
                            if !domains.exclude.is_empty() {
                                specific_exceptions.push((
                                    DomainSet {
                                        include: domains.exclude,
                                        exclude: Vec::new(),
                                    },
                                    sel.to_string(),
                                ));
                            }
                        }
                        continue 'lines;
                    }
                }
                // --- network family --------------------------------
                let exception = line.starts_with("@@");
                let body_src = if exception { &line[2..] } else { line };
                if body_src.is_empty() {
                    report.skipped_invalid += 1;
                    continue;
                }
                let (body_raw, opts, skip) = split_options(body_src);
                // `/regex/` and `/regex/$script` alike:
                // regex rules are skipped-and-counted,
                // never compiled as literal patterns.
                if body_raw.starts_with('/') && body_raw.ends_with('/') && body_raw.len() >= 3 {
                    report.skipped_regex += 1;
                    continue;
                }
                match skip {
                    OptSkip::Unsupported => {
                        report.skipped_unsupported_option += 1;
                        continue;
                    }
                    OptSkip::Replace => {
                        report.skipped_replace += 1;
                        continue;
                    }
                    OptSkip::None => {}
                }
                let opts = opts.unwrap_or(ParsedOptions {
                    party: None,
                    types_pos: 0,
                    types_neg: 0,
                    domains: None,
                    important: false,
                    badfilter: false,
                    page_flag: None,
                    methods_pos: Vec::new(),
                    methods_neg: Vec::new(),
                    to: None,
                    remove_param: None,
                    key: String::new(),
                });
                let body = body_raw.to_ascii_lowercase();
                // Domain anchor (computed before the page-flag
                // extraction: flag rules scope by it, below).
                let (anchor_host, pattern_body) = if let Some(rest) = body.strip_prefix("||") {
                    let cut = rest
                        .find(|c| ['^', '/', '*', '|'].contains(&c))
                        .unwrap_or(rest.len());
                    let host = &rest[..cut];
                    if host.is_empty() || host.contains(':') {
                        (None, body.as_str())
                    } else {
                        (Some(host.to_string()), &rest[cut..])
                    }
                } else {
                    (None, body.as_str())
                };
                // Remember whether that anchor is a PLAIN host. A
                // host cut short by `*` (||torlock.*/…,
                // ||geo*targetly…), ending in `.` or `-`
                // (||adservice.google.^), or carrying a port
                // produced a by_host key no real host suffix can
                // ever equal — ~194 shipped lines were filed,
                // counted, and permanently dead, including @@
                // exceptions.
                let anchor_plain = match body.strip_prefix("||") {
                    Some(rest) => {
                        let cut = rest
                            .find(|c| ['^', '/', '*', '|'].contains(&c))
                            .unwrap_or(rest.len());
                        let host = &rest[..cut];
                        !(host.is_empty()
                            || host.contains(':')
                            || rest.as_bytes().get(cut) == Some(&b'*')
                            || host.ends_with('.')
                            || host.ends_with('-'))
                    }
                    None => true,
                };
                // Page-flag rules ($generichide & friends): the
                // flag never enters the matcher.
                if let Some(flag) = opts.page_flag {
                    let scope = match (&opts.domains, &anchor_host) {
                        (Some(d), _) => Some(d.clone()),
                        (None, Some(h)) => Some(DomainSet {
                            include: vec![h.clone()],
                            exclude: Vec::new(),
                        }),
                        (None, None) => None,
                    };
                    page_flags.push(scope, flag);
                    report.page_flag_rules += 1;
                    continue;
                }
                // One spelling needs care: a trailing "^" right
                // after a "." (||adservice.google.^ — a host-
                // PREFIX rule) would demand a separator byte
                // where real URLs have the next domain label, so
                // that final "^" is dropped and the literal
                // prefix does the work.
                let (anchor_host, pattern_body) = if anchor_plain {
                    (anchor_host, pattern_body)
                } else {
                    match body.strip_prefix("||") {
                        Some(rest) => {
                            let rest = if rest.ends_with(".^") {
                                &rest[..rest.len() - 1]
                            } else {
                                rest
                            };
                            (None, rest)
                        }
                        None => (anchor_host, pattern_body),
                    }
                };
                let text = body.clone();
                let rule = NetRule {
                    text,
                    pattern: Pattern::compile(pattern_body),
                    anchor_host,
                    exception,
                    important: opts.important,
                    party: opts.party,
                    types_pos: opts.types_pos,
                    types_neg: opts.types_neg,
                    domains: opts.domains,
                    page_flag: opts.page_flag,
                    methods_pos: opts.methods_pos,
                    methods_neg: opts.methods_neg,
                    to: opts.to,
                    remove_param: opts.remove_param.clone(),
                };
                let identity = rule.identity(&opts.key);
                // `$removeparam` rules are
                // filed apart: they rewrite instead of blocking,
                // so they must never enter the block indexes.
                if opts.remove_param.is_some() {
                    remove_raw.push((rule, identity, opts.badfilter));
                } else {
                    raw_rules.push((rule, identity, opts.badfilter));
                }
            }
        }

        // $badfilter: a badfilter rule neutralizes its twin (same
        // identity) and itself never applies.
        let bad_keys: HashSet<String> = raw_rules
            .iter()
            .filter(|(_, _, bad)| *bad)
            .map(|(_, id, _)| id.clone())
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut rules: Vec<NetRule> = Vec::new();
        for (rule, identity, is_bad) in raw_rules {
            if is_bad {
                report.badfilter_rules += 1;
                continue;
            }
            if bad_keys.contains(identity.as_str()) {
                report.badfilter_neutralized += 1;
                continue;
            }
            if !seen.insert(identity) {
                report.duplicates_removed += 1;
                continue;
            }
            if rule.exception {
                report.network_exceptions += 1;
            } else {
                report.network_rules += 1;
            }
            rules.push(rule);
        }

        // The same neutralization for the rewrite table:
        // a `$badfilter` removeparam line
        // disables its twin, duplicates collapse, and the
        // survivors are counted as removeparam rules — never
        // as network rules.
        let remove_bad_keys: HashSet<String> = remove_raw
            .iter()
            .filter(|(_, _, bad)| *bad)
            .map(|(_, id, _)| id.clone())
            .collect();
        let mut remove_rules: Vec<NetRule> = Vec::new();
        {
            let mut seen: HashSet<String> = HashSet::new();
            for (rule, identity, is_bad) in remove_raw {
                if is_bad {
                    report.badfilter_rules += 1;
                    continue;
                }
                if remove_bad_keys.contains(identity.as_str()) {
                    report.badfilter_neutralized += 1;
                    continue;
                }
                if !seen.insert(identity) {
                    report.duplicates_removed += 1;
                    continue;
                }
                report.removeparam_rules += 1;
                remove_rules.push(rule);
            }
        }

        // Cosmetic exceptions subtract.
        for sel in &cosmetic_exceptions_generic {
            generic_cosmetic.remove(sel);
        }
        for (domains, sel) in &specific_exceptions {
            // In place: cloning every host key per
            // exception was quadratic allocation churn at
            // list scale (exceptions x specific hosts).
            for (host, set) in specific.iter_mut() {
                if domains.matches(host) {
                    set.remove(sel);
                }
            }
        }
        let specific_cosmetic: HashMap<String, Vec<String>> = specific
            .into_iter()
            .filter(|(_, set)| !set.is_empty())
            .map(|(host, set)| {
                let mut v: Vec<String> = set.into_iter().collect();
                v.sort();
                (host, v)
            })
            .collect();
        // The generic-exception channel. A scoped exception whose
        // selector lives in the GENERIC set cannot subtract from
        // the specific map (the selector isn't there); it is
        // recorded per host instead and the cosmetic runtime
        // suppresses those selectors from the combined list on
        // matching pages. The same holds for a selector that
        // survives in SOME specific set while the exception
        // names a subdomain of that set's host
        // (`example.com##.ad` + `sub.example.com#@#.ad`): the
        // subtraction above judges concrete host keys, so it
        // cannot remove `.ad` for the subdomain alone, and
        // without this channel the runtime would apply it
        // there anyway. Scopes with their own exclusions stay
        // specific-only (documented approximation — the runtime
        // walk has no DomainSet).
        let generic_exceptions: HashMap<String, Vec<String>> = {
            let specific_selectors: HashSet<&str> = specific_cosmetic
                .values()
                .flat_map(|set| set.iter().map(String::as_str))
                .collect();
            let mut map: HashMap<String, HashSet<String>> = HashMap::new();
            for (domains, sel) in &specific_exceptions {
                if !domains.exclude.is_empty()
                    || !(generic_cosmetic.contains(sel)
                        || specific_selectors.contains(sel.as_str()))
                {
                    continue;
                }
                for host in &domains.include {
                    map.entry(host.clone()).or_default().insert(sel.clone());
                }
            }
            map.into_iter()
                .map(|(host, set)| {
                    let mut v: Vec<String> = set.into_iter().collect();
                    v.sort();
                    (host, v)
                })
                .collect()
        };
        report.cosmetic_generic = generic_cosmetic.len();
        report.cosmetic_specific_hosts = specific_cosmetic.len();
        report.cosmetic_specific_rules = specific_cosmetic.values().map(std::vec::Vec::len).sum();

        // Scriptlet exceptions subtract: an exception
        // removes entries with the same canonical name and the
        // same normalized argument vector on every host its
        // scope matches; an exception with NO arguments removes
        // every entry of that name in scope. Dedupe then leaves
        // each host's entries in first-seen order.
        let scriptlet_excepted = |host: &str, e: &ScriptletEntry| -> bool {
            scriptlet_exceptions.iter().any(|(domains, x)| {
                x.name == e.name && (x.args.is_empty() || x.args == e.args) && domains.matches(host)
            })
        };
        // Generic entries are reachable only by a fully global
        // exception (no include, no exclude): a scoped one names
        // concrete hosts by construction.
        generic_scriptlets.retain(|e| {
            !scriptlet_exceptions.iter().any(|(d, x)| {
                d.include.is_empty()
                    && d.exclude.is_empty()
                    && x.name == e.name
                    && (x.args.is_empty() || x.args == e.args)
            })
        });
        let specific_scriptlets: HashMap<String, Vec<ScriptletEntry>> = specific_scriptlets
            .into_iter()
            .map(|(host, entries)| {
                let mut out: Vec<ScriptletEntry> = Vec::new();
                for e in entries {
                    if scriptlet_excepted(&host, &e) {
                        continue;
                    }
                    if !out.contains(&e) {
                        out.push(e);
                    }
                }
                (host, out)
            })
            .filter(|(_, v)| !v.is_empty())
            .collect();
        {
            let mut gseen: HashSet<ScriptletEntry> = HashSet::new();
            generic_scriptlets.retain(|e| gseen.insert(e.clone()));
        }
        // The runtime suppression channel: every scoped
        // exception ships keyed by host, so an entry
        // collected through the generic set or a
        // parent-domain walk is still suppressed on the
        // excepted host (and below it). The exclude half
        // ships WITH the entry — dropping exclude-bearing
        // exceptions here left the generic entry running
        // on the very host the exception named. An
        // exclude-only exception has no include host: it
        // is global-minus-one and ships under the empty
        // key. A fully global exception needs no channel
        // (the generic retain above already removed it).
        let generic_scriptlet_exceptions: HashMap<String, Vec<(ScriptletEntry, Vec<String>)>> = {
            let mut map: HashMap<String, Vec<(ScriptletEntry, Vec<String>)>> = HashMap::new();
            for (domains, entry) in &scriptlet_exceptions {
                if domains.include.is_empty() && domains.exclude.is_empty() {
                    continue;
                }
                let hosts: &[String] = if domains.include.is_empty() {
                    &[]
                } else {
                    &domains.include
                };
                let item = (entry.clone(), domains.exclude.clone());
                if hosts.is_empty() {
                    let list = map.entry(String::new()).or_default();
                    if !list.contains(&item) {
                        list.push(item.clone());
                    }
                }
                for host in hosts {
                    let list = map.entry(host.clone()).or_default();
                    if !list.contains(&item) {
                        list.push(item.clone());
                    }
                }
            }
            map
        };
        report.scriptlet_generic = generic_scriptlets.len();
        report.scriptlet_hosts = specific_scriptlets.len();
        report.scriptlet_entries = specific_scriptlets
            .values()
            .map(std::vec::Vec::len)
            .sum::<usize>()
            + generic_scriptlets.len();

        // Index network rules.
        let mut by_host: HashMap<String, Vec<u32>> = HashMap::new();
        let mut needles: Vec<String> = Vec::new();
        let mut needle_rules: Vec<Vec<u32>> = Vec::new();
        let mut needle_index: HashMap<String, usize> = HashMap::new();
        let mut always: Vec<u32> = Vec::new();
        for (i, rule) in rules.iter().enumerate() {
            let i = i as u32;
            match &rule.anchor_host {
                Some(host) => by_host.entry(host.clone()).or_default().push(i),
                None => {
                    if rule.page_flag.is_some()
                        && rule.pattern.segments.iter().all(std::vec::Vec::is_empty)
                    {
                        continue; // patternless flag rule: no network effect
                    }
                    match rule.pattern.longest_literal() {
                        Some(lit) if lit.len() >= 3 => {
                            let id = *needle_index.entry(lit.clone()).or_insert_with(|| {
                                needles.push(lit);
                                needle_rules.push(Vec::new());
                                needles.len() - 1
                            });
                            needle_rules[id].push(i);
                        }
                        _ => {
                            always.push(i);
                            report.generic_always_rules += 1;
                        }
                    }
                }
            }
        }
        let ac = AhoCorasick::build(&needles);

        let mut generic_cosmetic_vec: Vec<String> = generic_cosmetic.into_iter().collect();
        generic_cosmetic_vec.sort();

        Self {
            rules,
            by_host,
            ac,
            ac_rules: needle_rules,
            always,
            page_flags,
            generic_cosmetic: generic_cosmetic_vec,
            specific_cosmetic,
            generic_exceptions,
            generic_scriptlets,
            specific_scriptlets,
            generic_scriptlet_exceptions,
            remove_rules,
            report,
            cosmetic_cache: std::sync::OnceLock::new(),
            scriptlet_cache: std::sync::OnceLock::new(),
        }
    }

    pub fn report(&self) -> &CompileReport {
        &self.report
    }

    fn page_flag_active(&self, flag: PageFlag, page_host: &str) -> bool {
        self.page_flags
            .scopes(flag)
            .iter()
            .any(|scope| scope.as_ref().is_none_or(|s| s.matches(page_host)))
    }

    /// Decide one request. Pure, total, panic-free; every doubt
    /// resolves to Allow (safety law 3).
    pub fn decide(&self, url: &str, page_url: &str, rtype: ResourceType) -> Decision {
        self.decide_with_method(url, page_url, rtype, None)
    }

    /// [`decide`](Self::decide) with the request's HTTP method,
    /// for `$method=` rules. `None` = method unknown:
    /// method-scoped rules then do not apply (fail-open).
    pub fn decide_with_method(
        &self,
        url: &str,
        page_url: &str,
        rtype: ResourceType,
        method: Option<&str>,
    ) -> Decision {
        let Some(req_host) = host_of(url) else {
            return Decision::Allow;
        };
        // Safety law 2: loopback and internal origins, both ways.
        if is_local_host(&req_host) || is_internal_url(url) {
            return Decision::Allow;
        }
        let page_host = match host_of(page_url) {
            Some(h) => h,
            None => return Decision::Allow, // internal/start page: nothing to protect from itself
        };
        if is_local_host(&page_host) {
            return Decision::Allow;
        }
        // The string every step below reads is the same either
        // way.
        let lowered;
        let url_lower: &str = if url.bytes().any(|b| b.is_ascii_uppercase()) {
            lowered = url.to_ascii_lowercase();
            &lowered
        } else {
            url
        };
        // Every matching path below reads at most
        // GENERIC_SCAN_CAP bytes of the URL (anchored,
        // generic and always-candidate alike), so a
        // page-minted 100 KB URL cannot tax each resource
        // check linearly. A match wholly past the cap does
        // not fire — the fail-open direction.
        let (match_url, match_truncated) = capped_match_view(url_lower);
        let third_party = registrable_domain(&req_host) != registrable_domain(&page_host);
        let generic_blocked = self.page_flag_active(PageFlag::Genericblock, &page_host);

        let mut any_block = false;
        let mut any_exception = false;
        let mut any_important_block = false;
        let mut any_important_exception = false;

        let mut consider = |rule: &NetRule, url: &str, start: usize, exact: bool| -> bool {
            if rule.page_flag.is_some() {
                return false;
            }
            // $genericblock suppresses generic BLOCK rules only
            // a generic exception is not a generic
            // block rule, and uBO keeps it in force.
            if rule.anchor_host.is_none() && generic_blocked && !rule.exception {
                return false;
            }
            // Safety law 1: main-frame documents. A BLOCK
            // needs the domain anchor AND the document
            // type explicitly (`$document`, or `$all`
            // which carries the bit). An EXCEPTION needs
            // the anchor too, but an untyped exception
            // (`@@||host^`) excepts every type in ABP
            // semantics, document included — requiring
            // `$document` on it left `||host^$document`
            // blocks unexceptable by the plain spelling
            // lists actually write. A typed exception
            // without the document bit still cannot
            // except a document (`types_allow` below
            // would refuse it anyway).
            if rtype == ResourceType::Document {
                let doc_bit = rule.types_pos & ResourceType::Document.bit() != 0;
                let ok = rule.anchor_host.is_some()
                    && (doc_bit || (rule.exception && rule.types_pos == 0));
                if !ok {
                    return false;
                }
            }
            if let Some(want_tp) = rule.party {
                if want_tp != third_party {
                    return false;
                }
            }
            if !rule.types_allow(rtype) {
                return false;
            }
            if !rule.method_allows(method) {
                return false;
            }
            if let Some(domains) = &rule.domains {
                if !domains.matches(&page_host) {
                    return false;
                }
            }
            // `$to=` scopes by the REQUEST host.
            if let Some(to) = &rule.to {
                if !to.matches(&req_host) {
                    return false;
                }
            }
            if !rule
                .pattern
                .matches_from(url, start, exact, match_truncated)
            {
                return false;
            }
            match (rule.exception, rule.important) {
                (false, true) => any_important_block = true,
                (true, true) => any_important_exception = true,
                (false, false) => any_block = true,
                (true, false) => any_exception = true,
            }
            any_important_block
        };

        // Domain-anchored candidates: walk the request host's
        // suffixes; the pattern remainder begins right after the
        // host in the URL. The host's span comes from parsing the
        // authority — a `str::find` for the host
        // string over the whole URL can land inside userinfo or
        // the path when those contain the same text, and for an
        // IPv6 literal the first ':' sits inside the brackets.
        let after_host =
            host_span(match_url, &req_host).map_or(match_url.len(), |(_, after)| after);
        let mut suffix = req_host.as_str();
        let mut stop = false;
        loop {
            if let Some(idxs) = self.by_host.get(suffix) {
                for &idx in idxs {
                    let rule = &self.rules[idx as usize];
                    // An anchored pattern body that begins with '/'
                    // describes the PATH — but with an explicit
                    // port the remainder after the host begins with
                    // ':', so the slash form could never match a
                    // ported URL (`||ads.example.com/banner.js` vs
                    // `https://ads.example.com:8443/banner.js`).
                    // Skip the `:port` segment (through the next
                    // '/') before matching those rules only;
                    // `||host^` and friends keep matching at
                    // `after_host`, where ':' is the separator they
                    // expect.
                    let mut start = after_host;
                    if rule.pattern.begins_with_slash() && match_url[start..].starts_with(':') {
                        start = match match_url[start..].find('/') {
                            Some(rel) => start + rel,
                            None => match_url.len(),
                        };
                    }
                    if consider(rule, match_url, start, true) {
                        stop = true;
                        break;
                    }
                }
            }
            if stop {
                break;
            }
            match suffix.find('.') {
                Some(i) => suffix = &suffix[i + 1..],
                None => break,
            }
        }

        // Generic candidates via the AC needle index, over
        // the same capped prefix the anchored pass read.
        // Needle hits dedupe BEFORE expanding to rules: a
        // needle repeated through a long URL surfaces its
        // rules once, not once per occurrence.
        if !stop {
            let mut needle_hits: Vec<u32> = Vec::new();
            self.ac
                .scan(match_url.as_bytes(), |nid| needle_hits.push(nid));
            needle_hits.sort_unstable();
            needle_hits.dedup();
            let mut candidates: Vec<u32> = Vec::new();
            for nid in needle_hits {
                if let Some(rs) = self.ac_rules.get(nid as usize) {
                    candidates.extend(rs.iter().copied());
                }
            }
            candidates.extend(self.always.iter().copied());
            candidates.sort_unstable();
            candidates.dedup();
            for idx in candidates {
                let rule = &self.rules[idx as usize];
                if consider(rule, match_url, 0, false) {
                    break;
                }
            }
        }

        if any_important_block {
            return Decision::Block;
        }
        if any_important_exception || any_exception {
            return Decision::Allow;
        }
        if any_block {
            return Decision::Block;
        }
        Decision::Allow
    }

    /// The `$removeparam` pass: if any compiled
    /// removeparam rule applies to this request, return the URL
    /// with the named query parameters stripped; otherwise
    /// `None`. Pure and fail-open like [`decide`](Self::decide):
    /// loopback/internal in either direction is never touched,
    /// and any doubt returns `None` (the original URL stands).
    /// An `@@…$removeparam` exception cancels the block-side
    /// rules carrying the same spec when it matches the same
    /// request. Blocking law 1 does not apply here — nothing is
    /// blocked; documents are exactly what this pass is for.
    pub fn rewritten_url(
        &self,
        url: &str,
        page_url: &str,
        rtype: ResourceType,
        method: Option<&str>,
    ) -> Option<String> {
        if self.remove_rules.is_empty() {
            return None;
        }
        // No query string, nothing to strip: the whole rule
        // scan is skipped. A `?` inside the fragment is not
        // a query.
        let before_frag = url.split('#').next().unwrap_or(url);
        if !before_frag.contains('?') {
            return None;
        }
        let req_host = host_of(url)?;
        if is_local_host(&req_host) || is_internal_url(url) {
            return None;
        }
        let page_host = host_of(page_url)?;
        if is_local_host(&page_host) {
            return None;
        }
        let lowered;
        let url_lower: &str = if url.bytes().any(|b| b.is_ascii_uppercase()) {
            lowered = url.to_ascii_lowercase();
            &lowered
        } else {
            url
        };
        // Rule patterns match against the same capped
        // prefix decide() reads; the strip itself still runs
        // over the full URL, so parameters past the cap are
        // removed whenever a rule matches within it.
        let (match_url, match_truncated) = capped_match_view(url_lower);
        let third_party = registrable_domain(&req_host) != registrable_domain(&page_host);
        let after_host =
            host_span(match_url, &req_host).map_or(match_url.len(), |(_, after)| after);
        let mut specs: Vec<&RemoveParam> = Vec::new();
        let mut cancelled: Vec<&RemoveParam> = Vec::new();
        for rule in &self.remove_rules {
            let Some(spec) = &rule.remove_param else {
                continue;
            };
            if let Some(want_tp) = rule.party {
                if want_tp != third_party {
                    continue;
                }
            }
            if !rule.types_allow(rtype) || !rule.method_allows(method) {
                continue;
            }
            if let Some(domains) = &rule.domains {
                if !domains.matches(&page_host) {
                    continue;
                }
            }
            if let Some(to) = &rule.to {
                if !to.matches(&req_host) {
                    continue;
                }
            }
            let matched = match &rule.anchor_host {
                Some(anchor) => {
                    if req_host != *anchor
                        && !req_host
                            .strip_suffix(anchor.as_str())
                            .is_some_and(|pre| pre.ends_with('.'))
                    {
                        false
                    } else {
                        let mut start = after_host;
                        if rule.pattern.begins_with_slash() && match_url[start..].starts_with(':') {
                            start = match match_url[start..].find('/') {
                                Some(rel) => start + rel,
                                None => match_url.len(),
                            };
                        }
                        rule.pattern
                            .matches_from(match_url, start, true, match_truncated)
                    }
                }
                None => rule
                    .pattern
                    .matches_from(match_url, 0, false, match_truncated),
            };
            if !matched {
                continue;
            }
            if rule.exception {
                cancelled.push(spec);
            } else if !specs.contains(&spec) {
                specs.push(spec);
            }
        }
        specs.retain(|s| !cancelled.contains(s));
        if specs.is_empty() {
            return None;
        }
        strip_query_params(url, &specs)
    }

    // -- cosmetic layer ------------------------------------------------------

    /// The cosmetic byte budget this engine actually needs:
    /// the measured full payload (every
    /// compiled specific host, built once with an unbounded
    /// budget) plus 10% headroom and a fixed 1 KiB, floored at
    /// the shipped constant. The constant alone was a cliff —
    /// three hand-bumps (300k → 340k → 344k) each restored the
    /// every-host guarantee only until the next list refresh;
    /// deriving the budget from the payload keeps the guarantee
    /// structural. [`COSMETIC_SCRIPT_BUDGET`] remains the floor
    /// and the tripwire reference: the coverage test still pins
    /// hosts-shipped == hosts-compiled, now under this budget.
    pub fn derived_cosmetic_budget(&self) -> usize {
        let (script, _, _) = self.build_cosmetic_script(usize::MAX);
        let full = script.len();
        (full + full / 10 + 1024).max(COSMETIC_SCRIPT_BUDGET)
    }

    /// The scriptlet counterpart: the
    /// second-wave scriptlet families roughly doubled the
    /// compiled entry count, and the fixed budget became the
    /// same cliff the cosmetic budget was — hosts past it lost
    /// their scriptlets silently. Derived the same way:
    /// measured full payload + 10% + 1 KiB, floored at
    /// [`SCRIPTLET_SCRIPT_BUDGET`].
    pub fn derived_scriptlet_budget(&self) -> usize {
        let (script, _, _) = self.build_scriptlet_script(usize::MAX);
        let full = script.len();
        (full + full / 10 + 1024).max(SCRIPTLET_SCRIPT_BUDGET)
    }

    pub fn generic_cosmetic(&self) -> &[String] {
        &self.generic_cosmetic
    }

    pub fn specific_cosmetic(&self) -> &HashMap<String, Vec<String>> {
        &self.specific_cosmetic
    }

    /// Build the document-start cosmetic script: a self-contained
    /// runtime carrying the generic selectors plus host-specific
    /// selectors for the highest-volume hosts that fit the byte
    /// budget. Returns (script, hosts_included, generic_included).
    /// The script is a no-op on non-http(s) and loopback pages
    /// (safety law 2, cosmetic half) and cannot throw into the
    /// page.
    pub fn build_cosmetic_script(&self, byte_budget: usize) -> (String, usize, usize) {
        if let Some((script, hosts, generic, threshold)) = self.cosmetic_cache.get() {
            if byte_budget >= *threshold {
                return (script.clone(), *hosts, *generic);
            }
        }
        let (script, hosts, generic, threshold) = self.build_cosmetic_script_uncached(byte_budget);
        if byte_budget == usize::MAX {
            let _ = self
                .cosmetic_cache
                .set((script.clone(), hosts, generic, threshold));
        }
        (script, hosts, generic)
    }

    /// The generation itself; also returns the exact
    /// minimal budget that admits every specific host
    /// (the cache's admission threshold above).
    fn build_cosmetic_script_uncached(&self, byte_budget: usize) -> (String, usize, usize, usize) {
        // Page-flag scopes ship as (include, exclude)
        // pairs, one per declaration: flattening the
        // includes alone dropped every exclude, so
        // `example.com,~sub.example.com#$#generichide`
        // hid generics on the excepted subdomain too,
        // and an exclude-only scope (`~example.com`)
        // shipped as nothing at all instead of
        // "everywhere but here". `*_all` stays the
        // unconditional global declaration only.
        let mut gh_scopes: Vec<(&Vec<String>, &Vec<String>)> = Vec::new();
        let mut gh_all = false;
        let mut eh_scopes: Vec<(&Vec<String>, &Vec<String>)> = Vec::new();
        let mut eh_all = false;
        for (scopes, out, all) in [
            (
                self.page_flags.scopes(PageFlag::Generichide),
                &mut gh_scopes,
                &mut gh_all,
            ),
            (
                self.page_flags.scopes(PageFlag::Elemhide),
                &mut eh_scopes,
                &mut eh_all,
            ),
        ] {
            for scope in scopes {
                match scope {
                    Some(set) => out.push((&set.include, &set.exclude)),
                    None => *all = true,
                }
            }
        }
        // Generic selectors are the core value and always ship in
        // full.
        let generic_json =
            serde_json::to_string(&self.generic_cosmetic).unwrap_or_else(|_| "[]".to_string());
        // Serialized once, read twice (budget accounting
        // and the payload): the old code serialized each
        // of these twice. The generic-exception channel
        // ships in full (it is small: exceptions against
        // the generic set, keyed by host/entity) and
        // counts toward the same budget accounting.
        let gh_json = serde_json::to_string(&gh_scopes).unwrap_or_else(|_| "[]".to_string());
        let eh_json = serde_json::to_string(&eh_scopes).unwrap_or_else(|_| "[]".to_string());
        let ge_json =
            serde_json::to_string(&self.generic_exceptions).unwrap_or_else(|_| "{}".to_string());
        let mut ordered: Vec<(&String, &Vec<String>)> = self.specific_cosmetic.iter().collect();
        ordered.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
        // Borrowed rows into a BTreeMap: the same sorted
        // host order the old serde_json::Map produced,
        // without cloning every host and selector into a
        // Value tree first.
        let mut map: std::collections::BTreeMap<&str, &Vec<String>> =
            std::collections::BTreeMap::new();
        let mut count = 0usize;
        let len0 = COSMETIC_RUNTIME.len()
            + generic_json.len()
            + gh_json.len()
            + eh_json.len()
            + ge_json.len()
            + 256; // JSON braces/keys overhead allowance
        let mut len = len0;
        // The all-hosts threshold, tracked over the full
        // ordered sequence whether or not this budget
        // admits each host.
        let mut full_len = len0;
        let mut threshold = 0usize;
        for (host, sels) in ordered {
            let approx = host.len() + sels.iter().map(|s| s.len() + 3).sum::<usize>() + 8;
            if count > 0 {
                threshold = threshold.max(full_len + approx);
            }
            full_len += approx;
            if count > 0 && len + approx > byte_budget {
                continue;
            }
            len += approx;
            count += 1;
            map.insert(host.as_str(), sels);
        }
        let specific_json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
        let data = format!(
            "{{\"g\":{generic_json},\"s\":{specific_json},\"ge\":{ge_json},\"gh\":{gh_json},\"ghAll\":{gh_all},\"eh\":{eh_json},\"ehAll\":{eh_all}}}"
        );
        let data = neutralize_script_close(data);
        let script = splice_runtime_data(COSMETIC_RUNTIME, "__PICO_SHIELD_DATA__", &data);
        (script, count, self.generic_cosmetic.len(), threshold)
    }
}

/// `</` inside the data JSON would close the host
/// document's script element early; neutralize it —
/// but only pay the full copy when it is present.
fn neutralize_script_close(data: String) -> String {
    if data.contains("</") {
        data.replace("</", "<\\/")
    } else {
        data
    }
}

/// Splice `data` into the runtime template at `token`
/// in one allocation sized for the result (the old
/// `str::replace` scanned and copied the same way, but
/// without the capacity hint).
fn splice_runtime_data(runtime: &str, token: &str, data: &str) -> String {
    match runtime.find(token) {
        Some(at) => {
            let mut script = String::with_capacity(runtime.len() - token.len() + data.len());
            script.push_str(&runtime[..at]);
            script.push_str(data);
            script.push_str(&runtime[at + token.len()..]);
            script
        }
        None => runtime.to_string(),
    }
}

fn valid_selector(sel: &str) -> bool {
    !sel.is_empty()
        && sel.len() <= 1024
        && !sel.contains('{')
        && !sel.contains('}')
        && !sel.contains('<')
        && !sel.contains('\n')
}

/// uBO-extended pseudo-classes: selectors using them are
/// procedural filters, not CSS (see the compile pass). `:has(`
/// itself is standard CSS and deliberately NOT in this list;
/// `:has-text(` is the uBO invention.
const EXTENDED_PSEUDOS: &[&str] = &[
    ":has-text(",
    ":contains(",
    ":matches-css",
    ":matches-attr(",
    ":matches-prop(",
    ":upward(",
    ":xpath(",
    ":others(",
    ":watch-attr(",
    ":min-text-length(",
    ":has-display",
    // The denylist was incomplete —
    // these uBO actions shipped as plain CSS selectors, and
    // because the cosmetic runtime concatenates a host's
    // selectors into ONE rule, one invalid selector killed the
    // whole rule (generic set included) on ~90 :style( hosts.
    // They are actions this runtime cannot perform (it only
    // hides), so they are procedural skips, counted as such.
    ":style(",
    ":remove(",
    ":matches-path(",
    ":remove-attr(",
    ":remove-class(",
    ":if(",
    ":if-not(",
    ":matches-property",
    ":set-attr(",
];

fn is_procedural_selector(sel: &str) -> bool {
    if sel.starts_with('^') {
        return true;
    }
    // Every extended pseudo contains ':' — a selector
    // without one (the overwhelming majority) is plain
    // CSS, no scan of the denylist needed.
    if !sel.contains(':') {
        return false;
    }
    // Pseudo-class names are case-insensitive in HTML:
    // `:HAS-TEXT(` is the same procedural filter. The
    // lowercase copy is only needed when an ASCII
    // uppercase letter is actually present.
    if sel.bytes().any(|b| b.is_ascii_uppercase()) {
        let lower = sel.to_ascii_lowercase();
        EXTENDED_PSEUDOS.iter().any(|p| lower.contains(p))
    } else {
        EXTENDED_PSEUDOS.iter().any(|p| sel.contains(p))
    }
}

/// The cosmetic runtime (document-start). Deliberately boring:
/// build one stylesheet of `display:none!important` rules from
/// the generic set plus the rules for this host (parent-walked),
/// unless the host carries a generichide flag. A stylesheet —
/// not per-element JS — so late-inserted nodes are covered by
/// the CSS engine itself; no MutationObserver needed.
///
/// The runtime normalizes its hostname
/// ONCE at acquisition — `.replace(/\.+$/, "")` strips
/// trailing dots like the Rust layer's `host_of` — so a
/// trailing-dot FQDN (www.youtube.com.) hits its host-specific
/// cosmetics and `foo.localhost.` / `127.0.0.1.` classify
/// loopback in JS too. (The note lives HERE, not inside the
/// string: the runtime's length is the cosmetic budget's
/// starting term, so in-string comments cost real hosts.)
const COSMETIC_RUNTIME: &str = r#"(function () {
  try {
    if (window.__picoShieldCosmetic) return;
    window.__picoShieldCosmetic = 1;
    if (location.protocol !== "http:" && location.protocol !== "https:") return;
    var host = (location.hostname || "").toLowerCase().replace(/\.+$/, "");
    if (!host || host === "localhost" || host === "localhost." || host === "::1" || host === "0.0.0.0" || host.endsWith(".localhost") || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)) return;
    var D = __PICO_SHIELD_DATA__;
    function walk(obj, h) {
      var out = [];
      var cur = h;
      for (;;) {
        if (Object.prototype.hasOwnProperty.call(obj, cur)) out = out.concat(obj[cur]);
        var i = cur.indexOf(".");
        if (i < 0) return out;
        cur = cur.slice(i + 1);
      }
    }
    function scopeHit(entry) {
      if (entry.slice(-2) === ".*") {
        var stem = entry.slice(0, -2);
        var bare = host.slice(0, host.lastIndexOf("."));
        return bare === stem || bare.endsWith("." + stem);
      }
      return host === entry || host.endsWith("." + entry);
    }
    function flagOn(scopes, all) {
      if (all === true) return true;
      for (var si = 0; si < scopes.length; si++) {
        var inc = scopes[si][0], exc = scopes[si][1], xi, excluded = false;
        for (xi = 0; xi < exc.length; xi++) if (scopeHit(exc[xi])) { excluded = true; break; }
        if (excluded) continue;
        if (inc.length === 0) return true;
        for (xi = 0; xi < inc.length; xi++) if (scopeHit(inc[xi])) return true;
      }
      return false;
    }
    function entityKey(h) {
      var labels = h.split(".");
      if (labels.length < 2) return null;
      var take = 1;
      if (labels.length >= 3 && labels[labels.length - 1].length === 2 &&
          /^(co|com|org|net|ac|gov|edu|or|ne)$/.test(labels[labels.length - 2])) take = 2;
      return labels[labels.length - 1 - take] + ".*";
    }
    if (flagOn(D.eh, D.ehAll)) return;
    var sels = [];
    if (!flagOn(D.gh, D.ghAll)) sels = sels.concat(D.g);
    sels = sels.concat(walk(D.s, host));
    var ek = entityKey(host);
    if (ek && D.s[ek]) sels = sels.concat(D.s[ek]);
    if (D.ge) {
      var banned = null;
      var cur = host;
      for (;;) {
        if (D.ge[cur]) { banned = banned || {}; for (var bi = 0; bi < D.ge[cur].length; bi++) banned[D.ge[cur][bi]] = 1; }
        var ci = cur.indexOf(".");
        if (ci < 0) break;
        cur = cur.slice(ci + 1);
      }
      if (ek && D.ge[ek]) { banned = banned || {}; for (var bj = 0; bj < D.ge[ek].length; bj++) banned[D.ge[ek][bj]] = 1; }
      if (banned) sels = sels.filter(function (s) { return !banned[s]; });
    }
    if (!sels.length) return;
    var css = sels.join(",\n") + " { display: none !important; }";
    function apply() {
      try {
        var st = document.getElementById("pico-shield-style");
        if (!st) {
          st = document.createElement("style");
          st.id = "pico-shield-style";
          (document.head || document.documentElement).appendChild(st);
        }
        if (st.__picoApplied === css) return;
        st.__picoApplied = css;
        st.textContent = "";
        var sheet = st.sheet;
        if (!sheet) { st.textContent = css; return; }
        // Chunked insertRule with per-selector fallback:
        // one invalid selector in a joined list would
        // otherwise invalidate the ENTIRE cosmetic set.
        for (var ci = 0; ci < sels.length; ci += 256) {
          var chunk = sels.slice(ci, ci + 256);
          try {
            sheet.insertRule(chunk.join(",\n") + " { display: none !important; }", sheet.cssRules.length);
          } catch (e) {
            for (var si = 0; si < chunk.length; si++) {
              try {
                sheet.insertRule(chunk[si] + " { display: none !important; }", sheet.cssRules.length);
              } catch (e2) { /* invalid selector: skip it alone */ }
            }
          }
        }
      } catch (e) { /* page without a usable root: stay silent */ }
    }
    apply();
    document.addEventListener("DOMContentLoaded", apply);
  } catch (e) { /* never break the page */ }
})();
"#;

// ---------------------------------------------------------------------------
// Scriptlets — the `##+js(...)` layer
// ---------------------------------------------------------------------------

/// One compiled scriptlet invocation: a canonical dispatch
/// name plus its RAW argument tokens (quotes and `/regex/`
/// literals preserved exactly as written in the list). The
/// tokens cross into the page as JSON data and are interpreted
/// by the hand-written `SCRIPTLET_RUNTIME`; list content is
/// never interpolated into code.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScriptletEntry {
    pub name: String,
    pub args: Vec<String>,
}

/// Canonicalize a scriptlet name: uBO lists use both the short
/// aliases (`aopr`) and the long forms (`set-constant`), and
/// two spellings of the fetch-response replacer. The runtime's
/// dispatch table keys on the canonical names.
fn canonical_scriptlet_name(raw: &str) -> String {
    let n = raw.trim().to_ascii_lowercase();
    match n.as_str() {
        "set-constant" => "set".to_string(),
        "abort-on-property-read" => "aopr".to_string(),
        "abort-on-property-write" => "aopw".to_string(),
        "abort-current-inline-script" | "abort-current-script" => "acs".to_string(),
        "remove-attr" => "ra".to_string(),
        "trusted-replace-fetch-response" => "trusted-rpfr".to_string(),
        "prevent-xhr" => "no-xhr-if".to_string(),
        "cookie-remover" => "remove-cookie".to_string(),
        "no-settimeout-if" => "nostif".to_string(),
        "no-setinterval-if" => "nosiif".to_string(),
        "no-window-open-if" => "nowoif".to_string(),
        "addeventlistener-defuser" => "aeld".to_string(),
        _ => n,
    }
}

/// The dispatch set the runtime implements — chosen from the
/// Phase 0 census of the shipped lists: these names cover every
/// YouTube rule and the highest-value families overall. Any
/// other name is skipped-and-counted, never faked.
fn scriptlet_supported(name: &str) -> bool {
    matches!(
        name,
        "set"
            | "json-prune"
            | "json-prune-fetch-response"
            | "json-prune-xhr-response"
            | "trusted-rpfr"
            | "trusted-replace-xhr-response"
            | "no-fetch-if"
            | "no-xhr-if"
            | "aopr"
            | "aopw"
            | "acs"
            | "ra"
            | "set-attr"
            | "aeld"
            | "nostif"
            | "nosiif"
            | "nowoif"
            | "href-sanitizer"
            | "set-local-storage-item"
            | "set-session-storage-item"
            | "remove-cookie"
            | "nowebrtc"
    )
}

/// Parse a scriptlet call — the text after `##+js` /
/// `#@#+js`, shaped `(name, arg, arg...)` — into an entry.
/// The argument tokenizer follows uBO's grammar: each argument
/// is a `'...'` or `"..."` string, a `/regex/flags` literal, or
/// a bare token, and commas separate arguments only at the top
/// level (YouTube's own rules rely on this: `...\}{2\,4}...`
/// carries an escaped comma inside a regex, and the set-attr
/// rule carries quotes inside a bare selector). Like uBO's own
/// parser it is tolerant of the lists' sloppy edges: an
/// unterminated string or a `/regex` with no closing slash at
/// end-of-input degrades to a bare token rather than rejecting
/// the line. Returns None only when the call shape itself is
/// wrong (no parentheses, empty/oversized name, absurd arity).
fn parse_scriptlet_call(rhs: &str) -> Option<ScriptletEntry> {
    let rhs = rhs.trim();
    if !rhs.starts_with('(') || !rhs.ends_with(')') {
        return None;
    }
    let inner = &rhs[1..rhs.len() - 1];
    let b = inner.as_bytes();
    let mut args: Vec<String> = Vec::new();
    let mut i = 0usize;
    // Scan one token starting at `i` (first non-space byte);
    // returns the index just past the token.
    fn scan_quoted(b: &[u8], mut i: usize, q: u8) -> usize {
        i += 1; // opening quote
        while i < b.len() {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == q {
                return i + 1;
            }
            i += 1;
        }
        b.len() // unterminated: token runs to the end (tolerated)
    }
    fn scan_regex(b: &[u8], i: usize) -> Option<usize> {
        // From the opening '/', find an unescaped closing '/'
        // outside a [...] class, then flag letters, then require
        // ',' or end — otherwise this is not a regex token.
        let mut j = i + 1;
        let mut in_class = false;
        while j < b.len() {
            match b[j] {
                b'\\' => {
                    j += 2;
                    continue;
                }
                b'[' => in_class = true,
                b']' => in_class = false,
                b'/' if !in_class => {
                    let mut k = j + 1;
                    while k < b.len() && b[k].is_ascii_lowercase() {
                        k += 1;
                    }
                    if k >= b.len() || b[k] == b',' {
                        return Some(k);
                    }
                    return None;
                }
                _ => {}
            }
            j += 1;
        }
        None
    }
    fn scan_bare(b: &[u8], mut i: usize) -> usize {
        // Bare token: ends at the next top-level comma; quoted
        // sections inside it (a selector's [attr="a,b"]) do not
        // split.
        let mut quote: u8 = 0;
        while i < b.len() {
            let c = b[i];
            if quote != 0 {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == quote {
                    quote = 0;
                }
                i += 1;
                continue;
            }
            match c {
                b',' => return i,
                b'\'' | b'"' => {
                    quote = c;
                    i += 1;
                }
                b'\\' => i += 2,
                _ => i += 1,
            }
        }
        b.len()
    }
    loop {
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        // A quote or slash opens a string/regex token only if
        // the token is properly terminated by ',' or the end
        // (a bare JSON-ish argument like
        // `"adBlockWallEnabled":true` merely STARTS with a
        // quote — it is one bare token, quotes and all).
        let end = match b[i] {
            b'\'' | b'"' => {
                let e = scan_quoted(b, i, b[i]);
                let mut k = e;
                while k < b.len() && b[k] == b' ' {
                    k += 1;
                }
                if k >= b.len() || b[k] == b',' {
                    e
                } else {
                    scan_bare(b, i)
                }
            }
            b'/' => scan_regex(b, i).unwrap_or_else(|| scan_bare(b, i)),
            _ => scan_bare(b, i),
        };
        args.push(inner[i..end].trim().to_string());
        i = end;
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] != b',' {
            return None; // junk between tokens
        }
        i += 1;
        if i >= b.len() {
            args.push(String::new()); // trailing comma: empty arg
            break;
        }
    }
    let mut it = args.into_iter();
    let name_raw = it.next().unwrap_or_default();
    if name_raw.is_empty() || name_raw.len() > 64 {
        return None;
    }
    let name = canonical_scriptlet_name(&name_raw);
    let args: Vec<String> = it.collect();
    if args.len() > 16 || args.iter().any(|a| a.len() > 4096) {
        return None;
    }
    Some(ScriptletEntry { name, args })
}

impl ShieldEngine {
    pub fn generic_scriptlets(&self) -> &[ScriptletEntry] {
        &self.generic_scriptlets
    }

    pub fn specific_scriptlets(&self) -> &HashMap<String, Vec<ScriptletEntry>> {
        &self.specific_scriptlets
    }

    /// Build the scriptlet payload script: the audited runtime
    /// plus, as JSON data, the generic entries and the per-host
    /// entries for the highest-volume hosts fitting the byte
    /// budget. The YouTube family — this layer's reason to
    /// exist — is always included first, regardless of volume
    /// order. Returns (script, hosts_included, entries_included).
    pub fn build_scriptlet_script(&self, byte_budget: usize) -> (String, usize, usize) {
        if let Some((script, hosts, entries, threshold)) = self.scriptlet_cache.get() {
            if byte_budget >= *threshold {
                return (script.clone(), *hosts, *entries);
            }
        }
        let (script, hosts, entries, threshold) = self.build_scriptlet_script_uncached(byte_budget);
        if byte_budget == usize::MAX {
            let _ = self
                .scriptlet_cache
                .set((script.clone(), hosts, entries, threshold));
        }
        (script, hosts, entries)
    }

    fn build_scriptlet_script_uncached(&self, byte_budget: usize) -> (String, usize, usize, usize) {
        const PRIORITY: &[&str] = &[
            "www.youtube.com",
            "youtube.com",
            "m.youtube.com",
            "music.youtube.com",
            "tv.youtube.com",
            "youtubekids.com",
            "youtube-nocookie.com",
        ];
        // Borrowed entry rows: field order a/n/x is the
        // old serde_json::Map's sorted-key output, without
        // cloning every name and argument into a Value
        // tree. `x` (the exclude list) ships only when
        // non-empty, as before.
        #[derive(serde::Serialize)]
        struct EntryJson<'a> {
            a: &'a Vec<String>,
            n: &'a str,
            #[serde(skip_serializing_if = "slice_is_empty")]
            x: &'a [String],
        }
        fn slice_is_empty(v: &&[String]) -> bool {
            v.is_empty()
        }
        fn entry_json(e: &ScriptletEntry) -> EntryJson<'_> {
            EntryJson {
                a: &e.args,
                n: &e.name,
                x: &[],
            }
        }
        let generic_json = serde_json::to_string(
            &self
                .generic_scriptlets
                .iter()
                .map(entry_json)
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_string());
        let mut ordered: Vec<(&String, &Vec<ScriptletEntry>)> =
            self.specific_scriptlets.iter().collect();
        ordered.sort_by(|a, b| {
            let pa = PRIORITY.contains(&a.0.as_str());
            let pb = PRIORITY.contains(&b.0.as_str());
            pb.cmp(&pa)
                .then(b.1.len().cmp(&a.1.len()))
                .then(a.0.cmp(b.0))
        });
        // The suppression channel ships whole (a dropped
        // exception un-suppresses its entry), so its bytes
        // count against the budget before any specific
        // host is admitted.
        let xmap: std::collections::BTreeMap<&str, Vec<EntryJson<'_>>> = self
            .generic_scriptlet_exceptions
            .iter()
            .map(|(host, list)| {
                (
                    host.as_str(),
                    list.iter()
                        .map(|(e, exclude)| EntryJson {
                            a: &e.args,
                            n: &e.name,
                            x: exclude.as_slice(),
                        })
                        .collect(),
                )
            })
            .collect();
        let x_json = serde_json::to_string(&xmap).unwrap_or_else(|_| "{}".to_string());
        let mut map: std::collections::BTreeMap<&str, Vec<EntryJson<'_>>> =
            std::collections::BTreeMap::new();
        let mut hosts = 0usize;
        let mut entries = self.generic_scriptlets.len();
        let len0 = generic_json.len() + x_json.len() + 512;
        let mut len = len0;
        let mut full_len = len0;
        let mut threshold = 0usize;
        for (host, list) in ordered {
            let approx = host.len()
                + list
                    .iter()
                    .map(|e| e.name.len() + e.args.iter().map(|a| a.len() + 3).sum::<usize>() + 10)
                    .sum::<usize>()
                + 8;
            if hosts > 0 {
                threshold = threshold.max(full_len + approx);
            }
            full_len += approx;
            if hosts > 0 && len + approx > byte_budget {
                continue;
            }
            len += approx;
            hosts += 1;
            entries += list.len();
            map.insert(host.as_str(), list.iter().map(entry_json).collect());
        }
        let specific_json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
        let data = format!("{{\"g\":{generic_json},\"s\":{specific_json},\"x\":{x_json}}}");
        let data = neutralize_script_close(data);
        let script = splice_runtime_data(SCRIPTLET_RUNTIME, "__PICO_SCRIPTLET_DATA__", &data);
        (script, hosts, entries, threshold)
    }

    /// The ONE document-start script the app injects: scriptlet
    /// runtime first (its traps must exist before any page
    /// script runs), then the cosmetic runtime, then the
    /// filter pipeline's ghost-box collapse layer (it must be
    /// registered before page images can fail). All three are independently guarded, so a page
    /// that already received one is never double-wrapped.
    pub fn build_document_script(
        &self,
        cosmetic_budget: usize,
        scriptlet_budget: usize,
    ) -> (String, DocumentScriptInfo) {
        let (scriptlet_script, scriptlet_hosts, scriptlet_entries) =
            self.build_scriptlet_script(scriptlet_budget);
        let (cosmetic_script, cosmetic_hosts, _) = self.build_cosmetic_script(cosmetic_budget);
        let mut script = String::with_capacity(
            scriptlet_script.len()
                + cosmetic_script.len()
                + crate::core::filterpipe::COLLAPSE_RUNTIME.len()
                + 2,
        );
        script.push_str(&scriptlet_script);
        script.push('\n');
        script.push_str(&cosmetic_script);
        script.push('\n');
        script.push_str(crate::core::filterpipe::COLLAPSE_RUNTIME);
        let info = DocumentScriptInfo {
            bytes: script.len(),
            cosmetic_hosts,
            scriptlet_hosts,
            scriptlet_entries,
        };
        (script, info)
    }
}

/// What a built document script carries (for the startup log
/// line and the tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentScriptInfo {
    pub bytes: usize,
    pub cosmetic_hosts: usize,
    pub scriptlet_hosts: usize,
    pub scriptlet_entries: usize,
}

/// ONE hand-written implementation for every supported
/// scriptlet; the compiled list rules arrive as DATA
/// (`__PICO_SCRIPTLET_DATA__`: name + raw argument tokens) and
/// are interpreted through the fixed dispatch at the bottom —
/// list content is never evaluated as code. Discipline,
/// mirroring the cosmetic runtime and the engine's laws: no-op
/// on non-http(s) and loopback pages (checked BEFORE any wrapper
/// is installed, so on a localhost page `window.fetch` keeps its
/// exact original identity), every entry and every wrapper is
/// individually try/caught (any failure degrades to unmodified
/// browsing), and the one atomic OFF flag
/// (`window.__picoShieldOff`, set by the app's toggle) disarms
/// every wrapper dynamically.
const SCRIPTLET_RUNTIME: &str = r#"(function () {
  "use strict";
  try {
    if (window.__picoShieldScriptlets) return;
    if (location.protocol !== "http:" && location.protocol !== "https:") return;
    var host = (location.hostname || "").toLowerCase().replace(/\.+$/, "");
    if (!host || host === "localhost" || host === "localhost." || host === "::1" || host === "[::1]" || host === "0.0.0.0" || host.endsWith(".localhost") || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)) return;
    var D = __PICO_SCRIPTLET_DATA__;
    // ---- collect this host's entries: generic, exact host,
    // every parent domain (uBO applies a domain's scriptlets to
    // its subdomains), and the entity key `<sld>.*`.
    var entries = [];
    var seenKeys = {};
    function addAll(list) {
      if (!list) return;
      for (var i = 0; i < list.length; i++) {
        var e = list[i];
        var k = e.n + "\u0001" + (e.a || []).join("\u0001");
        if (seenKeys[k]) continue;
        seenKeys[k] = 1;
        entries.push(e);
      }
    }
    addAll(D.g);
    var cur = host;
    for (;;) {
      addAll(D.s[cur]);
      var di = cur.indexOf(".");
      if (di < 0) break;
      cur = cur.slice(di + 1);
    }
    var labels = host.split(".");
    if (labels.length >= 2) {
      var etake = 1;
      if (labels.length >= 3 && labels[labels.length - 1].length === 2 &&
          /^(co|com|org|net|ac|gov|edu|or|ne)$/.test(labels[labels.length - 2])) etake = 2;
      addAll(D.s[labels[labels.length - 1 - etake] + ".*"]);
    }
    if (D.x) {
      var banned = [];
      if (D.x[""]) banned = banned.concat(D.x[""]);
      var xcur = host;
      for (;;) {
        if (D.x[xcur]) banned = banned.concat(D.x[xcur]);
        var xi = xcur.indexOf(".");
        if (xi < 0) break;
        xcur = xcur.slice(xi + 1);
      }
      if (labels.length >= 2) {
        var xek = labels[labels.length - 1 - etake] + ".*";
        if (D.x[xek]) banned = banned.concat(D.x[xek]);
      }
      if (banned.length) {
        var xek2 = labels.length >= 2
          ? labels[labels.length - 1 - etake] + ".*" : "";
        entries = entries.filter(function (e) {
          for (var bi = 0; bi < banned.length; bi++) {
            var b = banned[bi];
            if (b.n !== e.n) continue;
            // The exception's own exclude list: on an
            // excluded host (or below it, or under its
            // entity key) this ban does not apply.
            var banExcluded = false;
            if (b.x) {
              for (var xi2 = 0; xi2 < b.x.length; xi2++) {
                var ex = b.x[xi2];
                if (host === ex || host.endsWith("." + ex) || ex === xek2) {
                  banExcluded = true;
                  break;
                }
              }
            }
            if (banExcluded) continue;
            if (!b.a || !b.a.length) return false;
            if (b.a.length === (e.a || []).length &&
                b.a.join("\u0001") === (e.a || []).join("\u0001")) return false;
          }
          return true;
        });
      }
    }
    window.__picoShieldScriptlets = 1;
    if (!entries.length) return;

    function off() { return !!window.__picoShieldOff; }

    // ---- prune accounting: per-path counters, flushed to the
    // host through the same window.ipc channel the nav notes
    // use (kind "shield_prune"), throttled and capped. The live
    // object is also exposed for tests/diagnostics.
    var counts = {};
    var flushTimer = 0;
    window.__picoShieldPruneCounts = counts;
    function hit(p) {
      try {
        counts[p] = (counts[p] || 0) + 1;
        if (!flushTimer) flushTimer = setTimeout(flushCounts, 2500);
      } catch (e) {}
    }
    var prunedBytes = 0;
    var prunedEvents = 0;
    window.__picoShieldPruned = { bytes: 0, events: 0 };
    function notePruned(size) {
      prunedBytes += size;
      prunedEvents += 1;
      window.__picoShieldPruned.bytes = prunedBytes;
      window.__picoShieldPruned.events = prunedEvents;
      if (!flushTimer) flushTimer = setTimeout(flushCounts, 2500);
    }
    function flushCounts() {
      flushTimer = 0;
      try {
        var items = [];
        for (var k in counts) {
          if (items.length < 16) { items.push({ p: k, n: Math.min(counts[k], 100000) }); delete counts[k]; }
        }
        if (items.length && window.ipc && window.ipc.postMessage) {
          window.ipc.postMessage(JSON.stringify({ kind: "shield_prune", items: items }));
        }
        if ((prunedBytes > 0 || prunedEvents > 0) && window.ipc && window.ipc.postMessage) {
          var sendBytes = Math.min(prunedBytes, 16777216);
          var sendEvents = Math.min(prunedEvents, 100000);
          window.ipc.postMessage(JSON.stringify({ kind: "shield_pruned", bytes: sendBytes, events: sendEvents }));
          prunedBytes -= sendBytes;
          prunedEvents -= sendEvents;
          window.__picoShieldPruned.bytes = prunedBytes;
          window.__picoShieldPruned.events = prunedEvents;
          if (prunedBytes > 0 || prunedEvents > 0) flushTimer = setTimeout(flushCounts, 2500);
        }
      } catch (e) {}
    }
    try { window.addEventListener("pagehide", flushCounts); } catch (e) {}

    // ---- argument decoding. Tokens arrive raw: `'quoted'`,
    // `"quoted"`, `/regex/flags`, or bare.
    function unq(a) {
      if (typeof a !== "string" || a.length < 2) return a;
      var c = a.charAt(0);
      if (c !== "'" && c !== '"') return a;
      if (a.charAt(a.length - 1) === c) {
        var body = a.slice(1, -1);
        if (c === '"') { try { return JSON.parse(a); } catch (e) {} }
        return body.replace(/\\(.)/g, "$1");
      }
      // Unterminated string (the lists contain a few, e.g.
      // `acs, Math, '0x`): strip the lone leading quote.
      return a.slice(1).replace(/\\(.)/g, "$1");
    }
    function asRegex(a) {
      if (typeof a !== "string" || a.charAt(0) !== "/") return null;
      var m = /^\/(.*)\/([a-z]*)$/.exec(a);
      if (!m) return null;
      try { return new RegExp(m[1], m[2]); } catch (e) { return null; }
    }
    function patOf(a) {
      // A URL condition: /regex/flags, or a substring.
      var re = asRegex(a);
      if (re) return { re: re };
      var s = unq(a);
      return s ? { str: s } : null;
    }
    function patMatch(p, url) {
      if (!p) return false;
      if (p.re) { p.re.lastIndex = 0; return p.re.test(url); }
      return url.indexOf(p.str) !== -1;
    }
    function condsOf(args) {
      // propsToMatch marker tokens are uBO bookkeeping; the
      // conditions are the remaining tokens (`url:<pat>`, a
      // bare /regex/, or a bare substring).
      var pats = [];
      for (var i = 0; i < args.length; i++) {
        var a = args[i];
        if (a === "propsToMatch") continue;
        if (a.indexOf("url:") === 0) a = a.slice(4);
        var p = patOf(a);
        if (p) pats.push(p);
      }
      return pats;
    }
    function condsMatch(pats, url) {
      if (!pats || !pats.length) return true;
      for (var i = 0; i < pats.length; i++) if (patMatch(pats[i], url)) return true;
      return false;
    }

    function byteSizeOf(v) {
      try {
        var s = JSON.stringify(v);
        if (typeof s !== "string") return 0;
        var n = 0;
        for (var i = 0; i < s.length; i++) {
          var c = s.charCodeAt(i);
          if (c < 0x80) n += 1;
          else if (c < 0x800) n += 2;
          else if (c >= 0xD800 && c <= 0xDBFF) { n += 4; i++; }
          else n += 3;
        }
        return n;
      } catch (e) { return 0; }
    }
    function prunePath(obj, segs) {
      if (obj === null || typeof obj !== "object" || !segs.length) return false;
      var head = segs[0], rest = segs.slice(1), i, k;
      if (!rest.length) {
        if (head === "*") {
          var didAll = false;
          for (k in obj) {
            var szAll = byteSizeOf(obj[k]);
            if (del(obj, k)) { notePruned(szAll); didAll = true; }
          }
          return didAll;
        }
        var sz = byteSizeOf(obj[head]);
        if (del(obj, head)) { notePruned(sz); return true; }
        return false;
      }
      if (head === "[]") {
        if (!Array.isArray(obj)) return false;
        var didAny = false;
        for (i = 0; i < obj.length; i++) if (prunePath(obj[i], rest)) didAny = true;
        return didAny;
      }
      if (head === "[-]") {
        if (!Array.isArray(obj) || !obj.length) return false;
        return prunePath(obj[obj.length - 1], rest);
      }
      if (head === "*") {
        var didStar = false;
        for (k in obj) if (prunePath(obj[k], rest)) didStar = true;
        return didStar;
      }
      var next = obj[head];
      if (next === null || typeof next !== "object") return false;
      return prunePath(next, rest);
    }
    function del(obj, key) {
      if (!Object.prototype.hasOwnProperty.call(obj, key)) return false;
      try { delete obj[key]; return true; } catch (e) {}
      try { obj[key] = undefined; return true; } catch (e) {}
      return false;
    }
    function pathExists(obj, segs) {
      if (!segs.length) return true;
      if (obj === null || typeof obj !== "object") return false;
      var head = segs[0], rest = segs.slice(1), i, k;
      if (head === "[]") {
        if (!Array.isArray(obj)) return false;
        for (i = 0; i < obj.length; i++) if (pathExists(obj[i], rest)) return true;
        return false;
      }
      if (head === "[-]") {
        return Array.isArray(obj) && obj.length > 0 && pathExists(obj[obj.length - 1], rest);
      }
      if (head === "*") {
        for (k in obj) if (pathExists(obj[k], rest)) return true;
        return false;
      }
      if (!Object.prototype.hasOwnProperty.call(obj, head)) return false;
      return pathExists(obj[head], rest);
    }
    // Apply a prune rule {req, paths} to a parsed object (in
    // place); returns true when something was deleted.
    function applyPrune(obj, rule) {
      var i;
      for (i = 0; i < rule.req.length; i++) {
        if (!pathExists(obj, rule.req[i])) return false;
      }
      var did = false;
      for (i = 0; i < rule.paths.length; i++) {
        if (prunePath(obj, rule.paths[i])) { hit(rule.labels[i]); did = true; }
      }
      return did;
    }
    function parsePathList(arg) {
      var toks = String(arg || "").split(/\s+/), out = [];
      for (var i = 0; i < toks.length; i++) {
        var t = toks[i];
        if (!t || t === "important") continue;
        out.push(t);
      }
      return out;
    }
    // Json-prune argument shape: arg0 = paths (or required
    // paths when arg1 is present), arg1 = paths to prune,
    // later args = needle (substring the raw JSON must
    // contain). Fetch/XHR variants: arg0 = prune paths,
    // arg1 = needle, then conditions.
    function pruneRule(args, fetchStyle) {
      var a0 = parsePathList(args[0]);
      var rule = { req: [], paths: [], labels: [], needle: null, pats: null };
      var i;
      if (fetchStyle) {
        for (i = 0; i < a0.length; i++) { rule.paths.push(a0[i].split(".")); rule.labels.push(a0[i]); }
        if (args.length > 1) { var nd = unq(args[1]); rule.needle = nd === "" ? null : nd; }
        rule.pats = condsOf(args.slice(2));
      } else if (args.length > 1 && args[1] !== undefined && args[1] !== "" && looksLikePaths(args[1])) {
        var a1 = parsePathList(args[1]);
        for (i = 0; i < a0.length; i++) rule.req.push(a0[i].split("."));
        for (i = 0; i < a1.length; i++) { rule.paths.push(a1[i].split(".")); rule.labels.push(a1[i]); }
        for (i = 2; i < args.length; i++) if (args[i] !== "important" && rule.needle === null) rule.needle = unq(args[i]);
      } else {
        for (i = 0; i < a0.length; i++) { rule.paths.push(a0[i].split(".")); rule.labels.push(a0[i]); }
        for (i = 1; i < args.length; i++) if (args[i] !== "important" && rule.needle === null) rule.needle = unq(args[i]);
      }
      return rule;
    }
    function looksLikePaths(arg) {
      var toks = String(arg || "").split(/\s+/);
      for (var i = 0; i < toks.length; i++) {
        var t = toks[i];
        if (!t || t === "important") continue;
        if (!/^[-\w$.*[\]]+$/.test(t)) return false;
      }
      return true;
    }

    // ---- window-root traps: one accessor per global name,
    // shared by every `set` / trap scriptlet rooted there. The
    // handler runs on the value already present AND on every
    // later assignment — including `var name = ...` in page
    // scripts, whose assignment fires the setter because the
    // accessor pre-exists (the mechanism uBO's set-constant
    // relies on). Traps never restore themselves away: SPA
    // navigations reassign these globals per video.
    var rootHandlers = {};
    function addRootHandler(root, fn) {
      if (rootHandlers[root]) { rootHandlers[root].push(fn); return; }
      var fns = [fn];
      rootHandlers[root] = fns;
      var cur, has = false;
      try { cur = window[root]; has = cur !== undefined; } catch (e) {}
      try {
        Object.defineProperty(window, root, {
          configurable: true, enumerable: true,
          get: function () { return cur; },
          set: function (v) {
            cur = v; has = true;
            for (var i = 0; i < fns.length; i++) { try { fns[i](v); } catch (e) {} }
          }
        });
      } catch (e) { return; }
      if (has) { try { fn(cur); } catch (e) {} }
    }
    function walkTo(obj, segs, create) {
      var cur = obj;
      for (var i = 0; i < segs.length; i++) {
        if (cur === null || (typeof cur !== "object" && typeof cur !== "function")) return null;
        var nxt = cur[segs[i]];
        if (nxt === null || (typeof nxt !== "object" && typeof nxt !== "function")) {
          if (!create) return null;
          nxt = {};
          try { cur[segs[i]] = nxt; } catch (e) { return null; }
        }
        cur = nxt;
      }
      return cur;
    }
    var pinRecords = new WeakMap();
    function defineConst(obj, key, value) {
      try {
        var byKey = pinRecords.get(obj);
        if (!byKey) { byKey = new Map(); pinRecords.set(obj, byKey); }
        var rec = byKey.get(key);
        if (rec) { rec.value = value; return; }
        rec = { real: obj[key], value: value };
        Object.defineProperty(obj, key, {
          configurable: true, enumerable: true,
          get: function () { return off() ? rec.real : rec.value; },
          set: function (v) { rec.real = v; }
        });
        byKey.set(key, rec);
        return;
      } catch (e) {}
      try { obj[key] = value; } catch (e) {}
    }
    function constValue(tok) {
      switch (tok) {
        case "undefined": return undefined;
        case "null": return null;
        case "true": return true;
        case "false": return false;
        case "noopFunc": return function () {};
        case "trueFunc": return function () { return true; };
        case "falseFunc": return function () { return false; };
        case "noopPromise": return Promise.resolve();
        case "''": case '""': return "";
        case "{}": return {};
        case "[]": return [];
      }
      if (/^-?\d+(\.\d+)?$/.test(tok)) return Number(tok);
      return unq(tok);
    }
    var CHAIN_OK = /^[A-Za-z_$][\w$-]*(\.[A-Za-z_$][\w$-]*|\[\d+\])*$/;
    function chainSegs(chain) {
      return String(chain || "").replace(/\[(\d+)\]/g, ".$1").split(".");
    }
    function applySet(chain, value) {
      if (!CHAIN_OK.test(chain)) return;
      var segs = chainSegs(chain);
      var leaf = segs[segs.length - 1];
      if (segs.length === 1) { defineConst(window, leaf, value); return; }
      var root = segs[0], mid = segs.slice(1, -1);
      var applyTo = function (rootObj) {
        if (off()) return;
        var parent = mid.length ? walkTo(rootObj, mid, true) : rootObj;
        if (parent) defineConst(parent, leaf, value);
      };
      if (root === "window") { applyTo(window); return; }
      // Apply now if the root exists, and re-apply on every
      // (re)assignment of the root global.
      try { var existing = window[root]; if (existing !== undefined) applyTo(existing); } catch (e) {}
      addRootHandler(root, applyTo);
    }
    function applyTrap(chain, kind, needle) {
      // Kind: "aopr" (getter throws), "aopw" (setter throws),
      // "acs" (getter throws when an inline script reads).
      if (!CHAIN_OK.test(chain)) return;
      var segs = chainSegs(chain);
      var leaf = segs[segs.length - 1];
      var install = function (parent) {
        if (!parent) return;
        var orig;
        try { orig = parent[leaf]; } catch (e) { orig = undefined; }
        var shouldThrow = function () {
          if (off()) return false;
          if (kind === "acs") {
            try {
              var cs = document.currentScript;
              if (!cs || cs.src) return false;
              if (!needle) return true;
              return String(cs.textContent || "").indexOf(needle) !== -1;
            } catch (e) { return false; }
          }
          if (kind === "aopr" && needle) {
            try { return String(new Error().stack || "").indexOf(needle) !== -1; } catch (e) { return false; }
          }
          return true;
        };
        try {
          if (kind === "aopw") {
            Object.defineProperty(parent, leaf, {
              configurable: true, enumerable: true,
              get: function () { return orig; },
              set: function () { if (shouldThrow()) throw new Error("pico shield"); }
            });
          } else {
            Object.defineProperty(parent, leaf, {
              configurable: true, enumerable: true,
              get: function () { if (shouldThrow()) throw new Error("pico shield"); return orig; },
              set: function (v) { orig = v; }
            });
          }
        } catch (e) {}
      };
      if (segs.length === 1) { install(window); return; }
      var root = segs[0], mid = segs.slice(1, -1);
      var applyTo = function (rootObj) { install(mid.length ? walkTo(rootObj, mid, false) : rootObj); };
      if (root === "window") { applyTo(window); return; }
      try { var existing = window[root]; if (existing !== undefined) applyTo(existing); } catch (e) {}
      addRootHandler(root, applyTo);
    }

    // ---- text replace (trusted-rpfr / trusted-replace-xhr):
    // needle is a /regex/flags (its `$1` backrefs work through
    // string.replace), a quoted literal (split/join), or a bare
    // token treated as a regex source (uBO's `player?` form).
    function replaceRule(args) {
      var needle = args[0] || "", repl = unq(args[1] || "");
      if (!needle) return { re: null, lit: "", repl: repl, pats: [], label: "replace:" };
      var re = asRegex(needle), lit = null;
      if (!re) {
        if (needle.length >= 2 && (needle.charAt(0) === "'" || needle.charAt(0) === '"')) lit = unq(needle);
        else { try { re = new RegExp(needle, "g"); } catch (e) { lit = needle; } }
      }
      return { re: re, lit: lit, repl: repl, pats: condsOf(args.slice(2)), label: "replace:" + unq(needle).slice(0, 48) };
    }
    function applyReplace(text, rule) {
      var out = text;
      if (rule.re) { rule.re.lastIndex = 0; out = text.replace(rule.re, rule.repl); }
      else if (rule.lit !== null && rule.lit !== "") out = text.split(rule.lit).join(rule.repl);
      if (out !== text) hit(rule.label);
      return out;
    }
    // A no-*-if pattern: /regex/flags | substring, with an
    // optional trailing ` method:POST` condition.
    function blockRule(arg) {
      var a = String(arg || ""), method = null;
      var mi = a.lastIndexOf(" method:");
      if (mi > 0) { method = a.slice(mi + 8).trim().toUpperCase(); a = a.slice(0, mi); }
      var p = patOf(a);
      return { pat: p, method: method };
    }
    function blockMatch(rule, url, method) {
      if (!rule.pat) return false;
      if (rule.method && method && rule.method !== method) return false;
      return patMatch(rule.pat, url);
    }

    // ---- dispatch: sort the entries into rule lists, install
    // traps immediately, and wrap fetch/XHR/JSON.parse once.
    var jPrune = [], fPrune = [], xPrune = [], fReplace = [], xReplace = [];
    var fBlock = [], xBlock = [], domJobs = [];
    var stBlock = [], siBlock = [], woBlock = [], aelRules = [], cookiePats = [], hrefJobs = [], rtcBlock = false;
    for (var ei = 0; ei < entries.length; ei++) {
      var en = entries[ei], ea = en.a || [];
      try {
        switch (en.n) {
          case "set": applySet(ea[0], constValue(ea[1] === undefined ? "undefined" : ea[1])); break;
          case "aopr": applyTrap(ea[0], "aopr", ea[1] !== undefined ? unq(ea[1]) : null); break;
          case "aopw": applyTrap(ea[0], "aopw", null); break;
          case "acs": applyTrap(ea[0], "acs", ea[1] !== undefined ? unq(ea[1]) : null); break;
          case "json-prune": jPrune.push(pruneRule(ea, false)); break;
          case "json-prune-fetch-response": fPrune.push(pruneRule(ea, true)); break;
          case "json-prune-xhr-response": xPrune.push(pruneRule(ea, true)); break;
          case "trusted-rpfr": fReplace.push(replaceRule(ea)); break;
          case "trusted-replace-xhr-response": xReplace.push(replaceRule(ea)); break;
          case "no-fetch-if": fBlock.push(blockRule(ea[0])); break;
          case "no-xhr-if": xBlock.push(blockRule(ea[0])); break;
          case "ra": domJobs.push({ attrs: String(ea[0] || "").split("|"), sel: ea[1] ? unq(ea[1]) : null, val: null }); break;
          case "set-attr": if (ea[1]) domJobs.push({ attrs: [unq(ea[1])], sel: ea[0] ? unq(ea[0]) : null, val: ea[2] !== undefined ? unq(ea[2]) : "" }); break;
          case "nostif": stBlock.push(timerRule(ea)); break;
          case "nosiif": siBlock.push(timerRule(ea)); break;
          case "nowoif": { var wp = patOf(ea[0] || ""); if (wp) woBlock.push(wp); break; }
          case "aeld": aelRules.push({ type: ea[0] ? unq(ea[0]) : "", pat: patOf(ea[1] || "") }); break;
          case "remove-cookie": { var cp = cookiePat(ea[0]); if (cp) cookiePats.push(cp); break; }
          case "set-local-storage-item": storageSet(window.localStorage, ea); break;
          case "set-session-storage-item": storageSet(window.sessionStorage, ea); break;
          case "href-sanitizer": hrefJobs.push({ sel: ea[0] ? unq(ea[0]) : "a[href]", pat: ea[1] || "" }); break;
          case "nowebrtc": rtcBlock = true; break;
        }
      } catch (e) { /* one bad entry never stops the rest */ }
    }

    function timerRule(args) {
      // Nostif/nosiif shape: (needle, delay?) — the needle is
      // a /regex/ or substring matched against the callback's
      // source (or the string code itself); the optional delay
      // must equal the call's delay when present.
      var d = null;
      if (args.length > 1 && args[1] !== undefined && args[1] !== "") {
        var n = Number(unq(args[1]));
        if (isFinite(n)) d = n;
      }
      return { pat: patOf(args[0] || ""), delay: d };
    }
    function timerHit(rules, fn, delay) {
      var src = null;
      for (var i = 0; i < rules.length; i++) {
        var r = rules[i];
        if (!r.pat) continue;
        if (r.delay !== null && Number(delay || 0) !== r.delay) continue;
        if (src === null) { try { src = String(fn); } catch (e) { src = ""; } }
        if (patMatch(r.pat, src)) return true;
      }
      return false;
    }
    if (stBlock.length && typeof window.setTimeout === "function") {
      var origST = window.setTimeout;
      window.setTimeout = function (fn, delay) {
        try {
          if (!off() && timerHit(stBlock, fn, delay)) {
            hit("nostif");
            // A real (no-op) timer id: clearTimeout works,
            // truthiness checks pass, nothing ever fires.
            return origST.call(window, function () {}, 0);
          }
        } catch (e) {}
        return origST.apply(window, arguments);
      };
    }
    if (siBlock.length && typeof window.setInterval === "function") {
      var origSI = window.setInterval;
      window.setInterval = function (fn, delay) {
        try {
          if (!off() && timerHit(siBlock, fn, delay)) {
            hit("nosiif");
            return origSI.call(window, function () {}, 2147483647);
          }
        } catch (e) {}
        return origSI.apply(window, arguments);
      };
    }
    if (woBlock.length && typeof window.open === "function") {
      var origOpen2 = window.open;
      window.open = function (url) {
        try {
          if (!off() && url !== undefined && url !== null) {
            var u = String(url);
            for (var i = 0; i < woBlock.length; i++) {
              if (patMatch(woBlock[i], u)) { hit("nowoif"); return null; }
            }
          }
        } catch (e) {}
        return origOpen2.apply(window, arguments);
      };
    }
    if (aelRules.length && typeof EventTarget === "function" && EventTarget.prototype.addEventListener) {
      var origAEL = EventTarget.prototype.addEventListener;
      EventTarget.prototype.addEventListener = function (type, listener, opts) {
        try {
          if (!off() && listener) {
            var src = null;
            for (var i = 0; i < aelRules.length; i++) {
              var r = aelRules[i];
              if (r.type && String(type) !== r.type) continue;
              if (!r.pat) continue;
              if (src === null) {
                try { src = String(typeof listener === "function" ? listener : (listener.handleEvent || "")); }
                catch (e) { src = ""; }
              }
              if (patMatch(r.pat, src)) { hit("aeld"); return undefined; }
            }
          }
        } catch (e) {}
        return origAEL.apply(this, arguments);
      };
    }
    function cookiePat(a) {
      // Remove-cookie's argument names cookies to delete: a
      // /regex/flags literal, or a plain token uBO likewise
      // treats as a regex source over the cookie NAME.
      var re = asRegex(a || "");
      if (re) return re;
      var s = unq(a || "");
      if (!s) return null;
      try { return new RegExp(s); } catch (e) { return null; }
    }
    function sweepCookies() {
      if (off()) return;
      try {
        var raw = document.cookie || "";
        if (!raw) return;
        var parts = raw.split(";");
        for (var i = 0; i < parts.length; i++) {
          var nm = parts[i].split("=")[0].replace(/^\s+|\s+$/g, "");
          if (!nm) continue;
          for (var j = 0; j < cookiePats.length; j++) {
            cookiePats[j].lastIndex = 0;
            if (!cookiePats[j].test(nm)) continue;
            hit("remove-cookie");
            // Expire under the plain path and each registrable
            // domain spelling the page could have set it with.
            var suf = host;
            for (;;) {
              try {
                document.cookie = nm + "=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/; domain=" + suf;
                document.cookie = nm + "=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/; domain=." + suf;
              } catch (e) {}
              var di = suf.indexOf(".");
              if (di < 0) break;
              suf = suf.slice(di + 1);
            }
            try { document.cookie = nm + "=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/"; } catch (e) {}
            break;
          }
        }
      } catch (e) {}
    }
    if (cookiePats.length) {
      sweepCookies();
      try { document.addEventListener("DOMContentLoaded", sweepCookies); } catch (e) {}
    }
    function storageSet(store, args) {
      // Set-*-storage-item: (key, value) — the value token is
      // stored verbatim (unquoted); storage itself may throw
      // (opaque origins), which the dispatch's guard absorbs.
      if (off()) return;
      var k = unq(args[0] || "");
      if (!k || !store) return;
      if (args.length < 2 || args[1] === undefined) { store.removeItem(k); return; }
      store.setItem(k, unq(args[1]));
    }
    function runHrefJobs() {
      if (off()) return;
      for (var i = 0; i < hrefJobs.length; i++) {
        try {
          var job = hrefJobs[i];
          var re = asRegex(job.pat), lit = null;
          if (!re) {
            var s = unq(job.pat);
            if (s) { try { re = new RegExp(s, "g"); } catch (e) { lit = s; } }
          }
          if (!re && !lit) continue;
          var els = document.querySelectorAll(job.sel);
          for (var j = 0; j < els.length; j++) {
            try {
              var href = els[j].getAttribute("href");
              if (!href) continue;
              var out = href;
              if (re) { re.lastIndex = 0; out = href.replace(re, ""); }
              else out = href.split(lit).join("");
              if (out !== href) { els[j].setAttribute("href", out); hit("href-sanitizer"); }
            } catch (e) {}
          }
        } catch (e) {}
      }
    }
    if (hrefJobs.length) {
      runHrefJobs();
      try {
        document.addEventListener("DOMContentLoaded", runHrefJobs);
        window.addEventListener("load", runHrefJobs);
      } catch (e) {}
    }
    if (rtcBlock) {
      // Nowebrtc: hand the page an inert RTCPeerConnection —
      // its constructor returns a no-op surface while Shield
      // is on, and the real constructor while off (the OFF
      // law), so a toggle restores calling exactly.
      try {
        var OrigRTC = window.RTCPeerConnection || window.webkitRTCPeerConnection;
        if (typeof OrigRTC === "function") {
          var RtcStub = function () {
            if (off()) return new OrigRTC();
            hit("nowebrtc");
            return {
              addEventListener: function () {}, removeEventListener: function () {},
              addIceCandidate: function () { return Promise.resolve(); },
              addTrack: function () { return {}; }, addTransceiver: function () { return {}; },
              close: function () {}, restartIce: function () {},
              createDataChannel: function () {
                return { send: function () {}, close: function () {}, addEventListener: function () {}, removeEventListener: function () {}, readyState: "closed" };
              },
              createOffer: function () { return Promise.reject(new Error("webrtc disabled by pico shield")); },
              createAnswer: function () { return Promise.reject(new Error("webrtc disabled by pico shield")); },
              setLocalDescription: function () { return Promise.resolve(); },
              setRemoteDescription: function () { return Promise.resolve(); },
              getStats: function () { return Promise.resolve(new Map()); },
              connectionState: "closed", iceConnectionState: "closed", signalingState: "closed",
              localDescription: null, remoteDescription: null, currentLocalDescription: null, currentRemoteDescription: null
            };
          };
          RtcStub.generateCertificate = OrigRTC.generateCertificate;
          try { window.RTCPeerConnection = RtcStub; } catch (e) {}
          try { if (window.webkitRTCPeerConnection) window.webkitRTCPeerConnection = RtcStub; } catch (e) {}
        }
      } catch (e) {}
    }

    // Json-prune: intercept JSON.parse.
    if (jPrune.length && typeof JSON !== "undefined" && JSON.parse) {
      var origParse = JSON.parse;
      JSON.parse = function (text) {
        var out = origParse.apply(this, arguments);
        try {
          if (!off() && typeof text === "string" && out !== null && typeof out === "object") {
            for (var i = 0; i < jPrune.length; i++) {
              var r = jPrune[i];
              if (r.needle !== null && text.indexOf(r.needle) === -1) continue;
              try { applyPrune(out, r); } catch (e) {}
            }
          }
        } catch (e) {}
        return out;
      };
    }

    // Fetch: block-listed requests resolve to an empty 200;
    // matching responses are pruned/replaced on a CLONE (the
    // original stream is never consumed by the wrapper), and
    // any failure returns the original response untouched.
    function fetchUrl(input) {
      try {
        if (typeof input === "string") return input;
        if (input && typeof input.url === "string") return input.url;
      } catch (e) {}
      return "";
    }
    function fetchMethod(input, init) {
      try {
        var m = (init && init.method) || (input && input.method) || "GET";
        return String(m).toUpperCase();
      } catch (e) { return "GET"; }
    }
    function transformText(text, url, prunes, replaces) {
      var out = text, i, r;
      for (i = 0; i < replaces.length; i++) {
        r = replaces[i];
        if (condsMatch(r.pats, url)) { try { out = applyReplace(out, r); } catch (e) {} }
      }
      for (i = 0; i < prunes.length; i++) {
        r = prunes[i];
        if (!condsMatch(r.pats, url)) continue;
        if (r.needle !== null && out.indexOf(r.needle) === -1) continue;
        try {
          var rawParse = (typeof origParse === "function") ? origParse : JSON.parse;
          var obj = rawParse(out);
          if (obj !== null && typeof obj === "object" && applyPrune(obj, r)) out = JSON.stringify(obj);
        } catch (e) {}
      }
      return out;
    }
    if ((fPrune.length || fReplace.length || fBlock.length) && typeof window.fetch === "function") {
      var origFetch = window.fetch;
      window.fetch = function (input, init) {
        try {
          if (!off()) {
            var url = fetchUrl(input), method = fetchMethod(input, init), i;
            for (i = 0; i < fBlock.length; i++) {
              if (blockMatch(fBlock[i], url, method)) {
                if (typeof Response === "function") {
                  return Promise.resolve(new Response("", { status: 200, statusText: "OK", headers: { "Content-Type": "text/plain" } }));
                }
                break;
              }
            }
            if (fPrune.length || fReplace.length) {
              var p = origFetch.apply(this, arguments);
              return Promise.resolve(p).then(function (resp) {
                try {
                  if (off()) return resp;
                  var relevant = false, j;
                  for (j = 0; j < fReplace.length && !relevant; j++) relevant = condsMatch(fReplace[j].pats, url);
                  for (j = 0; j < fPrune.length && !relevant; j++) relevant = condsMatch(fPrune[j].pats, url);
                  if (!relevant || !resp || typeof resp.clone !== "function") return resp;
                  var cl = resp.clone();
                  return cl.text().then(function (text) {
                    try {
                      if (off()) return resp;
                      var out = transformText(text, url, fPrune, fReplace);
                      if (out !== text && typeof Response === "function") {
                        var hdrs = resp.headers;
                        try {
                          var nh = new Headers(resp.headers);
                          nh.delete("content-length");
                          hdrs = nh;
                        } catch (e) {}
                        return new Response(out, { status: resp.status, statusText: resp.statusText, headers: hdrs });
                      }
                    } catch (e) {}
                    return resp;
                  }, function () { return resp; });
                } catch (e) { return resp; }
              });
            }
            return origFetch.apply(this, arguments);
          }
        } catch (e) {}
        return origFetch.apply(this, arguments);
      };
    }

    // XMLHttpRequest: open() records url+method; send() arms a
    // completion hook for matching requests. Text responses are
    // transformed and shadowed as own properties; `json`
    // responses are pruned in place (same object the page will
    // read). Block-listed requests never reach the network:
    // the instance is completed synthetically, empty.
    if ((xPrune.length || xReplace.length || xBlock.length) && typeof window.XMLHttpRequest === "function") {
      var XP = window.XMLHttpRequest.prototype;
      var origOpen = XP.open, origSend = XP.send;
      XP.open = function (method, url) {
        try {
          resetXhrInstance(this);
          this.__picoXhrGen = (this.__picoXhrGen || 0) + 1;
        } catch (e) {}
        try { this.__picoXhrUrl = String(url || ""); this.__picoXhrMethod = String(method || "GET").toUpperCase(); } catch (e) {}
        return origOpen.apply(this, arguments);
      };
      XP.send = function () {
        var self = this;
        try {
          if (!off()) {
            var url = self.__picoXhrUrl || "", method = self.__picoXhrMethod || "GET", i;
            for (i = 0; i < xBlock.length; i++) {
              if (blockMatch(xBlock[i], url, method)) { fakeEmptyXhr(self); return undefined; }
            }
            var relevant = false, j;
            for (j = 0; j < xReplace.length && !relevant; j++) relevant = condsMatch(xReplace[j].pats, url);
            for (j = 0; j < xPrune.length && !relevant; j++) relevant = condsMatch(xPrune[j].pats, url);
            if (relevant) {
              if (!installXhrGate(self, url)) {
                var doneFlag = false;
                var hookGen = 0;
                try { hookGen = self.__picoXhrGen || 0; } catch (e) {}
                var hook = function () {
                  if (doneFlag) return;
                  try { if ((self.__picoXhrGen || 0) !== hookGen) return; } catch (e) {}
                  var rs = 0;
                  try { rs = self.readyState; } catch (e) {}
                  if (rs !== 4) return;
                  doneFlag = true;
                  try { transformXhr(self, url); } catch (e) {}
                };
                try { self.__picoFbHooks = { rs: hook, load: hook }; } catch (e) {}
                try { self.addEventListener("readystatechange", hook); self.addEventListener("load", hook); } catch (e) {}
              }
            }
          }
        } catch (e) {}
        return origSend.apply(this, arguments);
      };
      function shadow(xhr, prop, val) {
        try { xhr.__picoXhrTouched = 1; } catch (e) {}
        try { Object.defineProperty(xhr, prop, { configurable: true, enumerable: true, writable: true, value: val }); } catch (e) {}
      }
      function resetXhrInstance(xhr) {
        try {
          try {
            var fb = xhr.__picoFbHooks;
            if (fb) {
              if (fb.rs) { try { xhr.removeEventListener("readystatechange", fb.rs); } catch (e) {} }
              if (fb.load) { try { xhr.removeEventListener("load", fb.load); } catch (e) {} }
              try { delete xhr.__picoFbHooks; } catch (e) { try { xhr.__picoFbHooks = undefined; } catch (e) {} }
            }
          } catch (e) {}
          if (!xhr.__picoXhrTouched) return;
          var props = ["responseText", "response", "responseXML", "readyState", "status", "statusText"];
          for (var i = 0; i < props.length; i++) { try { delete xhr[props[i]]; } catch (e) {} }
          xhr.__picoXhrTouched = 0;
        } catch (e) {}
      }
      function installXhrGate(xhr, url) {
        var dText, dResp;
        try {
          dText = Object.getOwnPropertyDescriptor(XP, "responseText");
          dResp = Object.getOwnPropertyDescriptor(XP, "response");
        } catch (e) { return false; }
        if (!dText || !dText.get || !dResp || !dResp.get) return false;
        var cache = { done: false, text: null, jsonDone: false };
        function gatedText(raw) {
          if (typeof raw !== "string") return raw;
          if (!cache.done) { cache.text = transformText(raw, url, xPrune, xReplace); cache.done = true; }
          return cache.text;
        }
        try {
          Object.defineProperty(xhr, "responseText", {
            configurable: true, enumerable: true,
            get: function () {
              var raw = dText.get.call(xhr);
              try {
                if (off() || xhr.readyState !== 4) return raw;
                var rt = xhr.responseType || "";
                if (rt !== "" && rt !== "text") return raw;
                return gatedText(raw);
              } catch (e) { return raw; }
            }
          });
          try { xhr.__picoXhrTouched = 1; } catch (e) {}
          Object.defineProperty(xhr, "response", {
            configurable: true, enumerable: true,
            get: function () {
              var rt = "";
              try { rt = xhr.responseType || ""; } catch (e) {}
              if (rt === "json") {
                var obj = dResp.get.call(xhr);
                try {
                  if (!off() && xhr.readyState === 4 && obj !== null && typeof obj === "object" && !cache.jsonDone) {
                    cache.jsonDone = true;
                    for (var i = 0; i < xPrune.length; i++) {
                      var r = xPrune[i];
                      if (!condsMatch(r.pats, url)) continue;
                      if (r.needle !== null) { try { if (JSON.stringify(obj).indexOf(r.needle) === -1) continue; } catch (e) {} }
                      try { applyPrune(obj, r); } catch (e) {}
                    }
                  }
                } catch (e) {}
                return obj;
              }
              var raw = dResp.get.call(xhr);
              try {
                if (off() || xhr.readyState !== 4) return raw;
                if (rt !== "" && rt !== "text") return raw;
                return gatedText(raw);
              } catch (e) { return raw; }
            }
          });
          try { xhr.__picoXhrTouched = 1; } catch (e) {}
          return true;
        } catch (e) { return false; }
      }
      function transformXhr(xhr, url) {
        if (off()) return;
        var rt = "";
        try { rt = xhr.responseType || ""; } catch (e) {}
        if (rt === "" || rt === "text") {
          var text;
          try { text = xhr.responseText; } catch (e) { return; }
          if (typeof text !== "string") return;
          var out = transformText(text, url, xPrune, xReplace);
          if (out !== text) { shadow(xhr, "responseText", out); shadow(xhr, "response", out); }
        } else if (rt === "json") {
          var obj;
          try { obj = xhr.response; } catch (e) { return; }
          if (obj !== null && typeof obj === "object") {
            for (var i = 0; i < xPrune.length; i++) {
              var r = xPrune[i];
              if (!condsMatch(r.pats, url)) continue;
              if (r.needle !== null) { try { if (JSON.stringify(obj).indexOf(r.needle) === -1) continue; } catch (e) {} }
              try { applyPrune(obj, r); } catch (e) {}
            }
          }
        }
      }
      function fakeEmptyXhr(xhr) {
        try {
          shadow(xhr, "readyState", 4);
          shadow(xhr, "status", 200);
          shadow(xhr, "statusText", "OK");
          shadow(xhr, "responseText", "");
          shadow(xhr, "response", "");
          shadow(xhr, "responseXML", null);
          var fire = function (type) {
            try {
              var ev = null;
              try { ev = new Event(type); } catch (e) { ev = { type: type }; }
              if (typeof xhr.dispatchEvent === "function") xhr.dispatchEvent(ev);
              var h = xhr["on" + type];
              if (typeof h === "function") h.call(xhr, ev);
            } catch (e) {}
          };
          var fakeGen = 0;
          try { fakeGen = xhr.__picoXhrGen || 0; } catch (e) {}
          setTimeout(function () {
            try { if ((xhr.__picoXhrGen || 0) !== fakeGen) return; } catch (e) {}
            fire("readystatechange"); fire("load"); fire("loadend");
          }, 0);
        } catch (e) {}
      }
    }

    // Remove-attr / set-attr: applied now, at DOMContentLoaded,
    // and on DOM mutations (guarded so our own writes cannot
    // loop: a write happens only when the value differs).
    if (domJobs.length) {
      var runDomJobs = function () {
        if (off()) return;
        for (var i = 0; i < domJobs.length; i++) {
          var job = domJobs[i];
          try {
            for (var a = 0; a < job.attrs.length; a++) {
              var attr = job.attrs[a];
              var els = job.sel ? document.querySelectorAll(job.sel) : document.querySelectorAll("[" + attr + "]");
              for (var j = 0; j < els.length; j++) {
                var el = els[j];
                if (job.val === null) { if (el.hasAttribute(attr)) el.removeAttribute(attr); }
                else if (el.getAttribute(attr) !== job.val) el.setAttribute(attr, job.val);
              }
            }
          } catch (e) {}
        }
      };
      runDomJobs();
      try {
        document.addEventListener("DOMContentLoaded", runDomJobs);
        if (typeof MutationObserver === "function" && document.documentElement) {
          var domTimer = 0;
          var mo = new MutationObserver(function () {
            if (domTimer) return;
            domTimer = setTimeout(function () { domTimer = 0; runDomJobs(); }, 250);
          });
          mo.observe(document.documentElement, { childList: true, subtree: true, attributes: true });
        }
      } catch (e) {}
    }
  } catch (e) { /* never break the page */ }
})();
"#;

// ---------------------------------------------------------------------------
// Decisions + shared runtime state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Block,
}

impl Decision {
    pub fn is_block(self) -> bool {
        matches!(self, Self::Block)
    }
}

/// The neutered response for a blocked request: images get the
/// transparent GIF; everything else an empty body (scripts get
/// an empty script). Never an error page for subresources.
pub fn neutered_body(rtype: ResourceType) -> (Option<&'static [u8]>, &'static str) {
    match rtype {
        ResourceType::Image => (Some(TRANSPARENT_GIF), "image/gif"),
        ResourceType::Script => (None, "text/javascript"),
        ResourceType::Stylesheet => (None, "text/css"),
        _ => (None, "text/plain"),
    }
}

/// Cap on individually-logged block lines per session (mirrors
/// the media probe's discipline: classify, don't mirror).
pub const SHIELD_LOG_SAMPLE: usize = 20;

/// Cap on individually-logged prune lines per session:
/// the scriptlet payload reports per-path prune counts; the
/// app logs a sample, never a mirror.
pub const SHIELD_PRUNE_LOG_SAMPLE: usize = 20;

/// Cap on per-site exemptions one layer remembers. Far
/// past any hand-toggled count; the bound exists so a
/// corrupted persisted set cannot grow runtime state
/// without limit.
pub const MAX_SITE_EXEMPTIONS: usize = 4096;

/// One layer's per-site exemption set: origins
/// (`scheme://authority`, as the app's `origin_of` spells
/// them) where that layer stands down for the page. Shared
/// shape for the Shield and Lite runtimes; each runtime
/// owns its own set, so the layers exempt independently.
/// Keys normalize by trim + ASCII lowercase on every path
/// in and out, so a persisted set and a live origin always
/// meet in the same spelling.
pub(crate) struct SiteExemptions {
    origins: Mutex<HashSet<String>>,
}

impl SiteExemptions {
    pub(crate) fn new() -> Self {
        Self {
            origins: Mutex::new(HashSet::new()),
        }
    }

    fn key(origin: &str) -> String {
        origin.trim().to_ascii_lowercase()
    }

    pub(crate) fn site_exempt(&self, origin: &str) -> bool {
        let key = Self::key(origin);
        if key.is_empty() {
            return false;
        }
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
    }

    /// Flip one origin's exemption; returns the new state
    /// (`true` = exempt, the layer is off for that site).
    /// An empty origin never exempts; at the cap, a new
    /// origin does not exempt either (removing one always
    /// works).
    pub(crate) fn toggle_site_exemption(&self, origin: &str) -> bool {
        let key = Self::key(origin);
        if key.is_empty() {
            return false;
        }
        let mut set = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if set.remove(&key) || set.len() >= MAX_SITE_EXEMPTIONS {
            false
        } else {
            set.insert(key);
            true
        }
    }

    /// The exempt origins, sorted for deterministic
    /// persistence.
    pub(crate) fn exempt_origins(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// Replace the set wholesale (state restore). Entries
    /// normalize like live origins, empties drop, and the
    /// cap bounds what a persisted file can install.
    pub(crate) fn set_exempt_origins(&self, origins: Vec<String>) {
        let mut set = HashSet::new();
        for origin in origins {
            let key = Self::key(&origin);
            if key.is_empty() || set.len() >= MAX_SITE_EXEMPTIONS {
                continue;
            }
            set.insert(key);
        }
        *self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = set;
    }
}

/// Runtime state shared between the app and every content
/// WebView's request handler. Handlers read it lock-cheaply and
/// never wait on compilation: until the engine lands (and
/// whenever the Shield is off) the answer is Allow — safety
/// law 3 at the wiring level.
pub struct ShieldRuntime {
    engine: RwLock<Option<std::sync::Arc<ShieldEngine>>>,
    script: RwLock<Option<std::sync::Arc<String>>>,
    pub on: AtomicBool,
    pub session_blocked: AtomicU64,
    per_tab: Mutex<HashMap<u64, u64>>,
    log_sample_left: Mutex<usize>,
    prune_log_left: Mutex<usize>,
    /// Per-tab page state for party/`domain=` context and the
    /// main-frame determination: the last committed URL, the
    /// last main-frame navigation target (from NavigationStarting,
    /// which WebView2 raises for the main frame only), and
    /// whether that target is still LIVE (its navigation in
    /// flight). The live flag is what lets Lite's provisional
    /// watch exemption read the pending target without a stale
    /// target exempting a page the tab already left: commit/SPA
    /// adoption syncs pending to committed and clears it, and a
    /// failed or download-swallowed navigation settles it.
    page_urls: Mutex<HashMap<u64, (String, String, bool)>>,
    /// Origins where the Shield stands down for the page
    /// (per-site exemption; persisted by the app).
    exempt: SiteExemptions,
}

impl Default for ShieldRuntime {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ShieldRuntime {
    pub fn new(on: bool) -> Self {
        Self {
            engine: RwLock::new(None),
            script: RwLock::new(None),
            on: AtomicBool::new(on),
            session_blocked: AtomicU64::new(0),
            per_tab: Mutex::new(HashMap::new()),
            log_sample_left: Mutex::new(SHIELD_LOG_SAMPLE),
            prune_log_left: Mutex::new(SHIELD_PRUNE_LOG_SAMPLE),
            page_urls: Mutex::new(HashMap::new()),
            exempt: SiteExemptions::new(),
        }
    }

    /// Is the Shield exempt (off) for this page origin?
    pub fn site_exempt(&self, origin: &str) -> bool {
        self.exempt.site_exempt(origin)
    }

    /// Flip this origin's Shield exemption; returns the
    /// new state (`true` = exempt/off for that site).
    pub fn toggle_site_exemption(&self, origin: &str) -> bool {
        self.exempt.toggle_site_exemption(origin)
    }

    /// The Shield-exempt origins, sorted, for persistence.
    pub fn exempt_origins(&self) -> Vec<String> {
        self.exempt.exempt_origins()
    }

    /// Restore the Shield-exempt origins from persistence.
    pub fn set_exempt_origins(&self, origins: Vec<String>) {
        self.exempt.set_exempt_origins(origins)
    }

    pub fn install(&self, engine: ShieldEngine, script: String) {
        if let Ok(mut slot) = self.script.write() {
            *slot = Some(std::sync::Arc::new(script));
        }
        if let Ok(mut slot) = self.engine.write() {
            *slot = Some(std::sync::Arc::new(engine));
        }
    }

    /// The combined document-start script (scriptlets +
    /// cosmetics), built once at compile time.
    pub fn document_script(&self) -> Option<std::sync::Arc<String>> {
        self.script.read().ok().and_then(|s| s.clone())
    }

    pub fn engine_snapshot(&self) -> Option<std::sync::Arc<ShieldEngine>> {
        self.engine.read().ok().and_then(|s| s.clone())
    }

    /// Consume one prune-log sample slot. The app logs a
    /// `shield prune:` line only while this returns true.
    pub fn claim_prune_log(&self) -> bool {
        let mut left = self
            .prune_log_left
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *left > 0 {
            *left -= 1;
            true
        } else {
            false
        }
    }

    // The unified pipeline (filterpipe) has owned the
    // handler's decision, leaving should_block with zero
    // production callers — while its tests kept asserting
    // behavior (POST blocking) the real browser never
    // performed.

    /// Record a block: bump session + per-tab counters, and say
    /// whether this block may consume a log-sample slot.
    pub fn record_block(&self, tab: u64) -> (u64, u64, bool) {
        let total = self.session_blocked.fetch_add(1, Ordering::Relaxed) + 1;
        let tab_count = {
            let mut map = self
                .per_tab
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let e = map.entry(tab).or_insert(0);
            *e += 1;
            *e
        };
        let log_it = {
            let mut left = self
                .log_sample_left
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *left > 0 {
                *left -= 1;
                true
            } else {
                false
            }
        };
        (total, tab_count, log_it)
    }

    pub fn tab_blocked(&self, tab: u64) -> u64 {
        self.per_tab
            .lock()
            .map_or(0, |m| m.get(&tab).copied().unwrap_or(0))
    }

    /// Record a committed/adopted page URL. Pending syncs to
    /// it and stops being live: the navigation it named has
    /// landed (or an SPA route superseded it), so no stale
    /// target may keep speaking for the page.
    pub fn set_page_url(&self, tab: u64, committed: &str) {
        if let Ok(mut map) = self.page_urls.lock() {
            let e = map
                .entry(tab)
                .or_insert_with(|| (String::new(), String::new(), false));
            e.0 = committed.to_string();
            e.1 = committed.to_string();
            e.2 = false;
        }
    }

    pub fn set_pending_main(&self, tab: u64, url: &str) {
        if let Ok(mut map) = self.page_urls.lock() {
            let e = map
                .entry(tab)
                .or_insert_with(|| (String::new(), String::new(), false));
            e.1 = url.to_string();
            e.2 = true;
        }
    }

    /// The pending target's navigation ended without a commit
    /// (failed/refused, or swallowed as a download): it stops
    /// being live, so it no longer speaks for the page. The
    /// URL itself stays for the main-frame determination,
    /// which must never lose the last target mid-flight.
    pub fn settle_pending_main(&self, tab: u64) {
        if let Ok(mut map) = self.page_urls.lock() {
            if let Some(e) = map.get_mut(&tab) {
                e.2 = false;
            }
        }
    }

    /// (committed page URL, pending main-frame target) for a tab.
    pub fn page_state(&self, tab: u64) -> (String, String) {
        self.page_urls.lock().map_or_else(
            |_| (String::new(), String::new()),
            |m| {
                m.get(&tab)
                    .map(|(c, p, _)| (c.clone(), p.clone()))
                    .unwrap_or_default()
            },
        )
    }

    /// Is this tab's page watch-shaped right now (committed,
    /// or a live pending target)? Lite's provisional
    /// exemption fact; see
    /// `core::lite::effective_page_watch_shaped`.
    pub fn page_watch_shaped(&self, tab: u64) -> bool {
        self.page_urls.lock().is_ok_and(|m| {
            m.get(&tab).is_some_and(|(committed, pending, live)| {
                crate::core::lite::effective_page_watch_shaped(committed, pending, *live)
            })
        })
    }

    pub fn forget_tab(&self, tab: u64) {
        if let Ok(mut map) = self.page_urls.lock() {
            map.remove(&tab);
        }
        if let Ok(mut map) = self.per_tab.lock() {
            map.remove(&tab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(list: &str) -> ShieldEngine {
        ShieldEngine::compile(&[list])
    }

    #[test]
    fn exclude_only_scriptlet_does_not_apply_on_excluded_host() {
        // `~host##+js(...)` is "everywhere except host":
        // filing it as an unconditional generic entry ran
        // the scriptlet on the excluded host too.
        let e = engine("~example.com##+js(set, x, true)");
        let (script, _, _) = e.build_scriptlet_script(usize::MAX);
        assert!(
            script.contains("\"example.com\""),
            "exclusion must ship in the payload: {script}"
        );
        // The runtime must consult the exclusion channel.
        assert!(script.contains("D.x"), "runtime reads exclusions");
    }

    #[test]
    fn negated_party_aliases_invert_and_flag_misforms_skip() {
        let page = "https://news.example/";
        // ~3p = first-party only; ~1p = third-party only.
        let e = engine("||ads.example^$~3p");
        assert!(
            e.decide(
                "https://ads.example/a.js",
                "https://ads.example/",
                ResourceType::Script
            )
            .is_block(),
            "~3p blocks first-party"
        );
        assert!(
            !e.decide("https://ads.example/a.js", page, ResourceType::Script)
                .is_block(),
            "~3p must not block third-party"
        );
        let e = engine("||ads.example^$~1p");
        assert!(e
            .decide("https://ads.example/a.js", page, ResourceType::Script)
            .is_block());
        assert!(!e
            .decide(
                "https://ads.example/a.js",
                "https://ads.example/",
                ResourceType::Script
            )
            .is_block());
        // Negated/value-bearing flag forms are not uBO
        // syntax: skip-and-count, never misapply.
        for list in [
            "||ads.example^$~badfilter",
            "@@||ads.example^$~generichide",
            "@@||ads.example^$~elemhide",
            "||ads.example^$important=foo",
            "||ads.example^$script=foo",
            "||ads.example^$third-party=x",
        ] {
            let e = engine(list);
            assert_eq!(
                e.report().skipped_unsupported_option,
                1,
                "{list} must skip as unsupported"
            );
            assert_eq!(e.report().network_rules, 0, "{list}");
            assert_eq!(e.report().page_flag_rules, 0, "{list}");
        }
    }

    #[test]
    fn method_negated_value_form_is_honored() {
        // Real uBO syntax is `$method=~get`, not `$~method=get`.
        let e = engine("||ads.example^$method=~get");
        let page = "https://news.example/";
        assert_eq!(e.report().skipped_unsupported_option, 0);
        assert!(e
            .decide_with_method(
                "https://ads.example/a",
                page,
                ResourceType::Other,
                Some("POST")
            )
            .is_block());
        assert!(!e
            .decide_with_method(
                "https://ads.example/a",
                page,
                ResourceType::Other,
                Some("GET")
            )
            .is_block());
    }

    #[test]
    fn regex_rule_with_options_is_skipped_as_regex() {
        for list in ["/ads[0-9]+/$script", "@@/ads[0-9]+/$image"] {
            let e = engine(list);
            assert_eq!(e.report().skipped_regex, 1, "{list}");
            assert_eq!(e.report().network_rules, 0, "{list}");
            assert_eq!(e.report().network_exceptions, 0, "{list}");
        }
    }

    #[test]
    fn empty_domain_option_and_encoded_removeparam_name() {
        // `$domain=` with no value must not widen to
        // everywhere.
        for list in [
            "||ads.example^$domain=",
            "||ads.example^$to=",
            "||ads.example^$domain=~",
        ] {
            let e = engine(list);
            assert_eq!(e.report().skipped_unsupported_option, 1, "{list}");
        }
        // Percent-encoded parameter names are the same
        // parameter.
        let e = engine("||tracker.example^$removeparam=utm_source");
        assert_eq!(
            e.rewritten_url(
                "https://tracker.example/p?utm%5Fsource=x&id=7",
                "https://news.example/",
                ResourceType::Document,
                Some("GET"),
            ),
            Some("https://tracker.example/p?id=7".to_string())
        );
    }

    #[test]
    fn procedural_pseudo_case_and_invalid_selector_isolation() {
        // Uppercase extended pseudos are the same uBO
        // procedural filters; shipping one as plain CSS
        // invalidates the joined selector list.
        let e = engine("example.com##.ad:HAS-TEXT(sponsored)\nexample.com##.ad:if(.x)");
        assert_eq!(e.report().skipped_procedural, 2);
        assert_eq!(e.report().cosmetic_lines, 0);
        // The runtime inserts rules in chunks with a
        // per-selector fallback, so one invalid selector
        // cannot kill the whole cosmetic set.
        let e = engine("##.generic-ad");
        let (script, _, _) = e.build_cosmetic_script(usize::MAX);
        assert!(script.contains("insertRule"), "{script}");
    }

    #[test]
    fn trailing_wildcard_before_end_anchor_matches_rest() {
        let page = "https://news.example/";
        let e = engine("abc*|");
        assert!(e
            .decide("https://cdn.example/abcXYZ", page, ResourceType::Other)
            .is_block());
        assert!(e
            .decide("https://cdn.example/abc", page, ResourceType::Other)
            .is_block());
        assert!(!e
            .decide("https://cdn.example/abdXYZ", page, ResourceType::Other)
            .is_block());
    }

    #[test]
    fn page_state_pending_liveness_follows_the_navigation() {
        // Lite's provisional watch fact rides this state:
        // a live pending watch target exempts before commit,
        // commit/SPA adoption syncs pending to the page the
        // tab is on, and a settled (failed/download) target
        // stops speaking for the page.
        let rt = ShieldRuntime::new(true);
        let home = "https://www.youtube.com/";
        let watch = "https://www.youtube.com/watch?v=AAA";
        rt.set_page_url(1, home);
        assert!(!rt.page_watch_shaped(1));
        // NavigationStarting to a watch page: live pending.
        rt.set_pending_main(1, watch);
        assert!(rt.page_watch_shaped(1), "in-flight watch target");
        assert_eq!(rt.page_state(1), (home.to_string(), watch.to_string()));
        // Commit adoption syncs both halves.
        rt.set_page_url(1, watch);
        assert!(rt.page_watch_shaped(1));
        assert_eq!(rt.page_state(1), (watch.to_string(), watch.to_string()));
        // SPA route back home: adoption syncs, exemption ends
        // with the dying page — no stale pending watch.
        rt.set_page_url(1, home);
        assert!(!rt.page_watch_shaped(1), "SPA home adoption");
        // A watch navigation that fails settles: the home
        // page that stayed is not exempt.
        rt.set_pending_main(1, watch);
        assert!(rt.page_watch_shaped(1));
        rt.settle_pending_main(1);
        assert!(!rt.page_watch_shaped(1), "settled failed navigation");
        // The settled target URL remains for the main-frame
        // determination.
        assert_eq!(rt.page_state(1).1, watch);
        // Unknown tab: no exemption.
        assert!(!rt.page_watch_shaped(99));
    }

    #[test]
    fn removeparam_strips_when_query_present_and_skips_without() {
        let e = engine("||tracker.example^$removeparam=utm_source");
        let page = "https://news.example/";
        assert_eq!(
            e.rewritten_url(
                "https://tracker.example/p?utm_source=x&id=7",
                page,
                ResourceType::Document,
                Some("GET"),
            ),
            Some("https://tracker.example/p?id=7".to_string()),
            "query present: the strip still happens"
        );
        assert_eq!(
            e.rewritten_url(
                "https://tracker.example/p",
                page,
                ResourceType::Document,
                Some("GET"),
            ),
            None,
            "no query: nothing to strip"
        );
        assert_eq!(
            e.rewritten_url(
                "https://tracker.example/p#frag?utm_source=x",
                page,
                ResourceType::Document,
                Some("GET"),
            ),
            None,
            "a ? inside the fragment is not a query"
        );
    }

    #[test]
    fn pattern_matching_reads_only_the_capped_prefix() {
        let page = "https://news.example/";
        // Anchored rule matching within the cap blocks even
        // when the URL runs far past it.
        let e = engine("||ads.example.com/banner-ad.js");
        let long_tail = format!(
            "https://ads.example.com/banner-ad.js?x={}",
            "a".repeat(GENERIC_SCAN_CAP * 2)
        );
        assert!(e.decide(&long_tail, page, ResourceType::Script).is_block());
        // The same anchored match lying wholly past the cap
        // does not fire (fail-open), and neither does a
        // generic needle past the cap.
        let past_cap = format!(
            "https://ads.example.com/{}/banner-ad.js",
            "a".repeat(GENERIC_SCAN_CAP)
        );
        assert!(!e.decide(&past_cap, page, ResourceType::Script).is_block());
        let e = engine("/banner-ad.");
        assert!(!e
            .decide(
                &past_cap.replace("ads.example.com", "cdn.example"),
                page,
                ResourceType::Script
            )
            .is_block());
        // Always-candidate rule (literal too short for the
        // needle index): same cap.
        let e = engine("*ad*");
        assert!(e
            .decide("https://cdn.example/ad", page, ResourceType::Script)
            .is_block());
        let past = format!("https://cdn.example/{}/ad", "x".repeat(GENERIC_SCAN_CAP));
        assert!(!e.decide(&past, page, ResourceType::Script).is_block());
    }

    #[test]
    fn cap_boundary_is_not_a_fake_string_end() {
        // The capped prefix ends exactly after `/track`; the
        // real URL continues with a non-separator. Neither an
        // end-anchored pattern nor a trailing separator may
        // treat the cap boundary as the string's end.
        let page = "https://news.example/";
        let head = "https://cdn.example/";
        let pad = GENERIC_SCAN_CAP - head.len() - "/track".len();
        let url = format!("{head}{}/trackmore", "a".repeat(pad));
        assert_eq!(url.len(), GENERIC_SCAN_CAP + 4);
        for rule in ["/track|", "/track^"] {
            let e = engine(rule);
            assert!(
                !e.decide(&url, page, ResourceType::Script).is_block(),
                "{rule} must not match at the cap boundary"
            );
            // The same rule on a URL that really ends there
            // still matches.
            assert!(e
                .decide("https://cdn.example/track", page, ResourceType::Script)
                .is_block());
        }
    }

    #[test]
    fn include_expansion_caps_fail_the_expansion_whole() {
        let resolve = |name: &str| -> Option<String> { Some(format!("||{name}.example^\n")) };
        let parent = "||main.example^\n!#include a.txt\n!#include b.txt\n";
        // Under both caps: expands.
        let out =
            expand_includes_capped(parent, &resolve, 4096, 8).expect("under the caps expands");
        assert_eq!(out.resolved, 2);
        // Byte cap below the expanded size: fails whole.
        assert!(expand_includes_capped(parent, &resolve, 32, 8).is_none());
        // Include-count cap below the directive count: fails
        // whole, before resolving past the cap.
        assert!(expand_includes_capped(parent, &resolve, 4096, 1).is_none());
        // The default-capped entry point still expands.
        assert!(expand_includes(parent, &resolve).is_some());
        // Branching growth is bounded by the byte cap even
        // when every sublist is small: many repeats of one
        // sibling cannot expand past it.
        let many = "!#include a.txt\n".repeat(100);
        assert!(expand_includes_capped(&many, &resolve, 512, MAX_INCLUDE_COUNT).is_none());
    }

    #[test]
    fn site_exemptions_toggle_persist_and_stay_independent() {
        let shield = ShieldRuntime::new(true);
        let lite = crate::core::lite::LiteRuntime::new(true);
        let origin = "https://news.example";
        assert!(!shield.site_exempt(origin));
        assert!(shield.toggle_site_exemption(origin), "now exempt/off");
        assert!(shield.site_exempt(origin));
        assert!(!lite.site_exempt(origin), "layers exempt independently");
        assert!(!shield.toggle_site_exemption(origin), "back on");
        assert!(!shield.site_exempt(origin));
        // Persistence round-trip: sorted, normalized,
        // empties and duplicates dropped.
        shield.set_exempt_origins(vec![
            "https://b.example".to_string(),
            " HTTPS://A.EXAMPLE ".to_string(),
            "https://b.example".to_string(),
            String::new(),
        ]);
        assert_eq!(
            shield.exempt_origins(),
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
        assert!(shield.site_exempt("https://a.example"));
        // Lite's twin behaves the same on its own set.
        assert!(lite.toggle_site_exemption(origin));
        assert_eq!(lite.exempt_origins(), vec![origin.to_string()]);
        lite.set_exempt_origins(Vec::new());
        assert!(!lite.site_exempt(origin));
        // An empty origin never exempts.
        assert!(!shield.toggle_site_exemption(""));
        assert!(!shield.site_exempt(""));
    }

    #[test]
    fn local_and_non_public_classifiers_ignore_case_and_trailing_dots() {
        // The download transport passes the RAW redirect
        // host, so case/trailing-dot spellings must
        // classify exactly like the canonical ones — the
        // LAN guard compares lowercase literals.
        for host in [
            "LOCALHOST",
            "LoCaLhOsT",
            "localhost.",
            "LOCALHOST.",
            "dev.LOCALHOST",
            "dev.localhost.",
        ] {
            assert!(is_local_host(host), "{host} must be local");
            assert!(is_non_public_host(host), "{host} must be non-public");
        }
        for host in ["x.LOCAL", "Printer.Local", "printer.local."] {
            assert!(is_non_public_host(host), "{host} must be non-public");
            assert!(!is_local_host(host), "{host} is LAN, not loopback");
        }
        // The guard itself, with raw spellings on the
        // crossing side and on the origin side.
        assert!(redirect_crosses_to_non_public("example.com", "LOCALHOST"));
        assert!(redirect_crosses_to_non_public("example.com", "x.LOCAL"));
        assert!(redirect_crosses_to_non_public("EXAMPLE.COM", "localhost."));
        assert!(!redirect_crosses_to_non_public("LOCALHOST", "example.com"));
        assert!(!redirect_crosses_to_non_public(
            "printer.LOCAL",
            "192.168.1.11"
        ));
        // Look-alikes stay public in any case.
        for host in [
            "EXAMPLE.COM",
            "localhost.evil.com",
            "LOCALHOST.EVIL.COM",
            "evil-local.com",
        ] {
            assert!(!is_local_host(host), "{host} must NOT be local");
            assert!(!is_non_public_host(host), "{host} must be public");
        }
        // A single label is not loopback, but it is
        // non-public: it can only resolve on the LAN.
        assert!(!is_local_host("notlocalhost"));
        assert!(is_non_public_host("notlocalhost"));
    }

    #[test]
    fn urls_equivalent_folds_only_scheme_and_host_case() {
        // Host/scheme case folds; path/query case does not
        // (the iframe masquerade).
        assert!(urls_equivalent(
            "HTTPS://EXAMPLE.COM/watch?v=AbC",
            "https://example.com/watch?v=AbC"
        ));
        assert!(!urls_equivalent(
            "https://example.com/Watch",
            "https://example.com/watch"
        ));
        assert!(!urls_equivalent(
            "https://example.com/watch?v=ABC",
            "https://example.com/watch?v=abc"
        ));
        // Fragment and root slash are not distinguishing;
        // a non-root trailing slash is.
        assert!(urls_equivalent(
            "https://example.com",
            "https://example.com/#top"
        ));
        assert!(urls_equivalent(
            "https://example.com/?q=1",
            "https://example.com?q=1"
        ));
        assert!(!urls_equivalent(
            "https://example.com/watch/",
            "https://example.com/watch"
        ));
        // Default port and trailing-dot host fold; a
        // non-default port and userinfo case do not.
        assert!(urls_equivalent(
            "https://EXAMPLE.com.:443/a",
            "https://example.com/a"
        ));
        assert!(!urls_equivalent(
            "https://example.com:8443/a",
            "https://example.com/a"
        ));
        assert!(!urls_equivalent(
            "https://User@example.com/a",
            "https://user@example.com/a"
        ));
    }

    #[test]
    fn uppercase_filter_options_parse_case_insensitively() {
        let page = "https://news.example/";
        let e = engine("||ads.example.com^$SCRIPT");
        assert!(
            e.decide("https://ads.example.com/x.js", page, ResourceType::Script)
                .is_block(),
            "$SCRIPT is $script"
        );
        assert!(
            !e.decide("https://ads.example.com/x.png", page, ResourceType::Image)
                .is_block(),
            "the type scope still applies"
        );
        let e = engine("||ads.example.com^$Third-Party,IMAGE");
        assert!(e
            .decide("https://ads.example.com/x.png", page, ResourceType::Image)
            .is_block());
        // An uppercase unsupported option still skips the
        // rule instead of compiling as pattern text.
        let e = engine("||ads.example.com^$CSP=script-src 'none'");
        assert_eq!(e.report().skipped_unsupported_option, 1);
        assert!(!e
            .decide("https://ads.example.com/x.js", page, ResourceType::Script)
            .is_block());
    }

    #[test]
    fn untyped_exception_and_all_reach_the_document_law() {
        let page = "https://news.example/";
        let doc = "https://blocked.example/landing";
        // Anchored $document block, plain untyped
        // exception: the exception excepts the document.
        let e = engine("||blocked.example^$document\n@@||blocked.example^");
        assert!(
            !e.decide(doc, page, ResourceType::Document).is_block(),
            "untyped anchored exception excepts a document block"
        );
        // A typed exception without the document bit does
        // not.
        let e = engine("||blocked.example^$document\n@@||blocked.example^$script");
        assert!(e.decide(doc, page, ResourceType::Document).is_block());
        // An UNANCHORED untyped exception does not except
        // a document block (anchored only).
        let e = engine("||blocked.example^$document\n@@/landing");
        assert!(e.decide(doc, page, ResourceType::Document).is_block());
        // $all carries the document bit: anchored $all
        // blocks the main frame; unanchored $all does not.
        let e = engine("||blocked.example^$all");
        assert!(e.decide(doc, page, ResourceType::Document).is_block());
        assert!(e
            .decide("https://blocked.example/x.js", page, ResourceType::Script)
            .is_block());
        let e = engine("/landing$all");
        assert!(!e.decide(doc, page, ResourceType::Document).is_block());
        // Law 1 unchanged for the plain untyped block.
        let e = engine("||blocked.example^");
        assert!(!e.decide(doc, page, ResourceType::Document).is_block());
    }

    #[test]
    fn if_condition_recursion_is_capped() {
        // 100k negations / parens: false, no stack overflow.
        let bangs = "!".repeat(100_000);
        assert!(!eval_if_condition(&format!("{bangs}env_chromium")));
        let parens = format!("{}env_chromium{}", "(".repeat(100_000), ")".repeat(100_000));
        assert!(!eval_if_condition(&parens));
        // Ordinary nesting still evaluates.
        assert!(eval_if_condition("!!env_chromium"));
        assert!(eval_if_condition("((env_chromium))"));
        assert!(!eval_if_condition("!env_chromium"));
        // And through the compiler: the deep branch drops.
        let list = format!("!#if {bangs}env_chromium\n||ads.example.com^\n!#endif");
        let e = engine(&list);
        assert_eq!(e.report().network_rules, 0);
        assert_eq!(e.report().skipped_conditional, 1);
    }

    #[test]
    fn cosmetic_walk_collects_parents_and_flag_excludes_ship() {
        let e = engine(
            "example.com##.parent-ad\nsub.example.com##.child-ad\n##.generic-ad\n\
             example.com,~sub.example.com#$#generichide\n~only.example#$#elemhide",
        );
        let (script, _, _) = e.build_cosmetic_script(150_000);
        // Both parent and child selectors ship in the map;
        // the runtime walk concatenates every level
        // instead of returning the first hit.
        assert!(script.contains(".parent-ad"), "{script}");
        assert!(script.contains(".child-ad"), "{script}");
        assert!(
            script.contains("out = out.concat(obj[cur])"),
            "walk collects all parent entries: {script}"
        );
        assert!(
            !script.contains("return obj[cur]"),
            "walk must not stop at the most specific entry"
        );
        // Generichide scope ships include AND exclude as
        // one pair; elemhide exclude-only scope ships as
        // empty-include (everywhere but the exclude).
        assert!(
            script.contains(r#""gh":[[["example.com"],["sub.example.com"]]]"#),
            "generichide exclude scope carried: {script}"
        );
        assert!(
            script.contains(r#""eh":[[[],["only.example"]]]"#),
            "elemhide exclude-only scope carried: {script}"
        );
        assert!(script.contains("flagOn(D.gh, D.ghAll)"));
        assert!(script.contains("flagOn(D.eh, D.ehAll)"));
        assert!(script.contains("excluded = true"));
    }

    #[test]
    fn ac_scan_matches_naive_needle_search() {
        // Overlapping needles, suffix needles, needles
        // sharing prefixes: the frozen transition shape
        // (sorted vectors + dense root) must report the
        // same occurrence multiset a naive search does.
        let needles: Vec<String> = [
            "ad", "ads", "banner", "ban", "x.js", ".js", "tracker", "track", "a",
        ]
        .iter()
        .map(|n| n.to_string())
        .collect();
        let ac = AhoCorasick::build(&needles);
        for text in [
            "https://ads.example.com/banner.js",
            "nothing here",
            "adadads trackerx.js",
            "aaaa",
            "",
        ] {
            let mut got: Vec<u32> = Vec::new();
            ac.scan(text.as_bytes(), |id| got.push(id));
            got.sort_unstable();
            let mut want: Vec<u32> = Vec::new();
            for (id, needle) in needles.iter().enumerate() {
                let mut from = 0usize;
                while let Some(at) = text[from..].find(needle.as_str()) {
                    want.push(id as u32);
                    from += at + 1;
                }
            }
            want.sort_unstable();
            assert_eq!(got, want, "text={text}");
        }
    }

    #[test]
    fn cached_full_scripts_match_fresh_builds() {
        // The install sequence (derive budget from the
        // full script, then build under it) must produce
        // byte-identical scripts to a fresh unbounded
        // build, for both layers; and a small budget
        // after the cache is warm must still trim hosts
        // exactly as a cold small-budget build does.
        let mut list = String::new();
        for i in 0..60 {
            list.push_str(&format!("host{i}.example.com##.ad-{i}\n"));
            list.push_str(&format!(
                "host{i}.example.com##+js(set, adblock{i}, true)\n"
            ));
        }
        list.push_str("##.generic-ad\n##+js(set, generic, true)\n");
        let e = engine(&list);
        let (cold_small, cold_hosts, _) = e.build_cosmetic_script(1);
        assert_eq!(cold_hosts, 1, "tiny budget admits the first host only");
        let cosmetic_budget = e.derived_cosmetic_budget();
        let scriptlet_budget = e.derived_scriptlet_budget();
        let (via_cache, hosts, generic) = e.build_cosmetic_script(cosmetic_budget);
        let (full, full_hosts, full_generic) = e.build_cosmetic_script(usize::MAX);
        assert_eq!(via_cache, full);
        assert_eq!((hosts, generic), (full_hosts, full_generic));
        let (s_via_cache, s_hosts, s_entries) = e.build_scriptlet_script(scriptlet_budget);
        let (s_full, s_full_hosts, s_full_entries) = e.build_scriptlet_script(usize::MAX);
        assert_eq!(s_via_cache, s_full);
        assert_eq!((s_hosts, s_entries), (s_full_hosts, s_full_entries));
        // Warm cache, tiny budget: still trimmed, and
        // identical to the cold tiny-budget build.
        let (warm_small, warm_hosts, _) = e.build_cosmetic_script(1);
        assert_eq!(warm_hosts, 1);
        assert_eq!(warm_small, cold_small);
    }
}
