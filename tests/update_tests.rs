//! Auto-update pure-logic suites: version compare, release
//! parsing, checksum rules, notes rendering model, download
//! verification, and the pending-journal state machine.

use pico_core::core::update::*;

fn release(version: &str) -> Release {
    Release {
        version: version.into(),
        notes: String::new(),
        html_url: RELEASES_PAGE.into(),
        asset: None,
        draft: false,
        prerelease: false,
    }
}

fn pe_fixture(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[60..64].copy_from_slice(&128u32.to_le_bytes());
    bytes[128..132].copy_from_slice(b"PE\0\0");
    bytes[132..134].copy_from_slice(&[0x64, 0x86]); // x86-64
    bytes[134..136].copy_from_slice(&1u16.to_le_bytes()); // one section
    bytes[148..150].copy_from_slice(&240u16.to_le_bytes()); // optional header size
    bytes[150..152].copy_from_slice(&0x0022u16.to_le_bytes()); // executable, large-address
    bytes[152..154].copy_from_slice(&[0x0b, 0x02]); // PE32+
                                                    // Section header at 128 + 24 + 240 = 392: raw data
                                                    // 1024..2048, inside the fixture.
    bytes[392 + 16..392 + 20].copy_from_slice(&1024u32.to_le_bytes());
    bytes[392 + 20..392 + 24].copy_from_slice(&1024u32.to_le_bytes());
    bytes
}

#[test]
fn version_compare_table() {
    assert!(is_newer("0.45.0", "0.44.0"));
    assert!(is_newer("v0.45.0", "0.44.0"));
    assert!(is_newer("0.44.1", "0.44.0"));
    assert!(is_newer("1.0.0", "0.999.999"));
    assert!(is_newer("0.10.0", "0.9.0"));
    assert!(!is_newer("0.44.0", "0.44.0"));
    assert!(!is_newer("0.43.9", "0.44.0"));
    assert!(!is_newer("0.45.0-beta", "0.45.0"));
    assert!(is_newer("0.45.0", "0.45.0-beta"));
    assert!(is_newer("0.45.0-beta.11", "0.45.0-beta.2"));
    assert!(is_newer("0.45.0-rc.1", "0.45.0-beta.11"));
    assert!(!is_newer("0.45.0+build", "0.45.0"));
    assert!(!is_newer("junk", "0.44.0"));
    assert!(!is_newer("", "0.44.0"));
    assert!(!is_newer("99999999999999999999.0.0", "0.44.0"));
    assert!(parse_version("0.45").is_some());
    assert!(parse_version("0.45.0-").is_none());
    assert!(parse_version("0.45.0-beta..1").is_none());
    assert!(parse_version("0..1").is_none());
}

#[test]
fn offered_only_when_strictly_newer_not_draft_or_prerelease() {
    assert!(update_offered(&release("0.45.0"), "0.44.0"));
    assert!(!update_offered(&release("0.44.0"), "0.44.0"));
    assert!(!update_offered(&release("0.43.0"), "0.44.0"));
    let mut draft = release("0.45.0");
    draft.draft = true;
    assert!(!update_offered(&draft, "0.44.0"));
    let mut pre = release("0.45.0-beta");
    pre.prerelease = true;
    assert!(!update_offered(&pre, "0.44.0"));
    assert!(update_offered(&pre, "0.45.0-alpha"));
    assert!(install_guard(&release("0.45.0"), "0.44.0").is_ok());
    assert!(install_guard(&release("0.44.0"), "0.44.0").is_err());
}

#[test]
fn asset_pick_exactly_one_pico_exe() {
    let mk = |name: &str| ReleaseAsset {
        name: name.into(),
        url: "https://github.com/x".into(),
        size: 1,
        sha256: None,
    };
    assert_eq!(
        pick_asset(&[mk("Pico.7z"), mk("Pico.exe")]).unwrap().name,
        "Pico.exe"
    );
    assert!(pick_asset(&[mk("Pico.7z")]).is_none());
    assert!(pick_asset(&[mk("other.exe")]).is_none());
    assert!(pick_asset(&[mk("Pico.exe.zip")]).is_none());
    // Two candidates is ambiguous: refused, never guessed.
    assert!(pick_asset(&[mk("Pico.exe"), mk("pico.exe")]).is_none());
}

