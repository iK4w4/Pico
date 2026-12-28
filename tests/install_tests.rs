//! Managed-install (WinGet / Program Files) behaviour:
//! classification, the self-update guard, and the
//! pending-journal rules. The migration copy itself is
//! pinned in `portable_data.rs` (verified copy, source
//! kept when removal is not asked, existing home wins,
//! failure leaves the source untouched); here the
//! managed wiring that chooses copy-only is pinned.

use pico_core::core::install::{
    classify_path, self_update_block_reason, InstallKind, WINGET_UPGRADE_COMMAND,
};
use pico_core::core::update::{launch_action_for_kind, Journal, LaunchAction};
use std::path::Path;

#[test]
fn managed_paths_classify_managed_and_portable_paths_stay_portable() {
    for (path, want) in [
        // WinGet user scope and machine scope.
        (
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\iK4w4.Pico_Microsoft.Winget.Source_8wekyb3d8bbwe\Pico.exe",
            InstallKind::WinGet,
        ),
        (
            r"C:\Program Files\WinGet\Packages\iK4w4.Pico_Microsoft.Winget.Source_8wekyb3d8bbwe\Pico.exe",
            InstallKind::WinGet,
        ),
        // Program Files by another route.
        (r"C:\Program Files\Pico\Pico.exe", InstallKind::Installed),
        (
            r"C:\Program Files (x86)\Pico\Pico.exe",
            InstallKind::Installed,
        ),
        // Portable homes.
        (r"C:\Users\me\Downloads\Pico.exe", InstallKind::Portable),
        (r"C:\Users\me\Desktop\Pico.exe", InstallKind::Portable),
        (r"D:\Apps\Pico\Pico.exe", InstallKind::Portable),
        // Near misses never match.
        (r"D:\Program Files Backup\Pico.exe", InstallKind::Portable),
        (r"D:\WinGet\PackagesEvil\Pico.exe", InstallKind::Portable),
        // Case and separator variants still match whole.
        (
            "c:/users/me/appdata/local/microsoft/winget/packages/x/Pico.exe",
            InstallKind::WinGet,
        ),
        (r"C:\PROGRAM FILES\PICO\PICO.EXE", InstallKind::Installed),
    ] {
        assert_eq!(classify_path(path), want, "{path}");
        assert_eq!(classify_path(path).managed(), want.managed(), "{path}");
    }
}

#[test]
fn managed_copies_get_the_upgrade_command_and_portable_copies_do_not() {
    assert_eq!(
        WINGET_UPGRADE_COMMAND,
        "winget upgrade --id iK4w4.Pico --exact"
    );
    assert_eq!(
        self_update_block_reason(Path::new(r"C:\Users\me\Downloads\Pico.exe")),
        None
    );
    for path in [
        r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\x\Pico.exe",
        r"C:\Program Files\Pico\Pico.exe",
    ] {
        let why = self_update_block_reason(Path::new(path)).expect("managed copy is blocked");
        assert!(why.contains(WINGET_UPGRADE_COMMAND), "{why}");
        assert!(why.contains("will not replace itself"), "{why}");
    }
}

fn journal(exe: &str, attempts: u32, confirmed: bool) -> Journal {
    let mut j = Journal::new(exe.to_string(), "0.45.0".to_string(), "0.46.0".to_string());
    j.attempts = attempts;
    j.confirmed = confirmed;
    j
}

#[test]
fn managed_launch_never_counts_confirms_or_rolls_back() {
    let exe = r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\x\Pico.exe";
    // Rollback-due, count-due, confirmed, and wrong-version
    // records at this exe path all settle; none swaps.
    for (j, current) in [
        (journal(exe, 3, false), "0.46.0"),
        (journal(exe, 0, false), "0.46.0"),
        (journal(exe, 1, true), "0.46.0"),
        (journal(exe, 2, false), "0.45.0"),
        (journal(exe, 0, false), "0.47.0"),
    ] {
        assert_eq!(
            launch_action_for_kind(Some(&j), exe, current, 1_000_000, InstallKind::WinGet),
            LaunchAction::SettleAndRun,
            "{j:?} running {current}"
        );
        assert_eq!(
            launch_action_for_kind(Some(&j), exe, current, 1_000_000, InstallKind::Installed),
            LaunchAction::SettleAndRun,
            "{j:?} running {current}"
        );
    }
    // Settling keeps the proven-bad-version block and
    // clears pending; the `.old` copy is the shell's to
    // leave alone (pinned below).
    let settled = journal(exe, 2, false).settled("0.45.0");
    assert!(!settled.pending);
    assert_eq!(settled.blocked_version, "0.46.0");
    // No record, or a settled one: run.
    assert_eq!(
        launch_action_for_kind(None, exe, "0.46.0", 1_000_000, InstallKind::WinGet),
        LaunchAction::Run
    );
    let mut done = journal(exe, 0, false);
    done.pending = false;
    assert_eq!(
        launch_action_for_kind(Some(&done), exe, "0.46.0", 1_000_000, InstallKind::WinGet),
        LaunchAction::Run
    );
}

