//! The support report behind the help panel's
//! "Copy diagnostics" button: the facts a support answer
//! actually needs (version, theme, Shield/Lite state (including
//! whether Shield's lists are actually protecting),
//! store sizes as COUNTS, recent log lines) and nothing
//! else. No profile path, no page titles, no bookmark or
//! history contents — the log tail is the only free text,
//! and log lines are already redacted at write time
//! (query/fragment/credentials never reach the file);
//! the tail pass here re-strips control and invisible
//! format characters as a second wall, because the
//! report is meant to be pasted into a chat.
//!
//! The chrome names no payload: the app assembles every
//! field from its own state, exactly like the answer-copy
//! verb recomputes its text. Nothing is sent anywhere —
//! the report lands on the user's clipboard and they
//! choose where it goes.

/// Most log lines a report carries. Enough to cover the
/// current session's story (startup, list state, the
/// failure) without turning a chat paste into a wall.
pub const MAX_LOG_LINES: usize = 80;
/// Byte cap for the log tail, whichever limit hits first.
/// A paste this size stays readable in a support chat.
pub const MAX_LOG_BYTES: usize = 12_000;

/// The assembled facts. Counts only for the stores: their
/// contents are the user's, never the report's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostics {
    pub version: String,
    /// Installed WebView2 runtime version, when the OS
    /// query answered. Rendering failures split first on
    /// this version and the architecture, and the startup
    /// log line naming it falls out of the tail on any
    /// busy session, so the report carries both directly.
    pub webview_runtime: Option<String>,
    /// Process architecture (`std::env::consts::ARCH`).
    pub arch: String,
    /// Window size in physical pixels, as the OS reports
    /// it. Layout faults split first on window size and
    /// display scaling (a clipped or blurry UI at 125%
    /// can be perfect at 100%), and a screenshot alone
    /// does not carry either number.
    pub window_width: u32,
    pub window_height: u32,
    /// Display scaling in percent (100, 125, 150, ...).
    pub display_scale_percent: u32,
    pub theme_mode: String,
    pub palette: String,
    pub shield_on: bool,
    /// Whether a Shield engine is actually installed.
    /// `shield_on` alone can claim protection that is not
    /// happening yet (lists still downloading or missing),
    /// so the report carries both, like the site panel.
    pub shield_available: bool,
    /// Filter-list standing: ready, partial, downloading
    /// or missing (anything else renders as unknown).
    pub shield_lists_state: String,
    pub shield_lists_have: usize,
    pub shield_lists_total: usize,
    pub lite_on: bool,
    /// True when startup fell back to software rendering
    /// (the first WebView creation failed and the retry
    /// disabled the GPU). GPU acceleration is the
    /// runtime's default; this line is how a support
    /// report tells the two apart.
    pub software_rendering: bool,
    /// Windows graphics-preference outcome from startup:
    /// whether Pico asked the OS for the discrete
    /// high-performance GPU, found that choice already
    /// made, kept the user's power-saving choice, or
    /// could not register. On hybrid-graphics laptops
    /// this is the difference between rendering on the
    /// integrated GPU and the discrete one.
    pub gpu_preference: crate::core::gpupref::GpuPrefState,
    /// Requests each engine blocked this session. The
    /// on/lists facts say protection should be happening;
    /// a session count above zero proves the engine
    /// actually intercepted, and zero after real browsing
    /// is itself the clue. Counts only, never what was
    /// blocked.
    pub shield_blocked_session: u64,
    pub lite_blocked_session: u64,
    pub tabs: usize,
    pub pinned_tabs: usize,
    pub bookmarks: usize,
    pub history_entries: usize,
    pub downloads_active: usize,
    /// Auto-update standing, closed-set only: whether
    /// background checks are on, the update state (see
    /// `update_state`), and how many install attempts
    /// are pending. No version, URL, path or hash — a
    /// support report needs the standing, not the
    /// release's identity.
    pub update_auto_check: bool,
    pub update_state: String,
    pub update_pending_attempts: u32,
    /// Portable or managed install (see `core::install`):
    /// a managed copy never self-updates, which splits
    /// most update questions in support. The kind only,
    /// never the exe path.
    pub install_kind: crate::core::install::InstallKind,
    /// The raw log text; [`render`] takes its tail.
    pub log_text: String,
}