#[test]
fn url_allowlist() {
    assert!(update_url_allowed(
        "https://api.github.com/repos/iK4w4/Pico/releases/latest"
    ));
    assert!(update_url_allowed(
        "https://github.com/iK4w4/Pico/releases/download/0.45.0/Pico.exe"
    ));
    assert!(update_url_allowed(
        "https://release-assets.githubusercontent.com/x?sig=1"
    ));
    assert!(update_url_allowed("https://GITHUB.COM/x"));
    assert!(update_url_allowed("https://github.com:443/x"));
    assert!(!update_url_allowed("http://github.com/x"));
    assert!(!update_url_allowed("https://github.com.evil.com/x"));
    assert!(!update_url_allowed("https://evilgithub.com/x"));
    assert!(!update_url_allowed("https://github.com./x"));
    assert!(!update_url_allowed("https://github.com@example.com/x"));
    assert!(!update_url_allowed("https://github.com:8443/x"));
    assert!(!update_url_allowed("https://127.0.0.1/x"));
    assert!(!update_url_allowed("file:///x"));
}

#[test]
fn release_json_digest_and_notes_checksum() {
    let hex = "a".repeat(64);
    let text = format!(
        r###"{{"tag_name":"0.45.0","body":"## What's different\n\nSHA-256: {hex}","html_url":"https://github.com/iK4w4/Pico/releases/tag/0.45.0","assets":[
          {{"name":"Pico.7z","browser_download_url":"https://github.com/x/Pico.7z","size":9}},
          {{"name":"Pico.exe","browser_download_url":"https://github.com/x/Pico.exe","size":2700000,"digest":"sha256:{hex}"}}]}}"###
    );
    let r = parse_release_json(&text).unwrap();
    assert_eq!(r.version, "0.45.0");
    assert_eq!(r.asset.as_ref().unwrap().sha256.as_deref(), Some(&hex[..]));

    // Notes checksum fills a missing digest.
    let text = format!(
        r#"{{"tag_name":"v0.45.0","body":"SHA-256: {hex}","assets":[
          {{"name":"Pico.exe","browser_download_url":"https://github.com/x/Pico.exe","size":2700000}}]}}"#
    );
    let r = parse_release_json(&text).unwrap();
    assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(&hex[..]));

    // Digest/notes disagreement aborts the whole check.
    let other = "b".repeat(64);
    let text = format!(
        r#"{{"tag_name":"0.45.0","body":"SHA-256: {other}","assets":[
          {{"name":"Pico.exe","browser_download_url":"https://github.com/x/Pico.exe","size":2700000,"digest":"sha256:{hex}"}}]}}"#
    );
    assert!(parse_release_json(&text).is_err());
}

