//! Deterministic robustness sweep over every parser that sees untrusted
//! input: typed addresses, page IPC bodies, HTTP headers, filter lists,
//! file names and URLs.
//!
//! The release profile aborts on panic, so a parser that panics on a
//! hostile page or header takes the whole browser down. Each parser is
//! fed a few thousand inputs built from a seeded generator (no external
//! crates, reproducible on every run) and must return without panicking.
//! Where a parser has an invariant that holds for every input, it is
//! asserted too.

use pico_core::core::{
    action, addr, answer, detect, diagnostics, dlcmd, download, filterpipe, gpupref, icons, ipc,
    lists, lite, media, navcmd, navstore, procfail, qr, redact, server, shield, state, stats,
    tabcmd, teleport, themes,
};

/// Xorshift64*: tiny, fast, and good enough to spread inputs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Fragments that steer generated strings into the interesting corners
/// of URL, path, header and JSON grammars.
const PIECES: &[&str] = &[
    "http://",
    "https://",
    "file:///",
    "pico://",
    "javascript:",
    "data:",
    "//",
    "\\\\",
    "\\",
    "/",
    ":",
    "::",
    "[",
    "]",
    "[::1]",
    "@",
    "#",
    "?",
    "&",
    "=",
    "%",
    "%2F",
    "%00",
    "%zz",
    "%E2%80",
    "..",
    ".",
    "./",
    "../",
    "~",
    "localhost",
    "127.0.0.1",
    "0x7f.1",
    "example.com",
    "pico.dev",
    "C:",
    "C:\\dev\\a.html",
    "\\\\?\\",
    "\\\\.\\",
    "UNC",
    ":8080",
    ":0",
    ":65536",
    ":-1",
    "{",
    "}",
    "\"",
    "\\\"",
    ",",
    "[]",
    "{}",
    "null",
    "true",
    "1e309",
    "-0",
    "18446744073709551616",
    "\"cmd\":",
    "\"tab\":",
    "\"id\":",
    "\"url\":",
    " ",
    "\t",
    "\r\n",
    "\n",
    "\0",
    "\u{200b}",
    "\u{feff}",
    "\u{e0041}",
    "é",
    "€",
    "𝄞",
    "😀",
    "bytes=",
    "-",
    "0-",
    "-0",
    "5-1",
    "GMT",
    "Sun, 06 Nov 1994 08:49:37 GMT",
    "31 Feb",
    "W/\"x\"",
    "\"etag\"",
    "filename=",
    "filename*=UTF-8''",
    "attachment;",
    "||",
    "^",
    "$",
    "##",
    "#@#",
    "#?#",
    "!#if ",
    "!#endif",
    "! Expires: ",
    "days",
    "hours",
    "$removeparam=",
    "$domain=",
    "~a.b",
    "|",
    "*",
    "HTTP/1.1 ",
    "200 OK",
    "<title>",
    "</title>",
    "Server: ",
    "Content-Length: ",
    "\r\n\r\n",
    "<",
    ">",
];

fn gen_string(rng: &mut Rng) -> String {
    let mut s = String::new();
    for _ in 0..rng.below(12) {
        match rng.below(4) {
            0 => {
                let c = char::from_u32(rng.below(0x11_0000) as u32).unwrap_or('?');
                s.push(c);
            }
            1 => {
                for _ in 0..rng.below(6) {
                    s.push(char::from(b' ' + rng.below(95) as u8));
                }
            }
            _ => s.push_str(PIECES[rng.below(PIECES.len())]),
        }
    }
    s
}

fn inputs(seed: u64, n: usize) -> Vec<String> {
    let mut rng = Rng(seed | 1);
    let mut out: Vec<String> = PIECES.iter().map(|p| (*p).to_string()).collect();
    out.push(String::new());
    out.push("a".repeat(70_000));
    out.push("%".repeat(4096));
    out.push("[".repeat(4096));
    out.push("{\"".repeat(2048));
    while out.len() < n {
        out.push(gen_string(&mut rng));
    }
    out
}