impl Default for Diagnostics {
    /// Empty/unknown facts with the shipped defaults
    /// (auto-check on, update state unknown). Exists so
    /// assembly sites can write `..Default::default()`
    /// for fields they do not have; the app fills every
    /// field it knows explicitly.
    fn default() -> Self {
        Self {
            version: String::new(),
            webview_runtime: None,
            arch: String::new(),
            window_width: 0,
            window_height: 0,
            display_scale_percent: 0,
            theme_mode: String::new(),
            palette: String::new(),
            shield_on: false,
            shield_available: false,
            shield_lists_state: String::new(),
            shield_lists_have: 0,
            shield_lists_total: 0,
            lite_on: false,
            software_rendering: false,
            gpu_preference: crate::core::gpupref::GpuPrefState::NotApplicable,
            shield_blocked_session: 0,
            lite_blocked_session: 0,
            tabs: 0,
            pinned_tabs: 0,
            bookmarks: 0,
            history_entries: 0,
            downloads_active: 0,
            update_auto_check: true,
            update_state: "unknown".to_string(),
            update_pending_attempts: 0,
            install_kind: crate::core::install::InstallKind::Portable,
            log_text: String::new(),
        }
    }
}

/// The closed set of list states the report may name.
/// The state arrives as a plain string from the app, so
/// rendering it verbatim would let a stray value break
/// the report's line shape; unknown values say so.
fn lists_state(state: &str) -> &'static str {
    match state {
        "ready" => "ready",
        "partial" => "partial",
        "downloading" => "downloading",
        "missing" => "missing",
        _ => "unknown",
    }
}

/// A runtime/architecture string safe for one report line:
/// the runtime answer can carry a channel suffix, so
/// letters, digits, dots, dashes, underscores and single
/// spaces survive, capped; anything else (or nothing)
/// renders as unknown. The report is pasted into chats —
/// no injected line may ride in on these fields.
fn clean_token(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        .take(40)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || !cleaned.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        "unknown".to_string()
    } else {
        cleaned.to_string()
    }
}

/// The closed set of update states the report may name,
/// same discipline as [`lists_state`]: the state arrives
/// as a plain string from the app, and anything outside
/// the set renders as unknown rather than riding into
/// the report verbatim.
fn update_state(state: &str) -> &'static str {
    match state {
        "idle" => "idle",
        "checking" => "checking",
        "available" => "available",
        "downloading" => "downloading",
        "ready" => "ready",
        "installing" => "installing",
        "failed" => "failed",
        "blocked" => "blocked",
        "disabled" => "disabled",
        _ => "unknown",
    }
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

/// The last [`MAX_LOG_LINES`] lines of `log_text`, capped
/// at [`MAX_LOG_BYTES`], with control and invisible
/// format characters blanked. A byte cap that lands
/// mid-line drops the partial first line whole — a
/// half line reads as a different event.
pub fn log_tail(log_text: &str) -> String {
    let mut start = log_text.len().saturating_sub(MAX_LOG_BYTES);
    while start < log_text.len() && !log_text.is_char_boundary(start) {
        start += 1;
    }
    let mut tail = &log_text[start..];
    if start > 0 {
        // The cap cut into a line: drop through its end.
        tail = match tail.find('\n') {
            Some(at) => &tail[at + 1..],
            None => "",
        };
    }
    let lines: Vec<&str> = tail.lines().collect();
    let keep_from = lines.len().saturating_sub(MAX_LOG_LINES);
    let mut out = String::new();
    for line in &lines[keep_from..] {
        for c in line.chars() {
            if c.is_control() || crate::core::redact::is_invisible_format(c) {
                out.push(' ');
            } else {
                out.push(c);
            }
        }
        out.push('\n');
    }
    out
}