#[test]
fn release_json_malformed_and_missing_asset() {
    assert!(parse_release_json("not json").is_err());
    assert!(parse_release_json("{}").is_err());
    assert!(parse_release_json(r#"{"tag_name":"latest"}"#).is_err());
    // No exe asset still parses; preflight refuses plainly.
    let r = parse_release_json(
        r#"{"tag_name":"0.45.0","body":"","assets":[{"name":"Pico.7z","browser_download_url":"https://github.com/x/Pico.7z","size":9}]}"#,
    )
    .unwrap();
    assert!(r.asset.is_none());
    assert!(checksum_preflight(&r).is_err());
    // Draft/prerelease recorded, not errors.
    let r = parse_release_json(r#"{"tag_name":"0.45.0","draft":true,"prerelease":true}"#).unwrap();
    assert!(r.draft && r.prerelease);
    assert!(!update_offered(&r, "0.44.0"));
    // Asset on a disallowed host is skipped, never followed.
    let r = parse_release_json(
        r#"{"tag_name":"0.45.0","assets":[{"name":"Pico.exe","browser_download_url":"https://example.com/Pico.exe","size":9}]}"#,
    )
    .unwrap();
    assert!(r.asset.is_none());
}

#[test]
fn notes_checksum_forms() {
    let hex = "c".repeat(64);
    assert_eq!(
        notes_checksum(&format!("SHA-256: {hex}")),
        Some(hex.clone())
    );
    assert_eq!(
        notes_checksum(&format!("sha256: `{hex}`")),
        Some(hex.clone())
    );
    assert_eq!(
        notes_checksum(&format!("{hex}  Pico.exe")),
        Some(hex.clone())
    );
    assert_eq!(
        notes_checksum(&format!("{hex} *Pico.exe")),
        Some(hex.clone())
    );
    // A hash bound to the 7z never matches.
    assert_eq!(notes_checksum(&format!("{hex}  Pico.7z")), None);
    assert_eq!(notes_checksum(&format!("- SHA-256: {hex}")), None);
    assert_eq!(notes_checksum(&format!("SHA-256: {hex} trailing")), None);
    // Two different values: no value.
    let other = "d".repeat(64);
    assert_eq!(
        notes_checksum(&format!("SHA-256: {hex}\nSHA-256: {other}")),
        None
    );
    // Same value twice is fine; uppercase normalizes.
    assert_eq!(
        notes_checksum(&format!("SHA-256: {}\nSHA-256: {hex}", hex.to_uppercase())),
        Some(hex)
    );
}

#[test]
fn notes_render_text_only_and_checksum_line_dropped() {
    let hex = "e".repeat(64);
    let notes = format!(
        "## What's different since 0.44.0\n\n### Added\n\n- **Auto-update** — see [notes](javascript:alert(1)) and `code`\n- <script>alert(1)</script> stays text\n\nSHA-256: {hex}\n"
    );
    let blocks = parse_notes(&notes);
    assert_eq!(
        blocks[0],
        NoteBlock::Heading("What's different since 0.44.0".into())
    );
    assert_eq!(blocks[1], NoteBlock::Section("Added".into()));
    let plain = notes_plain(&notes);
    assert!(plain.contains("Auto-update"));
    assert!(plain.contains("<script>alert(1)</script> stays text"));
    assert!(!plain.contains(&hex), "checksum line must not render");
    assert!(!plain.contains("javascript:"));
    assert!(!plain.contains("**"));
}

#[test]
fn verify_download_gates() {
    let bytes = pe_fixture(600_000);
    let asset = ReleaseAsset {
        name: "Pico.exe".into(),
        url: "https://github.com/x".into(),
        size: bytes.len() as u64,
        sha256: Some(pico_core::core::sha256::sha256_hex(&bytes)),
    };
    assert!(verify_download(&bytes, &asset).is_ok());
    // No checksum: refused.
    let no_hash = ReleaseAsset {
        sha256: None,
        ..asset.clone()
    };
    assert!(verify_download(&bytes, &no_hash).is_err());
    assert!(checksum_preflight(&Release {
        asset: Some(no_hash),
        ..release("0.45.0")
    })
    .is_err());
    // Wrong hash: refused.
    let wrong = ReleaseAsset {
        sha256: Some("0".repeat(64)),
        ..asset.clone()
    };
    assert!(verify_download(&bytes, &wrong).is_err());
    // Truncated: refused.
    assert!(verify_download(&bytes[..1000], &asset).is_err());
    // Hash-matching non-PE: refused.
    let junk = vec![7u8; 600_000];
    let junk_asset = ReleaseAsset {
        size: junk.len() as u64,
        sha256: Some(pico_core::core::sha256::sha256_hex(&junk)),
        ..asset.clone()
    };
    assert!(verify_download(&junk, &junk_asset).is_err());
    assert!(is_pe_exe(&bytes));
    assert!(!is_pe_exe(&junk));
}

#[test]
fn journal_launch_state_machine() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    assert_eq!(
        launch_action(None, exe, "0.45.0", 1_000_000),
        LaunchAction::Run
    );
    let mut j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_000),
        LaunchAction::CountAndRun
    );
    j.attempts = 2;
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_000),
        LaunchAction::CountAndRun
    );
    j.attempts = MAX_UPDATE_ATTEMPTS;
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_000),
        LaunchAction::Rollback
    );
    j.confirmed = true;
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_000),
        LaunchAction::ClearAndRun
    );
    // Journal for another copy is ignored.
    let other = Journal::new(r"D:\Pico.exe".into(), "0.44.0".into(), "0.45.0".into());
    assert_eq!(
        launch_action(Some(&other), exe, "0.45.0", 1_000_000),
        LaunchAction::Run
    );
    // Path binding is case/separator-insensitive.
    assert!(paths_equal(r"c:/users/x/downloads/pico.exe", exe));
    assert!(paths_equal(r"\\?\C:\Users\x\Downloads\Pico.exe", exe));
    assert!(!paths_equal("", exe));
    // Blocked version is not auto-offered; newer still is.
    assert!(!auto_offered(&release("0.45.0"), "0.44.0", "0.45.0"));
    assert!(auto_offered(&release("0.45.1"), "0.44.0", "0.45.0"));
}