#[test]
fn address_bar_parsers_never_panic() {
    for s in inputs(0xA11CE, 6000) {
        let parsed = addr::parse_input(&s);
        if let Some(addr::Target::Url(u)) = &parsed {
            assert!(
                addr::is_allowed_navigation_url(u)
                    || u.starts_with("https://www.google.com/search"),
                "parse_input minted a URL the allowlist rejects: {s:?} -> {u:?}"
            );
        }
        let _ = addr::is_unc_address(&s);
        let _ = addr::web_origin(&s);
        let _ = addr::normalize_pico_url(&s);
        let _ = addr::route_new_window(&s);
        let _ = addr::typed_internal_page(&s);
        let _ = addr::google_search_url(&s);
        let _ = addr::file_url_to_path(&s);
    }
}

#[test]
fn page_ipc_parsers_never_panic() {
    for s in inputs(0x1BC, 6000) {
        let _ = ipc::parse_command(&s);
        let _ = ipc::parse_nav_note(&s);
        let _ = ipc::parse_paint_ack(&s);
        let _ = ipc::parse_lite_chosen(&s);
        let _ = ipc::parse_lite_unchosen(&s);
        let _ = ipc::parse_shield_pruned(&s);
        let _ = ipc::parse_shield_prune(&s);
        let _ = ipc::json_object_has_duplicate_keys(&s);
        let _ = ipc::url_has_userinfo(&s);
        let _ = dlcmd::parse_dl_body(&s);
        let _ = dlcmd::action_label(&s);
        let _ = navcmd::parse_nav_body(&s);
        let _ = navcmd::action_label(&s);
        let _ = tabcmd::parse_tab_body(&s);
        let _ = tabcmd::action_label(&s);
        let _ = action::looks_like_action(&s);
        let _ = action::is_action_url(&s);
    }
}

#[test]
fn http_and_header_parsers_never_panic() {
    for s in inputs(0x4774, 6000) {
        let _ = server::percent_decode(&s);
        let _ = server::normalize_relative_path(&s);
        let _ = server::parse_range(&s, 1000);
        let _ = server::parse_range(&s, 0);
        let _ = server::parse_range(&s, u64::MAX);
        if let Some(t) = server::parse_http_date(&s) {
            // Every accepted date must survive a format/parse round trip.
            assert_eq!(
                server::parse_http_date(&server::format_http_date(t)),
                Some(t),
                "http-date round trip broke for {s:?}"
            );
        }
        let _ = download::parse_content_range(&s);
        let _ = download::file_name_from_disposition(&s);
        let _ = download::strong_etag(&s);
        let _ = download::http_status_of(&s);
        let _ = download::classify_failure(&s);
        let _ = detect::parse_http_response(&s);
        let _ = detect::parse_title(&s);
        let _ = detect::clean_title(&s);
        let _ = detect::process_label(&s);
    }
}

#[test]
fn url_and_file_name_helpers_never_panic() {
    for s in inputs(0xF11E, 6000) {
        let name = download::sanitize_file_name(&s);
        assert!(
            !name.is_empty(),
            "sanitize_file_name returned empty for {s:?}"
        );
        assert!(
            !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
            "unsafe character survived sanitizing {s:?} -> {name:?}"
        );
        let _ = download::file_name_from_url(&s);
        let _ = download::url_host(&s);
        let _ = download::is_downloadable_url(&s);
        let _ = download::triage_download_uri(&s);
        let _ = download::strip_url_userinfo(&s);
        let _ = redact::redact_url(&s);
        let _ = redact::cap_and_clean(&s);
        let _ = navstore::host_of(&s);
        let _ = navstore::fallback_title(&s);
        let _ = navstore::canonical_nav_key(&s);
        let _ = navstore::is_recordable_url(&s);
        let _ = tabcmd::has_query_secret(&s);
        let _ = tabcmd::has_persisted_secret(&s);
        let _ = icons::icon_host_key(&s);
        let _ = lite::is_media_stream_url(&s);
        let _ = lite::is_watch_shaped_url(&s);
        let _ = lite::watch_identity(&s);
        let _ = media::args_are_media_safe(&s);
        let _ = media::probe_target(&s);
        let _ = filterpipe::classify_origin(&s);
        let _ = shield::host_of(&s);
        let _ = shield::is_local_host(&s);
        let _ = shield::registrable_domain(&s);
    }
}

