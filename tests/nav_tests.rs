//! Typed (or otherwise submitted) `pico://downloads` and
//! `pico://history` must open the MANAGED pages through
//! their openers — never a bare URL load into a normal
//! tab, whose command verbs would all be gate-denied.
//! `App::navigate_active` consults
//! `core::addr::typed_internal_page` BEFORE the generic
//! parse; these tests pin the classifier's exact-spelling
//! discipline and the wall behind it: spellings that are
//! not real pages classify as nothing AND stay refused
//! by `parse_input`.

use pico_core::core::addr::{
    is_allowed_navigation_url, normalize_pico_url, parse_input, route_new_window,
    typed_internal_page, NewWindowRoute, TypedInternalPage,
};

#[test]
fn typed_downloads_routes_to_the_opener() {
    for spelling in [
        "pico://downloads",
        "pico://downloads/",
        "pico://downloads//",
        "pico://downloads?filter=active",
        "pico://downloads#top",
        "https://pico.downloads/",
        "  pico://downloads  ",
    ] {
        assert_eq!(
            typed_internal_page(spelling),
            Some(TypedInternalPage::Downloads),
            "{spelling:?} must route to open_downloads_page"
        );
    }
}

#[test]
fn typed_history_routes_to_the_opener() {
    for spelling in [
        "pico://history",
        "pico://history/",
        "pico://history?q=example",
        "https://pico.history/",
    ] {
        assert_eq!(
            typed_internal_page(spelling),
            Some(TypedInternalPage::History),
            "{spelling:?} must route to open_history_page"
        );
    }
}

#[test]
fn lookalikes_are_refused() {
    for spelling in [
        "pico://downloads.evil",
        "pico://downloads.evil/",
        "pico://historyx",
        "pico://history.",
        "pico://downloads.",
        "pico://download",
        "pico://histor",
        "pico://downloads@evil.example",
    ] {
        assert_eq!(
            typed_internal_page(spelling),
            None,
            "{spelling:?} must NOT classify as a managed page"
        );
        // And the wall behind the classifier: the generic
        // parse refuses the pico: scheme outright, so a
        // lookalike can never load as a document either.
        assert_eq!(
            parse_input(spelling),
            None,
            "{spelling:?} must stay refused by parse_input"
        );
    }
}

#[test]
fn typed_start_still_means_home() {
    // The pre-existing behavior the fix must not disturb:
    // pico://start parses to the start URL, and
    // navigate_active's start check turns it into
    // go_home(). The managed-page classifier does not
    // claim it.
    assert_eq!(typed_internal_page("pico://start"), None);
    assert_eq!(
        parse_input("pico://start"),
        Some(pico_core::core::addr::Target::Url(
            pico_core::core::addr::START_URL.to_string()
        ))
    );
}

#[test]
fn history_joins_the_allowlist_and_the_fold() {
    assert!(is_allowed_navigation_url("pico://history"));
    assert!(is_allowed_navigation_url("pico://history/"));
    assert!(!is_allowed_navigation_url("pico://historyx"));
    assert!(!is_allowed_navigation_url("pico://history.evil"));
    assert_eq!(
        normalize_pico_url("https://pico.history/"),
        "pico://history/"
    );
    // A real pico.* website is untouched by the fold.
    assert_eq!(normalize_pico_url("https://pico.dev/"), "https://pico.dev/");
}

#[test]
fn source_scan_nav_surface_gates_enforced() {
    let app = {
        let root = env!("CARGO_MANIFEST_DIR");
        let mut out = String::new();
        for rel in [
            "src/app.rs",
            "src/app/attach.rs",
            "src/app/dlevents.rs",
            "src/app/visglue.rs",
        ] {
            out.push_str(
                &std::fs::read_to_string(format!("{root}/{rel}")).expect("read app module"),
            );
            out.push('\n');
        }
        // The split child modules declare moved items
        // pub(super); the pins scan plain `fn` shapes.
        out = out.replace("pub(super) fn ", "fn ");
        out
    };
    let span_of = |name: &str| -> String {
        let start = app.find(name).unwrap_or_else(|| panic!("{name} exists"));
        let end = app[start..]
            .find("\n    fn ")
            .map_or(app.len(), |i| start + i);
        app[start..end].to_string()
    };
    let chrome = span_of("fn on_chrome_nav_body");
    assert!(
        chrome.contains("NavSurface::Chrome"),
        "on_chrome_nav_body must gate verbs against the Chrome surface"
    );
    assert!(
        chrome.contains("reason=surface"),
        "a chrome-surface denial must be logged with its reason"
    );
    assert!(
        chrome.contains("missing chrome envelope"),
        "an envelope-less chrome nav body must be dropped, not dispatched"
    );
    let page = span_of("fn on_nav_page_body");
    assert!(
        page.contains("history_page_gate"),
        "on_nav_page_body must run the conjunctive history gate"
    );
    assert!(
        page.contains("on_start_page"),
        "on_nav_page_body must run the conjunctive start gate"
    );
    assert!(
        page.contains("reason=not-on-nav-page"),
        "a gate denial must be logged with its reason"
    );
}