#[test]
fn banner_and_throttle_policy() {
    assert!(update_banner_visible(Some("0.45.0"), "", true, false));
    assert!(!update_banner_visible(
        Some("0.45.0"),
        "0.45.0",
        true,
        false
    ));
    assert!(update_banner_visible(Some("0.45.1"), "0.45.0", true, false));
    assert!(!update_banner_visible(Some("0.45.0"), "", false, false));
    assert!(update_banner_visible(Some("0.45.0"), "", false, true));
    assert!(!update_banner_visible(None, "", true, true));
    let h = 3_600_000;
    assert!(auto_check_due(10 * h, 0, 6 * h));
    assert!(!auto_check_due(10 * h, 9 * h, 6 * h));
    assert!(auto_check_due(10 * h, 4 * h, 6 * h));
    // Future stamp beyond a day: clock skew, check is due.
    assert!(auto_check_due(10 * h, 10 * h + 25 * h, 6 * h));
}

#[test]
fn prerelease_tag_counts_even_without_flag() {
    // Flag off, prerelease tag: still a prerelease.
    let r = parse_release_json(r#"{"tag_name":"v0.46.0-beta.1","prerelease":false}"#).unwrap();
    assert!(r.prerelease);
    assert!(release_is_prerelease(&r));
    assert!(!update_offered(&r, "0.45.0"));
    assert!(update_offered(&r, "0.46.0-alpha"));
    // Hand-built release, flag off: offered-check agrees.
    assert!(!update_offered(&release("0.46.0-rc.1"), "0.45.0"));
    assert!(update_offered(&release("0.46.0"), "0.45.0"));
}

#[test]
fn blocked_and_dismissed_match_normalized() {
    assert!(versions_equal("v0.45.0", "0.45.0"));
    assert!(versions_equal("0.45.0+build7", "v0.45.0"));
    assert!(versions_equal("V0.45.0+build", "0.45.0+other"));
    assert!(!versions_equal("0.45.1", "0.45.0"));
    assert!(!versions_equal("", ""));
    assert!(!auto_offered(&release("0.45.0+build"), "0.44.0", "v0.45.0"));
    assert!(!auto_offered(&release("0.45.0"), "0.44.0", "0.45.0+build"));
    assert!(auto_offered(&release("0.45.1"), "0.44.0", "v0.45.0"));
    assert!(!update_banner_visible(
        Some("0.45.0+build"),
        "v0.45.0",
        true,
        false
    ));
    assert!(update_banner_visible(
        Some("0.45.1"),
        "v0.45.0",
        true,
        false
    ));
}

#[test]
fn checksum_found_beyond_display_truncation() {
    let hex = "f".repeat(64);
    // Checksum line sits past the 12k display cap.
    let filler = "x".repeat(MAX_NOTES_CHARS + 500);
    let body = format!("{filler}\nSHA-256: {hex}");
    let text = format!(
        r#"{{"tag_name":"0.45.0","body":{},"assets":[{{"name":"Pico.exe","browser_download_url":"https://github.com/x/Pico.exe","size":2700000}}]}}"#,
        serde_json::to_string(&body).unwrap()
    );
    let r = parse_release_json(&text).unwrap();
    assert_eq!(r.notes.chars().count(), MAX_NOTES_CHARS);
    assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(&hex[..]));
    // A disagreeing checksum past the cap also aborts.
    let other = "a".repeat(64);
    let text = format!(
        r#"{{"tag_name":"0.45.0","body":{},"assets":[{{"name":"Pico.exe","browser_download_url":"https://github.com/x/Pico.exe","size":2700000,"digest":"sha256:{other}"}}]}}"#,
        serde_json::to_string(&body).unwrap()
    );
    assert!(parse_release_json(&text).is_err());
}

