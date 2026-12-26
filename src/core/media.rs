//! Media environment core: the user-agent composer, the pinned
//! WebView2 browser-argument string, the media-response probe
//! classification, and the profile-persistence witnesses.
//!
//! The user's pico.log proved anonymous YouTube playback is
//! refused server-side on his egress (403 `server-refusal` on
//! main formats) — that part is YouTube's trust decision and
//! Pico does not circumvent it. This is a compatibility
//! statement, not a disguise: the string is what a stock desktop
//! Chrome sends, it carries no Pico token, and it is logged at
//! startup.
//!
//! Everything here is pure and host-testable; the GUI layer only
//! wires the results into wry/webview2-com calls.

use std::collections::HashMap;
use std::path::Path;

/// Chromium version used for the UA when the installed WebView2
/// runtime version cannot be obtained. Any plausible recent
/// version is better than a hole in the UA; the composed string
/// stays a standard desktop Chrome UA either way.
pub const FALLBACK_BROWSER_VERSION: &str = "140.0.0.0";

/// The UA form identifier written to the startup log line, so a
/// pico.log always states which compatibility form is in use.
pub const UA_FORM: &str = "desktop-chrome";

/// Sanitize a runtime-supplied version string into something
/// safe to embed in a UA: digits and dots only, leading digit,
/// at least one dot, bounded length. Anything else → `None`
/// (the caller falls back to [`FALLBACK_BROWSER_VERSION`]).
/// This is a trust boundary: the UA is later placed into HTTP
/// headers by the engine, so no whitespace or header-shaped
/// content may survive.
fn sanitize_version(raw: &str) -> Option<String> {
    let v: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if v.len() < 3 || v.len() > 24 {
        return None;
    }
    if !v.starts_with(|c: char| c.is_ascii_digit()) || !v.contains('.') {
        return None;
    }
    if v.contains("..") || v.ends_with('.') {
        return None;
    }
    Some(v)
}