#[test]
fn managed_launch_leaves_another_copys_pending_record_untouched() {
    let exe = r"C:\Program Files\Pico\Pico.exe";
    let other = journal(r"C:\Users\me\Downloads\Pico.exe", 3, false);
    assert_eq!(
        launch_action_for_kind(
            Some(&other),
            exe,
            "0.46.0",
            1_000_000,
            InstallKind::Installed
        ),
        LaunchAction::LeaveOtherCopyAndRun
    );
    // The portable state machine is untouched: the same
    // rollback-due record at a portable exe still rolls
    // back, and another copy's record still just runs.
    let portable = r"C:\Users\me\Downloads\Pico.exe";
    assert_eq!(
        launch_action_for_kind(
            Some(&journal(portable, 3, false)),
            portable,
            "0.46.0",
            1_000_000,
            InstallKind::Portable
        ),
        LaunchAction::Rollback
    );
    assert_eq!(
        launch_action_for_kind(
            Some(&journal(r"D:\Apps\Pico.exe", 3, false)),
            portable,
            "0.46.0",
            1_000_000,
            InstallKind::Portable
        ),
        LaunchAction::Run
    );
}

/// The shell wiring, pinned by source scan in the
/// house style: every beside-exe write path refuses a
/// managed copy first, migration is copy-only for one,
/// and the chrome replaces Install with the copyable
/// command. (The pure decisions above are the
/// behaviour; these pins keep the shell executing
/// them.)
#[test]
fn managed_wiring_is_pinned_in_the_shell() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |rel: &str| {
        std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    };
    let updater = read("src/updater.rs");
    // Download and install refuse before staging/swap.
    let download = updater
        .split("pub fn download_and_stage")
        .nth(1)
        .expect("download_and_stage");
    assert!(
        download.find("self_update_block_reason").expect("guard")
            < download.find("prepare_staging_dir").expect("staging"),
        "managed guard must precede staging"
    );
    let install = updater
        .split("pub fn install_staged")
        .nth(1)
        .expect("install_staged");
    assert!(
        install.find("self_update_block_reason").expect("guard")
            < install.find("acquire_lock").expect("lock"),
        "managed guard must precede the install lock and swap"
    );
    // The launch gate and healthy confirm settle a
    // managed record without deleting the `.old` copy.
    assert!(updater.contains("launch_action_for_kind"));
    assert!(updater.contains("LeaveOtherCopyAndRun"));
    let confirm = updater
        .split("pub fn confirm_healthy")
        .nth(1)
        .expect("confirm_healthy")
        .split("pub fn note_clean_exit")
        .next()
        .expect("confirm body");
    assert!(
        confirm.find("managed()").expect("managed branch")
            < confirm.find("cleanup_old").expect("cleanup"),
        "managed confirm must settle before any .old cleanup"
    );

    let app = read("src/app.rs");
    // Migration is copy-only for a managed copy.
    assert!(app.contains("migrate_legacy_home(&legacy_exe, &home_dir, !install_kind.managed())"));
    // No legacy Downloads adoption beside a managed exe.
    assert!(app.contains("legacy_downloads_usable"));
    // Diagnostics carries the kind.
    assert!(app.contains("install_kind: crate::updater::install_kind()"));

    let chrome = read("assets/chrome.html");
    assert!(chrome.contains("Copy command"));
    assert!(chrome.contains("winget upgrade --id iK4w4.Pico --exact"));
    assert!(chrome.contains("managed install, updates via WinGet"));
    assert!(chrome.contains("u.managedMessage"));
}