#[test]
fn pe_gate_rejects_dll_and_truncated_sections() {
    let bytes = pe_fixture(600_000);
    assert!(is_pe_exe(&bytes));
    // DLL characteristic set: refused.
    let mut dll = bytes.clone();
    dll[150..152].copy_from_slice(&0x2022u16.to_le_bytes());
    assert!(!is_pe_exe(&dll));
    // Section raw data beyond EOF: refused.
    let mut trunc = bytes.clone();
    trunc[392 + 16..392 + 20].copy_from_slice(&900_000u32.to_le_bytes());
    assert!(!is_pe_exe(&trunc));
    // Section table beyond EOF (many sections claimed).
    let mut table = bytes.clone();
    table[134..136].copy_from_slice(&20_000u16.to_le_bytes());
    assert!(!is_pe_exe(&table));
    // No sections at all: refused.
    let mut none = bytes.clone();
    none[134..136].copy_from_slice(&0u16.to_le_bytes());
    assert!(!is_pe_exe(&none));
}

#[test]
fn preflight_refuses_below_size_floor() {
    let small = Release {
        asset: Some(ReleaseAsset {
            name: "Pico.exe".into(),
            url: "https://github.com/x".into(),
            size: (MIN_EXE_BYTES - 1) as u64,
            sha256: Some("a".repeat(64)),
        }),
        ..release("0.45.0")
    };
    assert!(checksum_preflight(&small).is_err());
    let ok = Release {
        asset: Some(ReleaseAsset {
            size: MIN_EXE_BYTES as u64,
            ..small.asset.clone().unwrap()
        }),
        ..release("0.45.0")
    };
    assert!(checksum_preflight(&ok).is_ok());
}

#[test]
fn journal_pending_refusal_logic() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    assert_eq!(journal_install_block(None, exe), JournalInstallBlock::None);
    assert!(!pending_journal_blocks_download(None, exe));
    assert!(!confirm_may_delete_old(None, exe, "0.45.0"));
    // Pending for this exe: install and download both refuse,
    // whatever version it names; confirm may delete .old.
    let mut j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    assert_eq!(
        journal_install_block(Some(&j), exe),
        JournalInstallBlock::ThisExePending
    );
    assert!(pending_journal_blocks_download(Some(&j), exe));
    assert!(confirm_may_delete_old(Some(&j), exe, "0.45.0"));
    // Pending for another copy: install refuses (never
    // overwrite), download for this exe is not blocked, and
    // confirm must not delete this exe's .old.
    let other = Journal::new(r"D:\Pico.exe".into(), "0.44.0".into(), "0.45.0".into());
    assert_eq!(
        journal_install_block(Some(&other), exe),
        JournalInstallBlock::OtherExePending
    );
    assert!(!pending_journal_blocks_download(Some(&other), exe));
    assert!(!confirm_may_delete_old(Some(&other), exe, "0.45.0"));
    // Settled journal blocks nothing and confirm deletes
    // nothing.
    j.pending = false;
    assert_eq!(
        journal_install_block(Some(&j), exe),
        JournalInstallBlock::None
    );
    assert!(!pending_journal_blocks_download(Some(&j), exe));
    assert!(!confirm_may_delete_old(Some(&j), exe, "0.45.0"));
}

#[test]
fn carried_blocked_version_is_this_exes_own_only() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    let mut mine = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    mine.blocked_version = "0.43.0".into();
    mine.pending = false;
    assert_eq!(carried_blocked_version(Some(&mine), exe), "0.43.0");
    // Another copy's journal: its blocked version must
    // not carry into this exe's install.
    let mut other = Journal::new(r"D:\Pico.exe".into(), "0.44.0".into(), "0.45.0".into());
    other.blocked_version = "0.43.0".into();
    other.pending = false;
    assert_eq!(carried_blocked_version(Some(&other), exe), "");
    assert_eq!(carried_blocked_version(None, exe), "");
}

