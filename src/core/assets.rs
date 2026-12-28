//! Embedded page assembly — the ONLY way chrome/start HTML is
//! built.

/// The raw chrome template (assets/chrome.html).
pub const CHROME_TEMPLATE: &str = include_str!("../../assets/chrome.html");
/// The raw start-page template (assets/start.html).
pub const START_TEMPLATE: &str = include_str!("../../assets/start.html");
pub const DOWNLOADS_TEMPLATE: &str = include_str!("../../assets/downloads.html");
pub const HISTORY_TEMPLATE: &str = include_str!("../../assets/history.html");
pub const DLROWS: &str = include_str!("../../assets/dlrows.js");
/// The page runtime shared by the three internal pages
/// (assets/pageruntime.js): the IPC post helper, the theme
/// entry point, the byte/duration formatters and the favicon
/// attach helper — ONE implementation spliced into the start,
/// downloads and history documents at assembly, the JS twin
/// of [`SHARED_CSS`]. (The chrome document does not load it:
/// the chrome has its own command senders. DlRows likewise
/// keeps its own guarded formatter copies, because DlRows is
/// spliced into the chrome too, where this runtime never
/// loads.)
pub const PAGERUNTIME: &str = include_str!("../../assets/pageruntime.js");
/// The search fold shared by every document with a search
/// box (assets/searchfold.js): one implementation spliced
/// into the chrome and the three internal pages, so tab
/// search and shortcut help fold spelling variants exactly
/// like bookmark, history and download search.
pub const SEARCHFOLD: &str = include_str!("../../assets/searchfold.js");
/// The design system shared by both pages (assets/style.css).
pub const SHARED_CSS: &str = include_str!("../../assets/style.css");

/// The runtime window icon: raw 64×64 RGBA resampled from
/// the master artwork (`assets/icon-master.png`) — the same
/// artwork the exe's
/// compiler-built `.ico` carries. The app hands these
/// bytes to tao at window creation, so the taskbar mark does
/// not depend on the resource section at all.
pub const ICON_RGBA_64: &[u8] = include_bytes!("../../assets/icon_64.rgba");
/// Icon edge length in pixels ([`ICON_RGBA_64`] is square).
pub const ICON_SIZE: u32 = 64;

/// Token in both templates where the shared CSS is injected.
pub const CSS_TOKEN: &str = "/*__SHARED_CSS__*/";
/// Token in the start template where the initial-data JSON is
/// injected.
pub const INIT_TOKEN: &str = "__PICO_INIT_JSON__";
/// Token in the chrome and downloads templates (inside their
/// single inline `<script>`) where the shared DlRows renderer
/// is spliced by the assemble functions.
pub const DLROWS_TOKEN: &str = "/*__DLROWS__*/";
/// Token in the start, downloads and history templates
/// (inside their single inline `<script>`) where the shared
/// page runtime ([`PAGERUNTIME`]) is spliced by the assemble
/// functions.
pub const PAGERUNTIME_TOKEN: &str = "/*__SHARED_JS__*/";
/// Token in all four templates (inside their single inline
/// `<script>`) where the shared search fold ([`SEARCHFOLD`])
/// is spliced by the assemble functions.
pub const SEARCHFOLD_TOKEN: &str = "/*__SEARCHFOLD__*/";
/// Token in all four templates where the assemble functions
/// substitute the display version (the version is
/// single-sourced from `core::DISPLAY_VERSION`; a template
/// never carries the literal, so a bump cannot leave a stale
/// version painted on any page).
pub const VERSION_TOKEN: &str = "__PICO_VERSION__";