/// Render the report as plain text, ready to paste.
pub fn render(d: &Diagnostics) -> String {
    let shield_note = if d.shield_on && !d.shield_available {
        ", not protecting yet"
    } else {
        ""
    };
    // Logical size is what layout actually sees; a zero
    // or absurd scale falls back to the physical size
    // rather than dividing by nothing.
    let scale = match d.display_scale_percent {
        0 => 100,
        n => n.clamp(25, 800),
    };
    let logical = |physical: u32| {
        ((u64::from(physical) * 100 + u64::from(scale) / 2) / u64::from(scale)) as u32
    };
    let mut out = format!(
        "Pico {} diagnostics\n\
         WebView2 runtime: {} · Architecture: {}\n\
         Window: {} × {} · Display scaling: {}%\n\
         Theme: {} ({})\n\
         Shield: {}{} (lists {}, {} of {}, blocked {} this session) · Lite: {} (blocked {} this session)\n\
         Rendering: {}\n\
         Tabs: {} ({} pinned) · Bookmarks: {} · History entries: {} · Downloads active: {}\n\
         Updates: auto-check {} · state {} · pending attempts {} · install {}\n",
        clean_token(Some(&d.version)),
        clean_token(d.webview_runtime.as_deref()),
        clean_token(Some(&d.arch)),
        logical(d.window_width),
        logical(d.window_height),
        scale,
        clean_token(Some(&d.theme_mode)),
        clean_token(Some(&d.palette)),
        on_off(d.shield_on),
        shield_note,
        lists_state(&d.shield_lists_state),
        d.shield_lists_have,
        d.shield_lists_total,
        d.shield_blocked_session,
        on_off(d.lite_on),
        d.lite_blocked_session,
        if d.software_rendering {
            "software (GPU fallback after a failed start)"
        } else {
            use crate::core::gpupref::GpuPrefState as G;
            match d.gpu_preference {
                G::Registered | G::AlreadyHighPerformance => {
                    "GPU accelerated (high-performance GPU preference set)"
                }
                G::RespectedPowerSaving => {
                    "GPU accelerated (power-saving GPU preference kept)"
                }
                G::Failed => {
                    "GPU accelerated (runtime default; high-performance preference could not be set)"
                }
                G::NotApplicable => "GPU accelerated (runtime default)",
            }
        },
        d.tabs,
        d.pinned_tabs,
        d.bookmarks,
        d.history_entries,
        d.downloads_active,
        on_off(d.update_auto_check),
        update_state(&d.update_state),
        d.update_pending_attempts,
        d.install_kind.label(),
    );
    let tail = log_tail(&d.log_text);
    if tail.is_empty() {
        out.push_str("\nRecent log: (empty)\n");
    } else {
        out.push_str("\nRecent log:\n");
        out.push_str(&tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(log_text: String) -> Diagnostics {
        Diagnostics {
            version: "0.45.0".to_string(),
            webview_runtime: Some("141.0.3485.0".to_string()),
            arch: "x86_64".to_string(),
            window_width: 1475,
            window_height: 975,
            display_scale_percent: 125,
            theme_mode: "system".to_string(),
            palette: "royal".to_string(),
            shield_on: true,
            shield_available: true,
            shield_lists_state: "ready".to_string(),
            shield_lists_have: 4,
            shield_lists_total: 4,
            lite_on: false,
            software_rendering: false,
            gpu_preference: crate::core::gpupref::GpuPrefState::Registered,
            shield_blocked_session: 12,
            lite_blocked_session: 3,
            tabs: 3,
            pinned_tabs: 1,
            bookmarks: 12,
            history_entries: 340,
            downloads_active: 1,
            update_auto_check: true,
            update_state: "available".to_string(),
            update_pending_attempts: 0,
            install_kind: crate::core::install::InstallKind::Portable,
            log_text,
        }
    }

    #[test]
    fn report_carries_facts_and_counts_only() {
        let text = render(&sample(
            "[1] startup\n[2] shield: lists compiled\n".to_string(),
        ));
        assert!(text.starts_with("Pico 0.45.0 diagnostics\n"));
        assert!(text.contains("WebView2 runtime: 141.0.3485.0 · Architecture: x86_64"));
        assert!(text.contains("Window: 1180 × 780 · Display scaling: 125%"));
        assert!(text.contains("Theme: system (royal)"));
        assert!(text.contains(
            "Shield: on (lists ready, 4 of 4, blocked 12 this session) · Lite: off (blocked 3 this session)"
        ));
        assert!(text.contains("Tabs: 3 (1 pinned) · Bookmarks: 12"));
        assert!(text.contains("Rendering: GPU accelerated (high-performance GPU preference set)"));
        let mut kept = sample(String::new());
        kept.gpu_preference = crate::core::gpupref::GpuPrefState::RespectedPowerSaving;
        assert!(render(&kept).contains("power-saving GPU preference kept"));
        let mut soft = sample(String::new());
        soft.software_rendering = true;
        assert!(render(&soft).contains("Rendering: software (GPU fallback"));
        assert!(text.contains("[2] shield: lists compiled"));
        // No path-shaped line ever: the profile folder is
        // the one fact support reports must not carry.
        assert!(!text.contains("LOCALAPPDATA"));
        assert!(!text.contains(":\\"));
    }

    #[test]
    fn tail_keeps_only_the_last_lines() {
        let log: String = (0..200).map(|i| format!("[{i}] line {i}\n")).collect();
        let tail = log_tail(&log);
        assert_eq!(tail.lines().count(), MAX_LOG_LINES);
        assert!(tail.contains("[199] line 199"));
        assert!(!tail.contains("[119] line 119"));
    }

    #[test]
    fn tail_byte_cap_drops_the_partial_line_and_blanks_controls() {
        let mut log = "x".repeat(MAX_LOG_BYTES);
        log.push_str("\n[9] keep\u{1b}[31m me\u{202e}please\n");
        let tail = log_tail(&log);
        assert!(tail.len() <= MAX_LOG_BYTES + 64);
        assert!(!tail.contains('x'), "the cut line is dropped whole");
        assert!(tail.contains("[9] keep [31m me please"));
        assert!(!tail.contains('\u{1b}'));
        assert!(!tail.contains('\u{202e}'));
    }

    #[test]
    fn shield_on_without_lists_says_not_protecting_yet() {
        let mut d = sample(String::new());
        d.shield_available = false;
        d.shield_lists_state = "missing\nInjected: line".to_string();
        d.shield_lists_have = 0;
        let text = render(&d);
        assert!(text.contains(
            "Shield: on, not protecting yet (lists unknown, 0 of 4, blocked 12 this session)"
        ));
        assert!(!text.contains("Injected"));
        // Off is off: no not-protecting note when the user
        // turned Shield off themselves.
        d.shield_on = false;
        d.shield_lists_state = "missing".to_string();
        let text = render(&d);
        assert!(text.contains("Shield: off (lists missing, 0 of 4, blocked 12 this session)"));
    }

    #[test]
    fn runtime_and_arch_cannot_inject_report_lines() {
        let mut d = sample(String::new());
        d.webview_runtime = Some("141.0.3485.0 beta\nInjected: line".to_string());
        d.arch = "\u{202e}x86_64".to_string();
        let text = render(&d);
        assert!(text.contains("WebView2 runtime: 141.0.3485.0 betaInjected line"));
        assert!(text.contains("Architecture: x86_64"));
        assert!(!text.contains("\nInjected"));
        assert!(!text.contains('\u{202e}'));
        // No answer from the OS query says unknown, never blank.
        d.webview_runtime = None;
        d.arch = String::new();
        let text = render(&d);
        assert!(text.contains("WebView2 runtime: unknown · Architecture: unknown"));
    }

    #[test]
    fn window_size_reads_logical_and_scale_never_divides_by_zero() {
        let mut d = sample(String::new());
        d.window_width = 1180;
        d.window_height = 780;
        d.display_scale_percent = 0;
        let text = render(&d);
        assert!(text.contains("Window: 1180 × 780 · Display scaling: 100%"));
        d.display_scale_percent = u32::MAX;
        let text = render(&d);
        assert!(text.contains("Display scaling: 800%"));
    }

    #[test]
    fn update_standing_is_closed_set_and_carries_no_release_identity() {
        let text = render(&sample(String::new()));
        assert!(text.contains(
            "Updates: auto-check on · state available · pending attempts 0 · install portable"
        ));
        // A stray state value cannot inject a line or
        // smuggle a version/URL into the report.
        let mut d = sample(String::new());
        d.update_auto_check = false;
        d.update_state = "9.9.9\nInjected: line".to_string();
        d.update_pending_attempts = 2;
        let text = render(&d);
        assert!(text.contains(
            "Updates: auto-check off · state unknown · pending attempts 2 · install portable"
        ));
        assert!(!text.contains("Injected"));
        assert!(!text.contains("9.9.9"));
        // Default assembly renders the shipped defaults.
        let text = render(&Diagnostics::default());
        assert!(text.contains(
            "Updates: auto-check on · state unknown · pending attempts 0 · install portable"
        ));
        // A managed copy says so — the kind only, no path.
        let mut d = sample(String::new());
        d.install_kind = crate::core::install::InstallKind::WinGet;
        let text = render(&d);
        assert!(text.contains("pending attempts 0 · install managed"));
        assert!(!text.contains("WinGet\\Packages"));
    }

    #[test]
    fn version_theme_and_palette_cannot_inject_report_lines() {
        // Same closed-shape discipline as runtime/arch:
        // these three strings arrive from state/assembly
        // and must not break the report's line shape.
        let mut d = sample(String::new());
        d.version = "0.45.2\nInjected: line".to_string();
        d.theme_mode = "dark\nInjected: line".to_string();
        d.palette = "royal\u{202e}evil".to_string();
        let text = render(&d);
        assert!(!text.contains("\nInjected"), "{text}");
        assert!(!text.contains('\u{202e}'));
        assert!(text.starts_with("Pico 0.45.2Injected line diagnostics\n"));
    }

    #[test]
    fn empty_log_says_so() {
        let text = render(&sample(String::new()));
        assert!(text.contains("Recent log: (empty)"));
    }
}
