use pico_core::core::assets::{
    assemble_chrome_html, assemble_downloads_html, assemble_history_html, assemble_start_html,
    extract_inline_scripts, CHROME_TEMPLATE, CSS_TOKEN, DOWNLOADS_TEMPLATE, HISTORY_TEMPLATE,
    INIT_TOKEN, REQUIRED_CHROME_IDS, SHARED_CSS, START_TEMPLATE, VERSION_TOKEN,
};
use pico_core::core::DISPLAY_VERSION;

#[test]
fn chrome_final_html_is_complete() {
    let html = assemble_chrome_html();
    assert!(
        html.len() > 10_000,
        "chrome page suspiciously small: {} bytes",
        html.len()
    );
    assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
    assert!(!html.contains("/*__"), "an assembler token survived");
    assert!(!html.contains("{{"), "a template token survived");
    assert!(html.contains("--bg:"), "shared CSS variables missing");
    assert!(
        html.trim_end().ends_with("</html>"),
        "page must end with </html>"
    );
    for id in REQUIRED_CHROME_IDS {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "required chrome control #{id} missing from the final HTML"
        );
    }
    // The self-diagnosis machinery must be in the shipped page.
    assert!(html.contains("__picoGotSnapshot"), "snapshot flag missing");
    assert!(
        html.contains("didn&rsquo;t connect") || html.contains("didn't connect"),
        "shell warning text missing"
    );
    // Static skeleton: the version badge is correct BEFORE any Rust
    // message arrives.
    assert!(
        html.contains(&format!(">{DISPLAY_VERSION}<")),
        "static version badge must say {DISPLAY_VERSION}"
    );
}

#[test]
fn start_final_html_is_complete() {
    let html = assemble_start_html("{\"marker\":true}");
    assert!(html.len() > 5_000, "start page suspiciously small");
    assert!(!html.contains(CSS_TOKEN), "CSS token survived assembly");
    assert!(!html.contains(INIT_TOKEN), "init token survived assembly");
    assert!(html.contains("--bg:"), "shared CSS variables missing");
    assert!(html.trim_end().ends_with("</html>"));
    for id in ["services", "services-empty", "recents", "others"] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "start page element #{id} missing"
        );
    }
    assert!(html.contains("\"marker\":true"), "init JSON not embedded");
    assert!(
        html.contains(&format!(">{DISPLAY_VERSION}<")),
        "start page must say {DISPLAY_VERSION}"
    );
    // Script-breakout neutralization is part of assembly: a hostile
    // title inside the init JSON cannot close the script element.
    let hostile = assemble_start_html("{\"t\":\"x</script><script>alert(1)</script>\"}");
    assert!(
        hostile.contains("<\\/script>"),
        "init JSON must be neutralized"
    );
    assert_eq!(
        hostile.matches("</script>").count(),
        1,
        "only the page's own closing script tag may appear literally"
    );
}

/// The display version is single-sourced. Every assembled
/// page carries the current DISPLAY_VERSION (in at least
/// the two spots each page paints it), no version token
/// survives assembly, and NO raw template carries the
/// version as a hand-maintained literal — the templates
/// hold only the token, so a version bump cannot leave a
/// stale literal painted on any page.
#[test]
fn assembled_pages_carry_the_display_version_and_no_stale_literal() {
    let pages = [
        ("chrome", assemble_chrome_html()),
        ("start", assemble_start_html("{}")),
        ("downloads", assemble_downloads_html("{}")),
        ("history", assemble_history_html("{}")),
    ];
    for (name, html) in &pages {
        assert!(
            html.matches(DISPLAY_VERSION).count() >= 2,
            "{name} must paint DISPLAY_VERSION ({DISPLAY_VERSION}) in at least two spots, found {}",
            html.matches(DISPLAY_VERSION).count()
        );
        assert!(
            !html.contains(VERSION_TOKEN),
            "{name}: the version token survived assembly"
        );
    }
    for (name, template) in [
        ("chrome", CHROME_TEMPLATE),
        ("start", START_TEMPLATE),
        ("downloads", DOWNLOADS_TEMPLATE),
        ("history", HISTORY_TEMPLATE),
    ] {
        assert!(
            template.contains(VERSION_TOKEN),
            "{name} template must carry the version token"
        );
        assert!(
            !template.contains(DISPLAY_VERSION),
            "{name} template carries DISPLAY_VERSION ({DISPLAY_VERSION}) as a literal — \
             it must hold only the token"
        );
    }
}

/// The core half (keying, bounds, the shell wiring) is pinned
/// in tests/icon_pair.rs.
#[test]
fn favicon_slots_ship_in_the_assembled_pages() {
    let start = assemble_start_html("{}");
    assert!(start.contains("fav-img"), "start icon slot missing");
    assert!(start.contains("attachIcon"), "start icon attach missing");
    assert!(
        start.contains("data:image/png;base64,"),
        "start must validate the core's data URI prefix"
    );
    let history = pico_core::core::assets::assemble_history_html("{}");
    assert!(history.contains("hist-fav"), "history icon slot missing");
    assert!(
        history.contains("attachIcon"),
        "history icon attach missing"
    );
    let chrome = assemble_chrome_html();
    assert!(chrome.contains("sug-img"), "suggestion icon slot missing");
    assert!(
        chrome.contains("sugIconUri"),
        "suggestion icon validation missing"
    );
    for (name, page) in [
        ("chrome", chrome.as_str()),
        ("start", start.as_str()),
        ("history", history.as_str()),
    ] {
        assert!(
            page.contains("img-src data:;"),
            "{name} must keep img-src data: (the favicon transport)"
        );
        assert!(
            !page.contains("pico.icons") && !page.contains("pico://icon"),
            "{name} must not reference an icon protocol route"
        );
    }
}