#[test]
fn filter_list_compiler_never_panics() {
    let mut rng = Rng(0x5A1E1D);
    for _ in 0..200 {
        let mut list = String::from("[Adblock Plus 2.0]\n");
        for _ in 0..rng.below(40) {
            let line: String = (0..rng.below(5))
                .map(|_| PIECES[rng.below(PIECES.len())])
                .collect();
            list.push_str(&line);
            list.push('\n');
        }
        let _ = lists::validate_list_text(&list);
        let _ = lists::parse_expires(&list);
        let engine = shield::ShieldEngine::compile(&[&list]);
        for u in [
            "https://ads.example.com/x.js",
            "http://127.0.0.1:5173/",
            &list,
        ] {
            let _ = engine.decide(u, "https://example.com/", shield::ResourceType::Script);
        }
    }
}

#[test]
fn qr_encoder_handles_every_length_up_to_capacity() {
    let mut rng = Rng(0x9C);
    for len in 0..=3000 {
        let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        match qr::encode(&data) {
            Ok(m) => assert!(m.size >= 21, "a QR symbol is at least 21 modules"),
            Err(qr::QrError::Empty) => assert_eq!(len, 0, "only an empty payload is Empty"),
            Err(qr::QrError::TooLong { bytes }) => assert_eq!(bytes, len),
        }
    }
}

#[test]
fn header_values_and_persisted_fields_never_panic() {
    let lan = Some(std::net::Ipv4Addr::new(192, 168, 1, 20));
    for s in inputs(0xD47E, 6000) {
        if let Some(ms) = download::parse_retry_after_ms(&s, 1_000_000) {
            // A date in the past is a zero delay, never a wrap.
            assert!(ms < u64::MAX / 2 || s.trim().bytes().all(|b| b.is_ascii_digit()));
        }
        let _ = server::parse_request_head(s.as_bytes(), 8080);
        let _ = stats::parse_content_length(Some(&s));
        let _ = state::verbatim_form(&s);
        let _ = media::compose_user_agent(Some(&s));
        let _ = teleport::resolve(&s, lan, false);
        let _ = teleport::resolve(&s, None, true);
        let c = themes::Rgb::from_hex(&s);
        if s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
            assert!(
                c.to_hex().eq_ignore_ascii_case(&s),
                "hex round trip broke for {s:?}"
            );
        }
    }
}

#[test]
fn history_suggestions_never_panic_on_any_query() {
    let mut store = navstore::NavStore::default();
    let mut now = 1_700_000_000_000u64;
    for s in inputs(0x5E7, 600) {
        now += 1000;
        let _ = store.record_visit(&format!("https://example.com/{s}"), &s, now);
        let _ = store.toggle_bookmark(&format!("https://{s}.test/"), &s, now);
    }
    for q in inputs(0x5E8, 3000) {
        let _ = store.suggestions(&q, now, 8);
        let _ = store.search_history(&q);
    }
}

#[test]
fn far_future_and_malformed_http_dates_are_rejected() {
    for bad in [
        "Sun, 06 Nov 99999999999999 08:49:37 GMT",
        "Sun, 06 Nov +1994 08:49:37 GMT",
        "Sun, 6 Nov 1994 08:49:37 GMT",
        "Sun, 06 Nov 1994 8:49:37 GMT",
        "Sun, 06 Nov 1994 08:49:37:00 GMT",
        "Sun, 31 Apr 2025 08:49:37 GMT",
    ] {
        assert_eq!(server::parse_http_date(bad), None, "{bad:?}");
        assert_eq!(download::parse_retry_after_ms(bad, 0), None, "{bad:?}");
    }
    assert_eq!(
        download::parse_retry_after_ms("99999999999999999999999", 0),
        Some(u64::MAX),
        "an overlong delay saturates; the caller caps it"
    );
}