#[test]
fn journal_bound_to_running_version() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    // Pending 0.44.0 -> 0.45.0, but the old exe is running:
    // the swap never landed. Never count, confirm, or roll
    // back the old copy; settle instead.
    let mut j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    assert_eq!(
        launch_action(Some(&j), exe, "0.44.0", 1_000_000),
        LaunchAction::SettleAndRun
    );
    j.attempts = MAX_UPDATE_ATTEMPTS;
    assert_eq!(
        launch_action(Some(&j), exe, "0.44.0", 1_000_000),
        LaunchAction::SettleAndRun,
        "attempts past the limit must not roll back the old exe"
    );
    j.confirmed = true;
    assert_eq!(
        launch_action(Some(&j), exe, "0.44.0", 1_000_000),
        LaunchAction::SettleAndRun,
        "confirmed must not clear/delete .old from the old exe"
    );
    // A third version (manual install/restore) settles too.
    assert_eq!(
        launch_action(Some(&j), exe, "0.46.0", 1_000_000),
        LaunchAction::SettleAndRun
    );
    assert_eq!(
        launch_action(Some(&j), exe, "0.43.0", 1_000_000),
        LaunchAction::SettleAndRun
    );
    // Running the to-version (normalized) acts as before.
    j.confirmed = false;
    j.attempts = 0;
    assert_eq!(
        launch_action(Some(&j), exe, "v0.45.0+build", 1_000_000),
        LaunchAction::CountAndRun
    );
    // Confirm may delete .old only from the to-version.
    assert!(confirm_may_delete_old(Some(&j), exe, "0.45.0"));
    assert!(!confirm_may_delete_old(Some(&j), exe, "0.44.0"));
    assert!(!confirm_may_delete_old(Some(&j), exe, "0.46.0"));
}

#[test]
fn settled_journal_blocks_only_proven_bad_revert() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    // Swap never landed (no attempts): settle, block
    // nothing, the update may be retried.
    let j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    let s = j.settled("0.44.0");
    assert!(!s.pending && s.attempts == 0 && s.blocked_version.is_empty());
    // To-version launched unconfirmed, from-version back:
    // manual revert of a bad copy; block re-offer.
    let mut j = j.clone();
    j.attempts = 2;
    j.last_attempt_ms = 123;
    let s = j.settled("0.44.0");
    assert!(!s.pending && s.attempts == 0 && s.last_attempt_ms == 0);
    assert_eq!(s.blocked_version, "0.45.0");
    // Confirmed healthy once, then restored by hand: the
    // version was proven, never blocked for that.
    j.confirmed = true;
    assert!(j.settled("0.44.0").blocked_version.is_empty());
    // Another version running: prior blocked memory kept,
    // to-version not newly blocked.
    j.confirmed = false;
    j.blocked_version = "0.44.5".into();
    assert_eq!(j.settled("0.46.0").blocked_version, "0.44.5");
}

#[test]
fn attempts_count_once_per_start_episode() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    let mut j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    j.attempts = 1;
    j.last_attempt_ms = 1_000_000;
    // Concurrent Ctrl+N / quick reopen inside the interval:
    // same episode, no new count.
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_000 + 5_000),
        LaunchAction::Run
    );
    // A later unproven start counts again.
    assert_eq!(
        launch_action(
            Some(&j),
            exe,
            "0.45.0",
            1_000_000 + ATTEMPT_COUNT_INTERVAL_MS
        ),
        LaunchAction::CountAndRun
    );
    // Clock skew: a stamp far in the future cannot suppress
    // counting indefinitely.
    assert!(attempt_due(
        1_000_000,
        1_000_000 + ATTEMPT_COUNT_INTERVAL_MS + 1
    ));
    assert!(!attempt_due(1_000_000, 1_000_000 + 1_000));
    assert!(attempt_due(1_000_000, 0));
    // Rollback-due still rolls back inside the interval:
    // three spaced unproven starts already happened.
    j.attempts = MAX_UPDATE_ATTEMPTS;
    assert_eq!(
        launch_action(Some(&j), exe, "0.45.0", 1_000_001),
        LaunchAction::Rollback
    );
}

#[test]
fn clean_exit_resets_only_pending_to_version() {
    let exe = r"C:\Users\x\Downloads\Pico.exe";
    let mut j = Journal::new(exe.into(), "0.44.0".into(), "0.45.0".into());
    j.attempts = 2;
    assert!(clean_exit_resets_attempts(Some(&j), exe, "0.45.0"));
    // Old exe / other version / other copy: no reset.
    assert!(!clean_exit_resets_attempts(Some(&j), exe, "0.44.0"));
    assert!(!clean_exit_resets_attempts(
        Some(&j),
        r"D:\Pico.exe",
        "0.45.0"
    ));
    assert!(!clean_exit_resets_attempts(None, exe, "0.45.0"));
    // Nothing counted, confirmed, or settled: nothing to do.
    j.attempts = 0;
    assert!(!clean_exit_resets_attempts(Some(&j), exe, "0.45.0"));
    j.attempts = 2;
    j.confirmed = true;
    assert!(!clean_exit_resets_attempts(Some(&j), exe, "0.45.0"));
    j.confirmed = false;
    j.pending = false;
    assert!(!clean_exit_resets_attempts(Some(&j), exe, "0.45.0"));
}