#[test]
fn pages_cannot_mint_a_history_tab() {
    // route_new_window: the history page joins the
    // downloads page under the explicit internal-page
    // denial — a page must not mint a tab showing the
    // user's browsing record.
    for spelling in ["pico://history", "pico://history/", "https://pico.history/"] {
        assert_eq!(
            route_new_window(spelling),
            NewWindowRoute::Deny("internal-page"),
            "{spelling} must be denied as an internal page"
        );
    }
}

use pico_core::core::navstore::{
    canonical_nav_key, is_recordable_url, load_from_checked, merge_nav_stores, save_merged,
    save_to, Bookmark, HistoryEntry, NavLoadOutcome, NavStore,
};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn nav_tmp(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pico-nav0411-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn folded_internal_spellings_are_never_recordable() {
    for u in [
        "https://pico.START/",
        "https://PICO.start/",
        "https://pico.start:443/",
        "https://pico.start./",
        "https://pico.downloads./",
        "https://pico.history:443/x",
    ] {
        assert!(!is_recordable_url(u), "{u} must not be recordable");
    }
    // A public lookalike host is unaffected.
    assert!(is_recordable_url("https://pico.start.example.com/"));
    assert!(is_recordable_url("https://example.com/pico.start"));
}

#[test]
fn canonical_key_unifies_spelling_variants() {
    assert_eq!(
        canonical_nav_key("https://EXAMPLE.com:443/a#frag"),
        "https://example.com/a"
    );
    assert_eq!(
        canonical_nav_key("https://example.com./a"),
        canonical_nav_key("https://example.com/a")
    );
    assert_eq!(
        canonical_nav_key("http://example.com:8080/a"),
        "http://example.com:8080/a",
        "a non-default port is identity"
    );
    assert_ne!(
        canonical_nav_key("https://example.com/A"),
        canonical_nav_key("https://example.com/a"),
        "paths stay case-sensitive"
    );
    let mut s = NavStore::default();
    let now = now_ms();
    assert!(s.record_visit("https://EXAMPLE.com/a#one", "A", now));
    assert!(s.record_visit("https://example.com/a#two", "A", now + 1));
    assert_eq!(s.history.len(), 1, "fragment variants are one entry");
    assert_eq!(s.history[0].visits, 2);
    assert!(s.toggle_bookmark("https://example.com/a", "A", now));
    assert!(s.is_bookmarked("https://example.com.:443/a#x"));
    assert!(!s.toggle_bookmark("https://example.com/a#other", "A", now));
    assert!(s.bookmarks.is_empty(), "the variant spelling toggles off");
}

#[test]
fn corrupt_nav_file_is_quarantined_before_any_save() {
    let dir = nav_tmp("f2");
    let path = dir.join("nav.json");
    std::fs::write(&path, "{torn write").expect("plant corrupt");
    let outcome = load_from_checked(&path, now_ms());
    assert!(matches!(outcome, NavLoadOutcome::Corrupt(_)), "{outcome:?}");
    assert!(!path.exists(), "the corrupt file moved aside at load");
    assert_eq!(
        std::fs::read(dir.join("nav.json.corrupt")).expect("quarantine kept"),
        b"{torn write",
        "the user's only copy survives as .corrupt"
    );
    // And the session's first save writes a FRESH file —
    // it cannot destroy the quarantined copy.
    save_to(&path, &NavStore::default()).expect("fresh save");
    assert!(path.is_file());
    assert!(dir.join("nav.json.corrupt").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn one_malformed_entry_no_longer_poisons_the_file() {
    let dir = nav_tmp("f3");
    let path = dir.join("nav.json");
    let text = r#"{
        "version": 1,
        "bookmarks": [
            {"url": "https://example.com/good", "title": "Good", "added_at": 5},
            {"url": "https://example.com/bad"},
            42
        ],
        "history": [
            {"url": "https://example.org/h", "title": "H", "last_visited": 7, "visits": 3},
            {"url": 9, "title": "broken", "last_visited": 1, "visits": 1}
        ]
    }"#;
    std::fs::write(&path, text).expect("plant");
    match load_from_checked(&path, now_ms()) {
        NavLoadOutcome::Loaded(s) => {
            assert_eq!(s.bookmarks.len(), 1);
            assert_eq!(s.bookmarks[0].url, "https://example.com/good");
            assert_eq!(s.history.len(), 1);
            assert_eq!(s.history[0].visits, 3);
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_complete_save_temp_is_recovered_and_stale_temps_reaped() {
    let dir = nav_tmp("f10");
    let path = dir.join("nav.json");
    let mut s = NavStore::default();
    let now = now_ms();
    s.record_visit("https://example.com/kept", "Kept", now);
    let text = serde_json::to_string_pretty(&s).expect("serialize");
    let temp = dir.join("nav.json.4242.tmp");
    std::fs::write(&temp, &text).expect("plant temp");
    match load_from_checked(&path, now) {
        NavLoadOutcome::Loaded(loaded) => {
            assert_eq!(loaded.history.len(), 1);
            assert_eq!(loaded.history[0].url, "https://example.com/kept");
        }
        other => panic!("expected recovery, got {other:?}"),
    }
    assert!(path.is_file(), "the temp was promoted");
    assert!(!temp.exists());
    // A stale temp beside a healthy main file is reaped.
    let stale = dir.join("nav.json.777.tmp");
    std::fs::write(&stale, &text).expect("plant stale temp");
    let f = std::fs::File::options()
        .write(true)
        .open(&stale)
        .expect("open stale");
    f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))
        .expect("age the temp");
    drop(f);
    let _ = load_from_checked(&path, now_ms());
    assert!(!stale.exists(), "stale temps are cleaned on load");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merge_unions_two_processes_without_double_counting() {
    let mut ours = NavStore::default();
    ours.bookmarks.push(Bookmark {
        url: "https://example.com/ours".into(),
        title: "Ours".into(),
        added_at: 10,
    });
    ours.history.push(HistoryEntry {
        url: "https://example.com/shared".into(),
        title: "Old title".into(),
        last_visited: 100,
        visits: 3,
        recent_visits: Vec::new(),
        typed_visits: 0,
        unproven: false,
    });
    let mut disk = NavStore::default();
    disk.bookmarks.push(Bookmark {
        url: "https://example.com/theirs".into(),
        title: "Theirs".into(),
        added_at: 20,
    });
    disk.history.push(HistoryEntry {
        url: "https://example.com/shared#variant".into(),
        title: "New title".into(),
        last_visited: 200,
        visits: 5,
        recent_visits: Vec::new(),
        typed_visits: 0,
        unproven: false,
    });
    let merged = merge_nav_stores(&ours, &disk);
    assert_eq!(merged.bookmarks.len(), 2, "bookmarks union");
    assert_eq!(merged.history.len(), 1, "history unions by canonical key");
    assert_eq!(
        merged.history[0].visits, 5,
        "visits take the max, never a sum"
    );
    assert_eq!(merged.history[0].last_visited, 200);
    assert_eq!(merged.history[0].title, "New title");
}

#[test]
fn save_merged_preserves_the_other_processs_records() {
    let dir = nav_tmp("f9");
    let path = dir.join("nav.json");
    let now = now_ms();
    let mut process_a = NavStore::default();
    process_a.record_visit("https://example.com/from-a", "A", now);
    save_to(&path, &process_a).expect("A saves");
    // Process B still holds its startup snapshot (empty)
    // plus its own new record; its save must not erase A.
    let mut process_b = NavStore::default();
    process_b.record_visit("https://example.com/from-b", "B", now);
    save_merged(&path, &process_b, now).expect("B saves merged");
    match load_from_checked(&path, now) {
        NavLoadOutcome::Loaded(s) => {
            let urls: Vec<&str> = s.history.iter().map(|e| e.url.as_str()).collect();
            assert!(urls.contains(&"https://example.com/from-a"), "{urls:?}");
            assert!(urls.contains(&"https://example.com/from-b"), "{urls:?}");
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sanitizer_sorts_bookmarks_by_added_at_and_clamps_the_future() {
    // The sort half of S1 stands.
    let now = 1_000_000_000_000u64;
    let mut s = NavStore::default();
    // Over the cap, added_at ASCENDING in file order.
    for i in 0..(pico_core::core::navstore::MAX_BOOKMARKS + 5) {
        s.bookmarks.push(Bookmark {
            url: format!("https://example.com/{i}"),
            title: "T".into(),
            added_at: i as u64,
        });
    }
    s.history.push(HistoryEntry {
        url: "https://example.com/future".into(),
        title: "F".into(),
        last_visited: now + 999_999_999_999,
        visits: 1,
        recent_visits: Vec::new(),
        typed_visits: 0,
        unproven: false,
    });
    let s = s.sanitized(now);
    assert_eq!(
        s.bookmarks.len(),
        pico_core::core::navstore::MAX_BOOKMARKS + 5,
        "the sanitizer never prunes bookmarks"
    );
    assert_eq!(
        s.bookmarks[0].added_at,
        (pico_core::core::navstore::MAX_BOOKMARKS + 4) as u64,
        "sorted most-recently-added first"
    );
    assert_eq!(s.history[0].last_visited, now, "future timestamps clamp");
}

#[test]
fn failed_navigations_are_not_recorded_but_http_errors_are() {
    use pico_core::core::navstore::verdict_records_visit;
    assert!(verdict_records_visit(true, 200));
    assert!(
        verdict_records_visit(true, 0),
        "local/succeeded loads record"
    );
    assert!(verdict_records_visit(false, 404), "a 404 page is a visit");
    assert!(verdict_records_visit(false, 500), "a 500 page is a visit");
    assert!(
        verdict_records_visit(false, 200),
        "a page that stopped its own load (window.stop) still displayed"
    );
    assert!(
        !verdict_records_visit(false, 0),
        "a transport failure (no response) is not a visit"
    );
}

use pico_core::core::navstore::{PendingVisit, VerdictOutcome};

struct RecordFlow {
    store: NavStore,
    pending: PendingVisit,
    now: u64,
    next_id: u64,
    last_id: u64,
}

impl RecordFlow {
    fn new() -> Self {
        Self {
            store: NavStore::default(),
            pending: PendingVisit::new(),
            now: now_ms(),
            next_id: 0,
            last_id: 0,
        }
    }
    fn commit(&mut self, url: &str) {
        self.next_id += 1;
        self.last_id = self.next_id;
        if let Some(evicted) = self.pending.note_candidate(self.last_id, url, false) {
            self.store.record_visit(&evicted.url, "", self.now);
        }
    }
    fn verdict(&mut self, success: bool, http_status: i32) {
        if let VerdictOutcome::Record { url, .. } =
            self.pending
                .note_verdict(self.last_id, success, http_status)
        {
            self.store.record_visit(&url, "", self.now);
        }
    }
    fn start(&mut self) {
        for rec in self.pending.flush_all() {
            self.store.record_visit(&rec.url, "", self.now);
        }
    }
    fn urls(&self) -> Vec<String> {
        let mut v: Vec<String> = self.store.history.iter().map(|e| e.url.clone()).collect();
        v.sort();
        v
    }
}

#[test]
fn user_sequence_bookmark_then_two_navigations_all_record() {
    // The user's exact sequence: open a site from a
    // bookmark, then navigate to two more sites. All
    // three must be in history, persisted, and survive
    // a save/load cycle.
    let dir = nav_tmp("seq0412");
    let path = dir.join("nav.json");
    let mut flow = RecordFlow::new();
    flow.commit("https://www.youtube.com/");
    flow.verdict(true, 200);
    flow.commit("https://example.com/");
    flow.verdict(true, 200);
    flow.commit("https://rust-lang.org/");
    flow.verdict(true, 200);
    assert_eq!(
        flow.urls(),
        vec![
            "https://example.com/".to_string(),
            "https://rust-lang.org/".to_string(),
            "https://www.youtube.com/".to_string(),
        ]
    );
    save_merged(&path, &flow.store, flow.now).expect("save");
    match load_from_checked(&path, flow.now) {
        NavLoadOutcome::Loaded(s) => {
            let mut urls: Vec<String> = s.history.iter().map(|e| e.url.clone()).collect();
            urls.sort();
            assert_eq!(
                urls,
                vec![
                    "https://example.com/".to_string(),
                    "https://rust-lang.org/".to_string(),
                    "https://www.youtube.com/".to_string(),
                ],
                "all three visits survive the save/load cycle"
            );
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn superseded_navigation_cannot_poison_the_next_record() {
    // Here the verdict carries no URL and decides only B's own
    // candidate; B had received its document (status 200), so
    // B records — and C records too.
    let mut flow = RecordFlow::new();
    flow.commit("https://www.youtube.com/");
    flow.verdict(true, 200);
    flow.commit("https://example.com/");
    flow.verdict(false, 200); // aborted mid-load, document received
    flow.commit("https://rust-lang.org/");
    flow.verdict(true, 200);
    assert_eq!(
        flow.urls(),
        vec![
            "https://example.com/".to_string(),
            "https://rust-lang.org/".to_string(),
            "https://www.youtube.com/".to_string(),
        ],
        "an aborted navigation's verdict must never refuse the next page"
    );
}

#[test]
fn failed_attempt_does_not_block_the_successful_retry() {
    // The gate's second proven failure: a failed
    // attempt left the tab's mark equal to the URL, and
    // the user's successful retry of the SAME URL was
    // refused (the mark is consulted at the retry's
    // commit, before the retry's success could clear
    // it). The verdict design has no cross-navigation
    // state: the failure drops its own candidate only.
    let mut flow = RecordFlow::new();
    flow.commit("https://unreachable.example/");
    flow.verdict(false, 0); // DNS failure: error page, not a visit
    assert!(flow.urls().is_empty(), "the failure itself must not record");
    flow.commit("https://unreachable.example/");
    flow.verdict(true, 200); // the retry succeeds
    assert_eq!(
        flow.urls(),
        vec!["https://unreachable.example/".to_string()]
    );
}

#[test]
fn lost_verdict_degrades_to_recording_never_to_silence() {
    // If a navigation's verdict never arrives (the raw
    // registration failed, or a read failed), its
    // candidate is flushed as a record when the next
    // navigation starts — the page committed and
    // displayed. Nothing is silently lost.
    let mut flow = RecordFlow::new();
    flow.commit("https://example.com/");
    flow.start(); // next navigation begins; no verdict ever came
    flow.commit("https://rust-lang.org/");
    flow.verdict(true, 200);
    assert_eq!(
        flow.urls(),
        vec![
            "https://example.com/".to_string(),
            "https://rust-lang.org/".to_string(),
        ]
    );
}

// Two-store simulations at the file level: A and B start from the same saved
// store; B deletes and saves; A — still holding the pre-delete copy — records
// something new and saves MERGED. The deletion must win for everything at or
// before its timestamp; the genuinely new record must survive. Timestamps are
// explicit and kept in the past so the load-time clamp never rewrites them.
// ---------------------------------------------------------------------------

fn tomb_base() -> u64 {
    now_ms() - 100_000
}

fn history_urls(s: &NavStore) -> Vec<String> {
    let mut v: Vec<String> = s.history.iter().map(|e| e.url.clone()).collect();
    v.sort();
    v
}

fn load_ok(path: &std::path::Path, now: u64) -> NavStore {
    match load_from_checked(path, now) {
        NavLoadOutcome::Loaded(s) => *s,
        other => panic!("expected Loaded, got {other:?}"),
    }
}

#[test]
fn cleared_history_stays_cleared_across_a_stale_merge() {
    let dir = nav_tmp("tombclear");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.record_visit("https://one.example/", "1", t + 1_000));
    assert!(a.record_visit("https://two.example/", "2", t + 2_000));
    save_to(&path, &a).expect("seed save");
    // B loads the same store, clears, saves.
    let mut b = load_ok(&path, t + 2_500);
    b.clear_history(t + 3_000);
    save_to(&path, &b).expect("clear save");
    // A, still holding the pre-clear copy, records one
    // NEW visit and saves merged.
    assert!(a.record_visit("https://three.example/", "3", t + 4_000));
    save_merged(&path, &a, t + 4_000).expect("merged save");
    let merged = load_ok(&path, t + 5_000);
    assert_eq!(
        history_urls(&merged),
        vec!["https://three.example/".to_string()],
        "cleared entries stay gone; the post-clear visit survives"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removed_history_entry_stays_removed_across_a_stale_merge() {
    let dir = nav_tmp("tombremove");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.record_visit("https://one.example/", "1", t + 1_000));
    assert!(a.record_visit("https://two.example/", "2", t + 2_000));
    save_to(&path, &a).expect("seed save");
    let mut b = load_ok(&path, t + 2_500);
    assert!(b.remove_history("https://one.example/", t + 3_000));
    save_to(&path, &b).expect("remove save");
    assert!(a.record_visit("https://three.example/", "3", t + 4_000));
    save_merged(&path, &a, t + 4_000).expect("merged save");
    let merged = load_ok(&path, t + 5_000);
    assert_eq!(
        history_urls(&merged),
        vec![
            "https://three.example/".to_string(),
            "https://two.example/".to_string(),
        ],
        "the removed entry stays gone; its sibling and the new visit survive"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removed_bookmark_stays_removed_across_a_stale_merge() {
    let dir = nav_tmp("tombbookmark");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.toggle_bookmark("https://keep.example/", "K", t + 1_000));
    assert!(a.toggle_bookmark("https://drop.example/", "D", t + 1_500));
    save_to(&path, &a).expect("seed save");
    let mut b = load_ok(&path, t + 2_500);
    assert!(b.remove_bookmark("https://drop.example/", t + 3_000));
    save_to(&path, &b).expect("remove save");
    // A's stale copy still holds both bookmarks; a new
    // visit + merged save must not resurrect the drop.
    assert!(a.record_visit("https://three.example/", "3", t + 4_000));
    save_merged(&path, &a, t + 4_000).expect("merged save");
    let merged = load_ok(&path, t + 5_000);
    let mut marks: Vec<String> = merged.bookmarks.iter().map(|b| b.url.clone()).collect();
    marks.sort();
    assert_eq!(marks, vec!["https://keep.example/".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn revisit_after_clear_survives_the_next_merge() {
    let dir = nav_tmp("tombrevisit");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.record_visit("https://one.example/", "1", t + 1_000));
    save_to(&path, &a).expect("seed save");
    let mut b = load_ok(&path, t + 2_500);
    b.clear_history(t + 3_000);
    save_to(&path, &b).expect("clear save");
    // The user visits the same page again AFTER the
    // clear: the fresh action supersedes the deletion.
    assert!(a.record_visit("https://one.example/", "1", t + 4_000));
    save_merged(&path, &a, t + 4_000).expect("merged save");
    let merged = load_ok(&path, t + 5_000);
    assert_eq!(
        history_urls(&merged),
        vec!["https://one.example/".to_string()],
        "a visit after the clear is a new fact, not a resurrection"
    );
    assert_eq!(merged.history[0].last_visited, t + 4_000);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn old_format_nav_json_loads_without_tombstone_fields() {
    // nav.json written before the
    // tombstone fields existed has neither key — serde
    // defaults must load it with entries intact and an
    // empty deletion state.
    let dir = nav_tmp("tomboldfmt");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let json = format!(
        r#"{{"bookmarks":[{{"url":"https://mark.example/","title":"M","added_at":{}}}],"history":[{{"url":"https://hist.example/","title":"H","last_visited":{},"visits":3}}]}}"#,
        t + 1_000,
        t + 2_000
    );
    std::fs::write(&path, json).expect("write old-format nav.json");
    let s = load_ok(&path, t + 5_000);
    assert_eq!(s.bookmarks.len(), 1);
    assert_eq!(s.history.len(), 1);
    assert_eq!(s.history[0].visits, 3);
    assert_eq!(s.history_cleared_at, 0);
    assert!(s.tombstones.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn canonical_key_unifies_bare_host_and_slash() {
    // An empty path tail normalizes to "/", so
    // the bare host and the slashed spelling are
    // ONE entry, not two.
    assert_eq!(
        canonical_nav_key("https://example.com"),
        canonical_nav_key("https://example.com/")
    );
    assert_eq!(
        canonical_nav_key("https://example.com"),
        "https://example.com/"
    );
    assert_eq!(
        canonical_nav_key("https://example.com?x=1"),
        "https://example.com/?x=1"
    );
    let mut s = NavStore::default();
    let now = now_ms();
    assert!(s.record_visit("https://example.com", "A", now));
    assert!(s.record_visit("https://example.com/", "A", now + 1));
    assert_eq!(s.history.len(), 1, "bare and slashed are one visit");
    assert_eq!(s.history[0].visits, 2);
}

#[test]
fn coalesced_deletion_never_resurrects_across_an_intervening_save() {
    // When A's batched flush finally runs `save_merged`, the
    // deletion must still win — the tombstone rides A's
    // in-memory store into the merge, and B's intervening
    // whole-store write (which still contains the entry) must
    // not resurrect it.
    let dir = nav_tmp("coalesce");
    let path = dir.join("nav.json");
    let t = now_ms();
    // Both processes start from a store holding the entry.
    let mut base = NavStore::default();
    base.record_visit("https://example.com/doomed", "Doomed", t + 1_000);
    base.record_visit("https://example.com/kept", "Kept", t + 1_000);
    save_to(&path, &base).expect("seed save");
    let mut process_a = base.clone();
    let process_b = base.clone();
    // A deletes the entry — in memory only (the coalesce
    // window: no save has run yet).
    assert!(process_a.remove_history("https://example.com/doomed", t + 2_000));
    // B saves first, still holding the entry.
    save_merged(&path, &process_b, t + 3_000).expect("B saves inside A's window");
    // A's batched flush lands.
    save_merged(&path, &process_a, t + 4_000).expect("A flushes");
    match load_from_checked(&path, t + 5_000) {
        NavLoadOutcome::Loaded(s) => {
            let urls: Vec<&str> = s.history.iter().map(|e| e.url.as_str()).collect();
            assert!(
                !urls.contains(&"https://example.com/doomed"),
                "the deleted entry must never resurrect: {urls:?}"
            );
            assert!(urls.contains(&"https://example.com/kept"), "{urls:?}");
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Lane D — F1: nav-save stat-guard fast path
// ---------------------------------------------------------------------------

#[test]
fn nav_fast_path_taken_when_file_untouched() {
    use pico_core::core::navstore::{nav_fast_path_saves, save_merged_adopt};
    let dir = nav_tmp("lane-d-f1-fast");
    let path = dir.join("nav.json");
    let now = now_ms();
    let mut store = NavStore::default();
    store.record_visit("https://example.com/one", "One", now);
    // First save: no guard memory yet — full path, and the
    // caller adopts the written store.
    save_merged_adopt(&path, &mut store, now).expect("first save");
    let hits_before = nav_fast_path_saves();
    store.record_visit("https://example.com/two", "Two", now + 1);
    save_merged_adopt(&path, &mut store, now + 2).expect("second save");
    assert!(
        nav_fast_path_saves() > hits_before,
        "the untouched file must take the fast path"
    );
    match load_from_checked(&path, now + 2) {
        NavLoadOutcome::Loaded(s) => {
            let urls: Vec<&str> = s.history.iter().map(|e| e.url.as_str()).collect();
            assert!(urls.contains(&"https://example.com/one"), "{urls:?}");
            assert!(urls.contains(&"https://example.com/two"), "{urls:?}");
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
}

#[test]
fn nav_external_modification_forces_merge_and_preserves_records() {
    use pico_core::core::navstore::save_merged_adopt;
    let dir = nav_tmp("lane-d-f1-ext");
    let path = dir.join("nav.json");
    let now = now_ms();
    let mut store = NavStore::default();
    store.record_visit("https://example.com/ours", "Ours", now);
    save_merged_adopt(&path, &mut store, now).expect("our save");
    // Another writer replaces the file (a direct save_to —
    // exactly how a second process's save would land).
    let mut other = NavStore::default();
    other.record_visit("https://example.com/theirs", "Theirs", now + 1);
    other.record_visit("https://example.com/ours", "Ours", now);
    save_to(&path, &other).expect("external save");
    // Our next save must NOT take the direct-write fast
    // path over their file: the merge must preserve their
    // record alongside our new one.
    store.record_visit("https://example.com/new", "New", now + 2);
    save_merged_adopt(&path, &mut store, now + 3).expect("merged save");
    match load_from_checked(&path, now + 3) {
        NavLoadOutcome::Loaded(s) => {
            let urls: Vec<&str> = s.history.iter().map(|e| e.url.as_str()).collect();
            assert!(urls.contains(&"https://example.com/theirs"), "{urls:?}");
            assert!(urls.contains(&"https://example.com/ours"), "{urls:?}");
            assert!(urls.contains(&"https://example.com/new"), "{urls:?}");
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Lane D — source-scan pins for the app-side perf guarantees
// ---------------------------------------------------------------------------

fn app_source() -> String {
    // The app module as one text: app.rs plus its split
    // child modules (attach / dlevents / visglue).
    let root = env!("CARGO_MANIFEST_DIR");
    let mut out = String::new();
    for rel in [
        "src/app.rs",
        "src/app/attach.rs",
        "src/app/dlevents.rs",
        "src/app/visglue.rs",
    ] {
        out.push_str(&std::fs::read_to_string(format!("{root}/{rel}")).expect("read app module"));
        out.push('\n');
    }
    // The split child modules declare moved items
    // pub(super); the pins scan plain `fn` shapes.
    out = out.replace("pub(super) fn ", "fn ");
    out
}

#[test]
fn history_push_is_active_only_and_activation_refreshes() {
    let app = app_source();
    assert!(
        app.contains("t.is_history && t.id == self.active"),
        "push_history_page must push only to the active history tab"
    );
    // The activation guarantee: `activate` force-pushes the
    // history page for a history tab, so a background
    // history tab is never stale once shown.
    let activate_at = app.find("fn activate(").expect("activate fn");
    let activate_body = &app[activate_at..activate_at + 6000];
    assert!(
        activate_body.contains("self.push_history_page(true)"),
        "activate must refresh a history tab on activation"
    );
}

#[test]
fn start_push_early_outs_before_json_when_no_start_tab() {
    let app = app_source();
    let at = app
        .find("fn push_nav_to_start_tabs")
        .expect("push_nav_to_start_tabs fn");
    let body = &app[at..at + 4000];
    let early = body
        .find("!self.tabs.iter().any(|t| t.is_start)")
        .expect("early-out check");
    let json_build = body
        .find("bookmarks_payload_json(&self.nav.bookmarks")
        .expect("bookmarks json build");
    assert!(
        early < json_build,
        "the no-start-tab early-out must precede any JSON building"
    );
    assert!(
        body.contains("nav_mirror_dirty = true"),
        "the early-out must mark the serve-time mirror dirty"
    );
}

#[test]
fn nav_seams_present() {
    let app = app_source();
    assert!(
        app.contains("dl_last_progress_push_ms") && app.contains(">= 1000"),
        "F5: progress ticks must coalesce to ~1 Hz when no downloads surface is visible"
    );
    assert!(
        app.contains("LayoutWitnessFlush") && app.contains("layout_witness_pending"),
        "F6: the layout witness must be rate-limited with a trailing flush"
    );
    let at = app
        .find("fn notify_parent_moved")
        .expect("notify_parent_moved");
    let body = &app[at..at + 1500];
    assert!(
        body.contains("t.id == self.active") && body.contains("gate_target"),
        "F7: move notify must reach only chrome + active view + gate target"
    );
}

/// A time-range clear ("last hour") deletes the RECENT
/// entries — visited at or after the cutoff — and records
/// the cleared interval, so a second Pico window still
/// holding the pre-clear store cannot merge them back in.
/// The record must touch history only: a bookmark for a
/// page visited inside the cleared range survives (the
/// per-entry tombstones a first attempt used are shared
/// with bookmarks and would have deleted it).
#[test]
fn range_cleared_history_stays_cleared_across_a_stale_merge() {
    let dir = nav_tmp("rangeclear");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.record_visit("https://old.example/", "old", t + 1_000));
    assert!(a.toggle_bookmark("https://recent.example/", "recent", t + 1_500));
    assert!(a.record_visit("https://recent.example/", "recent", t + 5_000));
    save_to(&path, &a).expect("seed save");
    // B loads the same store and clears the last stretch:
    // everything visited at or after t + 3_000 (the recent
    // entry only; the old entry and the bookmark stay).
    let mut b = load_ok(&path, t + 5_500);
    let removed = b.clear_history_range(t + 3_000, t + 6_000);
    assert_eq!(removed, 1, "one recent entry cleared");
    assert_eq!(history_urls(&b), vec!["https://old.example/".to_string()]);
    save_to(&path, &b).expect("range-clear save");
    // A, still holding the pre-clear copy, records a NEW
    // visit and saves merged.
    assert!(a.record_visit("https://later.example/", "later", t + 7_000));
    save_merged(&path, &a, t + 7_000).expect("merged save");
    let merged = load_ok(&path, t + 8_000);
    let urls = history_urls(&merged);
    assert!(
        !urls.contains(&"https://recent.example/".to_string()),
        "the range-cleared entry must not resurrect: {urls:?}"
    );
    assert!(
        urls.contains(&"https://old.example/".to_string()),
        "the older entry survives: {urls:?}"
    );
    assert!(
        urls.contains(&"https://later.example/".to_string()),
        "the post-clear visit survives: {urls:?}"
    );
    assert!(
        merged
            .bookmarks
            .iter()
            .any(|b| b.url == "https://recent.example/"),
        "the bookmark for a range-cleared page survives"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Re-visiting a range-cleared page after the clear is a
/// genuine new record: its `last_visited` lands past the
/// cleared interval, so the merge keeps it.
#[test]
fn revisit_after_range_clear_survives_a_stale_merge() {
    let dir = nav_tmp("rangerevisit");
    let path = dir.join("nav.json");
    let t = tomb_base();
    let mut a = NavStore::default();
    assert!(a.record_visit("https://recent.example/", "recent", t + 5_000));
    save_to(&path, &a).expect("seed save");
    let mut b = load_ok(&path, t + 5_500);
    assert_eq!(b.clear_history_range(t + 3_000, t + 6_000), 1);
    save_to(&path, &b).expect("range-clear save");
    // A re-visits the cleared page after the clear.
    assert!(a.record_visit("https://recent.example/", "recent", t + 7_000));
    save_merged(&path, &a, t + 7_000).expect("merged save");
    let merged = load_ok(&path, t + 8_000);
    assert_eq!(
        history_urls(&merged),
        vec!["https://recent.example/".to_string()],
        "the post-clear re-visit survives"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Session restore must never leave the window with no tab.
/// `screened_url` keeps `file://` URLs (pinned by the session
/// tests), but `add_tab` refuses them through the navigation
/// allowlist — so a session file holding only such URLs (or one
/// whose every tab hits the cap) restored ZERO tabs and left the
/// window blank. The restore loop now counts what actually
/// opened and falls back to a start tab.
#[test]
fn session_restore_falls_back_to_a_start_tab_when_nothing_opened() {
    let app = app_source();
    let at = app
        .find("session restored:")
        .expect("session restore log line");
    let body = &app[at.saturating_sub(2500)..at + 400];
    assert!(
        body.contains("if opened == 0"),
        "restore must count opened tabs and fall back: {body}"
    );
    assert!(
        body.contains("app.add_tab(START_URL, true, true)"),
        "the fallback opens a start tab"
    );
    assert!(
        body.contains("if id == 0"),
        "a refused tab must be skipped, not counted"
    );
    assert!(
        body.contains("let mut opened = 0usize"),
        "the opened counter must exist"
    );
}
