//! Address-parsing and IPC-protocol tests: the two input surfaces a
//! user (or a hostile page) can reach without any other gate.

use pico_core::core::addr::{
    is_allowed_navigation_url, is_safe_local_path, is_unc_address, normalize_pico_url, parse_input,
    same_origin, web_origin, Target,
};
use pico_core::core::ipc::{parse_command, parse_nav_note, Command, Dedupe, NavHow, SocialSite};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// parse_input
// ---------------------------------------------------------------------------

#[test]
fn bare_port_becomes_loopback_url() {
    assert_eq!(
        parse_input("3000"),
        Some(Target::Url("http://127.0.0.1:3000/".to_string()))
    );
    assert_eq!(
        parse_input("5173"),
        Some(Target::Url("http://127.0.0.1:5173/".to_string()))
    );
}

#[test]
fn localhost_forms_normalize() {
    assert_eq!(
        parse_input("localhost:8080/app"),
        Some(Target::Url("http://localhost:8080/app".to_string()))
    );
    assert_eq!(
        parse_input("127.0.0.1:3000"),
        Some(Target::Url("http://127.0.0.1:3000".to_string()))
    );
    assert_eq!(
        parse_input("[::1]:9000/x"),
        Some(Target::Url("http://[::1]:9000/x".to_string()))
    );
}

#[test]
fn full_urls_pass_through() {
    assert_eq!(
        parse_input("https://example.com/a?b=1"),
        Some(Target::Url("https://example.com/a?b=1".to_string()))
    );
    assert_eq!(
        parse_input("http://192.168.1.10:8000/"),
        Some(Target::Url("http://192.168.1.10:8000/".to_string()))
    );
}

#[test]
fn folded_start_url_typed_by_hand_is_the_start_page() {
    // The spellings wry's rewrite actually produces (and a
    // hand-typed lowercase twin) — the fold is deliberately
    // case-sensitive, matching normalize_pico_url.
    for spelling in [
        "https://pico.start/",
        "https://pico.start",
        "http://pico.start/",
    ] {
        assert_eq!(
            parse_input(spelling),
            Some(Target::Url("pico://start".to_string())),
            "{spelling} is the start page"
        );
    }
    assert_eq!(
        parse_input("https://pico.dev/"),
        Some(Target::Url("https://pico.dev/".to_string()))
    );
    assert_eq!(
        parse_input("https://pico.example.com/start"),
        Some(Target::Url("https://pico.example.com/start".to_string()))
    );
}

#[test]
fn domain_without_scheme_gets_https() {
    assert_eq!(
        parse_input("example.com/docs"),
        Some(Target::Url("https://example.com/docs".to_string()))
    );
    assert_eq!(
        parse_input("sub.example.co.uk"),
        Some(Target::Url("https://sub.example.co.uk".to_string()))
    );
}

#[test]
fn junk_inputs_are_rejected() {
    // What remains junk: empties and scheme-smuggling.
    for junk in [
        "",
        "   ",
        "javascript:alert(1)",
        "java script:alert(1)",
        "data:text/html,<b>x</b>",
        "http://",
    ] {
        assert_eq!(parse_input(junk), None, "input {junk:?} must be rejected");
    }
}

fn search(query: &str) -> Option<Target> {
    Some(Target::Url(format!(
        "https://www.google.com/search?q={query}"
    )))
}

/// The address-bar search matrix: what
/// becomes a Google search, what still navigates, what still
/// belongs to the file logic — and what stays refused.
#[test]
fn address_bar_search_matrix() {
    // ---- prose and single labels become searches ----
    assert_eq!(parse_input("youtube"), search("youtube"));
    assert_eq!(parse_input("github"), search("github"));
    assert_eq!(parse_input("pico"), search("pico"));
    assert_eq!(
        parse_input("how to cook rice"),
        search("how%20to%20cook%20rice")
    );
    assert_eq!(parse_input("hello world"), search("hello%20world"));
    assert_eq!(parse_input("a b c"), search("a%20b%20c"));
    // Leading/trailing space is trimmed before anything else.
    assert_eq!(parse_input("  youtube  "), search("youtube"));
    // Reserved characters in the query are percent-encoded.
    assert_eq!(parse_input("what is 2+2?"), search("what%20is%202%2B2%3F"));
    // Unicode queries encode as UTF-8 percent-escapes.
    assert_eq!(parse_input("café menu"), search("caf%C3%A9%20menu"));
    match parse_input("پرسش") {
        Some(Target::Url(u)) => {
            assert!(
                u.starts_with("https://www.google.com/search?q=%D9%BE"),
                "{u}"
            );
        }
        other => panic!("a unicode single word must search, got {other:?}"),
    }
    // A colon after a MULTI-WORD prefix is prose punctuation:
    // the prefix is no scheme token and the tail has whitespace
    // too, so the input falls through to the search branch.
    assert_eq!(
        parse_input("how to: cook rice"),
        search("how%20to%3A%20cook%20rice")
    );
    // But a scheme-SHAPED single word before the colon is a
    // scheme claim and stays refused, prose after it or not.
    assert_eq!(parse_input("recipe: pasta sauce"), None);
    // Not plausible hosts: numeric / one-letter TLDs, single
    // labels with path segments, underscore labels.
    assert_eq!(parse_input("foo.123"), search("foo.123"));
    assert_eq!(parse_input("example.c"), search("example.c"));
    assert_eq!(parse_input("foo/bar"), search("foo%2Fbar"));
    assert_eq!(parse_input("my_server"), search("my_server"));

    // ---- plausible bare hosts still navigate ----
    assert_eq!(
        parse_input("example.com"),
        Some(Target::Url("https://example.com".to_string()))
    );
    assert_eq!(
        parse_input("sub.example.co.uk/path"),
        Some(Target::Url("https://sub.example.co.uk/path".to_string()))
    );
    assert_eq!(
        parse_input("docs.rs/crate"),
        Some(Target::Url("https://docs.rs/crate".to_string()))
    );
    // A bare IPv4 navigates (it is a host, not a query).
    assert_eq!(
        parse_input("8.8.8.8"),
        Some(Target::Url("https://8.8.8.8".to_string()))
    );
    // Local forms are untouched.
    assert_eq!(
        parse_input("localhost:3000"),
        Some(Target::Url("http://localhost:3000".to_string()))
    );
    assert_eq!(
        parse_input("127.0.0.1:8080"),
        Some(Target::Url("http://127.0.0.1:8080".to_string()))
    );
    assert_eq!(
        parse_input("https://example.com/a?b=1"),
        Some(Target::Url("https://example.com/a?b=1".to_string()))
    );

    // (The existing-file case is File, pinned by
    // existing_file_path_becomes_file_target.)
    for name in [
        "LLM.html",
        "notes.txt",
        "PAGE.HTML",
        "app.json",
        "pages/manual.pdf",
    ] {
        match parse_input(name) {
            Some(Target::Url(u)) => assert!(
                !u.contains("google.com/search"),
                "{name} must follow file logic, not search (got {u})"
            ),
            other => panic!("{name}: expected the legacy file-logic tail, got {other:?}"),
        }
    }
    // Another process's stray CWD file named like a host word
    // must not flip a search into a navigation: a plain single
    // word with no dot and no file extension searches even
    // though a file could theoretically share its name in some
    // directory — parse_input only opens EXISTING files, and
    // "readme" here resolves through the search branch unless
    // the file exists (it does not in the test CWD).
    assert_eq!(parse_input("readme"), search("readme"));
}