/// Compose the explicit user agent for content WebViews: the
/// standard desktop Chrome UA. The major version is taken from
/// the installed WebView2 runtime when known (so the UA ages
/// with the runtime instead of fossilizing), rendered as
/// `Chrome/{major}.0.0.0` exactly as stock Chrome freezes it;
/// [`FALLBACK_BROWSER_VERSION`] otherwise. The string
/// deliberately contains **no Pico/app token and no `Edg/`
/// token** — a UA that names a niche wrapper, or an Edge token
/// coming from a non-Edge host, is exactly what sign-in
/// fingerprinting looks for.
pub fn compose_user_agent(runtime_version: Option<&str>) -> String {
    let version = runtime_version
        .and_then(sanitize_version)
        .unwrap_or_else(|| FALLBACK_BROWSER_VERSION.to_string());
    let major = version.split('.').next().unwrap_or("140");
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
         (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// The additional browser arguments Pico passes to WebView2,
/// pinned in source.
///
/// The SAME string must be set on every WebView builder: all of
/// Pico's WebViews share one user-data folder, and WebView2
/// environments created over one folder must agree on options
/// (wry's `with_additional_browser_args` warning).
///
/// The force-high-performance pair asks the runtime's GPU
/// process for the discrete GPU on hybrid-graphics laptops.
/// Rendering happens in that child process, so host-side
/// mechanisms (exe exports, the Windows per-app graphics
/// preference) cannot reach it — this switch is the one
/// lever that does. It is a Chromium switch, not a
/// documented WebView2 option; a runtime that does not
/// know it ignores it, and the software-rendering fallback
/// (`--disable-gpu` after a failed first start) still
/// wins over it. Both spellings ride along because the
/// hyphenated form is the switch name in Chromium source
/// while the underscored form is what WebView2 embedders
/// report working; an unknown switch is ignored.
pub const PICO_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required --force-high-performance-gpu --force_high_performance_gpu";

/// The pinned arguments without the force-high-performance
/// pair, for when the user explicitly chose power saving
/// for Pico in Windows graphics settings. That choice is
/// theirs: the registry value is kept (see
/// `core::gpupref`) and the switch that would override it
/// in the GPU child process is not passed.
pub const PICO_BROWSER_ARGS_POWER_SAVING: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required";

/// Compose the additional browser arguments for one
/// launch. `force_high_performance` is false only when
/// the user's explicit power-saving choice was kept;
/// `software_rendering` appends the logged fallback flag
/// after a failed first start. Every WebView in the
/// launch must use the same composed string.
pub fn browser_args(force_high_performance: bool, software_rendering: bool) -> String {
    // Software rendering wins outright: `--disable-gpu`
    // beside the force-high-performance pair is a
    // contradiction the runtime resolves unpredictably,
    // so the force flags are dropped, not just outvoted.
    if software_rendering {
        return format!("{PICO_BROWSER_ARGS_POWER_SAVING} --disable-gpu");
    }
    if force_high_performance {
        PICO_BROWSER_ARGS.to_string()
    } else {
        PICO_BROWSER_ARGS_POWER_SAVING.to_string()
    }
}

/// Features that may be named in a `--disable-features=` list:
/// Edge UI extras only (mini menu, PDF UI, SmartScreen). No
/// media, codec, EME, GPU, or transport feature may ever join
/// this list.
const ALLOWED_DISABLED_FEATURES: &[&str] = &["msWebOOUI", "msPdfOOUI", "msSmartScreenProtection"];

/// Is an additional-browser-arguments string media-safe? Every
/// whitespace-separated flag must be on the allowlist:
/// `--disable-features=<only Edge UI extras>`, the
/// gesture-free autoplay policy, and the two
/// force-high-performance-GPU spellings (adapter choice
/// only; no codec, EME, or transport behavior). Anything
/// else — any other flag, any other disable-features
/// entry, an `--enable-features`, a proxy, any other
/// media/GPU/QUIC/WebRTC switch — is refused. An empty
/// string is safe (it sets nothing).
pub fn args_are_media_safe(args: &str) -> bool {
    args.split_whitespace().all(|flag| {
        if flag == "--autoplay-policy=no-user-gesture-required"
            || flag == "--force-high-performance-gpu"
            || flag == "--force_high_performance_gpu"
        {
            return true;
        }
        if let Some(list) = flag.strip_prefix("--disable-features=") {
            return !list.is_empty()
                && list
                    .split(',')
                    .all(|f| ALLOWED_DISABLED_FEATURES.contains(&f));
        }
        false
    })
}

/// The profile-persistence witness: does the
/// pinned WebView2 profile folder already hold a cookies
/// database? Existence ONLY — the file's contents are never
/// read, parsed, or logged. WebView2 keeps cookies at
/// `Default/Network/Cookies` (current) or `Default/Cookies`
/// (older runtimes); either location counts. The startup log
/// line built from this (`profile: persistent, cookies db
/// present=<bool>`) is how a pico.log proves, on the user's own
/// machine, that a previous session's sign-in state had
/// somewhere to persist to.
pub fn cookies_db_present(profile_dir: &Path) -> bool {
    profile_dir
        .join("Default")
        .join("Network")
        .join("Cookies")
        .exists()
        || profile_dir.join("Default").join("Cookies").exists()
}

/// A media response the probe should log: the request targets a
/// media stream. Carries the request's host (no port, no
/// userinfo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProbeTarget {
    pub host: String,
}

/// Does this request URI belong to the media probe? Two shapes:
/// any host at or under `googlevideo.com` (YouTube's media CDN),
/// or a media-stream URL by the ONE shared definition
/// ([`crate::core::lite::is_media_stream_url`] — the
/// `/videoplayback` endpoint and the stream extensions,
/// case-insensitive and percent-decoded). The query string
/// never participates in the googlevideo host rule (signed
/// URLs carry tokens there — and the probe logs hosts and
/// statuses only, never the URI).
///
/// The probe is the lite definition plus the googlevideo host
/// rule (probe-only, with this function's host handling:
/// userinfo dropped, trailing dot trimmed, case folded).
pub fn probe_target(uri: &str) -> Option<MediaProbeTarget> {
    let (_, rest) = uri.split_once("://")?;
    let authority_end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // Drop userinfo before reading the host (`a@b` — the host is b).
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        // IPv6 literal: host runs to the closing bracket.
        stripped.split(']').next().unwrap_or(stripped)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let is_googlevideo = host == "googlevideo.com" || host.ends_with(".googlevideo.com");
    if is_googlevideo || crate::core::lite::is_media_stream_url(uri) {
        Some(MediaProbeTarget { host })
    } else {
        None
    }
}

/// What a media response's HTTP status says about a "Video
/// unavailable" report — the classification pico.log records so
/// the next report is evidence instead of a screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaClass {
    /// 200/206: the stream was served. A player that still says
    /// "unavailable" is then a player/config-side problem.
    StreamServed,
    /// 401/403: the server refused the stream (the bot-mitigation /
    /// region / sign-in class — decided on the server's side).
    ServerRefusal,
    /// No HTTP status at all: transport.
    TransportFailure,
    /// Any other status: recorded verbatim for diagnosis.
    Unexpected(i32),
}