/// Control ids the chrome page must contain for the shell to be
/// operable. The asset tests assert every one survives assembly.
pub const REQUIRED_CHROME_IDS: &[&str] = &[
    // The merged header: one top row (brand + tab strip + window
    // controls) and the feather strip — no separate titlebar row,
    // no dedicated drag div (the row's non-control areas drag).
    "shell",
    "topbar",
    "feather",
    "tabstrip",
    "newtab",
    "navbar",
    "back",
    "fwd",
    "reload",
    "home",
    "addr",
    "addr-wrap",
    "openfile",
    "theme",
    "win-min",
    "win-max",
    "win-close",
    "svc-badge",
    "errbar",
    "shellwarn",
    "ver",
    // Branding: the brand block's "by @iK4w4" text-button (opens
    // the author's Telegram via the enum-only Social command).
    "brand-by",
    // The Shield toggle + its blocked-count chip.
    "shield",
    "shield-badge",
    "lite",
    "lite-badge",
    "teleport",
    "tpanel",
    "tp-backdrop",
    // Teleport panel internals (the asset census
    // now covers the whole panel, not just its shell).
    "tp-close",
    "tp-url",
    "tp-qr",
    "tp-note",
    "tp-copy",
    // Theme picker button + panel.
    "palette",
    "ppanel",
    "pp-grid",
    "pp-close",
    "pp-backdrop",
    // Downloads button + count badge + panel.
    "downloads",
    "dl-count",
    "dpanel",
    "dp-close",
    "dl-add-url",
    "dl-add-btn",
    "dl-default-conn",
    "dl-list",
    "dl-empty",
    // Download toast: the pill + its two text spans.
    "dl-toast",
    "dl-toast-lead",
    "dl-toast-name",
    // Downloads popover footer: the All-downloads
    // button that opens the full downloads page.
    "dl-all",
    // Bookmarks + suggestions: the star toggle in
    // the address-bar well and the suggestions dropdown
    // under it.
    "bookmark-star",
    "suggest",
    "suggest-list",
    "tabmenu",
    "tab-drop",
    // Shell overlays: find bar, tab search, site panel,
    // permission prompt, zoom + site indicators.
    "findbar",
    "find-input",
    "find-count",
    "find-prev",
    "find-next",
    "find-close",
    "tabsearch",
    "tabsearch-input",
    "tabsearch-list",
    "helppanel",
    "help-close",
    "help-search-input",
    "help-empty",
    "help-diagnostics",
    // Updates: the help panel's Updates row and the
    // centered update dialog with its controls.
    "help-update-version",
    "help-update-check",
    "help-update-auto",
    "help-update-status",
    "updatepanel",
    "update-close",
    "update-title",
    "update-notes",
    "update-status",
    "update-progress",
    "update-progress-bar",
    "update-install",
    "update-restart",
    "update-later",
    "update-view-release",
    "update-cancel",
    "sitepanel",
    "site-origin",
    "site-shield",
    "site-lite",
    "site-lite-hint",
    "site-clear",
    "permprompt",
    "perm-text",
    "perm-allow",
    "perm-deny",
    "zoom-ind",
    "site-btn",
];

/// Control ids the downloads page must contain. The
/// asset tests assert every one survives assembly.
pub const REQUIRED_DOWNLOADS_IDS: &[&str] = &[
    "dl-search",
    "dl-chips",
    "dl-add-url",
    "dl-add-btn",
    "dl-max-concurrent",
    "dl-speed-limit",
    "dl-clear-completed",
    "dl-clear-all",
    "dl-page-list",
    "dl-page-empty",
    "dl-page-nomatch",
    "dl-nomatch-clear",
    "dl-count-line",
    "dl-status",
    "dl-ver",
];

/// Control ids the history page must contain. The
/// asset tests assert every one survives assembly.
pub const REQUIRED_HISTORY_IDS: &[&str] = &[
    "hist-search",
    "hist-clear",
    "hist-range",
    "hist-list",
    "hist-empty",
    "hist-nomatch",
    "hist-nomatch-clear",
    "hist-count-line",
    "hist-status",
    "hist-ver",
];

/// The full shared stylesheet as served: the hand-written
/// design system plus the GENERATED theme token blocks
/// (core::themes — sixteen palettes × two modes).
/// Computed once; both pages inject exactly these bytes.
pub fn shared_css_full() -> &'static str {
    static FULL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FULL.get_or_init(|| format!("{SHARED_CSS}\n{}", crate::core::themes::themes_css()))
}