#[test]
fn control_characters_are_rejected() {
    assert_eq!(parse_input("http://example.com/\u{7}"), None);
    assert_eq!(parse_input("exam\nple.com"), None);
    assert_eq!(parse_input("\u{0}3000"), None);
}

#[test]
fn existing_file_path_becomes_file_target() {
    let f = std::env::temp_dir().join("pico-addr-test.html");
    std::fs::write(&f, "<title>x</title>").expect("write temp file");
    let got = parse_input(&f.to_string_lossy());
    assert_eq!(got, Some(Target::File(f.clone())));
    // The file:// spelling of the same existing file resolves to the
    // same File target (the app then serves it through the static
    // server — never as a raw file:// document).
    let url = format!("file://{}", f.to_string_lossy());
    assert_eq!(parse_input(&url), Some(Target::File(f.clone())));
    let _ = std::fs::remove_file(&f);
}

#[test]
fn unc_paths_are_refused_as_input() {
    assert_eq!(parse_input(r"\\evil.example\share\x.html"), None);
    assert_eq!(parse_input(r"\\?\C:\secret.html"), None);
    assert!(is_unc_address(r"\\server\share"));
    assert!(is_unc_address("//server/share"));
    assert!(!is_unc_address(r"C:\pages\a.html"));
    assert!(!is_safe_local_path(Path::new(r"\\server\share\x.html")));
    assert!(!is_safe_local_path(Path::new(r"\\.\pipe\x")));
    assert!(is_safe_local_path(Path::new("/tmp/a.html")));
}

// ---------------------------------------------------------------------------
// navigation allowlist / origins
// ---------------------------------------------------------------------------

#[test]
fn navigation_allowlist() {
    for ok in [
        "http://example.com/",
        "https://example.com/a?b=c#d",
        "pico://start",
        "http://127.0.0.1:4321/r/123/x.html",
    ] {
        assert!(is_allowed_navigation_url(ok), "{ok} should be allowed");
    }
    for no in [
        "javascript:alert(1)",
        "data:text/html;base64,PHNjcmlwdD4=",
        "file:///C:/Windows/win.ini",
        "view-source:http://example.com/",
        "res://ieframe.dll/",
        "vbscript:msgbox",
        "chrome://settings",
        "about:blank",
        "",
        "http://exa mple.com/",
        "https://example.com/\u{1}",
    ] {
        assert!(!is_allowed_navigation_url(no), "{no:?} must be refused");
    }
}

#[test]
fn origins_compare_by_scheme_host_port() {
    assert!(same_origin("http://a.test:80/x", "http://a.test/y"));
    assert!(same_origin("https://a.test/x", "https://a.test:443/y"));
    assert!(!same_origin("http://a.test/", "https://a.test/"));
    assert!(!same_origin("http://a.test:1/", "http://a.test:2/"));
    assert!(!same_origin("http://a.test/", "http://b.test/"));
    assert_eq!(
        web_origin("http://EXAMPLE.com:8080/x"),
        Some(("http".to_string(), "example.com".to_string(), 8080))
    );
    assert_eq!(web_origin("pico://start"), None);
    assert_eq!(web_origin("not a url"), None);
}

// ---------------------------------------------------------------------------
// IPC commands
// ---------------------------------------------------------------------------