#[test]
fn local_answer_and_shell_policies_never_panic() {
    // The address-bar answer engine was the one parser
    // this sweep missed: seed it with shapes that reach
    // its grammars (calculations, tokens, headers,
    // identifiers), then mutate — truncations, splices,
    // unicode inserts — because its slicing is where a
    // multibyte panic would live.
    const SEEDS: &[&str] = &[
        "2+2",
        "sqrt(2)",
        "15% of 200",
        "10 km to miles",
        "#ff8800",
        "rgb(255,128,0)",
        "978-3-16-148410-0",
        "DE89370400440532013000",
        "550e8400-e29b-41d4-a716-446655440000",
        "jwt decode eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjF9.sig",
        "json format {\"a\":[1,2,{\"b\":\"é😀\"}]}",
        "aGVsbG8gd29ybGQ=",
        "sha256 abc",
        "cidr 192.168.1.10/24",
        "cron */5 * * * *",
        "chmod 755",
        "unix 1700000000",
        "100°F to C",
        "1e999",
        "999999999999999999999!",
        "authorization Bearer abc.def",
        "count héllo wörld 😀",
        "iban GB29NWBK60161331926819",
        "semver 1.2.3-beta.1+build",
        "aa:bb:cc:dd:ee:ff",
        "2024-02-29",
        "12:30:45",
        "base64 aGVsbG8=",
        "hex deadbeef",
        "rot13 hello",
        "morse ... --- ...",
        "roman MCMXCIV",
        "color oklch(0.7 0.15 240)",
    ];
    const INSERTS: &[&str] = &[
        "é",
        "😀",
        "\u{202e}",
        "/",
        "\\",
        "%",
        "#",
        "?",
        "@",
        "..",
        "://",
        "999999999999999999",
        "-",
        "_",
        "=",
        "&",
        ";",
        "'",
        "\"",
        "<",
        ">",
        "(",
        ")",
        "[",
        "]",
        "{",
        "}",
        "*",
        "+",
        ".",
        " ",
        "\t",
        "a",
        "0",
        "Z",
        "~",
        "`",
        "$",
        "!",
        "|",
        "^",
        ":",
        ",",
    ];
    let mut rng = Rng(0xA55E7);
    for seed in SEEDS {
        let _ = answer::local_answer(seed);
    }
    for _ in 0..20_000 {
        let base = SEEDS[rng.below(SEEDS.len())];
        let mut s = base.to_string();
        match rng.below(5) {
            0 => {
                let n = rng.below(s.chars().count() + 1);
                s = s.chars().take(n).collect();
            }
            1 => {
                let pos = rng.below(s.chars().count() + 1);
                let ins = INSERTS[rng.below(INSERTS.len())];
                s = s.chars().take(pos).collect::<String>()
                    + ins
                    + &s.chars().skip(pos).collect::<String>();
            }
            2 => s.push_str(SEEDS[rng.below(SEEDS.len())]),
            3 => s = s.repeat(1 + rng.below(4)),
            _ => {
                s.push_str(INSERTS[rng.below(INSERTS.len())]);
                s.push_str(SEEDS[rng.below(SEEDS.len())]);
            }
        }
        let _ = answer::local_answer(&s);
        let _ = gpupref::decide(Some(&s));
        let _ = gpupref::sibling_verdict(
            "C:\\new\\Pico.exe",
            &[(s.clone(), Some(s.clone())), (s.clone(), None)],
        );
        let _ = diagnostics::log_tail(&s);
        let _ = redact::redact_free_text(&s);
    }
    // Raw kind values from the runtime, including
    // negative and far-future ones, classify and decide
    // without panicking for both chrome and tab.
    for raw in -2..64 {
        let kind = procfail::classify(raw);
        for attempts in [0, 1, 2, 3, u32::MAX] {
            let _ = procfail::recovery(kind, true, attempts);
            let _ = procfail::recovery(kind, false, attempts);
        }
        let _ = procfail::spare_must_discard(kind);
        let _ = procfail::consumes_budget(kind);
    }
}