/// One-pass template assembly: every splice token's FIRST
/// occurrence and every version token are located in the
/// TEMPLATE, then the document is built in a single
/// allocation. The old chain of `replacen` calls copied
/// the whole (up to ~276 KB chrome) document once per
/// token — four to five full copies plus a final
/// whole-document version scan on every serve.
///
/// Equivalence with that chain rests on two pinned facts
/// (asserted in the tests): no spliced constant (shared
/// CSS, DlRows, page runtime, search fold) contains any
/// splice or version token, so the chain's later passes
/// could only ever find tokens in the template itself;
/// and the init JSON — the one splice whose content is
/// not a constant — gets its version tokens substituted
/// before splicing, exactly as the chain's final
/// whole-document pass substituted them after.
fn assemble(template: &str, splices: &[(&str, &str)]) -> String {
    // (position, token length, replacement)
    let mut events: Vec<(usize, usize, &str)> = Vec::with_capacity(splices.len() + 4);
    for (token, replacement) in splices {
        if let Some(pos) = template.find(token) {
            events.push((pos, token.len(), replacement));
        }
    }
    for (pos, _) in template.match_indices(VERSION_TOKEN) {
        events.push((pos, VERSION_TOKEN.len(), super::DISPLAY_VERSION));
    }
    events.sort_by_key(|(pos, _, _)| *pos);
    let extra: usize = events
        .iter()
        .map(|(_, token_len, replacement)| replacement.len().saturating_sub(*token_len))
        .sum();
    let mut out = String::with_capacity(template.len() + extra);
    let mut cursor = 0usize;
    for (pos, token_len, replacement) in events {
        if pos < cursor {
            continue; // overlapping token: first splice wins
        }
        out.push_str(&template[cursor..pos]);
        out.push_str(replacement);
        cursor = pos + token_len;
    }
    out.push_str(&template[cursor..]);
    out
}

/// The init JSON as spliced: `</` neutralized so a hostile
/// local page title cannot break out of the `<script>`
/// element, and version tokens substituted (see
/// [`assemble`]). Borrowed untouched when neither applies —
/// the common case allocates nothing here.
fn safe_init_json(init_json: &str) -> std::borrow::Cow<'_, str> {
    let mut safe = std::borrow::Cow::Borrowed(init_json);
    if safe.contains("</") {
        safe = std::borrow::Cow::Owned(safe.replace("</", "<\\/"));
    }
    if safe.contains(VERSION_TOKEN) {
        safe = std::borrow::Cow::Owned(safe.replace(VERSION_TOKEN, super::DISPLAY_VERSION));
    }
    safe
}

/// Build the chrome document: template + shared CSS. Pure and
/// total — the templates are compile-time constants, so this
/// cannot fail; if a future edit removes the CSS token the
/// substitution silently no-ops and the integrity tests (which
/// require the `--bg:` definitions in the output) fail instead.
pub fn assemble_chrome_html() -> String {
    assemble(
        CHROME_TEMPLATE,
        &[
            (CSS_TOKEN, shared_css_full()),
            (SEARCHFOLD_TOKEN, SEARCHFOLD),
            (DLROWS_TOKEN, DLROWS),
        ],
    )
}

/// Build the start-page document: template + shared CSS +
/// initial data. `init_json` is a serialized JSON object; any
/// `</` sequence inside it is neutralized here so a hostile
/// local page title cannot break out of the `<script>` element
/// the JSON lives in.
pub fn assemble_start_html(init_json: &str) -> String {
    let safe_json = safe_init_json(init_json);
    assemble(
        START_TEMPLATE,
        &[
            (CSS_TOKEN, shared_css_full()),
            (SEARCHFOLD_TOKEN, SEARCHFOLD),
            (PAGERUNTIME_TOKEN, PAGERUNTIME),
            (INIT_TOKEN, &safe_json),
        ],
    )
}

/// Build the downloads-page document: template +
/// shared CSS + initial data, exactly like
/// [`assemble_start_html`] — including the `</`
/// neutralization of the init JSON.
pub fn assemble_downloads_html(init_json: &str) -> String {
    let safe_json = safe_init_json(init_json);
    assemble(
        DOWNLOADS_TEMPLATE,
        &[
            (CSS_TOKEN, shared_css_full()),
            (SEARCHFOLD_TOKEN, SEARCHFOLD),
            (DLROWS_TOKEN, DLROWS),
            (PAGERUNTIME_TOKEN, PAGERUNTIME),
            (INIT_TOKEN, &safe_json),
        ],
    )
}

/// Build the history-page document: template +
/// shared CSS + initial data, exactly like
/// [`assemble_downloads_html`] — including the `</`
/// neutralization of the init JSON. (No DlRows splice:
/// the history page renders its own rows.)
pub fn assemble_history_html(init_json: &str) -> String {
    let safe_json = safe_init_json(init_json);
    assemble(
        HISTORY_TEMPLATE,
        &[
            (CSS_TOKEN, shared_css_full()),
            (SEARCHFOLD_TOKEN, SEARCHFOLD),
            (PAGERUNTIME_TOKEN, PAGERUNTIME),
            (INIT_TOKEN, &safe_json),
        ],
    )
}