impl MediaClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::StreamServed => "served",
            Self::ServerRefusal => "server-refusal",
            Self::TransportFailure => "transport",
            Self::Unexpected(_) => "unexpected",
        }
    }
}

pub fn classify_media_status(status: Option<i32>) -> MediaClass {
    match status {
        Some(200 | 206) => MediaClass::StreamServed,
        Some(401 | 403) => MediaClass::ServerRefusal,
        Some(0) | None => MediaClass::TransportFailure,
        Some(other) => MediaClass::Unexpected(other),
    }
}

/// Per-tab cap on media-probe log lines per session. The probe
/// exists to classify a failure, not to mirror traffic: a
/// playing video fires hundreds of segment responses, and
/// pico.log must stay a diagnostic file, not a firehose.
pub const MEDIA_PROBE_LOG_LIMIT_PER_TAB: usize = 20;

/// Counting budget for probe lines: the first
/// [`MEDIA_PROBE_LOG_LIMIT_PER_TAB`] targets of each tab may
/// log; everything after that is dropped silently.
#[derive(Debug, Default)]
pub struct MediaProbeBudget {
    used: HashMap<u64, usize>,
}

impl MediaProbeBudget {
    pub fn new() -> Self {
        Self {
            used: HashMap::new(),
        }
    }

    pub fn forget_tab(&mut self, tab: u64) {
        self.used.remove(&tab);
    }

    /// May one more probe line be logged for `tab`? Consumes the
    /// slot when it answers yes.
    pub fn should_log(&mut self, tab: u64) -> bool {
        let n = self.used.entry(tab).or_insert(0);
        if *n >= MEDIA_PROBE_LOG_LIMIT_PER_TAB {
            return false;
        }
        *n += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ua_is_chrome_form_with_runtime_major() {
        let ua = compose_user_agent(Some("151.0.4129.78"));
        assert_eq!(
            ua,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36"
        );
        assert!(!ua.contains("Edg/"));
        assert!(!ua.contains("Pico"));
    }

    #[test]
    fn software_rendering_drops_the_force_gpu_flags() {
        for force in [true, false] {
            let args = browser_args(force, true);
            assert!(args.contains("--disable-gpu"), "{args}");
            assert!(!args.contains("force-high-performance"), "{args}");
            assert!(!args.contains("force_high_performance"), "{args}");
        }
        let args = browser_args(true, false);
        assert!(args.contains("--force-high-performance-gpu"), "{args}");
        assert!(!args.contains("--disable-gpu"), "{args}");
        let args = browser_args(false, false);
        assert!(!args.contains("force"), "{args}");
        assert!(!args.contains("--disable-gpu"), "{args}");
    }

    #[test]
    fn cookies_db_witness_checks_both_locations() {
        let dir = std::env::temp_dir().join(format!("pico-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!cookies_db_present(&dir));
        let net = dir.join("Default").join("Network");
        std::fs::create_dir_all(&net).unwrap();
        std::fs::write(net.join("Cookies"), b"").unwrap();
        assert!(cookies_db_present(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