fn cmd_json(t: &str) -> String {
    format!(r#"{{"v":1,"boot":"bootA","req":1,"t":"{t}"}}"#)
}

#[test]
fn commands_parse() {
    let env = parse_command(&cmd_json("new_tab")).expect("new_tab parses");
    assert_eq!(env.cmd, Command::NewTab);
    let env = parse_command(r#"{"boot":"b","req":7,"t":"close_tab","tab":42}"#).expect("close_tab");
    assert_eq!(env.cmd, Command::CloseTab { tab: 42 });
    let env = parse_command(r#"{"boot":"b","req":8,"t":"navigate","text":"localhost:3000"}"#)
        .expect("nav");
    assert_eq!(
        env.cmd,
        Command::Navigate {
            text: "localhost:3000".to_string()
        }
    );
    let env = parse_command(r#"{"boot":"b","req":9,"t":"cycle_tab","dir":-1}"#).expect("cycle");
    assert_eq!(env.cmd, Command::CycleTab { dir: -1 });
}

#[test]
fn tab_and_tool_commands_parse() {
    // The wire names the chrome page emits.
    for (wire, want) in [
        ("lite_toggle", Command::LiteToggle),
        ("teleport", Command::Teleport),
        ("teleport_close", Command::TeleportClose),
        ("teleport_copy", Command::TeleportCopy),
        ("help_open", Command::HelpOpen),
        ("help_close", Command::HelpClose),
        ("diagnostics_copy", Command::DiagnosticsCopy),
    ] {
        let env = parse_command(&cmd_json(wire)).expect(wire);
        assert_eq!(env.cmd, want, "{wire}");
    }
}

#[test]
fn update_commands_parse_and_carry_no_payload() {
    // The wire names the chrome page emits for updates.
    for (wire, want) in [
        ("update_check", Command::UpdateCheck),
        ("update_install", Command::UpdateInstall),
        ("update_restart", Command::UpdateRestart),
        ("update_dismiss", Command::UpdateDismiss),
        ("update_auto_toggle", Command::UpdateAutoToggle),
        ("update_open", Command::UpdateOpen),
        ("update_close", Command::UpdateClose),
        ("update_cancel", Command::UpdateCancel),
        ("update_view_release", Command::UpdateViewRelease),
    ] {
        let env = parse_command(&cmd_json(wire)).expect(wire);
        assert_eq!(env.cmd, want, "{wire}");
        // No URL, version or hash may ride an update verb:
        // the app holds the release, the chrome only names
        // the action.
        for field in ["url", "version", "sha256", "text", "id"] {
            let body = format!(r#"{{"v":1,"boot":"b","req":1,"t":"{wire}","{field}":"x"}}"#);
            assert!(
                parse_command(&body).is_err(),
                "{wire} with a {field} field must be rejected"
            );
        }
    }
}

#[test]
fn commands_reject_garbage() {
    for bad in [
        "",
        "not json",
        "{}",
        r#"{"req":1,"t":"new_tab"}"#,                    // no boot
        r#"{"boot":"b","t":"new_tab"}"#,                 // no req
        r#"{"boot":"b","req":1,"t":"rm_rf"}"#,           // unknown command
        r#"{"boot":"","req":1,"t":"new_tab"}"#,          // empty boot
        r#"{"v":2,"boot":"b","req":1,"t":"new_tab"}"#,   // future protocol
        r#"{"v":"1","boot":"b","req":1,"t":"new_tab"}"#, // version not a number
    ] {
        assert!(parse_command(bad).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn commands_enforce_size_caps() {
    let big_text = "x".repeat(9000);
    let body = format!(r#"{{"boot":"b","req":1,"t":"navigate","text":"{big_text}"}}"#);
    assert!(parse_command(&body).is_err());
    let big_body = format!(r#"{{"boot":"{}","req":1,"t":"new_tab"}}"#, "b".repeat(200));
    assert!(parse_command(&big_body).is_err(), "boot id cap");
}

#[test]
fn dedupe_drops_replays_and_resets_on_new_boot() {
    let mut d = Dedupe::new(4);
    let env = parse_command(&cmd_json("reload")).expect("parse");
    assert!(d.check(&env), "first delivery accepted");
    assert!(!d.check(&env), "exact replay dropped");
    // A different boot's ordinary command does
    // NOT flip the live boot (a stale queued command from a
    // reloaded generation must not clear the live seen-set)…
    let other_boot =
        parse_command(r#"{"boot":"bootB","req":1,"t":"reload"}"#).expect("parse other boot");
    assert!(!d.check(&other_boot), "non-ready new boot is not adopted");
    assert!(!d.check(&env), "live boot's dedupe state survived");
    // …but a new generation's `ready` handshake adopts it and
    // resets the set.
    let other_ready =
        parse_command(r#"{"boot":"bootB","req":1,"t":"ready"}"#).expect("parse other ready");
    assert!(d.check(&other_ready), "ready adopts the new boot");
    assert!(!d.check(&other_ready));
    let other_cmd =
        parse_command(r#"{"boot":"bootB","req":2,"t":"reload"}"#).expect("parse other cmd");
    assert!(d.check(&other_cmd), "the adopted boot's commands flow");
}

#[test]
fn command_parse_pins_and_cycle_dir_validation() {
    for (body, want) in [
        (
            r#"{"boot":"b","req":1,"t":"switch_tab","tab":3}"#,
            Command::SwitchTab { tab: 3 },
        ),
        (r#"{"boot":"b","req":1,"t":"back"}"#, Command::Back),
        (r#"{"boot":"b","req":1,"t":"forward"}"#, Command::Forward),
        (r#"{"boot":"b","req":1,"t":"home"}"#, Command::Home),
        (r#"{"boot":"b","req":1,"t":"open_file"}"#, Command::OpenFile),
        (
            r#"{"boot":"b","req":1,"t":"theme_toggle"}"#,
            Command::ThemeToggle,
        ),
        (r#"{"boot":"b","req":1,"t":"win_min"}"#, Command::WinMin),
        (r#"{"boot":"b","req":1,"t":"win_max"}"#, Command::WinMax),
        (r#"{"boot":"b","req":1,"t":"win_drag"}"#, Command::WinDrag),
        (r#"{"boot":"b","req":1,"t":"win_close"}"#, Command::WinClose),
        (
            r#"{"boot":"b","req":1,"t":"cycle_tab","dir":1}"#,
            Command::CycleTab { dir: 1 },
        ),
    ] {
        let env = parse_command(body).expect(body);
        assert_eq!(env.cmd, want, "{body}");
    }
    for bad_dir in ["0", "2", "-2", "2147483647"] {
        let body = format!(r#"{{"boot":"b","req":1,"t":"cycle_tab","dir":{bad_dir}}}"#);
        assert!(
            parse_command(&body).is_err(),
            "dir {bad_dir} must be rejected"
        );
    }
}

#[test]
fn social_command_carries_only_the_enum() {
    let env = parse_command(r#"{"v":1,"boot":"b","req":1,"t":"social","site":"telegram"}"#)
        .expect("telegram social command parses");
    assert_eq!(
        env.cmd,
        Command::Social {
            site: SocialSite::Telegram
        }
    );
    let env = parse_command(r#"{"v":1,"boot":"b","req":2,"t":"social","site":"youtube"}"#)
        .expect("youtube social command parses");
    assert_eq!(
        env.cmd,
        Command::Social {
            site: SocialSite::Youtube
        }
    );
    // The enum maps to exactly the author's two constant URLs.
    assert_eq!(SocialSite::Telegram.url(), "https://t.me/iK4w4");
    assert_eq!(SocialSite::Youtube.url(), "https://www.youtube.com/@iK4w4");
    // Unknown variants, missing fields, and URL-shaped smuggling are
    // all rejected — the feature cannot become an open redirect.
    for bad in [
        r#"{"v":1,"boot":"b","req":3,"t":"social","site":"myspace"}"#,
        r#"{"v":1,"boot":"b","req":3,"t":"social","site":"https://evil.example"}"#,
        r#"{"v":1,"boot":"b","req":3,"t":"social"}"#,
        r#"{"v":1,"boot":"b","req":3,"t":"social","site":"Telegram"}"#,
    ] {
        assert!(parse_command(bad).is_err(), "{bad} must be rejected");
    }
    // The start-page action channel shares the same enum discipline.
    assert_eq!(
        SocialSite::from_wire("telegram"),
        Some(SocialSite::Telegram)
    );
    assert_eq!(SocialSite::from_wire("youtube"), Some(SocialSite::Youtube));
    assert_eq!(SocialSite::from_wire("Telegram"), None);
    assert_eq!(SocialSite::from_wire("https://t.me/iK4w4"), None);
    assert_eq!(SocialSite::from_wire(""), None);
}

// ---------------------------------------------------------------------------
// dedupe retirement: a destroyed chrome generation
// must never speak again
// ---------------------------------------------------------------------------

#[test]
fn dedupe_retired_boot_is_dropped_forever() {
    let mut d = Dedupe::new(16);
    let gen1 = parse_command(r#"{"boot":"gen1","req":1,"t":"ready"}"#).expect("parse");
    assert!(d.check(&gen1), "gen1 first delivery accepted");
    // The watchdog destroys gen1's WebView and retires its boot.
    d.retire_current_boot();
    // A stale gen1 command still queued in the event loop (even a
    // late `ready`, even a fresh req number) is dropped…
    let stale_ready = parse_command(r#"{"boot":"gen1","req":2,"t":"ready"}"#).expect("parse");
    assert!(!d.check(&stale_ready), "retired boot must be dropped");
    let stale_close = parse_command(r#"{"boot":"gen1","req":3,"t":"win_close"}"#).expect("parse");
    assert!(!d.check(&stale_close), "retired boot must stay dropped");
    // …and dropping it must NOT disturb the live generation: gen2's
    // boot is adopted once and its dedupe state survives further
    // stale deliveries.
    let gen2 = parse_command(r#"{"boot":"gen2","req":1,"t":"ready"}"#).expect("parse");
    assert!(d.check(&gen2), "gen2 first delivery accepted");
    let stale_again = parse_command(r#"{"boot":"gen1","req":9,"t":"reload"}"#).expect("parse");
    assert!(
        !d.check(&stale_again),
        "gen1 stays retired after gen2 boots"
    );
    assert!(
        !d.check(&gen2),
        "gen2 dedupe state must survive stale gen1 traffic"
    );
    // Retiring with no live boot is a no-op, not a panic.
    let mut fresh = Dedupe::new(16);
    fresh.retire_current_boot();
    let env = parse_command(&cmd_json("reload")).expect("parse");
    assert!(fresh.check(&env));
}

// ---------------------------------------------------------------------------
// normalize_pico_url: fold ONLY Pico's internal hosts
// ---------------------------------------------------------------------------

#[test]
fn normalize_folds_only_internal_hosts() {
    // Wry's rewrites of Pico's own pages/actions fold back.
    for (raw, want) in [
        ("https://pico.chrome/", "pico://chrome/"),
        ("https://pico.chrome", "pico://chrome"),
        ("http://pico.start/", "pico://start/"),
        ("https://pico.recent/3", "pico://recent/3"),
        ("https://pico.pick-file/", "pico://pick-file/"),
        ("https://pico.social/telegram", "pico://social/telegram"),
        // The band's Reset anchor folds too (A1/A4).
        ("https://pico.stats-reset/", "pico://stats-reset/"),
        ("https://pico.stats-reset", "pico://stats-reset"),
        ("pico://chrome", "pico://chrome"),
        ("pico://start", "pico://start"),
    ] {
        assert_eq!(normalize_pico_url(raw), want, "fold of {raw}");
    }
    // Real websites on pico.* domains are NOT folded — they stay
    // ordinary https URLs and remain browsable.
    for raw in [
        "https://pico.dev/",
        "https://pico.sh/docs",
        "https://pico.example.com/",
        "https://pico.chrome.evil.example/",
    ] {
        assert_eq!(normalize_pico_url(raw), raw, "{raw} must not fold");
    }
    // Trick shapes never fold INTO an internal page: a dotted host
    // is not an internal host even when its first label matches.
    assert_ne!(
        normalize_pico_url("https://pico.chrome.evil.example/"),
        "pico://chrome/"
    );
    // Ordinary URLs pass through untouched.
    assert_eq!(
        normalize_pico_url("https://example.com/pico.chrome"),
        "https://example.com/pico.chrome"
    );
}

#[test]
fn dedupe_stays_bounded() {
    let mut d = Dedupe::new(16);
    for req in 0..500u64 {
        let body = format!(r#"{{"boot":"b","req":{req},"t":"reload"}}"#);
        let env = parse_command(&body).expect("parse");
        assert!(d.check(&env));
    }
    // The oldest entries were evicted (that's fine — req ids are
    // monotonic per boot, an evicted replay is ancient history).
    let old = parse_command(r#"{"boot":"b","req":0,"t":"reload"}"#).expect("parse");
    assert!(d.check(&old), "evicted id is accepted again by design");
}

// ---------------------------------------------------------------------------
// navigation notes
// ---------------------------------------------------------------------------

#[test]
fn nav_notes_parse_and_classify() {
    let note =
        parse_nav_note(r#"{"kind":"nav","how":"push","href":"http://a.test/x","title":"T"}"#)
            .expect("push note");
    assert_eq!(note.how, NavHow::Push);
    assert_eq!(note.href, "http://a.test/x");
    let note =
        parse_nav_note(r#"{"kind":"nav","how":"pop","href":"https://a.test/"}"#).expect("pop note");
    assert_eq!(note.how, NavHow::Pop);
    assert_eq!(note.title, "");
}

#[test]
fn nav_notes_reject_unknown_fields_and_duplicate_keys() {
    // parse_nav_note is at family strictness, like its
    // sibling report parsers.
    for bad in [
        r#"{"kind":"nav","how":"push","href":"http://a.test/x","title":"T","extra":1}"#,
        r#"{"kind":"nav","how":"push","how":"pop","href":"http://a.test/x"}"#,
    ] {
        assert!(parse_nav_note(bad).is_none(), "{bad} must be dropped");
    }
    // The observer script's exact valid shapes still parse.
    assert!(
        parse_nav_note(r#"{"kind":"nav","how":"push","href":"http://a.test/x","title":"T"}"#)
            .is_some()
    );
    assert!(parse_nav_note(r#"{"kind":"nav","how":"pop","href":"https://a.test/"}"#).is_some());
}

#[test]
fn nav_notes_reject_non_web_and_oversize() {
    for bad in [
        r#"{"kind":"nav","how":"push","href":"file:///etc/passwd"}"#,
        r#"{"kind":"nav","how":"push","href":"pico://start"}"#,
        r#"{"kind":"nav","how":"teleport","href":"http://a.test/"}"#,
        r#"{"kind":"cmd","how":"push","href":"http://a.test/"}"#,
        r#"{"kind":"nav","how":"push"}"#,
        "garbage",
    ] {
        assert!(parse_nav_note(bad).is_none(), "{bad} must be dropped");
    }
    let long_title = "t".repeat(5000);
    let body =
        format!(r#"{{"kind":"nav","how":"init","href":"http://a.test/","title":"{long_title}"}}"#);
    let note = parse_nav_note(&body).expect("long titles truncate, not drop");
    assert!(note.title.chars().count() <= 512);
}

#[test]
fn file_url_conversion_is_windows_only_safe() {
    // On any platform a file:// URL inside a served page is not a
    // local path we honor; the helper exists for completeness.
    let p = pico_core::core::addr::file_url_to_path("http://example.com/x");
    assert_eq!(p, None::<PathBuf>);
    // A genuine file:// URL converts (the app re-checks it through
    // the UNC gate and canonicalization before touching the disk).
    assert_eq!(
        pico_core::core::addr::file_url_to_path("file:///tmp/x.html"),
        Some(PathBuf::from("/tmp/x.html"))
    );
    // UNC file URLs never convert to a local path.
    assert_eq!(
        pico_core::core::addr::file_url_to_path("file://evil.example/share/x.html"),
        None::<PathBuf>
    );
}

#[test]
fn file_url_drive_forms_share_one_pipeline() {
    // The backslash drive form converts like
    // the slash form — through the same percent-decoding
    // and control rejection, not a parallel early return.
    let norm = |p: PathBuf| p.to_string_lossy().replace('\\', "/");
    assert_eq!(
        norm(
            pico_core::core::addr::file_url_to_path(r"file://C:\Users\me\page.html")
                .expect("backslash drive form converts")
        ),
        "C:/Users/me/page.html"
    );
    assert_eq!(
        norm(
            pico_core::core::addr::file_url_to_path("file://C:/my%20file.html")
                .expect("slash drive form converts")
        ),
        "C:/my file.html"
    );
    // An encoded control is rejected in the backslash form
    // exactly as in the slash form.
    assert_eq!(
        pico_core::core::addr::file_url_to_path(r"file://C:\evil%00.html"),
        None::<PathBuf>
    );
}

#[test]
fn mixed_separator_unc_and_device_forms_are_refused() {
    // Windows treats `/` and `\` as the same
    // separator, so mixed spellings are UNC/device paths
    // too — the gates classify on both-separator prefixes
    // and separator-squashed namespace spellings.
    for p in [
        r"\/.\pipe\namedpipe",
        r"/\.\pipe\namedpipe",
        r"\/evil.example\share\x.html",
        r"/\evil.example/share/x.html",
        r"\device/foo",
        "/??/C:/x",
    ] {
        assert!(!is_safe_local_path(Path::new(p)), "{p} must be unsafe");
    }
    assert!(is_unc_address(r"\/evil.example\share"));
    assert!(is_unc_address(r"/\evil.example\share"));
    assert!(!is_safe_local_path(Path::new(r"\\evil.example\share")));
    assert!(!is_safe_local_path(Path::new("//evil.example/share")));
    assert!(is_safe_local_path(Path::new(r"\\?\C:\Users\me")));
    assert!(is_safe_local_path(Path::new(r"C:\Users\me\page.html")));
    assert!(is_safe_local_path(Path::new("/tmp/x.html")));
    assert!(!is_unc_address(r"C:\Users\me"));
}

#[test]
fn dirty_tails_are_not_minted_into_urls() {
    // Whitespace/backslash tails fall through
    // (to search / refusal) instead of riding verbatim into
    // a minted URL the navigation allowlist would reject.
    for input in ["localhost/my page.html", "[::1]/my page.html"] {
        match parse_input(input) {
            Some(Target::Url(u)) => assert!(
                u.starts_with("https://www.google.com/search?q="),
                "{input} minted {u}"
            ),
            other => panic!("{input}: expected a search, got {other:?}"),
        }
    }
    assert_eq!(parse_input("example.com:8080/a\\b"), None);
}

#[test]
fn localhost_subdomains_are_http() {
    // `*.localhost` is a local dev host in
    // every form, like `localhost` itself.
    assert_eq!(
        parse_input("foo.localhost:5173"),
        Some(Target::Url("http://foo.localhost:5173".to_string()))
    );
    assert_eq!(
        parse_input("foo.localhost"),
        Some(Target::Url("http://foo.localhost".to_string()))
    );
    assert_eq!(
        parse_input("app.localhost/dashboard"),
        Some(Target::Url("http://app.localhost/dashboard".to_string()))
    );
}

#[test]
fn navigate_text_boundary_is_exact() {
    // 8192 bytes of navigate text is the cap: at it passes, above fails.
    let at = format!(
        r#"{{"boot":"b","req":1,"t":"navigate","text":"{}"}}"#,
        "a".repeat(8192)
    );
    assert!(parse_command(&at).is_ok());
    let over = format!(
        r#"{{"boot":"b","req":1,"t":"navigate","text":"{}"}}"#,
        "a".repeat(8193)
    );
    assert!(parse_command(&over).is_err());
    // A nav note with an over-cap href is dropped, not truncated.
    let long_href = format!(
        r#"{{"kind":"nav","how":"push","href":"http://a.test/{}"}}"#,
        "p".repeat(9000)
    );
    assert!(parse_nav_note(&long_href).is_none());
}

// ---------------------------------------------------------------------
// shield_prune IPC parsing (caps, shape, forgery posture)
// ---------------------------------------------------------------------

use pico_core::core::ipc::{looks_like_shield_prune, parse_shield_prune};

#[test]
fn shield_prune_parses_well_formed_reports() {
    let body = r#"{"kind":"shield_prune","items":[{"p":"adPlacements","n":3},{"p":"entries.[-].command.reelWatchEndpoint.adClientParams.isAd","n":12}]}"#;
    assert!(looks_like_shield_prune(body));
    let items = parse_shield_prune(body).expect("well-formed");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].path, "adPlacements");
    assert_eq!(items[0].count, 3);
    assert_eq!(items[1].count, 12);
}

#[test]
fn shield_prune_rejects_other_kinds_and_garbage() {
    assert!(parse_shield_prune(r#"{"kind":"nav","items":[]}"#).is_none());
    assert!(parse_shield_prune("not json").is_none());
    assert!(parse_shield_prune(r#"{"kind":"shield_prune"}"#).is_none());
    assert!(!looks_like_shield_prune(
        r#"{"kind":"nav","how":"init","href":"https://x.example/"}"#
    ));
    // Oversized body: rejected by length before parsing.
    let big = format!(
        "{{\"kind\":\"shield_prune\",\"items\":[{{\"p\":\"{}\",\"n\":1}}]}}",
        "a".repeat(20_000)
    );
    assert!(parse_shield_prune(&big).is_none());
    assert!(!looks_like_shield_prune(&big));
}

#[test]
fn report_pre_filters_match_the_kind_assignment_not_quoted_words() {
    // A nav note whose page TITLE contains
    // the quoted marker words must route as a nav note, never
    // into a report branch (each handler branch returns
    // unconditionally, so a misroute swallows the note).
    use pico_core::core::ipc::looks_like_shield_pruned;
    let note = r#"{"kind":"nav","how":"push","href":"https://x.example/","title":"all about \"shield_prune\" and \"lite_chosen\" and \"shield_pruned\""}"#;
    assert!(!looks_like_shield_prune(note));
    assert!(!looks_like_lite_chosen(note));
    assert!(!looks_like_shield_pruned(note));
    // The genuine bodies still match.
    assert!(looks_like_shield_prune(
        r#"{"kind":"shield_prune","items":[]}"#
    ));
    assert!(looks_like_lite_chosen(r#"{"kind":"lite_chosen"}"#));
    assert!(looks_like_shield_pruned(
        r#"{"kind":"shield_pruned","bytes":1,"events":1}"#
    ));
}

#[test]
fn shield_prune_caps_items_paths_and_counts() {
    // 17 items: over the cap, whole message refused.
    let items: Vec<String> = (0..17)
        .map(|i| format!("{{\"p\":\"p{i}\",\"n\":1}}"))
        .collect();
    let body = format!(
        "{{\"kind\":\"shield_prune\",\"items\":[{}]}}",
        items.join(",")
    );
    assert!(parse_shield_prune(&body).is_none());
    // Bad items are dropped individually; counts clamp.
    let body = r#"{"kind":"shield_prune","items":[{"p":"","n":1},{"p":"ok.path","n":0},{"p":"ok.path","n":999999999},{"p":"badpath","n":2}]}"#;
    let items = parse_shield_prune(body).expect("parses");
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].count, 100_000,
        "count clamps to the payload ceiling"
    );
    assert_eq!(items[1].path, "badpath");
    // Control characters in a path: dropped.
    let body = "{\"kind\":\"shield_prune\",\"items\":[{\"p\":\"a\\u0007b\",\"n\":1}]}";
    let items = parse_shield_prune(body).expect("parses");
    assert!(items.is_empty());
}

// ---------------------------------------------------------------------------
// lite_chosen IPC parsing (payload-free, forgery posture)
// ---------------------------------------------------------------------------

use pico_core::core::ipc::{looks_like_lite_chosen, parse_lite_chosen};

#[test]
fn lite_chosen_parses_only_the_exact_report() {
    assert!(looks_like_lite_chosen(r#"{"kind":"lite_chosen"}"#));
    assert!(parse_lite_chosen(r#"{"kind":"lite_chosen"}"#));
    // Any payload at all is a rejection: the report is the fact,
    // nothing rides along (deny_unknown_fields).
    assert!(!parse_lite_chosen(
        r#"{"kind":"lite_chosen","url":"https://evil.example/"}"#
    ));
    assert!(!parse_lite_chosen(r#"{"kind":"lite_chosen","n":1}"#));
    // Other kinds and garbage never parse.
    assert!(!parse_lite_chosen(r#"{"kind":"nav"}"#));
    assert!(!parse_lite_chosen(r#"{"kind":"shield_prune"}"#));
    assert!(!parse_lite_chosen("not json"));
    assert!(!parse_lite_chosen(""));
    assert!(!looks_like_lite_chosen(r#"{"kind":"nav"}"#));
    // Oversized bodies are rejected by both stages.
    let big = format!(
        "{{\"kind\":\"lite_chosen\",\"pad\":\"{}\"}}",
        "x".repeat(70_000)
    );
    assert!(!looks_like_lite_chosen(&big));
    assert!(!parse_lite_chosen(&big));
}

use pico_core::core::addr::{submit_route, SubmitRoute};

/// The dispatch-layer distinction: an address-bar
/// submission on a start tab converts it in place (URL and file
/// targets alike); on a content tab a URL loads in place and a
/// file keeps its open-in-new-tab route. Start-PAGE launcher
/// actions never pass through submit_route at all — they are
/// dispatched by core::action and keep OpenNew semantics there.
#[test]
fn submit_route_matrix() {
    let url = Target::Url("https://example.com/".to_string());
    let search = Target::Url("https://www.google.com/search?q=x".to_string());
    let file = Target::File(std::path::PathBuf::from("/tmp/a.html"));
    assert_eq!(submit_route(true, &url), SubmitRoute::ConvertStart);
    assert_eq!(submit_route(true, &search), SubmitRoute::ConvertStart);
    assert_eq!(submit_route(true, &file), SubmitRoute::ConvertStartWithFile);
    assert_eq!(submit_route(false, &url), SubmitRoute::LoadCurrent);
    assert_eq!(submit_route(false, &file), SubmitRoute::OpenFileInNewTab);
}

/// The picker speaks three verbs: open, close, and set. The
/// set id is bounded at parse time (the app re-validates it
/// against the palette table before persisting anything).
#[test]
fn theme_commands_parse() {
    let env = parse_command(&cmd_json("palette")).expect("palette parses");
    assert_eq!(env.cmd, Command::Palette);
    let env = parse_command(&cmd_json("palette_close")).expect("palette_close parses");
    assert_eq!(env.cmd, Command::PaletteClose);
    let env = parse_command(r#"{"boot":"b","req":3,"t":"theme_set","id":"ember"}"#)
        .expect("theme_set parses");
    assert_eq!(env.cmd, Command::ThemeSet { id: "ember".into() });
    // A page cannot invent an unbounded id.
    let huge = format!(
        r#"{{"boot":"b","req":4,"t":"theme_set","id":"{}"}}"#,
        "x".repeat(200)
    );
    assert!(
        parse_command(&huge).is_err(),
        "oversized id must be rejected"
    );
    assert!(parse_command(r#"{"boot":"b","req":5,"t":"theme_set"}"#).is_err());
    assert!(
        parse_command(r#"{"boot":"b","req":6,"t":"theme_set","id":""}"#).is_err(),
        "empty id must be rejected"
    );
}

// ---------------------------------------------------------------------------
// The bad-port and bracket matrices
// ---------------------------------------------------------------------------

#[test]
fn bad_ports_are_refused_uniformly() {
    for bad in [
        "127.0.0.1:99999",
        "127.0.0.1:0",
        "[::1]:99999",
        "[::1]:0",
        ":99999",
        ":0",
        "65536",
        "0",
        "00",
        "example.com:99999",
        "localhost:abc",
        "256.256.256.256:8080",
    ] {
        assert_eq!(
            parse_input(bad),
            None,
            "{bad} must be refused, not searched"
        );
    }
    // The valid neighbours of every refused form still navigate.
    assert_eq!(
        parse_input("127.0.0.1:65535"),
        Some(Target::Url("http://127.0.0.1:65535".to_string()))
    );
    assert_eq!(
        parse_input(":8080"),
        Some(Target::Url("http://127.0.0.1:8080/".to_string()))
    );
}

#[test]
fn bracketed_ipv6_suffixes_navigate() {
    for (input, want) in [
        ("[::1]/path", "http://[::1]/path"),
        ("[::1]?q=1", "http://[::1]?q=1"),
        ("[::1]#f", "http://[::1]#f"),
        ("[::1]", "http://[::1]"),
    ] {
        assert_eq!(
            parse_input(input),
            Some(Target::Url(want.to_string())),
            "{input}"
        );
    }
}

#[test]
fn bare_loopback_and_unspecified_go_http() {
    assert_eq!(
        parse_input("127.0.0.1"),
        Some(Target::Url("http://127.0.0.1".to_string()))
    );
    assert_eq!(
        parse_input("127.0.0.1/app"),
        Some(Target::Url("http://127.0.0.1/app".to_string()))
    );
    assert_eq!(
        parse_input("0.0.0.0"),
        Some(Target::Url("http://0.0.0.0".to_string()))
    );
    // LAN addresses cannot hold public certificates: plain http,
    // the same as their with-port form. Public addresses keep https.
    for (typed, want) in [
        ("192.168.1.1", "http://192.168.1.1"),
        ("10.0.0.5/admin", "http://10.0.0.5/admin"),
        ("172.16.4.2", "http://172.16.4.2"),
        ("169.254.10.1", "http://169.254.10.1"),
        ("100.64.0.1", "http://100.64.0.1"),
        ("172.32.0.1", "https://172.32.0.1"),
        ("1.1.1.1", "https://1.1.1.1"),
    ] {
        assert_eq!(
            parse_input(typed),
            Some(Target::Url(want.to_string())),
            "{typed}"
        );
    }
}

#[test]
fn local_only_host_names_open_over_http() {
    for (typed, want) in [
        ("printer.local", "http://printer.local"),
        ("app.test:3000/x", "http://app.test:3000/x"),
        ("nas.home.arpa", "http://nas.home.arpa"),
        ("api.internal:8080", "http://api.internal:8080"),
        ("router.lan", "http://router.lan"),
        ("app.localhost", "http://app.localhost"),
        ("example.com:8443", "https://example.com:8443"),
        ("local.com", "https://local.com"),
    ] {
        assert_eq!(
            parse_input(typed),
            Some(Target::Url(want.to_string())),
            "{typed}"
        );
    }
}

#[test]
fn credentialed_urls_typed_pass_pageminted_denied() {
    use pico_core::core::addr::{route_new_window, NewWindowRoute};
    // Typed by the user: preserved verbatim (their own act).
    assert_eq!(
        parse_input("http://user:pass@example.com/"),
        Some(Target::Url("http://user:pass@example.com/".to_string()))
    );
    // Minted by a page via window.open: denied.
    assert!(matches!(
        route_new_window("https://google.com:443@evil.example/"),
        NewWindowRoute::Deny("credentialed-url")
    ));
    assert!(matches!(
        route_new_window("https://example.com/"),
        NewWindowRoute::OpenTab(_)
    ));
}

// ---------------------------------------------------------------------------
// parse_command rejects unknown fields;:
// the userinfo navigation predicate's decision table.
// ---------------------------------------------------------------------------

#[test]
fn commands_reject_unknown_fields() {
    // A valid navigate command carrying an extra field is
    // rejected — serde's internally-tagged enum would
    // otherwise ignore the key silently.
    assert!(
        parse_command(r#"{"boot":"b","req":1,"t":"navigate","text":"example.com","tab":9}"#)
            .is_err()
    );
    // A junk field on a field-carrying variant (theme_set).
    assert!(
        parse_command(r#"{"boot":"b","req":1,"t":"theme_set","id":"forest","junk":true}"#).is_err()
    );
    // A junk field on cycle_tab.
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"cycle_tab","dir":1,"text":"x"}"#).is_err());
    // A junk field on a field-less variant.
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"new_tab","tab":9}"#).is_err());
    assert!(parse_command(
        r#"{"boot":"b","req":1,"t":"social","site":"telegram","url":"https://evil.example"}"#
    )
    .is_err());
    // Another variant's field is unknown HERE even though it
    // exists elsewhere in the protocol.
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"close_tab","tab":3,"dir":1}"#).is_err());
    // The clean shapes keep parsing (the whole existing suite
    // pins them too).
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"navigate","text":"example.com"}"#).is_ok());
    assert!(parse_command(r#"{"v":1,"boot":"b","req":1,"t":"theme_set","id":"forest"}"#).is_ok());
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"cycle_tab","dir":-1}"#).is_ok());
    assert!(parse_command(r#"{"boot":"b","req":1,"t":"new_tab"}"#).is_ok());
}

#[test]
fn userinfo_nav_allowed_decision_table() {
    use pico_core::core::ipc::userinfo_nav_allowed;
    let typed = "https://user:pass@example.com/account";
    // No userinfo: not this predicate's concern, always true.
    assert!(userinfo_nav_allowed("https://example.com/", None));
    assert!(userinfo_nav_allowed(
        "https://example.com/",
        Some("https://other.example/")
    ));
    // Credentialed + exact expectation (the typed URL): true.
    assert!(userinfo_nav_allowed(typed, Some(typed)));
    // Credentialed without an expectation: false.
    assert!(!userinfo_nav_allowed(typed, None));
    // Credentialed with a DIFFERENT expectation (a page
    // racing the user's own submission): false.
    assert!(!userinfo_nav_allowed(
        "https://google.com:443@evil.example/",
        Some(typed)
    ));
    // A near-miss expectation (trailing slash) is not a match:
    // the comparison is byte-exact.
    assert!(!userinfo_nav_allowed(
        typed,
        Some("https://user:pass@example.com/account/")
    ));
    // An '@' in the PATH is not userinfo.
    assert!(userinfo_nav_allowed("https://example.com/@user", None));
}

// ---------------------------------------------------------------------------
// Downloads commands: the downloads variants of the chrome
// `Command` enum were deleted by design in the rebuild — every
// downloads verb on every surface now travels as a canonical
// `{"kind":"dl", ...}` body, and its parse contract lives in
// `core::dlcmd`'s unit tests plus `tests/dl_replay.rs` (dispatch)
// and `tests/dl_pair.rs` (the JS/Rust pair law). Nothing downloads-
// shaped remains for `parse_command` to assert here.
// ---------------------------------------------------------------------------

#[test]
fn parse_input_direct_over_cap_prose_searches_without_panic() {
    // Gap: parse_input called directly (no IPC cap in the
    // way) with a multi-KB prose string produces a search URL —
    // linear work, no panic, no truncation of the query.
    let prose = "word ".repeat(5000);
    match parse_input(&prose) {
        Some(Target::Url(u)) => {
            assert!(u.starts_with("https://www.google.com/search?q="));
            assert!(u.len() > 20_000);
        }
        other => panic!("expected a search URL, got {other:?}"),
    }
}

// ---------------------------------------------------------------------
// Userinfo helpers + shield_prune strictness
// ---------------------------------------------------------------------

use pico_core::core::ipc::{url_has_userinfo, userinfo_adoption_allowed};

#[test]
fn url_has_userinfo_reads_the_authority_only() {
    assert!(url_has_userinfo("https://user:pass@h.example/x"));
    assert!(url_has_userinfo("https://user@h.example/"));
    assert!(!url_has_userinfo("https://h.example/x@y"));
    assert!(!url_has_userinfo("https://h.example/x"));
    assert!(!url_has_userinfo("about:blank"));
}

#[test]
fn userinfo_adoption_requires_an_exact_marker() {
    // on_page_load is the second layer
    // behind the navigation handler. A credentialed URL may
    // be ADOPTED into tab state only when the navigation
    // handler recorded an exact expectation match for it —
    // a redirect chain that lands on a credentialed URL
    // without the handler's blessing is refused adoption.
    let url = "https://google.com:443@evil.example/x";
    assert!(!userinfo_adoption_allowed(url, None));
    assert!(!userinfo_adoption_allowed(
        url,
        Some("https://other.example/")
    ));
    assert!(userinfo_adoption_allowed(url, Some(url)));
    // Non-credentialed URLs adopt freely, marker or not.
    assert!(userinfo_adoption_allowed("https://h.example/", None));
}

#[test]
fn shield_prune_rejects_unknown_fields() {
    // parse_shield_prune was the one
    // report parser without deny_unknown_fields — its two
    // siblings (lite_chosen, shield_pruned) both reject.
    assert!(
        parse_shield_prune(r#"{"kind":"shield_prune","items":[{"p":"a.b","n":1}],"extra":1}"#)
            .is_none()
    );
    assert!(
        parse_shield_prune(r#"{"kind":"shield_prune","items":[{"p":"a.b","n":1,"x":2}]}"#)
            .is_none()
    );
    // The exact shape still parses.
    assert!(parse_shield_prune(r#"{"kind":"shield_prune","items":[{"p":"a.b","n":1}]}"#).is_some());
}

#[test]
fn shield_prune_paths_are_cut_at_query_and_fragment() {
    // Item paths are page-controlled text logged verbatim
    // under a trusted-looking prefix.
    let body = r#"{"kind":"shield_prune","items":[{"p":"https://x.example/a?code=SECRET#tok","n":1},{"p":"real.prop.path","n":2}]}"#;
    let items = parse_shield_prune(body).expect("well-formed");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].path, "https://x.example/a");
    assert!(!items[0].path.contains("SECRET"));
    assert_eq!(items[1].path, "real.prop.path");
}

#[test]
fn strict_envelope_id_enforces_version_and_boot_bounds() {
    use pico_core::core::ipc::strict_envelope_id;
    let ok = serde_json::json!({"v": 1, "boot": "b1", "req": 7});
    assert_eq!(strict_envelope_id(&ok), Some(("b1".to_string(), 7)));
    let absent_v = serde_json::json!({"boot": "b1", "req": 7});
    assert_eq!(strict_envelope_id(&absent_v), Some(("b1".to_string(), 7)));
    let future = serde_json::json!({"v": 999, "boot": "b1", "req": 7});
    assert_eq!(strict_envelope_id(&future), None);
    let long_boot = serde_json::json!({"boot": "x".repeat(138), "req": 7});
    assert_eq!(strict_envelope_id(&long_boot), None);
    let empty_boot = serde_json::json!({"boot": "", "req": 7});
    assert_eq!(strict_envelope_id(&empty_boot), None);
    let no_req = serde_json::json!({"boot": "b1"});
    assert_eq!(strict_envelope_id(&no_req), None);
}

#[test]
fn duplicate_top_level_keys_are_detected() {
    use pico_core::core::ipc::{json_object_has_duplicate_keys, parse_command};
    assert!(json_object_has_duplicate_keys(
        r#"{"action":"pause","action":"clear-all"}"#
    ));
    // An escaped spelling of the same key is the same key.
    assert!(json_object_has_duplicate_keys(
        r#"{"action":"pause","acti\u006fn":"clear-all"}"#
    ));
    // Duplicates in NESTED objects are not this check's
    // business (the strict parsers own those shapes).
    assert!(!json_object_has_duplicate_keys(
        r#"{"a":{"x":1,"x":2},"b":[1,2]}"#
    ));
    assert!(!json_object_has_duplicate_keys(
        r#"{"a":"} not a brace","b":2}"#
    ));
    assert!(!json_object_has_duplicate_keys(r#"{"a":1,"b":2}"#));
    assert!(!json_object_has_duplicate_keys("not json"));
    // And parse_command refuses a duplicated key outright.
    let dup = r#"{"boot":"b","req":1,"req":2,"t":"win_min"}"#;
    assert!(parse_command(dup).is_err());
}

#[test]
fn web_origin_canonicalizes_ipv6_spellings() {
    // The expanded and compressed spellings of one
    // IPv6 host are ONE origin — the host renders
    // from the parsed Ipv6Addr, not the as-written
    // literal. (No test pinned the long form before
    // this change; the split was the bug, not a
    // contract.)
    use pico_core::core::addr::{same_origin, web_origin};
    assert_eq!(
        web_origin("http://[0:0:0:0:0:0:0:1]/"),
        web_origin("http://[::1]/")
    );
    assert_eq!(
        web_origin("http://[::1]/"),
        Some(("http".to_string(), "::1".to_string(), 80)),
        "the host renders in the parsed address's compressed form"
    );
    assert!(same_origin(
        "http://[0:0:0:0:0:0:0:1]:8080/a",
        "http://[::1]:8080/b"
    ));
    assert!(!same_origin("http://[::1]/", "http://[::2]/"));
}

#[test]
fn shield_prune_drops_url_shaped_paths() {
    // A forged prune "path" carrying a full
    // credentialed URL must never reach the log;
    // genuine property paths still parse.
    use pico_core::core::ipc::parse_shield_prune;
    let forged = r#"{"kind":"shield_prune","items":[
        {"p":"https://user:pass@example.com/secret","n":3},
        {"p":"document.body.firstChild","n":2}
    ]}"#;
    let items = parse_shield_prune(forged).expect("report parses");
    assert_eq!(items.len(), 1, "the URL-shaped item is dropped");
    assert_eq!(items[0].path, "document.body.firstChild");
}

#[test]
fn shield_prune_drops_schemeless_credential_heads() {
    // Credential-shaped heads
    // with NO scheme slipped the `://` userinfo check —
    // bare, slash-prefixed and colon-bearing spellings
    // all carry the secret in the head segment.
    use pico_core::core::ipc::parse_shield_prune;
    let forged = r#"{"kind":"shield_prune","items":[
        {"p":"user:pass@evil.example","n":1},
        {"p":"//user:pass@evil.example/x","n":1},
        {"p":"a:b@evil.example","n":1},
        {"p":"\\\\user:pass@evil.example\\x","n":1},
        {"p":"document.body.firstChild","n":2},
        {"p":"entries.0.adClientParams","n":3}
    ]}"#;
    let items = parse_shield_prune(forged).expect("report parses");
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["document.body.firstChild", "entries.0.adClientParams"],
        "every credential-headed item is dropped, genuine paths stay"
    );
}

#[test]
fn report_prefilters_are_structural_and_whitespace_tolerant() {
    // Whitespace-variant bodies route exactly like
    // compact ones; a kind that merely CONTAINS the
    // word, or a non-object body, does not route at
    // all.
    use pico_core::core::ipc::{
        looks_like_lite_chosen, looks_like_shield_prune, looks_like_shield_pruned,
    };
    assert!(looks_like_shield_prune(
        r#"{ "kind" : "shield_prune", "items" : [] }"#
    ));
    assert!(looks_like_lite_chosen(r#"{ "kind" : "lite_chosen" }"#));
    assert!(looks_like_shield_pruned(
        r#"{ "kind" : "shield_pruned", "bytes" : 1, "events" : 1 }"#
    ));
    // Leading/trailing whitespace is trimmed away.
    assert!(looks_like_shield_prune(
        "  {\"kind\":\"shield_prune\",\"items\":[]}  "
    ));
    // Exact kind only: the pruned/prune pair stays disjoint.
    assert!(!looks_like_shield_prune(
        r#"{"kind":"shield_pruned","bytes":1,"events":1}"#
    ));
    assert!(!looks_like_shield_pruned(
        r#"{"kind":"shield_prune","items":[]}"#
    ));
    // Not an object / not JSON / kind not a string.
    assert!(!looks_like_shield_prune(r#"["shield_prune"]"#));
    assert!(!looks_like_shield_prune(r#"{"kind":7}"#));
    assert!(!looks_like_lite_chosen("shield_prune"));
}