/// Syntax-check every inline script with node's parser when node is
/// available. (`node --check` validates syntax only; behavior is
/// covered by the structural assertions in this suite.)
#[test]
fn inline_scripts_parse_under_node() {
    let pages = [
        ("chrome", assemble_chrome_html()),
        ("start", assemble_start_html("{}")),
        // The downloads and history pages' scripts join the
        // syntax check.
        (
            "downloads",
            pico_core::core::assets::assemble_downloads_html("{}"),
        ),
        (
            "history",
            pico_core::core::assets::assemble_history_html("{}"),
        ),
    ];
    let node = which_node();
    for (name, html) in pages {
        let scripts = extract_inline_scripts(&html);
        assert!(!scripts.is_empty(), "{name} page has no inline script");
        let Some(node) = &node else { continue };
        for (i, script) in scripts.iter().enumerate() {
            let path = std::env::temp_dir()
                .join(format!("pico-page-{name}-{i}-{}.js", std::process::id()));
            std::fs::write(&path, script).expect("write temp script");
            let out = std::process::Command::new(node)
                .arg("--check")
                .arg(&path)
                .output()
                .expect("run node --check");
            let _ = std::fs::remove_file(&path);
            assert!(
                out.status.success(),
                "node --check failed for {name} script {i}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// The author's mark is on both pages, the
/// social chips are wired by enum name only, and the two destination
/// URLs appear NOWHERE in either page — they live exclusively as
/// constants in Rust (`SocialSite::url`), so no page content can
/// retarget them.
#[test]
fn branding_is_present_and_enum_wired() {
    let chrome = assemble_chrome_html();
    // Titlebar: wordmark + muted "by @iK4w4" text-button.
    assert!(
        chrome.contains("by @iK4w4"),
        "chrome titlebar must carry the byline"
    );
    assert!(
        chrome.contains("id=\"brand-by\""),
        "chrome byline button missing"
    );
    assert!(
        chrome.contains("Telegram — @iK4w4"),
        "byline tooltip must name Telegram"
    );
    // The chrome page sends the enum command for Telegram.
    assert!(
        chrome.contains("\"social\"") && chrome.contains("\"telegram\""),
        "chrome byline must send the social/telegram enum command"
    );

    let start = assemble_start_html("{}");
    // Hero heading + byline row + footer line.
    assert!(start.contains(&format!("Pico <span class=\"v\">{DISPLAY_VERSION}</span>")));
    assert!(start.contains("by @iK4w4"), "start byline text missing");
    assert!(
        start.contains(&format!("Pico {DISPLAY_VERSION} · by @iK4w4")),
        "start footer must read 'Pico {DISPLAY_VERSION} · by @iK4w4'"
    );
    // Chips: action-URL hrefs carrying ONLY the enum name, plus the
    // data-social attributes the DOM test drives.
    assert!(start.contains("href=\"pico://social/telegram\""));
    assert!(start.contains("href=\"pico://social/youtube\""));
    assert!(start.contains("data-social=\"telegram\""));
    assert!(start.contains("data-social=\"youtube\""));
    // Chip glyphs are inline SVG — no <img>, no external references.
    assert!(
        !start.contains("<img"),
        "start page must not use <img> for brand glyphs"
    );
    assert!(
        !chrome.contains("<img"),
        "chrome page must not contain <img> markup"
    );
    // The destination URLs live in Rust only — never in the pages.
    for page in [&chrome, &start] {
        assert!(
            !page.contains("https://t.me"),
            "Telegram URL must not appear in a page"
        );
        assert!(
            !page.contains("youtube.com"),
            "YouTube URL must not appear in a page"
        );
        assert!(
            !page.contains("http://") && !page.contains("https://"),
            "pages must not reference external URLs at all"
        );
    }
}

#[test]
fn header_structure_is_contract() {
    use pico_core::core::layout::{CHROME_H, FEATHER_H, SOLID_H};
    let html = assemble_chrome_html();

    // No separate titlebar row, no dedicated drag div.
    assert!(
        !html.contains("id=\"titlebar\""),
        "the standalone titlebar row must be gone"
    );
    assert!(
        !html.contains("id=\"drag\""),
        "the dedicated drag div must be gone (the top row drags)"
    );
    // The merged structure exists.
    for id in ["shell", "topbar", "feather"] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "merged header element #{id} missing"
        );
    }
    // DOM order: brand block (with the byline) BEFORE the tab strip;
    // window controls inside the same top row (before the navbar).
    let pos = |needle: &str| {
        html.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from chrome html"))
    };
    assert!(
        pos("id=\"brand-by\"") < pos("id=\"tabstrip\""),
        "brand block must precede the tab strip"
    );
    assert!(
        pos("id=\"topbar\"") < pos("id=\"win-close\"")
            && pos("id=\"win-close\"") < pos("id=\"navbar\""),
        "window controls must live in the top row"
    );
    assert!(
        pos("id=\"newtab\"") < pos("id=\"navbar\""),
        "the + button rides the tab strip in the top row"
    );
    // Geometry agreement with core::layout — the CSS numbers are
    // derived from the constants here, never re-typed blindly.
    assert!(
        html.contains(&format!("height: {}px", CHROME_H as u32)),
        "chrome CSS must size the shell to CHROME_H ({} DIP)",
        CHROME_H as u32
    );
    assert!(
        html.contains(&format!("height: {}px", FEATHER_H as u32)),
        "feather strip must be FEATHER_H ({} DIP) tall",
        FEATHER_H as u32
    );
    // The address row's solid paint stops at SOLID_H: the stop sits
    // (SOLID_H − top row 40) DIP into the navbar's gradient.
    assert!(
        html.contains(&format!("{}px", SOLID_H as u32 - 40)),
        "navbar solid stop must sit at SOLID_H − 40 ({} DIP)",
        SOLID_H as u32 - 40
    );
    assert!(
        html.contains("linear-gradient(to bottom, var(--surface), transparent)"),
        "feather fade gradient missing"
    );
    assert!(
        html.contains("linear-gradient(to bottom, var(--feather-shade), transparent 78%)"),
        "feather shade layer must be built from the --feather-shade token"
    );
    assert!(
        !html.contains("rgba(0, 0, 0, 0.22)"),
        "the old hardcoded feather shade must not return"
    );
    // The body is transparent (the controller is too — app.rs), so
    // the window's themed background is the failure color.
    assert!(
        html.contains("background: transparent"),
        "chrome body must be transparent for the feather"
    );
    // The tab strip can actually shrink (flex min-width floor off),
    // so brand + controls are never pushed off at 30 tabs.
    assert!(
        html.contains("min-width: 0; height: 40px"),
        "tab strip must opt out of the flex content floor"
    );
    // Shellwarn overlays the TOP of the chrome — it must never
    // reflow the 86 DIP geometry.
    assert!(
        html.contains("right: 0; top: 0; z-index: 99"),
        "shellwarn must be pinned to the top as an overlay"
    );
    let style = chrome_style_block();
    assert!(
        rule_body(&style, "#topbar").contains("background: var(--surface)"),
        "top row must paint the one material (var(--surface))"
    );
    assert!(
        rule_body(&style, ".tab::before").contains("clip-path: inset(-18px -18px 0 -18px)"),
        "the tab shadow layer must be clipped at the tab's bottom edge"
    );
    assert!(
        style.contains("radial-gradient(circle at 0 0")
            && style.contains("radial-gradient(circle at 100% 0"),
        "the active tab must carry both concave fillet gradients"
    );
}

/// Extract the chrome template's own `<style>` block (the part
/// after the shared-CSS injection token).
fn chrome_style_block() -> String {
    let t = CHROME_TEMPLATE;
    let start = t
        .find("<style>")
        .expect("chrome template has a style block")
        + "<style>".len();
    let end = t.find("</style>").expect("style block closes");
    t[start..end].to_string()
}

/// Remove /* ... */ comments so prose can never trip the scanners.
fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(s) = rest.find("/*") {
        out.push_str(&rest[..s]);
        match rest[s..].find("*/") {
            Some(e) => rest = &rest[s + e + 2..],
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// The declaration body of the FIRST rule matching `selector`.
fn rule_body(css: &str, selector: &str) -> String {
    let clean = strip_comments(css);
    let at = clean
        .find(selector)
        .unwrap_or_else(|| panic!("selector {selector} missing"));
    let open = clean[at..].find('{').expect("rule opens") + at;
    let close = clean[open..].find('}').expect("rule closes") + open;
    clean[open + 1..close].to_string()
}

fn theme_block(palette: &str, mode: &str) -> String {
    let css = assemble_chrome_html();
    let marker = format!("[data-palette=\"{palette}\"][data-theme=\"{mode}\"]");
    let at = css
        .find(&marker)
        .unwrap_or_else(|| panic!("theme block {marker} missing"));
    let open = css[at..].find('{').expect("theme block opens") + at;
    let close = css[open..].find("\n}").expect("theme block closes") + open;
    css[open + 1..close].to_string()
}

/// The alpha component of an `rgba(...)` token value in `block`.
/// Searches for the token's DEFINITION (`--token:`) — a
/// theme block also contains var() REFERENCES to the token (e.g.
/// --neu-focus references --focus-glow) before the definition.
fn rgba_alpha(block: &str, token: &str) -> f64 {
    let definition = format!("{token}:");
    let at = block
        .find(&definition)
        .unwrap_or_else(|| panic!("{token} definition missing"));
    let rest = &block[at..];
    let open = rest.find("rgba(").expect("token value must be rgba()");
    let close = rest.find(')').expect("rgba() closes");
    rest[open + 5..close]
        .rsplit(',')
        .next()
        .expect("alpha component")
        .trim()
        .parse::<f64>()
        .expect("alpha parses")
}

/// Every px literal (and bare 0) in a declaration value.
fn px_literals(value: &str) -> Vec<f64> {
    let chars: Vec<char> = value.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit()
            || (chars[i] == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
        {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let num: f64 = chars[start..i]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(f64::NAN);
            let unit: String = chars[i..].iter().take(2).collect();
            let bare = !chars.get(i).is_some_and(|c| c.is_alphabetic() || *c == '%');
            if unit == "px" || (num == 0.0 && bare) {
                out.push(num);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Every margin/padding/gap in the chrome CSS is drawn from the
/// spacing scale {0, 2, 4, 6, 8, 12, 16}. The single documented
/// exception — #navbar's geometry-derived vertical padding — is
/// pinned exactly, neutralized, and the scan proceeds without
/// it.
#[test]
fn chrome_spacing_stays_on_the_scale() {
    const SCALE: [f64; 7] = [0.0, 2.0, 4.0, 6.0, 8.0, 12.0, 16.0];
    let mut css = strip_comments(&chrome_style_block());
    assert!(
        css.contains("padding: 1px 12px 13px;"),
        "the #navbar geometry padding changed shape"
    );
    css = css.replace("padding: 1px 12px 13px;", "padding: 12px;");
    let props = [
        "margin",
        "margin-top",
        "margin-right",
        "margin-bottom",
        "margin-left",
        "padding",
        "padding-top",
        "padding-right",
        "padding-bottom",
        "padding-left",
        "gap",
        "row-gap",
        "column-gap",
    ];
    let mut checked = 0usize;
    for chunk in css.split([';', '{', '}']) {
        let Some((prop, value)) = chunk.split_once(':') else {
            continue;
        };
        if !props.contains(&prop.trim()) {
            continue;
        }
        for n in px_literals(value) {
            checked += 1;
            assert!(
                SCALE.contains(&n),
                "spacing value {n}px in '{}' is outside the scale {SCALE:?}",
                chunk.trim()
            );
        }
    }
    assert!(checked >= 20, "spacing scan saw too little ({checked})");
}

/// Text selection + caret: selected text in the
/// chrome is themed — the --selection token (an accent
/// tint derived to keep --text at AA in core::themes)
/// behind the theme's own text color, never the platform
/// blue/white — and the address input's caret is the
/// accent. Focus stays the wrap's shadow glow (pinned by
/// address_focus_is_a_shadow_only_glow); these two rules
/// are the rest of the bar's state styling.
#[test]
fn selection_and_caret_are_themed() {
    let html = assemble_chrome_html();
    let sel = rule_body(&html, "::selection");
    assert!(
        sel.contains("background: var(--selection)"),
        "selection background must be the --selection token"
    );
    assert!(
        sel.contains("color: var(--text)"),
        "selected text must keep the theme text color"
    );
    // "#addr {" — the bare "#addr" would match #addr-wrap
    // first (rule_body finds the first occurrence).
    let addr = rule_body(&html, "#addr {");
    assert!(
        addr.contains("caret-color: var(--accent)"),
        "the address caret must be the theme accent"
    );
}

/// The download toast's geometry is a three-party
/// contract, same as the popover's: the CSS declaration,
/// the DL_TOAST_* constants the app sizes the chrome rect
/// with, and this pin must agree. The pill height is the
/// closed form 18px line + 2 × 8px padding.
#[test]
fn download_toast_matches_the_layout_contract() {
    use pico_core::core::layout::{DL_TOAST_H, DL_TOAST_TOP};
    let html = assemble_chrome_html();
    let toast = rule_body(&html, "#dl-toast");
    for decl in [
        "position: fixed",
        "max-width: 360px",
        "border-radius: var(--r-lg)",
        "box-shadow: var(--neu-raised)",
        "padding: 8px 12px",
        "line-height: 18px",
        "cursor: pointer",
    ] {
        assert!(
            toast.contains(decl),
            "#dl-toast lost '{decl}' (the toast geometry is pinned)"
        );
    }
    assert!(
        toast.contains(&format!("top: {}px", DL_TOAST_TOP as i64)),
        "#dl-toast top must equal DL_TOAST_TOP ({DL_TOAST_TOP})"
    );
    assert!(
        toast.contains(&format!("right: {}px", 12)),
        "#dl-toast anchors right like the popover (12px)"
    );
    // The pill's own height is the closed form the app
    // extends the chrome rect for.
    assert_eq!(
        DL_TOAST_H, 34.0,
        "DL_TOAST_H must stay the 18px line + 2x8px padding closed form"
    );
    // The blocked variant leads in the theme's warn color.
    let warn = rule_body(&html, "#dl-toast.warn .dt-lead");
    assert!(warn.contains("color: var(--warn)"));
    // The toast's ids are structural anchors.
    for id in ["dl-toast", "dl-toast-lead", "dl-toast-name"] {
        assert!(
            pico_core::core::assets::REQUIRED_CHROME_IDS.contains(&id),
            "{id} must be a required chrome id"
        );
        assert!(html.contains(&format!("id=\"{id}\"")), "chrome lost #{id}");
    }
}

/// Border-radius values in the chrome come only from the shared
/// --r-* tokens (or 50% for true circles, or 0), and the tokens
/// themselves hold the scale.
#[test]
fn chrome_radii_come_from_the_token_scale() {
    let css = strip_comments(&chrome_style_block());
    let mut checked = 0usize;
    for chunk in css.split([';', '{', '}']) {
        let Some((prop, value)) = chunk.split_once(':') else {
            continue;
        };
        if prop.trim() != "border-radius" {
            continue;
        }
        checked += 1;
        for tok in value.split_whitespace() {
            assert!(
                tok.starts_with("var(--r-") || tok == "50%" || tok == "0" || tok == "inherit",
                "border-radius token '{tok}' is outside the radius system \
                 (var(--r-*) tokens, 50%, 0, or 'inherit' — the tab \
                 shadow layer inherits its tab's radius by design)"
            );
        }
    }
    assert!(checked >= 8, "radius scan saw too little ({checked})");
    for (name, val) in [
        ("--r-sm", "6px"),
        ("--r-md", "8px"),
        ("--r-lg", "14px"),
        ("--r-xl", "18px"),
        ("--r-pill", "999px"),
    ] {
        assert!(
            SHARED_CSS.contains(&format!("{name}: {val}")),
            "radius token {name} missing or changed"
        );
    }
}

/// The input itself never paints a ring (render pass 1 caught
/// the shared :focus-visible shadow doing exactly that inside
/// the pill).
#[test]
fn address_focus_is_a_shadow_only_glow() {
    let html = assemble_chrome_html();
    assert!(
        !html.contains("outline: 2px solid var(--accent)"),
        "the full-alpha focus hoop must not return"
    );
    assert!(
        !html.contains("border: 1px solid transparent"),
        "the pre-allocated focus border must not return"
    );
    let style = chrome_style_block();
    let wrap = rule_body(&style, "#addr-wrap");
    assert!(
        !wrap.contains("border:") && !wrap.contains("border-color"),
        "the address well must carry no border declaration, got: {wrap}"
    );
    assert!(
        wrap.contains("transition: box-shadow 120ms ease"),
        "addr focus must cross-fade its shadow in 120ms"
    );
    let focus = rule_body(&style, "#addr-wrap:focus-within");
    assert!(
        focus.contains(
            "box-shadow: var(--neu-inset), var(--neu-focus-ring), var(--neu-focus), var(--glow)"
        ),
        "focus must layer ring + glow over the resting inset pair, got: {focus}"
    );
    assert!(
        !focus.contains("border"),
        "focus must not introduce a border, got: {focus}"
    );
    // The input never draws its own focus ring — the wrap glow is
    // the address bar's only focus indication.
    let input_focus = rule_body(&style, "#addr:focus-visible");
    assert!(
        input_focus.contains("box-shadow: none"),
        "the address input must suppress its own focus ring, got: {input_focus}"
    );
    for p in pico_core::core::themes::PALETTES {
        for mode in ["light", "dark"] {
            let alpha = rgba_alpha(&theme_block(p.id, mode), "--focus-glow");
            assert!(
                alpha <= 0.18 + f64::EPSILON,
                "{} {mode} focus glow alpha {alpha} exceeds the 0.18 bound",
                p.id
            );
        }
    }
}

/// Icon buttons share one 30x30 box and the --r-md radius;
/// caption buttons are 38 wide; no per-button glyph-size
/// overrides survive; both rows' content starts on the shared 12
/// DIP page inset.
#[test]
fn chrome_controls_share_one_box_and_glyph_size() {
    let style = chrome_style_block();
    for sel in [".nbtn", "#newtab", ".tab .x"] {
        let body = rule_body(&style, sel);
        assert!(
            body.contains("width: 30px") && body.contains("height: 30px"),
            "{sel} must be a uniform 30x30 icon button"
        );
    }
    for sel in [".nbtn", "#newtab"] {
        assert!(
            rule_body(&style, sel).contains("border-radius: var(--r-md)"),
            "{sel} must use the --r-md radius"
        );
    }
    assert!(
        rule_body(&style, ".wbtn").contains("width: 38px"),
        "caption buttons are uniformly 38 DIP wide"
    );
    assert!(
        !style.contains(".wbtn svg") && !style.contains(".x svg"),
        "per-button glyph size overrides (13px/11px) must not return"
    );
    assert!(
        rule_body(&style, "#topbar").contains("padding: 0 0 0 12px"),
        "top row content must start on the 12 DIP page inset"
    );
}

/// The value of one `--token: value;` declaration inside a
/// theme block (trimmed, without the trailing semicolon).
fn token_value(block: &str, token: &str) -> String {
    let at = block
        .find(token)
        .unwrap_or_else(|| panic!("{token} missing from theme block"));
    let rest = &block[at + token.len()..];
    let end = rest.find(';').expect("token declaration ends");
    rest[..end].trim().to_string()
}

/// The --neu-* shadow GEOMETRY moved to the shared :root (it
/// only composes the per-theme tints), and is asserted there
/// once.
#[test]
fn both_themes_define_token_set() {
    for p in pico_core::core::themes::PALETTES {
        for mode in ["light", "dark"] {
            let block = theme_block(p.id, mode);
            for name in pico_core::core::themes::TOKEN_NAMES {
                let tok = format!("{name}:");
                assert!(block.contains(&tok), "{} {mode} is missing {tok}", p.id);
            }
            assert_eq!(
                token_value(&block, "--bg:"),
                token_value(&block, "--surface:"),
                "{} {mode}: --bg and --surface must be ONE material color",
                p.id
            );
        }
    }
    for tok in [
        "--neu-raised:",
        "--neu-raised-sm:",
        "--neu-inset:",
        "--neu-pressed:",
        "--neu-focus:",
        "--neu-focus-ring:",
    ] {
        assert!(
            SHARED_CSS.contains(tok),
            "shared :root is missing the {tok} geometry token"
        );
    }
    // The close hover resolves through the token, never a literal.
    assert!(
        assemble_chrome_html().contains("background: var(--danger)"),
        "close hover must use the --danger token"
    );
}

fn which_node() -> Option<std::path::PathBuf> {
    for cand in ["/usr/bin/node", "/usr/local/bin/node"] {
        let p = std::path::PathBuf::from(cand);
        if p.exists() {
            return Some(p);
        }
    }
    // Fall back to PATH lookup.
    let out = std::process::Command::new("node")
        .arg("--version")
        .output()
        .ok()?;
    if out.status.success() {
        Some(std::path::PathBuf::from("node"))
    } else {
        None
    }
}

/// Extract the start template's own `<style>` block.
fn start_style_block() -> String {
    let t = pico_core::core::assets::START_TEMPLATE;
    let start = t.find("<style>").expect("start template has a style block") + "<style>".len();
    let end = t.find("</style>").expect("style block closes");
    t[start..end].to_string()
}

/// Every CSS source that ships: (name, comment-stripped text).
/// The shared CSS is scanned raw (it holds the token definitions;
/// the scans below only look at `box-shadow` / `border` /
/// `outline` DECLARATIONS, never at custom-property definitions).
fn all_css_sources() -> Vec<(&'static str, String)> {
    vec![
        ("shared", strip_comments(SHARED_CSS)),
        ("chrome", strip_comments(&chrome_style_block())),
        ("start", strip_comments(&start_style_block())),
    ]
}

/// Iterate (property, value) declaration pairs in a CSS text,
/// using the same brace/semicolon chunking as the spacing scan.
fn declarations(css: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for chunk in css.split([';', '{', '}']) {
        let Some((prop, value)) = chunk.split_once(':') else {
            continue;
        };
        out.push((prop.trim().to_string(), value.trim().to_string()));
    }
    out
}

/// Cut the FIRST rule matching `selector` out of a CSS text
/// (selector through its closing brace).
fn remove_rule(css: &str, selector: &str) -> String {
    let Some(at) = css.find(selector) else {
        return css.to_string();
    };
    let open = css[at..].find('{').map(|i| at + i).expect("rule opens");
    let close = css[open..]
        .find('}')
        .map(|i| open + i)
        .expect("rule closes");
    format!("{}{}", &css[..at], &css[close + 1..])
}

/// Cut the `@media (forced-colors: active)` block out of a CSS
/// text (balanced braces). Inside that query the system has
/// forced box-shadow to none, so borders and outlines in
/// system colors are the ONLY way edges, focus and state stay
/// visible; the shadow-only scans below therefore run on the
/// CSS outside it, and a dedicated test pins the block itself.
fn remove_forced_colors(css: &str) -> String {
    let Some(at) = css.find("@media (forced-colors: active)") else {
        return css.to_string();
    };
    let open = css[at..].find('{').map(|i| at + i).expect("block opens");
    let mut depth = 0usize;
    let mut close = None;
    for (i, ch) in css[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close.expect("forced-colors block closes");
    format!("{}{}", &css[..at], &css[close + 1..])
}

/// Every border declaration in the shipped CSS must be the
/// `none` reset — with ONE allowlisted exception: the loading
/// spinner's ring (.tab .spin), a functional progress indicator
/// whose border IS its rendering, removed here by exact
/// selector before the scan. The forced-colors block is cut
/// first (see remove_forced_colors).
#[test]
fn no_border_draws_a_shape_anywhere() {
    for (name, css) in all_css_sources() {
        let css = remove_forced_colors(&css);
        // Remove the allowlisted spinner rule (exact selector).
        if css.contains(".tab .spin") {
            assert!(
                rule_body(&css, ".tab .spin").contains("border: 2px solid"),
                "the spinner exception must be the rule we think it is"
            );
        }
        let css = remove_rule(&css, ".tab .spin");
        for (prop, value) in declarations(&css) {
            let is_border = prop == "border"
                || (prop.starts_with("border-")
                    && !prop.starts_with("border-radius")
                    && prop != "border-image");
            if !is_border {
                continue;
            }
            assert!(
                value == "none" || value == "0",
                "{name}: border declaration '{prop}: {value}' draws a shape — \
                 controls are shaped by shadow only"
            );
        }
    }
}

/// The two GLOW tokens are the second sanctioned shadow
/// vocabulary — the accent layer the glow contract sites compose
/// over the neumorphic base.
#[test]
fn every_box_shadow_references_a_neu_token() {
    let mut checked = 0usize;
    for (name, css) in all_css_sources() {
        for (prop, value) in declarations(&css) {
            if prop != "box-shadow" {
                continue;
            }
            checked += 1;
            // `none !important` is the print block killing
            // every shadow on paper; still no shadow.
            if value == "none" || value == "none !important" {
                continue;
            }
            for term in value.split(',') {
                // Focus rings carry !important (cascade pin
                // below); the token check is about the term.
                let term = term.trim().trim_end_matches("!important").trim();
                assert!(
                    (term.starts_with("var(--neu-")
                        || term == "var(--glow)"
                        || term == "var(--glow-soft)")
                        && term.ends_with(')'),
                    "{name}: box-shadow term '{term}' is not a sanctioned token reference"
                );
            }
        }
    }
    assert!(
        checked >= 15,
        "shadow scan saw too few declarations ({checked})"
    );
}

/// Cascade-aware focus pin: the shared bare `:focus-visible`
/// ring is `!important` (it loses on specificity to every
/// resting-shadow page rule otherwise), so EVERY page rule
/// that paints or suppresses a focus shadow must carry
/// `!important` too — an intentional layered ring without it
/// would be flattened to the bare ring, and a suppression
/// without it would stop suppressing.
#[test]
fn focus_visible_shadows_win_the_cascade() {
    fn style_of(template: &str) -> String {
        let start = template.find("<style>").expect("style block") + "<style>".len();
        let end = template.find("</style>").expect("style closes");
        strip_comments(&template[start..end])
    }
    let shared = strip_comments(SHARED_CSS);
    let global = rule_body(&shared, ":focus-visible");
    assert!(
        global.contains("box-shadow: var(--neu-focus-ring) !important"),
        "shared ring must be !important, got: {global}"
    );
    let mut checked = 0usize;
    for (name, css) in [
        ("shared", shared),
        ("chrome", style_of(CHROME_TEMPLATE)),
        ("start", style_of(START_TEMPLATE)),
        ("downloads", style_of(DOWNLOADS_TEMPLATE)),
        ("history", style_of(HISTORY_TEMPLATE)),
    ] {
        // Walk rules: selector chunk, then body chunk.
        let mut rest = css.as_str();
        while let Some(open) = rest.find('{') {
            let selector = &rest[..open];
            let Some(close) = rest[open..].find('}') else {
                break;
            };
            let body = &rest[open + 1..open + close];
            if selector.contains(":focus-visible") && body.contains("box-shadow:") {
                checked += 1;
                for decl in body.split(';') {
                    let decl = decl.trim();
                    if decl.starts_with("box-shadow:") {
                        assert!(
                            decl.ends_with("!important"),
                            "{name}: focus shadow must carry !important to beat \
                             the shared ring: {selector} {{ {decl} }}"
                        );
                    }
                }
            }
            rest = &rest[open + close + 1..];
        }
    }
    assert!(checked >= 20, "focus scan saw too little ({checked})");
    // The two suppressions, by name.
    let chrome = style_of(CHROME_TEMPLATE);
    for sel in ["#addr:focus-visible", "#tabsearch-input:focus-visible"] {
        assert!(
            rule_body(&chrome, sel).contains("box-shadow: none !important"),
            "{sel} suppression must be !important"
        );
    }
}

/// Permission card + tab-key + notice/aria pins from the
/// regression audit: #perm-text clamps inside the 160 cap
/// with the full origin on the title, tab keydown vetoes
/// modifier chords, the error bar yields to a shell notice,
/// and badge/zoom accessible names carry their counts.
#[test]
fn shell_overlay_audit_pins() {
    let chrome = assemble_chrome_html();
    let style = chrome_style_block();
    let perm = rule_body(&style, "#perm-text");
    assert!(perm.contains("-webkit-line-clamp: 4"), "perm clamp: {perm}");
    assert!(
        rule_body(&style, "#permprompt").contains("max-height: 160px"),
        "permission card cap stays 160"
    );
    assert!(chrome.contains("permText.title = String(s.permission.origin"));
    assert!(chrome.contains("if (ev.altKey || ev.ctrlKey || ev.metaKey) return;"));
    assert!(chrome.contains("!ev.shiftKey && ev.key === \"Delete\""));
    assert!(chrome.contains("ev.shiftKey && ev.key === \"F10\""));
    assert!(chrome.contains("if (s.activeError && !s.shellNotice)"));
    assert!(chrome.contains("zi.setAttribute(\"aria-label\", zi.title)"));
    assert!(chrome.contains("badge.setAttribute(\"aria-label\", badge.title)"));
    assert!(chrome.contains("failBadge.setAttribute(\"aria-label\""));
    // The maximize/restore control names the action the
    // snapshot's maximized state implies, never one static
    // label for both states.
    assert!(chrome.contains("s.maximized ? \"Restore\" : \"Maximize\""));
    assert!(!chrome.contains("Maximize or restore"));
    // Focus restore verifies the landing: a return target
    // inside a surface that closed first (help under a
    // permission prompt) is hidden, focus() on it is a
    // no-op, and the fallback chain must catch that
    // instead of stranding focus on <body>.
    assert!(chrome.contains("document.activeElement === cand"));
    assert!(chrome.contains("preInertFocus"));
}

#[test]
fn focus_treatment_uses_no_outline() {
    for (name, css) in all_css_sources() {
        // Outside forced colors, where the shadow ring is gone
        // and an outline is the only focus indicator left.
        let css = remove_forced_colors(&css);
        for (prop, value) in declarations(&css) {
            if prop == "outline" {
                assert_eq!(value, "none", "{name}: outline must be none, got '{value}'");
            }
            assert!(
                prop != "outline-offset",
                "{name}: outline-offset is an outline-era leftover"
            );
        }
    }
}

/// Windows contrast themes force box-shadow to none, which
/// would erase every control edge, the focus ring and the
/// pressed/selected state. The shared sheet and the chrome
/// must each carry a forced-colors block restoring those
/// affordances in system colors — and those system colors
/// must not leak into the normal themes.
#[test]
fn forced_colors_restore_shadow_only_affordances() {
    let shared = strip_comments(SHARED_CSS);
    let chrome = strip_comments(&chrome_style_block());
    for (name, css) in [("shared", &shared), ("chrome", &chrome)] {
        assert!(
            css.contains("@media (forced-colors: active)"),
            "{name}: forced-colors block missing"
        );
        let outside = remove_forced_colors(css);
        for sys in ["ButtonBorder", "Highlight"] {
            assert!(
                !outside.contains(sys),
                "{name}: system color {sys} leaked outside forced colors"
            );
        }
    }
    // Generic affordances live in the shared sheet so every
    // page (chrome, start, history, downloads) gets them.
    for needle in [
        "border: 1px solid ButtonBorder",
        ":focus-visible",
        "outline: 2px solid Highlight",
        "[aria-pressed=\"true\"]",
        "[aria-selected=\"true\"]",
    ] {
        assert!(
            shared.contains(needle),
            "shared forced-colors lost {needle}"
        );
    }
    // Chrome-only surfaces and keyboard-selected rows.
    for needle in [".sug-row.sel", ".ts-row.sel", ".panel", "#suggest"] {
        let at = chrome
            .find("@media (forced-colors: active)")
            .expect("chrome block present");
        assert!(
            chrome[at..].contains(needle),
            "chrome forced-colors lost {needle}"
        );
    }
}

/// A higher-contrast system preference lifts the faintest
/// text tier and the inset line to muted strength in the
/// shared sheet (every page), by token remap only — and the
/// selector must outrank the generated theme blocks, which
/// are appended after the shared sheet, or the remap would
/// silently lose the cascade.
#[test]
fn prefers_contrast_more_lifts_the_faintest_tier() {
    let shared = strip_comments(SHARED_CSS);
    assert_eq!(
        shared.matches("@media (prefers-contrast: more)").count(),
        1,
        "exactly one prefers-contrast block"
    );
    for needle in [
        ":root[data-palette][data-theme]",
        "--faint: var(--muted);",
        "--inset-line: var(--muted);",
    ] {
        assert!(
            shared.contains(needle),
            "prefers-contrast block lost {needle}"
        );
    }
}

/// Printing Pico's own pages: paper cannot click and
/// browsers drop backgrounds, so a dark theme would print
/// light text on a white sheet with search boxes and buttons
/// in the way. The shared sheet must carry one print block
/// remapping tokens to the system paper colors (selector
/// outranking the generated theme blocks), hiding controls,
/// and forcing off-screen rows to render — and those paper
/// colors must not leak into the screen themes.
#[test]
fn print_pages_use_paper_colors_and_hide_controls() {
    let shared = strip_comments(SHARED_CSS);
    assert_eq!(
        shared.matches("@media print").count(),
        1,
        "exactly one print block"
    );
    let at = shared.find("@media print").expect("print block present");
    for needle in [
        ":root[data-palette][data-theme]",
        "--bg: Canvas;",
        "--text: CanvasText;",
        "--neu-raised: none;",
        "button, input, textarea, select",
        "display: none !important;",
        "content-visibility: visible !important;",
        "break-inside: avoid;",
    ] {
        assert!(shared[at..].contains(needle), "print block lost {needle}");
    }
    for paper in ["Canvas", "CanvasText"] {
        assert!(
            !shared[..at].contains(paper),
            "paper color {paper} leaked outside print"
        );
    }
}

/// The F1 shortcuts help must list the chords the shell
/// actually binds (chrome keydown + the content-focus
/// accelerator table share this list), open and close over
/// IPC, and keep the support contact visible. A chord
/// renamed in the handlers without updating the help —
/// or the help losing its wiring — fails here.
#[test]
fn shortcuts_help_lists_the_bound_chords() {
    let html = assemble_chrome_html();
    for needle in [
        "id=\"helppanel\"",
        "id=\"help-close\"",
        "id=\"help-diagnostics\"",
        "id=\"help-search-input\"",
        "id=\"help-empty\"",
        "filterHelp",
        "Search shortcuts",
        "Copy diagnostics",
        "Keyboard shortcuts",
        "<kbd>Ctrl+T</kbd>",
        "<kbd>Ctrl+Shift+T</kbd>",
        "<kbd>Ctrl+Shift+A</kbd>",
        "<kbd>Alt+Shift+D</kbd>",
        "Duplicate tab",
        "Middle-click a tab to close it",
        "Scroll the wheel over the tab strip",
        r#"sendTab({ action: "duplicate", tab: state.active })"#,
        "<kbd>Ctrl+L</kbd>",
        "<kbd>Ctrl+F</kbd>",
        "<kbd>Ctrl+D</kbd>",
        "<kbd>Ctrl+H</kbd>",
        "<kbd>Ctrl+J</kbd>",
        "<kbd>Ctrl+Shift+R</kbd>",
        "<kbd>Ctrl+Shift+S</kbd>",
        "<kbd>F11</kbd>",
        "<kbd>F1</kbd>",
        "@AskKawaBot",
        "help_open",
        "help_close",
        "diagnostics_copy",
        "s.helpOpen",
    ] {
        assert!(html.contains(needle), "shortcuts help lost {needle}");
    }
    // The geometry contract: the card's CSS cap is the
    // layout module's HELP_MAX_H, at the shared anchor.
    assert_eq!(pico_core::core::layout::HELP_MAX_H, 500.0);
    assert!(
        html.contains("#helppanel {")
            && html.contains("top: 80px")
            && html.contains("max-height: min(500px, calc(100vh - 90px))"),
        "help card geometry drifted from core::layout"
    );
}

/// The update surfaces: the help panel's Updates row above
/// the support footer, the centered dialog cloned from the
/// help card, and the notice pill. Every control emits a
/// payload-free update verb, notes render as text only,
/// and the dialog geometry matches core::layout.
#[test]
fn update_surfaces_are_wired() {
    let html = assemble_chrome_html();
    for id in [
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
    ] {
        assert!(
            REQUIRED_CHROME_IDS.contains(&id),
            "update control #{id} missing from the required census"
        );
        assert!(html.contains(&format!("id=\"{id}\"")), "chrome lost #{id}");
    }
    for needle in [
        "Check for updates",
        "Check automatically",
        "Install update",
        "Restart to update",
        "View release",
        "Update available",
        "update_check",
        "update_install",
        "update_restart",
        "update_dismiss",
        "update_auto_toggle",
        "update_open",
        "update_close",
        "update_cancel",
        "update_view_release",
        "s.update",
        "renderUpdate",
        "renderUpdateNotes",
        "aria-live=\"polite\"",
        "role=\"progressbar\"",
        "aria-modal=\"true\"",
    ] {
        assert!(html.contains(needle), "update surfaces lost {needle}");
    }
    // The Updates row sits above the support footer, and
    // the support contact stays.
    let updates_at = html.find("id=\"help-updates\"").expect("updates row");
    let foot_at = html.find("id=\"help-foot\"").expect("help footer");
    assert!(
        updates_at < foot_at,
        "Updates row must sit above the footer"
    );
    assert!(html.contains("@AskKawaBot"), "support contact lost");
    // Notes are DOM text, never markup: the notes renderer
    // must not assign innerHTML.
    let notes_fn = html
        .split("function renderUpdateNotes")
        .nth(1)
        .expect("notes renderer")
        .split("function renderUpdate(")
        .next()
        .expect("notes renderer body");
    assert!(
        !notes_fn.contains("innerHTML"),
        "release notes must render as text only"
    );
    assert!(notes_fn.contains("textContent") || notes_fn.contains("createTextNode"));
    // The geometry contract: the dialog's CSS cap is the
    // layout module's UPDATE_DIALOG_MAX_H, same anchor.
    assert_eq!(pico_core::core::layout::UPDATE_DIALOG_MAX_H, 520.0);
    assert!(
        html.contains("#updatepanel {")
            && html.contains("max-height: min(520px, calc(100vh - 90px))"),
        "update dialog geometry drifted from core::layout"
    );
    // Token-only styling for the new surfaces: no hex
    // colors in their CSS block.
    let css = html
        .split("#help-updates {")
        .nth(1)
        .expect("update css")
        .split("#sitepanel {")
        .next()
        .expect("update css block");
    // Id selectors only: a '#' must start an id name,
    // never a hex color (digit-led).
    for (pos, _) in css.match_indices('#') {
        let next = css[pos + 1..].chars().next().unwrap_or(' ');
        assert!(
            !next.is_ascii_digit(),
            "hard-coded color in update CSS near: {}",
            &css[pos..css.len().min(pos + 24)]
        );
    }
}

/// The runtime RGBA is exactly
/// 64x64x4; the .ico the resource compiler consumed is a real
/// multi-frame ICO of PNG-compressed images; and the .rc that
/// produced the checked-in .res names ONLY an icon — no
/// manifest, no version info, nothing else to give an
/// activation context.
#[test]
fn icon_assets_are_well_formed() {
    use pico_core::core::assets::{ICON_RGBA_64, ICON_SIZE};
    assert_eq!(ICON_SIZE, 64);
    assert_eq!(
        ICON_RGBA_64.len(),
        64 * 64 * 4,
        "runtime icon must be raw 64x64 RGBA"
    );
    // The mark is not a blank tile: some pixels are opaque.
    assert!(
        ICON_RGBA_64.chunks(4).any(|px| px[3] == 255),
        "icon has no opaque pixels"
    );
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ico = std::fs::read(root.join("assets/pico.ico")).expect("pico.ico checked in");
    assert_eq!(&ico[0..4], &[0, 0, 1, 0], "ICO magic (reserved, type=icon)");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert_eq!(count, 8, "ICO must carry 8 frames (16..256)");
    // The first frame's data is a PNG (all frames are).
    // ICONDIRENTRY: 4 one-byte fields, 2 u16s, then
    // dwBytesInRes (+8) and dwImageOffset (+12).
    let size = u32::from_le_bytes([ico[6 + 8], ico[6 + 9], ico[6 + 10], ico[6 + 11]]);
    let off = u32::from_le_bytes([ico[6 + 12], ico[6 + 13], ico[6 + 14], ico[6 + 15]]) as usize;
    assert!(size > 8 && off + (size as usize) <= ico.len());
    assert_eq!(
        &ico[off..off + 4],
        &[0x89, b'P', b'N', b'G'],
        "ICO frames must be PNG-compressed"
    );
    let rc = std::fs::read_to_string(root.join("assets/pico.rc")).expect("pico.rc checked in");
    assert!(rc.contains("ICON"), "the .rc must declare the icon");
    assert!(
        !rc.contains("MANIFEST") && !rc.contains("VERSIONINFO") && !rc.contains("RT_MANIFEST"),
        "the .rc must contain NOTHING but the icon"
    );
}

#[test]
fn start_page_layout_and_recents_controls() {
    let html = assemble_start_html("{}");
    let at = |needle: &str| {
        html.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing"))
    };
    let hero = at("class=\"hero\"");
    let services = at("id=\"services\"");
    let recents = at("id=\"recents\"");
    let footer = at("class=\"footer\"");
    assert!(
        hero < services && services < recents && recents < footer,
        "section order must be hero < services < recents < footer"
    );
    // The drop hint rides with the file-opening cluster (after
    // the recents list), not in the hero.
    let hint = at("or drop an HTML file anywhere");
    assert!(
        hint > recents && hint < footer,
        "drop hint must sit with the recents/actions cluster"
    );
    assert!(
        !html[hero..services].contains("drop an HTML file"),
        "the hero must not carry the drop hint anymore"
    );
    // The byline lives in the footer zone now.
    let byline = at("class=\"byline\"");
    assert!(byline > footer, "the byline must be inside the footer zone");
    for id in [
        "recents-head",
        "recents-count",
        "recents-vis",
        "recents-clear",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "recents control #{id} missing"
        );
    }
    assert!(html.contains("href=\"pico://recents-visibility/hide\""));
    assert!(html.contains("href=\"pico://recents-clear\""));
    // The page posts the three new action kinds.
    for kind in ["recent-remove", "recents-clear", "recents-visibility"] {
        assert!(
            html.contains(kind),
            "start page must post the {kind} action"
        );
    }
    assert!(
        html.contains("__picoSetRecentsHidden"),
        "hidden-state push hook missing"
    );
}

/// The six user-supplied hexes ARE the two materials: dark is
/// built on the near-black violet, light is its mirror on the
/// pale lavender, and the accents are the palette's own steps.
/// These pins make a future theme edit argue with the test
/// suite before it argues with the user's screenshot.
#[test]
fn palette_materials_and_accents() {
    let dark = theme_block("violet", "dark");
    assert_eq!(token_value(&dark, "--bg:"), "#0E0B1D");
    assert_eq!(token_value(&dark, "--surface:"), "#0E0B1D");
    assert_eq!(token_value(&dark, "--text:"), "#C9C2E3");
    assert_eq!(token_value(&dark, "--accent:"), "#8B7CC7");
    let light = theme_block("violet", "light");
    assert_eq!(token_value(&light, "--bg:"), "#D9D4EB");
    assert_eq!(token_value(&light, "--surface:"), "#D9D4EB");
    assert_eq!(token_value(&light, "--text:"), "#0E0B1D");
    assert_eq!(token_value(&light, "--accent:"), "#5A3B8C");
}

/// Derivation equality: every generated block
/// in the shipped pages carries EXACTLY the values
/// core::themes::derive computes — the derivation is re-run
/// here from the table, so a hand-edit to a shipped value (or
/// a derivation change that skips the pages) fails loudly.
/// This is the per-theme purity law: a shipped color is a
/// palette hex or a documented derivation OF one, by
/// construction.
#[test]
fn generated_blocks_equal_the_derivation() {
    for p in pico_core::core::themes::PALETTES {
        for (mode, dark) in [("dark", true), ("light", false)] {
            let block = theme_block(p.id, mode);
            for (name, value) in pico_core::core::themes::derive(p, dark) {
                assert_eq!(
                    token_value(&block, &format!("{name}:")),
                    value,
                    "{} {mode} {name} differs from the derivation",
                    p.id
                );
            }
        }
    }
}

#[test]
fn palette_purity_no_old_hexes() {
    let chrome = assemble_chrome_html();
    let start = assemble_start_html("{}");
    for (name, text) in [
        ("shared css", SHARED_CSS),
        ("chrome", chrome.as_str()),
        ("start", start.as_str()),
    ] {
        let lower = text.to_lowercase();
        for old in ["#212429", "#e6e9ef", "#2e5f8a", "#93b8e6", "#dde3ec"] {
            assert!(
                !lower.contains(old),
                "{name} still carries the old palette hex {old}"
            );
        }
    }
    // Generalized literal scan.
    let mut allowed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for p in pico_core::core::themes::PALETTES {
        for s in p.slots {
            allowed.insert(s.to_lowercase());
        }
        for dark in [true, false] {
            for (_, v) in pico_core::core::themes::derive(p, dark) {
                let vl = v.to_lowercase();
                if vl.starts_with('#') {
                    allowed.insert(vl);
                }
            }
        }
    }
    for c in [
        "#ffffff", "#fff", "#000000", "#b3261e", "#229ed9", "#ff0033",
    ] {
        allowed.insert(c.to_string());
    }
    // Scan DECLARATION VALUES only — selectors are full of id
    // references (#addr, #back) that are not colors, and
    // comments are stripped first (a comment's colon otherwise
    // glues the next selector into a fake "value").
    for (name, css) in [
        ("chrome", chrome_style_block()),
        ("start", start_style_block()),
    ] {
        for (_, value) in declarations(&strip_comments(&css)) {
            let lower = value.to_lowercase();
            let bytes = lower.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'#' {
                    let mut j = i + 1;
                    while j < bytes.len() && (bytes[j] as char).is_ascii_hexdigit() {
                        j += 1;
                    }
                    let lit = &lower[i..j];
                    if lit.len() == 4 || lit.len() == 7 {
                        assert!(
                            allowed.contains(lit),
                            "{name} carries unaccounted color literal {lit}"
                        );
                    }
                    i = j;
                } else {
                    i += 1;
                }
            }
        }
    }
}

/// Glow contract: the --glow layer appears at
/// EXACTLY the approved sites and nowhere else — the address
/// bar when focused, the active tab's top edge, the brand
/// mark, icon buttons on hover, the filter/teleport/palette
/// buttons in their active state, the picker cards, the
/// start page's primary cards on hover, the
/// savings band's tiles on hover, the Downloads
/// button while its panel is open, and the 0.44 surfaces'
/// hover/focus/latch states. Resting surfaces never
/// glow (that would kill the material).
#[test]
fn glow_lives_only_at_the_approved_sites() {
    let style = chrome_style_block();
    for sel in [
        "#addr-wrap:focus-within",
        ".nbtn:hover",
        "#newtab:hover",
        "#dl-add-url:focus-visible",
        "#tpanel .tp-url:focus-visible",
        "#dl-add-btn:hover",
        "#dl-toast:hover",
        "#shield[aria-pressed=\"true\"]",
        "#lite[aria-pressed=\"true\"]",
        "#teleport[aria-expanded=\"true\"]",
        "#palette[aria-expanded=\"true\"]",
        "#downloads[aria-expanded=\"true\"]",
        ".pcard:hover",
        ".pcard[aria-pressed=\"true\"]",
        "#help-diagnostics:hover",
    ] {
        let body = rule_body(&style, sel);
        assert!(
            body.contains("var(--glow"),
            "approved glow site {sel} lost its glow, got: {body}"
        );
    }
    for sel in [".brand .dot", ".tab[aria-selected=\"true\"]::before"] {
        let body = rule_body(&style, sel);
        assert!(
            body.contains("var(--glow-soft"),
            "approved soft-glow site {sel} lost its glow, got: {body}"
        );
    }
    let start = start_style_block();
    assert!(
        rule_body(&start, ".card:hover").contains("var(--glow)"),
        "start cards must glow on hover"
    );
    assert!(
        !start.contains(".stat-tile:hover"),
        "savings tiles have no hover state (they are not clickable, and a selection fill under faint text fails contrast)"
    );
    // Total census across both pages' local styles: the sites
    // above and nothing else. (The generated theme blocks
    // DEFINE --glow; they never reference var(--glow).)
    let total = style.matches("var(--glow").count() + start.matches("var(--glow").count();
    // 30 chrome + 1 start: the original set plus the 0.44
    // surfaces' hover/focus/latch glows (find bar, tab search,
    // site panel latches + zoom stepper, permission prompt,
    // zoom indicator, site button, help diagnostics button)
    // and the update surfaces' three (notes focus, dialog
    // button hover, dialog/help button focus) — the .nbtn
    // pattern, still never a resting surface.
    assert_eq!(
        total, 31,
        "glow reference count drifted from the approved set (30 chrome + 1 start)"
    );
}

/// Rearrangement contract: the address row's
/// controls stand in the cluster order — navigation left
/// of the bar, filters right of it, send/appearance last —
/// separated by groove markers, and the counter badges
/// collapse before anything can overflow at min width.
#[test]
fn navbar_clusters_stand_in_order() {
    let html = assemble_chrome_html();
    let nav_at = html.find("id=\"navbar\"").expect("navbar exists");
    let nav = &html[nav_at..];
    let order = [
        "id=\"back\"",
        "id=\"fwd\"",
        "id=\"reload\"",
        "id=\"home\"",
        "id=\"openfile\"",
        "id=\"addr\"",
        "id=\"shield\"",
        "id=\"lite\"",
        "id=\"teleport\"",
        "id=\"palette\"",
        "id=\"theme\"",
    ];
    let mut last = 0usize;
    for (i, id) in order.iter().enumerate() {
        let at = nav
            .find(id)
            .unwrap_or_else(|| panic!("{id} missing from navbar"));
        assert!(i == 0 || at > last, "{id} stands out of the cluster order");
        last = at;
    }
    assert_eq!(
        nav.matches("class=\"vsep\"").count(),
        3,
        "the navbar needs its three groove separators"
    );
    let style = chrome_style_block();
    assert!(
        style.contains("@media (max-width: 1150px)")
            && style.contains(".badges .badge { display: none !important; }"),
        "counter badges must collapse to icon-only before overflow"
    );
    assert!(
        style.contains("@media (max-width: 820px)"),
        "the brand byline yields at min width"
    );
}

/// The shared sheet carries the [hidden] guard, the
/// palette-dot ring token and the scrollbar tokens; the
/// chrome's three panels share the extracted .panel base
/// hung at the one 80px anchor.
#[test]
fn shared_sheet_and_panel_base_pins() {
    assert!(
        SHARED_CSS.contains("[hidden] { display: none !important; }"),
        "the shared sheet must carry the [hidden] guard"
    );
    assert!(
        SHARED_CSS.contains("--neu-pdot-ring: inset 0 0 0 1px rgba(128,128,128,.45);"),
        "the palette-dot ring token must live in the shared sheet's :root"
    );
    assert!(
        SHARED_CSS.contains("::-webkit-scrollbar-thumb { background: var(--faint);"),
        "the shared sheet must carry the scrollbar token styling"
    );
    let style = chrome_style_block();
    assert!(
        !style.contains("--neu-pdot-ring:"),
        "the ring token definition must not stay in the chrome page"
    );
    for sel in [".panel {", ".panel-head {", ".panel-title {", ".panel-x {"] {
        assert!(style.contains(sel), "shared panel base lost {sel}");
    }
    let html = assemble_chrome_html();
    for id in ["ppanel", "dpanel", "tpanel"] {
        assert!(
            html.contains(&format!("class=\"panel\" id=\"{id}\"")),
            "#{id} must carry the shared panel class"
        );
    }
    // One anchor top for every top-hung overlay (layout.rs agrees).
    assert!(style.contains("#suggest {\n  position: fixed; top: 80px;"));
    assert!(rule_body(&style, "#dpanel").contains("top: 80px"));
    assert!(rule_body(&style, "#dl-toast").contains("top: 80px"));
}

#[test]
fn round3_strip_and_chrome_pins() {
    let style = chrome_style_block();
    // The strip owns the middle space (flex: 1 1 auto): a
    // shrink-to-fit strip sizes from tab CONTENT, not the
    // 200px flex-basis, and squeezed every tab to ~129px.
    assert!(
        rule_body(&style, "#tabstrip").contains("flex: 1 1 auto"),
        "#tabstrip must own the middle space (flex: 1 1 auto) so tabs keep their 200px basis"
    );
    assert!(
        rule_body(&style, ".tab {").contains("flex: 0 1 200px"),
        ".tab must prefer its 200px basis (flex: 0 1 200px)"
    );
    assert!(
        rule_body(&style, ".win-controls").contains("margin-left: auto"),
        ".win-controls must carry margin-left: auto so the cluster stays flush right"
    );
    assert!(
        rule_body(&style, "#tabstrip").contains("padding: 0 12px"),
        "#tabstrip horizontal padding must be 0 12px so edge fillets are not clipped"
    );
    assert!(
        rule_body(&style, "\n.badge {").contains("line-height: 13px"),
        ".badge must pin line-height: 13px"
    );
    assert!(
        rule_body(&style, ".dl-fail-badge {").contains("line-height: 13px"),
        ".dl-fail-badge must pin line-height: 13px"
    );
    let html = assemble_chrome_html();
    assert!(
        html.contains("tabstrip.addEventListener(\"wheel\""),
        "the tab strip must carry a wheel handler"
    );
    assert!(
        html.contains("ev.deltaX !== 0") && html.contains("tabstrip.scrollLeft += ev.deltaY"),
        "the wheel handler must translate vertical wheel deltas into strip scrolling"
    );
    assert!(
        html.contains("title=\"Start page (Alt+Home)\""),
        "the Home button tooltip must advertise Alt+Home"
    );
}

/// Every script Pico injects into web pages (the Shield's scriptlet,
/// cosmetic and collapse layers, the Lite gate, the navigation
/// observer) must parse, compiled from the real-shaped synthetic
/// filter lists. Skipped when node is not installed.
#[test]
fn injected_page_scripts_parse_under_node() {
    use pico_core::core::{filterpipe, ipc, shield::ShieldEngine};
    let Some(node) = which_node() else { return };
    let lists = [
        include_str!("fixtures/easylist-synthetic.txt"),
        include_str!("fixtures/easyprivacy-synthetic.txt"),
        include_str!("fixtures/ublock-filters-synthetic.txt"),
        include_str!("fixtures/ublock-privacy-synthetic.txt"),
    ];
    let engine = ShieldEngine::compile(&lists);
    let (document, _) = engine.build_document_script(344_000, 344_000);
    let (cosmetic, _, _) = engine.build_cosmetic_script(344_000);
    let scripts = [
        ("document", document),
        ("cosmetic", cosmetic),
        ("collapse", filterpipe::COLLAPSE_RUNTIME.to_string()),
        ("lite-gate", filterpipe::LITE_GATE_RUNTIME.to_string()),
        ("lite-document", filterpipe::lite_document_script()),
        ("nav-observer", ipc::NAV_OBSERVER_SCRIPT.to_string()),
    ];
    for (name, script) in scripts {
        assert!(!script.trim().is_empty(), "{name} script is empty");
        let path =
            std::env::temp_dir().join(format!("pico-inject-{name}-{}.js", std::process::id()));
        std::fs::write(&path, &script).expect("write temp script");
        let out = std::process::Command::new(&node)
            .arg("--check")
            .arg(&path)
            .output()
            .expect("run node --check");
        let _ = std::fs::remove_file(&path);
        assert!(
            out.status.success(),
            "node --check failed for the {name} script: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// The chrome keydown handler must test the SHIFT variants of a
/// Ctrl chord BEFORE the plain one, or the plain branch swallows
/// them. `Ctrl+Shift+W` (close window) and `Ctrl+Shift+R`
/// (reader) sat AFTER their plain `Ctrl+W` / `Ctrl+R` branches
/// in the same `else if` chain, so they were dead code in
/// chrome focus — the browser closed a tab instead of the
/// window and reloaded instead of entering reader mode.
/// (`Ctrl+Shift+O` already preceded `Ctrl+O`.) Plain branches
/// refuse Shift/Alt and Shift branches refuse Alt, matching
/// the content-focus forwarder's exact-chord semantics, so an
/// AltGr keystroke (Ctrl+Alt on some layouts) can never fire a
/// chord while typing. This test pins the ordering and the
/// refusals so a future edit cannot re-break them.
#[test]
fn chrome_chords_test_shift_before_plain() {
    let html = assemble_chrome_html();
    let pos = |needle: &str| {
        html.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from chrome html"))
    };
    // Ctrl+Shift+W must be tested before Ctrl+W.
    assert!(
        pos("ev.shiftKey && !ev.altKey && (ev.key === \"w\" || ev.key === \"W\")")
            < pos("!ev.shiftKey && !ev.altKey && (ev.key === \"w\" || ev.key === \"W\")"),
        "Ctrl+Shift+W must precede Ctrl+W or it is shadowed"
    );
    // Ctrl+Shift+O must be tested before Ctrl+O.
    assert!(
        pos("ev.shiftKey && !ev.altKey && (ev.key === \"o\" || ev.key === \"O\")")
            < pos("!ev.shiftKey && !ev.altKey && (ev.key === \"o\" || ev.key === \"O\")"),
        "Ctrl+Shift+O must precede Ctrl+O or it is shadowed"
    );
    // Ctrl+Shift+R must be tested before Ctrl+R.
    assert!(
        pos("ev.shiftKey && !ev.altKey && (ev.key === \"r\" || ev.key === \"R\")")
            < pos("!ev.shiftKey && !ev.altKey && (ev.key === \"r\" || ev.key === \"R\")"),
        "Ctrl+Shift+R must precede Ctrl+R or it is shadowed"
    );
    // The plain branches must refuse Shift and Alt.
    for key in ["t", "w", "l", "r", "j", "d", "h", "f", "p", "n", "o", "u"] {
        let upper = key.to_uppercase();
        let plain = format!(
            "!ev.shiftKey && !ev.altKey && (ev.key === \"{key}\" || ev.key === \"{upper}\")"
        );
        assert!(
            html.contains(&plain),
            "plain Ctrl+{key} branch must refuse Shift/Alt: {plain}"
        );
    }
    // Non-letter plain chords refuse Alt too (Shift stays
    // allowed where the key value already encodes it: zoom
    // `+`, digits on layouts that shift for them).
    for needle in [
        "!ev.altKey && ev.key === \"Tab\"",
        "!ev.altKey && (ev.key === \"+\" || ev.key === \"=\")",
        "!ev.altKey && ev.key === \"-\"",
        "!ev.altKey && ev.key === \"0\"",
        "!ev.altKey && ev.key >= \"1\" && ev.key <= \"9\"",
        "!ev.altKey && ev.key === \"PageDown\"",
        "!ev.altKey && ev.key === \"PageUp\"",
        // F11 is the bare key only, as in content focus.
        "!mod && !ev.shiftKey && !ev.altKey && ev.key === \"F11\"",
        // Alt+Arrow/Home navigation requires Ctrl and Shift
        // NOT down (Alt+Shift+Arrow is word selection).
        "ev.altKey && !ev.shiftKey && !mod && ev.key === \"ArrowLeft\"",
        "ev.altKey && !ev.shiftKey && !mod && ev.key === \"ArrowRight\"",
        "ev.altKey && !ev.shiftKey && !mod && ev.key === \"Home\"",
    ] {
        assert!(html.contains(needle), "chord guard missing: {needle}");
    }
}

/// Notice/panel honesty pins: a blocked popup opens only
/// from the pill click (popup_open), never from the dismiss
/// verb expiry and panel-open retirement send; successes
/// render the check, not the warning triangle; the download
/// toast click opens Downloads as its title says; closed
/// tab-search rows reopen their own entry by id; the site
/// panel renders an explicit no-site state; the answer row
/// starts selected; the theme tooltip names the real next
/// state; permission answers echo the prompt token.
#[test]
fn chrome_notice_and_panel_honesty_pins() {
    let html = assemble_chrome_html();
    for needle in [
        "send({ t: \"popup_open\" })",
        "shellNoticeKind === \"popup\"",
        "send({ t: \"shell_notice_dismiss\" })",
        "shellNotice.success",
        "toast.classList.toggle(\"warn\", !shellNotice.success)",
        "sendDl({ action: \"open-page\" })",
        "send({ t: \"reopen_closed_at\", id: t.id })",
        "No site for this page",
        "document.getElementById(\"site-clear\").disabled = true",
        "suggestSel = hasAnswer ? 0 : -1",
        "s.themePref === \"dark\" ? \"Follow Windows theme\"",
        "token: permToken",
        "send({ t: \"view_source\" })",
        ".tab.pinned.muted .tab-mute",
        ".dl-row[data-status=\"failed\"] .dl-status { color: var(--warn); }",
        ".dl-row[data-status=\"done\"] .dl-fill { background: var(--ok); }",
        "disarmSiteClear",
    ] {
        assert!(html.contains(needle), "chrome pin missing: {needle}");
    }
    // The dismiss path must not carry the open verb: the
    // auto-expire timer and panel-open retirement both call
    // dismissShellNotice(true), and only the click handler
    // sends popup_open (exactly one send site).
    assert_eq!(
        html.matches("popup_open").count(),
        2,
        "popup_open: comment + one send"
    );
}

/// Destructive confirms: history clear-range, downloads
/// Clear all and per-row Delete file all arm first and
/// fire on the second click; a paused/failed row's
/// unknown-total bar does not pulse.
#[test]
fn destructive_confirms_arm_before_firing() {
    let history = assemble_history_html("{}");
    for needle in [
        "id=\"hist-range-clear\"",
        "Click again to clear ",
        "pendingRange",
    ] {
        assert!(history.contains(needle), "history pin missing: {needle}");
    }
    // The select change itself must not post the verb.
    let change = history
        .find("hist-range\").addEventListener(\"change\"")
        .expect("range change handler");
    let confirm = history[change..]
        .find("rangeClearEl.addEventListener")
        .map(|i| change + i)
        .expect("range confirm handler");
    let after = &history[change..confirm];
    assert!(
        !after.contains("history-clear-range"),
        "select change must arm, not fire"
    );

    let downloads = assemble_downloads_html("{}");
    for needle in [
        "Click again to clear all",
        "clearAllArmed",
        ".dlp-fill.unknown",
        "armedDeleteId",
        "dl-delete-file",
    ] {
        assert!(
            downloads.contains(needle),
            "downloads pin missing: {needle}"
        );
    }
    // Indeterminate pulses only while bytes can move.
    assert!(
        downloads.contains(
            "fillIndet: w === null && (task.status === \"downloading\" || task.status === \"queued\")"
        ),
        "indeterminate must stop for paused/failed"
    );
}

#[test]
fn internal_pages_bind_slash_to_their_search_box() {
    // "/" focuses each internal page's search box and Esc clears
    // it (shared runtime); the placeholder advertises the key,
    // and the start footer names F1 so the full shortcut list is
    // discoverable from the first page a new user sees.
    for (name, html, call) in [
        (
            "start",
            assemble_start_html("{}"),
            "bindSearchKeys(document.getElementById(\"bookmarks-search\"))",
        ),
        (
            "history",
            assemble_history_html("{}"),
            "bindSearchKeys(searchEl)",
        ),
        (
            "downloads",
            assemble_downloads_html("{}"),
            "bindSearchKeys(searchEl)",
        ),
    ] {
        assert!(
            html.contains("function bindSearchKeys(input)"),
            "{name} page lost the shared search-keys helper"
        );
        assert!(
            html.contains(call),
            "{name} page does not bind its search box"
        );
        assert!(
            html.contains("( / )"),
            "{name} search placeholder must advertise the / key"
        );
    }
    let start = assemble_start_html("{}");
    assert!(
        start.contains("<b>F1</b> all shortcuts"),
        "start footer must name the F1 shortcuts help"
    );
    // The chrome document never loads the page runtime.
    assert!(
        !assemble_chrome_html().contains("bindSearchKeys"),
        "chrome must not carry the internal-page search keys"
    );
}

#[test]
fn start_bookmarks_can_sort_a_to_z() {
    // Bookmarks arrive newest-first and only the first 200 render,
    // so a large collection hides older pages; the sort toggle
    // reorders the filtered list A-Z (title, then address) before
    // that cap, and back to newest.
    let start = assemble_start_html("{}");
    for needle in [
        "id=\"bookmarks-sort\"",
        "var bookmarkSortAZ = false;",
        "if (bookmarkSortAZ)",
        "Sort: Newest",
    ] {
        assert!(start.contains(needle), "start page lost {needle}");
    }
}

#[test]
fn download_speed_limit_presets_reach_slow_lines() {
    // The lowest preset used to be 512 KB/s, above a whole slow
    // connection, so the limit could never leave room for browsing
    // there. Presets now start at 32 KB/s, and a stored limit under
    // 1 MB/s that is not a preset still labels itself in KB/s.
    let downloads = assemble_downloads_html("{}");
    for needle in [
        "<option value=\"32\">32 KB/s</option>",
        "<option value=\"64\">64 KB/s</option>",
        "<option value=\"128\">128 KB/s</option>",
        "<option value=\"256\">256 KB/s</option>",
        "settings.speed_limit_kbps < 1024",
    ] {
        assert!(downloads.contains(needle), "downloads page lost {needle}");
    }
}

#[test]
fn start_bookmark_cards_skip_offscreen_rendering() {
    // Up to 200 bookmark cards render at once on the start page;
    // off-screen cards skip layout/paint (content-visibility),
    // like the history and downloads rows already do. The skip
    // must sit on the card itself, never the .bm-card wrapper:
    // paint containment on the wrapper would clip the card's
    // shadow and focus ring.
    let start = assemble_start_html("{}");
    assert!(
        start.contains(".bm-card .card {\n  flex: 1; min-width: 0;\n  content-visibility: auto;\n  contain-intrinsic-size: auto 104px;\n}"),
        "bookmark cards lost their off-screen rendering skip"
    );
    assert!(
        !start.contains(".bm-card { position: relative; display: flex; content-visibility"),
        "the skip must not move onto the wrapper (shadow clipping)"
    );
}

#[test]
fn internal_pages_keep_a_stable_scrollbar_gutter() {
    // Filtering a long history/downloads/bookmark list down to a
    // short one removes the scrollbar; without a reserved gutter
    // the centered column jumps sideways. both-edges keeps it
    // dead-center. The chrome root never scrolls, so no gutter
    // on its html (it would only shift the toolbar); its panels
    // and lists reserve their own, pinned separately.
    for (name, html) in [
        ("start", assemble_start_html("{}")),
        ("history", assemble_history_html("{}")),
        ("downloads", assemble_downloads_html("{}")),
    ] {
        assert!(
            html.contains("html { scrollbar-gutter: stable both-edges; }"),
            "{name} page lost its stable scrollbar gutter"
        );
    }
    assert!(
        !assemble_chrome_html().contains("html { scrollbar-gutter"),
        "chrome root must not reserve a scrollbar gutter"
    );
}

#[test]
fn scrollbars_answer_the_pointer_in_both_directions() {
    // Width alone sizes only the vertical bar; a horizontal bar
    // kept the chunky default height, the thumb gave no hover or
    // drag feedback, and the corner where the bars meet showed a
    // default light square in dark themes. All of it rides the
    // theme tokens, so every palette follows.
    for needle in [
        "::-webkit-scrollbar { width: 10px; height: 10px; }",
        "::-webkit-scrollbar-thumb:hover { background: var(--muted); }",
        "::-webkit-scrollbar-thumb:active { background: var(--accent); }",
        "::-webkit-scrollbar-corner { background: transparent; }",
    ] {
        assert!(
            SHARED_CSS.contains(needle),
            "shared sheet lost scrollbar rule: {needle}"
        );
    }
}

#[test]
fn chosen_mode_names_the_color_scheme() {
    // The theme tokens color everything Pico draws, but the
    // engine draws the canvas, native form controls, scrollbar
    // fallback and spellcheck underlines itself; without a
    // declared scheme those render light inside a dark theme.
    // "only" keeps the engine from overriding the picked mode.
    for needle in [
        ":root[data-theme=\"light\"] { color-scheme: only light; }",
        ":root[data-theme=\"dark\"] { color-scheme: only dark; }",
    ] {
        assert!(
            SHARED_CSS.contains(needle),
            "shared sheet lost color-scheme rule: {needle}"
        );
    }
}

#[test]
fn headings_balance_and_prose_wraps_pretty() {
    // Short headings and empty-state lines balance their line
    // lengths so no word strands alone on the last line;
    // longer prose gets the gentler pretty algorithm. The
    // rules stay targeted (never a global balance, which
    // taxes layout) and live in the shared sheet so every
    // internal page gets them.
    for needle in [
        "h1, h2, h3, .empty { text-wrap: balance; }",
        "p { text-wrap: pretty; }",
    ] {
        assert!(
            SHARED_CSS.contains(needle),
            "shared sheet lost text-wrap rule: {needle}"
        );
    }
    assert!(
        !SHARED_CSS.contains("* { text-wrap: balance"),
        "balance must stay targeted, never global"
    );
}

#[test]
fn touch_taps_on_controls_answer_at_once() {
    // Without touch-action, a tap on a control can wait while
    // the engine decides whether a second tap means
    // double-tap-to-zoom. Manipulation keeps panning and
    // pinch zoom, drops only that gesture, and lives in the
    // shared sheet so the chrome and every internal page get
    // it; web pages are separate documents.
    assert!(
        SHARED_CSS
            .contains("button, a, input, select, textarea, label { touch-action: manipulation; }"),
        "shared sheet lost the touch-action rule"
    );
    assert!(
        !SHARED_CSS.contains("touch-action: none"),
        "touch-action must never disable zoom outright"
    );
}

#[test]
fn download_bars_are_progressbars_for_assistive_tech() {
    // The download bar was a filled div only, so a screen
    // reader got no name and no percent from it. Both
    // surfaces share dlrows.js, so both bars now carry the
    // progressbar role named for their download, with the
    // value present only when a percent is known — an
    // unknown total is indeterminate and must not invent
    // an aria-valuenow.
    for html in [assemble_chrome_html(), assemble_downloads_html("{}")] {
        for needle in [
            "function barAttrs(task, story)",
            "role=\"progressbar\" aria-label=\"Download progress for ",
            "aria-valuemin=\"0\" aria-valuemax=\"100\"",
            "if (story.fillWidth !== null)",
            "' aria-valuenow=\"' + Math.round(story.fillWidth)",
        ] {
            assert!(html.contains(needle), "download bar lost: {needle}");
        }
    }
    let chrome = assemble_chrome_html();
    assert!(
        chrome.contains("class=\"dl-bar\"' + barAttrs(task, story)"),
        "panel bar lost its progressbar attributes"
    );
    let page = assemble_downloads_html("{}");
    assert!(
        page.contains("class=\"dlp-bar\"' + barAttrs(task, story)"),
        "downloads page bar lost its progressbar attributes"
    );
}

#[test]
fn touch_keyboards_match_the_field() {
    // A virtual keyboard labels its Enter key and picks its
    // layout from inputmode/enterkeyhint. Without them every
    // field got the generic keyboard: no Go key on the
    // address bar, no Search key on search boxes, and
    // auto-capitalizing could alter a typed address. The
    // address bar also takes searches, so it keeps the text
    // layout and only asks for Go.
    let chrome = assemble_chrome_html();
    for needle in [
        "id=\"addr\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" autocapitalize=\"off\" enterkeyhint=\"go\"",
        "id=\"dl-add-url\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" autocapitalize=\"off\" inputmode=\"url\" enterkeyhint=\"go\"",
        "id=\"find-input\" dir=\"auto\" class=\"well\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" enterkeyhint=\"search\"",
        "id=\"tabsearch-input\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" inputmode=\"search\" enterkeyhint=\"search\"",
        "id=\"help-search-input\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" inputmode=\"search\" enterkeyhint=\"search\"",
    ] {
        assert!(chrome.contains(needle), "chrome lost keyboard hint: {needle}");
    }
    assert!(
        assemble_start_html("{}").contains("id=\"bookmarks-search\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" inputmode=\"search\" enterkeyhint=\"search\""),
        "bookmark search lost its Search key"
    );
    assert!(
        assemble_history_html("{}").contains("id=\"hist-search\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" inputmode=\"search\" enterkeyhint=\"search\""),
        "history search lost its Search key"
    );
    let downloads = assemble_downloads_html("{}");
    for needle in [
        "id=\"dl-search\" dir=\"auto\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" inputmode=\"search\" enterkeyhint=\"search\"",
        "id=\"dl-add-url\" type=\"text\" spellcheck=\"false\" autocomplete=\"off\" autocapitalize=\"off\" inputmode=\"url\" enterkeyhint=\"go\"",
    ] {
        assert!(downloads.contains(needle), "downloads lost keyboard hint: {needle}");
    }
}

#[test]
fn free_text_fields_follow_the_typed_direction() {
    // dir=auto reads the first strong character: a Persian or
    // Arabic search starts at the right with punctuation in
    // place, an address or English search stays left-to-right.
    // Link-only fields keep the plain left-to-right direction,
    // since an address always reads that way.
    let chrome = assemble_chrome_html();
    for id in ["addr", "find-input", "tabsearch-input", "help-search-input"] {
        assert!(
            chrome.contains(&format!("id=\"{id}\" dir=\"auto\"")),
            "chrome field lost dir=auto: {id}"
        );
    }
    assert!(assemble_start_html("{}").contains("id=\"bookmarks-search\" dir=\"auto\""));
    assert!(assemble_history_html("{}").contains("id=\"hist-search\" dir=\"auto\""));
    let downloads = assemble_downloads_html("{}");
    assert!(downloads.contains("id=\"dl-search\" dir=\"auto\""));
    assert!(
        !chrome.contains("id=\"dl-add-url\" dir=") && !downloads.contains("id=\"dl-add-url\" dir="),
        "link fields must stay left-to-right"
    );
}

#[test]
fn hover_revealed_buttons_stay_visible_without_hover() {
    // Tab close, bookmark remove and recent remove reveal on
    // hover; a touch screen has no hover to reveal them, so
    // under (hover: none) each stays quietly visible instead
    // of being an invisible tap target.
    // 0.85, not 0.55: at 0.55 the glyph composites below
    // the 3:1 non-text floor in most themes; 0.85 holds
    // >=3.47:1 in all 32 palette x mode derivations.
    assert!(
        assemble_chrome_html().contains("@media (hover: none) { .tab .x { opacity: 0.85; } }"),
        "tab close button must stay visible without hover"
    );
    assert!(
        assemble_start_html("{}")
            .contains("@media (hover: none) { .bm-x, .recent-x { opacity: 0.85; } }"),
        "bookmark and recent remove buttons must stay visible without hover"
    );
}

#[test]
fn internal_search_folds_spelling_variants() {
    // Persian and Arabic share a script but not every code
    // point: yeh and kaf each have two forms, a zero-width
    // non-joiner sits inside words, vowel marks come and go,
    // and digits have three sets. Plain lowercase substring
    // search missed a title the user could see; both sides of
    // the bookmark, history and download searches now pass
    // through the shared searchFold, and Latin accents fold
    // with them. Stored text is never rewritten. Tab search
    // and the shortcut help had the same plain-lowercase gap
    // in the chrome, which never loaded the page runtime;
    // the fold is its own splice now, shared by all four.
    for (name, html) in [
        ("start", assemble_start_html("{}")),
        ("history", assemble_history_html("{}")),
        ("downloads", assemble_downloads_html("{}")),
    ] {
        assert!(
            html.contains("function searchFold(value)"),
            "{name} page lost the shared search fold"
        );
        assert!(
            html.matches("searchFold(").count() >= 4,
            "{name} search must fold the query and both fields"
        );
    }
    // The chrome carries the same one implementation (its own
    // splice, not the page runtime): tab search folds tab
    // titles and addresses, shortcut help folds its rows.
    let chrome = assemble_chrome_html();
    assert!(
        chrome.contains("function searchFold(value)"),
        "chrome lost the shared search fold"
    );
    assert!(
        chrome.matches("searchFold(").count() >= 6,
        "tab search and shortcut help must fold query and fields"
    );
    assert_eq!(
        chrome.matches("toLowerCase()").count(),
        1,
        "the fold's own lowercase is the only one left in the chrome"
    );
}

#[test]
fn chrome_controls_expose_their_shortcuts_to_assistive_tech() {
    // Tooltips name the chord for sighted users; aria-keyshortcuts
    // is how the same chord reaches a screen reader. Every control
    // whose title carries a chord must expose it, in the attribute's
    // own key names (Control, ArrowLeft, Escape), and the address
    // box and find box expose the chord that focuses them.
    let chrome = assemble_chrome_html();
    for (id, chord) in [
        ("newtab", "Control+T"),
        ("back", "Alt+ArrowLeft"),
        ("fwd", "Alt+ArrowRight"),
        ("reload", "Control+R F5"),
        ("home", "Alt+Home"),
        ("openfile", "Control+O"),
        ("addr", "Control+L"),
        ("bookmark-star", "Control+D"),
        ("downloads", "Control+J"),
        ("find-input", "Control+F"),
        ("find-prev", "Shift+Enter"),
        ("find-next", "Enter"),
        ("find-close", "Escape"),
    ] {
        let tag_start = chrome
            .find(&format!("id=\"{id}\""))
            .unwrap_or_else(|| panic!("chrome lost #{id}"));
        let tag_end = chrome[tag_start..]
            .find('>')
            .map(|off| tag_start + off)
            .unwrap_or(chrome.len());
        assert!(
            chrome[tag_start..tag_end].contains(&format!("aria-keyshortcuts=\"{chord}\"")),
            "#{id} must expose aria-keyshortcuts=\"{chord}\""
        );
    }
}

#[test]
fn internal_search_counts_are_announced_to_assistive_tech() {
    // The count lines update visually as the user types; a
    // screen reader hears nothing unless the count lands in a
    // status region that was already in the page. Each internal
    // page carries an empty role="status" region in its initial
    // markup, and the shared helper speaks into it once typing
    // pauses (1000 ms), never per keystroke, and never repeats
    // the same count on timer re-renders.
    for (name, html, region) in [
        (
            "start",
            assemble_start_html("{}"),
            "<span class=\"visually-hidden\" id=\"bookmarks-status\" role=\"status\"></span>",
        ),
        (
            "history",
            assemble_history_html("{}"),
            "<span class=\"visually-hidden\" id=\"hist-status\" role=\"status\"></span>",
        ),
        (
            "downloads",
            assemble_downloads_html("{}"),
            "<span class=\"visually-hidden\" id=\"dl-status\" role=\"status\"></span>",
        ),
    ] {
        assert!(
            html.contains(region),
            "{name} page lost its pre-existing status region"
        );
        assert!(
            html.contains("function announceCount(el, message)"),
            "{name} page lost the shared announce helper"
        );
        assert!(
            html.contains("announceCount(document.getElementById("),
            "{name} page never announces its search count"
        );
        // Clipped, never display:none — a hidden live region
        // is not announced.
        assert!(
            html.contains("clip-path: inset(50%)"),
            "{name} page lost the visually-hidden clip"
        );
    }
    let history = assemble_history_html("{}");
    for needle in [
        "}, 1000);",
        "message === _announcePending || message === _announceLast",
        "No history pages match your search.",
    ] {
        assert!(history.contains(needle), "announce helper lost {needle}");
    }
    // The chrome document never loads the page runtime.
    assert!(
        !assemble_chrome_html().contains("announceCount"),
        "chrome must not carry the internal-page announcer"
    );
}

#[test]
fn readme_tells_users_how_to_report_a_problem() {
    // Copy diagnostics existed, but nothing told a user to
    // reproduce the fault first, where to send the report, or
    // what to write beside it — so support got pastes with no
    // steps, or steps with no report. The README's
    // Troubleshooting section now carries the whole route,
    // including the privacy check before pasting.
    let readme = include_str!("../README.md");
    for needle in [
        "**Reporting a problem**",
        "make it happen once more",
        "**Copy diagnostics**",
        "what you clicked",
        "what you expected, what happened instead",
        "exact error text",
        "no page contents or paths",
        "leave out",
        // The one failure that stops Pico before any page opens:
        // a missing runtime. The fix names which official
        // installer fits an online PC and which fits an offline
        // one, so nobody has to guess between the choices.
        "**Pico says the WebView2 Runtime is not installed**",
        "Evergreen Bootstrapper",
        "Evergreen Standalone Installer",
        "developer.microsoft.com/microsoft-edge/webview2",
        "then start Pico again",
    ] {
        assert!(readme.contains(needle), "README lost {needle}");
    }
}

#[test]
fn nomatch_states_offer_a_way_back() {
    // A no-results panel that only says "Nothing matches" is a
    // dead end: the user must find the search box and empty it
    // by hand (Esc clears it, but nothing says so there). Each
    // internal page's no-match state now carries the action
    // that fills it again; downloads resets its status filter
    // too, since the chip alone can cause the empty list.
    let start = assemble_start_html("{}");
    for needle in [
        "id=\"bookmarks-nomatch-clear\"",
        "bookmarks-nomatch-clear\").hidden =",
        "allBookmarks.length === 0;",
    ] {
        assert!(start.contains(needle), "start page lost {needle}");
    }
    let history = assemble_history_html("{}");
    assert!(history.contains("id=\"hist-nomatch-clear\""));
    assert!(history.contains("hist-nomatch-clear\").addEventListener"));
    let downloads = assemble_downloads_html("{}");
    for needle in [
        "id=\"dl-nomatch-clear\"",
        "Show all downloads",
        "data-chip=\"all\"]",
    ] {
        assert!(downloads.contains(needle), "downloads page lost {needle}");
    }
    // The shared spacing hook carries no color of its own.
    assert!(start.contains(".empty-clear { margin-top: 12px; }"));
}

#[test]
fn chrome_scrollers_keep_their_scroll() {
    // Reaching the end of a chrome scroller must not chain
    // into a navigation gesture: a sideways swipe over the
    // tab strip is for the tabs, never back or forward, and
    // a pull over a panel never refreshes anything. Contain
    // keeps the scroller's own edge feedback; none would
    // remove it, so the value is pinned too.
    let chrome = assemble_chrome_html();
    for needle in [
        "#tabstrip, #suggest, #ppanel, #dl-list, #tpanel,",
        "#tabsearch-list, #help-list, #sitepanel {",
        "overscroll-behavior: contain;",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
    assert!(
        !chrome.contains("overscroll-behavior: none"),
        "contain, not none: edge feedback stays"
    );
    // The vertical scrollers also reserve the scrollbar's
    // space on both edges, so filtering a list across the
    // overflow line never narrows the rows and jumps them
    // sideways. The tab strip scrolls sideways with no bar,
    // so it stays out of the gutter rule.
    for needle in [
        "#suggest, #ppanel, #dl-list, #tpanel,",
        "#tabsearch-list, #help-list, #sitepanel {\n  scrollbar-gutter: stable both-edges;",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn find_bar_offers_match_case() {
    // Match case is a pressed-state toggle in the find bar:
    // the button names itself for assistive tech, syncs its
    // pressed state from the app snapshot, and sends the
    // one toggle verb (the app owns the matching rule).
    let chrome = assemble_chrome_html();
    for needle in [
        "id=\"find-case\" title=\"Match case\" aria-label=\"Match case\" aria-pressed=\"false\">Aa</button>",
        "#find-case[aria-pressed=\"true\"] { color: var(--accent); box-shadow: var(--neu-pressed); }",
        "s.findCase ? \"true\" : \"false\"",
        "send({ t: \"find_case_toggle\" })",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn site_panel_calls_out_international_names() {
    // A host label in punycode (xn--…) or already shown in
    // its own alphabet can look like a familiar name while
    // being a different site: the panel shows a plain note
    // for those hosts only, and hides it again for plain
    // hosts and internal pages.
    let chrome = assemble_chrome_html();
    for needle in [
        "<div class=\"site-row\" id=\"site-idn\" hidden>",
        ">International name</span>",
        ">Check the spelling before signing in</span>",
        "document.getElementById(\"site-idn\").hidden =",
        "return /^xn--/i.test(label) || /[^\\x00-\\x7f]/.test(label);",
        "document.getElementById(\"site-idn\").hidden = true;",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn site_button_announces_its_panel() {
    // The site button is a disclosure for the site panel:
    // it names the dialog it controls and its expanded
    // state syncs from the same snapshot that opens the
    // panel, like the downloads, send and theme buttons.
    let chrome = assemble_chrome_html();
    for needle in [
        "id=\"site-btn\" title=\"Site information\" aria-label=\"Site information\" aria-haspopup=\"dialog\" aria-expanded=\"false\" aria-controls=\"sitepanel\">",
        "#site-btn:active, #site-btn[aria-expanded=\"true\"] { box-shadow: var(--neu-pressed); }",
        "s.sitePanelOpen ? \"true\" : \"false\"",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn panel_buttons_announce_their_dialog() {
    // Every toolbar button that opens a role="dialog"
    // panel says so with aria-haspopup="dialog", matching
    // the panel's role, alongside its expanded state and
    // the panel it controls.
    let chrome = assemble_chrome_html();
    for needle in [
        "id=\"downloads\" title=\"Downloads (Ctrl+J)\" aria-label=\"Downloads\" aria-haspopup=\"dialog\" aria-expanded=\"false\" aria-controls=\"dpanel\"",
        "id=\"teleport\" title=\"Send to phone\" aria-label=\"Send this page to your phone\" aria-haspopup=\"dialog\" aria-expanded=\"false\" aria-controls=\"tpanel\"",
        "id=\"palette\" title=\"Themes\" aria-label=\"Choose a theme\" aria-haspopup=\"dialog\" aria-expanded=\"false\" aria-controls=\"ppanel\"",
        "id=\"dpanel\" role=\"dialog\"",
        "id=\"tpanel\" role=\"dialog\"",
        "id=\"ppanel\" role=\"dialog\"",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn address_bar_is_a_combobox_over_its_suggestions() {
    // The suggestion rows were role="option" with no ids
    // or selected state, and the bar never said a popup
    // was open: a screen reader heard neither the list
    // nor which row the arrows landed on.
    let chrome = assemble_chrome_html();
    for needle in [
        "role=\"combobox\" aria-expanded=\"false\"",
        "aria-controls=\"suggest\" aria-autocomplete=\"list\"",
        "id=\"suggest\" role=\"listbox\"",
        "el.id = \"sug-opt-\" + i;",
        "el.setAttribute(\"aria-selected\", i === suggestSel ? \"true\" : \"false\");",
        "addr.setAttribute(\"aria-expanded\", suggestOpen ? \"true\" : \"false\");",
        "addr.setAttribute(\"aria-activedescendant\", \"sug-opt-\" + suggestSel);",
        "addr.removeAttribute(\"aria-activedescendant\");",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn tab_strip_uses_roving_tabindex() {
    // ARIA tabs pattern: Tab into the strip lands on the
    // active tab and the next Tab leaves it; arrows move
    // within. Every tab being a Tab stop forced keyboard
    // users through the whole strip. A snapshot with no
    // active tab still leaves the first tab reachable.
    let chrome = assemble_chrome_html();
    for needle in [
        "el.tabIndex = tab.id === state.active ? 0 : -1;",
        "if (!activeEl) {",
        "if (firstTab) firstTab.tabIndex = 0;",
        "role\", \"tab\"",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
}

#[test]
fn notice_pill_is_a_keyboard_button_with_a_status_region() {
    // The notice pill opens Downloads, opens a blocked
    // popup, or dismisses — all click actions. As a plain
    // div it was unreachable by keyboard, and its
    // aria-label masked the message from screen readers.
    // It is a real button now; announcements ride a
    // separate non-interactive status region.
    let chrome = assemble_chrome_html();
    for needle in [
        "<button id=\"dl-toast\" type=\"button\"",
        "id=\"dl-toast-status\" role=\"status\"",
        "function announceToast()",
    ] {
        assert!(chrome.contains(needle), "chrome lost {needle}");
    }
    assert!(
        !chrome.contains("<div id=\"dl-toast\""),
        "the notice pill must not go back to a click-only div"
    );
    // Three paint paths share the pill: download notices,
    // shell notices, and the update pill.
    assert_eq!(
        chrome.matches("announceToast();").count(),
        3,
        "all notice paint paths must announce"
    );
}