#[test]
fn staged_guard_refuses_downgrade_blocked_prerelease() {
    assert!(staged_install_guard("0.45.0", "0.44.0", "").is_ok());
    // Same version and downgrade refuse (staged before a
    // manual upgrade, installed after).
    assert!(staged_install_guard("0.45.0", "0.45.0", "").is_err());
    assert!(staged_install_guard("0.44.0", "0.45.0", "").is_err());
    // Blocked rolled-back version refuses, normalized.
    assert!(staged_install_guard("0.45.0", "0.44.0", "0.45.0").is_err());
    assert!(staged_install_guard("v0.45.0+build", "0.44.0", "0.45.0").is_err());
    assert!(staged_install_guard("0.45.1", "0.44.0", "0.45.0").is_ok());
    // Prerelease staged over a release copy refuses; over a
    // prerelease copy it may install.
    assert!(staged_install_guard("0.46.0-beta", "0.45.0", "").is_err());
    assert!(staged_install_guard("0.46.0-beta", "0.46.0-alpha", "").is_ok());
}

#[test]
fn corrupt_journal_refuses_and_quarantine_names_unique() {
    assert!(corrupt_journal_refusal(JournalReadKind::Corrupt).is_some());
    assert!(corrupt_journal_refusal(JournalReadKind::Missing).is_none());
    assert!(corrupt_journal_refusal(JournalReadKind::Present).is_none());
    assert_eq!(next_quarantine_name(&[]), "update.json.corrupt");
    assert_eq!(
        next_quarantine_name(&["update.json.corrupt".into()]),
        "update.json.corrupt-1"
    );
    assert_eq!(
        next_quarantine_name(&[
            "update.json.corrupt".into(),
            "update.json.corrupt-1".into(),
            "UPDATE.JSON.CORRUPT-2".into(),
        ]),
        "update.json.corrupt-3"
    );
    // A gap is reused; unrelated files do not matter.
    assert_eq!(
        next_quarantine_name(&["update.json".into(), "update.json.corrupt-1".into()]),
        "update.json.corrupt"
    );
}

#[test]
fn duplicate_asset_past_scan_window_refused() {
    let asset = |name: &str, host: &str| {
        format!(
            r#"{{"name":"{name}","browser_download_url":"https://{host}/x/{name}","size":2700000}}"#
        )
    };
    let filler = |n: usize| {
        (0..n)
            .map(|i| asset(&format!("file{i}.txt"), "github.com"))
            .collect::<Vec<_>>()
            .join(",")
    };
    // Exactly one Pico.exe, past the old 64-asset window:
    // picked.
    let text = format!(
        r#"{{"tag_name":"0.45.0","assets":[{filler},{pico}]}}"#,
        filler = filler(100),
        pico = asset("Pico.exe", "github.com")
    );
    assert!(parse_release_json(&text).unwrap().asset.is_some());
    // A second Pico.exe past the window: ambiguous, refused
    // (previously invisible to the scan and installed).
    let text = format!(
        r#"{{"tag_name":"0.45.0","assets":[{pico},{filler},{pico2}]}}"#,
        pico = asset("Pico.exe", "github.com"),
        filler = filler(100),
        pico2 = asset("pico.exe", "github.com")
    );
    assert!(parse_release_json(&text).unwrap().asset.is_none());
    // A duplicate on a disallowed host still counts.
    let text = format!(
        r#"{{"tag_name":"0.45.0","assets":[{pico},{evil}]}}"#,
        pico = asset("Pico.exe", "github.com"),
        evil = asset("Pico.exe", "example.com")
    );
    assert!(parse_release_json(&text).unwrap().asset.is_none());
    // Past the asset cap the release is refused outright.
    let text = format!(
        r#"{{"tag_name":"0.45.0","assets":[{filler}]}}"#,
        filler = filler(MAX_RELEASE_ASSETS + 1)
    );
    assert!(parse_release_json(&text).is_err());
}