/// Extract the bodies of inline `<script>` elements (those
/// without a `src` attribute) from an HTML document. Used by the
/// asset tests to syntax-check the exact scripts the runtime
/// serves via `node --check`. Byte-based scanning; script bodies
/// in our templates never contain the literal `</script` except
/// at the real end tag.
pub fn extract_inline_scripts(html: &str) -> Vec<String> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(open) = find_ci(&bytes[pos..], b"<script") {
        let open = pos + open;
        let Some(gt_rel) = bytes[open..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag_end = open + gt_rel + 1;
        let tag = &html[open..tag_end];
        if tag.to_ascii_lowercase().contains("src=") {
            pos = tag_end;
            continue;
        }
        let Some(close_rel) = find_ci(&bytes[tag_end..], b"</script") else {
            break;
        };
        let close = tag_end + close_rel;
        out.push(html[tag_end..close].to_string());
        pos = close + 9;
    }
    out
}

/// ASCII case-insensitive substring search on bytes.
fn find_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| {
        haystack[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_assembly_is_complete() {
        let html = assemble_chrome_html();
        assert!(html.len() > 10_000, "chrome html too small: {}", html.len());
        assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
        assert!(
            !html.contains(DLROWS_TOKEN),
            "DlRows token survived chrome assembly"
        );
        assert!(
            html.contains("renderTaskList"),
            "chrome is missing the spliced DlRows renderer"
        );
        assert!(html.contains("--bg:"), "shared CSS variables missing");
        assert!(html.trim_end().ends_with("</html>"));
        for id in REQUIRED_CHROME_IDS {
            assert!(
                html.contains(&format!("id=\"{id}\"")),
                "chrome is missing control id {id}"
            );
        }
    }

    #[test]
    fn start_assembly_is_complete_and_escapes_script_breakout() {
        let html = assemble_start_html("{\"theme\":\"light\",\"x\":\"</script>\"}");
        assert!(html.len() > 5_000, "start html too small: {}", html.len());
        assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
        assert!(
            !html.contains(PAGERUNTIME_TOKEN),
            "page-runtime token survived assembly"
        );
        assert!(
            html.contains("window.__picoTheme"),
            "start is missing the spliced shared page runtime"
        );
        assert!(!html.contains(INIT_TOKEN), "init token survived assembly");
        assert!(html.contains("--bg:"), "shared CSS variables missing");
        assert!(
            html.contains("<\\/script>"),
            "init JSON was not neutralized"
        );
        assert!(html.trim_end().ends_with("</html>"));
        for id in ["services", "services-empty", "recents", "others"] {
            assert!(
                html.contains(&format!("id=\"{id}\"")),
                "start page is missing id {id}"
            );
        }
    }

    #[test]
    fn downloads_assembly_is_complete_and_escapes_script_breakout() {
        let html = assemble_downloads_html("{\"theme\":\"dark\",\"x\":\"</script>\"}");
        assert!(
            html.len() > 1_000,
            "downloads html too small: {}",
            html.len()
        );
        assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
        assert!(
            !html.contains(DLROWS_TOKEN),
            "DlRows token survived downloads assembly"
        );
        assert!(
            !html.contains(PAGERUNTIME_TOKEN),
            "page-runtime token survived downloads assembly"
        );
        assert!(
            html.contains("window.__picoTheme"),
            "downloads is missing the spliced shared page runtime"
        );
        assert!(
            html.contains("renderTaskList"),
            "downloads page is missing the spliced DlRows renderer"
        );
        assert!(!html.contains(INIT_TOKEN), "init token survived assembly");
        assert!(html.contains("--bg:"), "shared CSS variables missing");
        assert!(
            html.contains("<\\/script>"),
            "init JSON was not neutralized"
        );
        assert!(html.trim_end().ends_with("</html>"));
        for id in REQUIRED_DOWNLOADS_IDS {
            assert!(
                html.contains(&format!("id=\"{id}\"")),
                "downloads page is missing control id {id}"
            );
        }
        let scripts = extract_inline_scripts(&html);
        assert_eq!(
            scripts.len(),
            1,
            "downloads page ships exactly one inline script"
        );
        assert!(
            scripts[0].contains("__picoSetDownloads"),
            "downloads renderer missing __picoSetDownloads"
        );
    }

    #[test]
    fn history_assembly_is_complete_and_escapes_script_breakout() {
        let html = assemble_history_html("{\"theme\":\"dark\",\"x\":\"</script>\"}");
        assert!(html.len() > 1_000, "history html too small: {}", html.len());
        assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
        assert!(
            !html.contains(PAGERUNTIME_TOKEN),
            "page-runtime token survived history assembly"
        );
        assert!(
            html.contains("window.__picoTheme"),
            "history is missing the spliced shared page runtime"
        );
        assert!(!html.contains(INIT_TOKEN), "init token survived assembly");
        assert!(html.contains("--bg:"), "shared CSS variables missing");
        assert!(
            html.contains("<\\/script>"),
            "init JSON was not neutralized"
        );
        assert!(html.trim_end().ends_with("</html>"));
        for id in REQUIRED_HISTORY_IDS {
            assert!(
                html.contains(&format!("id=\"{id}\"")),
                "history page is missing control id {id}"
            );
        }
        let scripts = extract_inline_scripts(&html);
        assert_eq!(
            scripts.len(),
            1,
            "history page ships exactly one inline script"
        );
        assert!(
            scripts[0].contains("__picoSetHistory"),
            "history renderer missing __picoSetHistory"
        );
    }

    #[test]
    fn single_pass_assembly_matches_the_old_replacen_chain() {
        // The spliced constants carry no token of any kind:
        // the fact single-pass assembly's equivalence rests
        // on. If a future constant gains one, this fails
        // before the assembly can silently diverge.
        for constant in [shared_css_full(), SEARCHFOLD, DLROWS, PAGERUNTIME] {
            for token in [
                CSS_TOKEN,
                INIT_TOKEN,
                DLROWS_TOKEN,
                PAGERUNTIME_TOKEN,
                SEARCHFOLD_TOKEN,
                VERSION_TOKEN,
            ] {
                assert!(!constant.contains(token), "constant carries {token}");
            }
        }
        // Byte-identical to the old chain, including an
        // init payload carrying a script breakout, a
        // version token (substituted by the old final pass)
        // and a CSS token (never substituted: it arrived
        // after the CSS pass).
        let init = "{\"x\":\"</script> __PICO_VERSION__ /*__SHARED_CSS__*/\"}";
        let safe = init.replace("</", "<\\/");
        let old_chrome = CHROME_TEMPLATE
            .replacen(CSS_TOKEN, shared_css_full(), 1)
            .replacen(SEARCHFOLD_TOKEN, SEARCHFOLD, 1)
            .replacen(DLROWS_TOKEN, DLROWS, 1)
            .replace(VERSION_TOKEN, crate::core::DISPLAY_VERSION);
        assert_eq!(assemble_chrome_html(), old_chrome);
        let old_start = START_TEMPLATE
            .replacen(CSS_TOKEN, shared_css_full(), 1)
            .replacen(SEARCHFOLD_TOKEN, SEARCHFOLD, 1)
            .replacen(PAGERUNTIME_TOKEN, PAGERUNTIME, 1)
            .replacen(INIT_TOKEN, &safe, 1)
            .replace(VERSION_TOKEN, crate::core::DISPLAY_VERSION);
        assert_eq!(assemble_start_html(init), old_start);
        let old_downloads = DOWNLOADS_TEMPLATE
            .replacen(CSS_TOKEN, shared_css_full(), 1)
            .replacen(SEARCHFOLD_TOKEN, SEARCHFOLD, 1)
            .replacen(DLROWS_TOKEN, DLROWS, 1)
            .replacen(PAGERUNTIME_TOKEN, PAGERUNTIME, 1)
            .replacen(INIT_TOKEN, &safe, 1)
            .replace(VERSION_TOKEN, crate::core::DISPLAY_VERSION);
        assert_eq!(assemble_downloads_html(init), old_downloads);
        let old_history = HISTORY_TEMPLATE
            .replacen(CSS_TOKEN, shared_css_full(), 1)
            .replacen(SEARCHFOLD_TOKEN, SEARCHFOLD, 1)
            .replacen(PAGERUNTIME_TOKEN, PAGERUNTIME, 1)
            .replacen(INIT_TOKEN, &safe, 1)
            .replace(VERSION_TOKEN, crate::core::DISPLAY_VERSION);
        assert_eq!(assemble_history_html(init), old_history);
    }

    #[test]
    fn script_extraction_finds_inline_bodies() {
        let chrome = assemble_chrome_html();
        let scripts = extract_inline_scripts(&chrome);
        assert_eq!(scripts.len(), 1, "chrome ships exactly one inline script");
        assert!(scripts[0].contains("__pico"), "chrome renderer missing");
        let start = assemble_start_html("{}");
        let scripts = extract_inline_scripts(&start);
        assert_eq!(
            scripts.len(),
            1,
            "start page ships exactly one inline script"
        );
        assert!(scripts[0].contains("renderServices"));
    }
}
